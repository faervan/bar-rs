use std::any::TypeId;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};

use bar_rs_derive::Builder;
use handlebars::Handlebars;
use iced::futures::channel::mpsc::Sender;
use iced::widget::rule;
use iced::widget::{column, container, image, row, scrollable, svg, text};
use iced::{
    Color, Element, Padding, Rectangle, Subscription, futures::SinkExt, mouse, stream,
    widget::button::Style,
};
use system_tray::client::{ActivateRequest, Client, Event, UpdateEvent};
use system_tray::data::{BaseMap, apply_menu_diffs};
use system_tray::item::{IconPixmap, Status, StatusNotifierItem};
use system_tray::menu::{MenuItem, MenuType, ToggleState, ToggleType, TrayMenu};
use tokio::sync::{OnceCell, broadcast::error::RecvError, mpsc};

use crate::button::button;
use crate::fill::FillExt;
use crate::impl_wrapper;
use crate::{
    Message, NERD_FONT,
    config::{
        anchor::BarAnchor,
        module_config::{LocalModuleConfig, ModuleConfigOverride},
        popup_config::{PopupConfig, PopupConfigOverride},
    },
};

use super::Module;

/// Placeholder glyph rendered for tray items that provide no icon info at all
/// (no `IconName`, no `IconPixmap`).
const FALLBACK_GLYPH: &str = "\u{f0c9}";

/// Trailing hint on menu items that carry a submenu (`nf-fa-caret-right`,
/// the ▸ triangle). The popup renders the top level only, so the hint is
/// informational.
const SUBMENU_HINT: &str = "\u{f0da}";

/// Capacity of the queue holding client-bound requests (activations, menu
/// opens) until the tray subscription task drains them (see
/// [`TrayMod::request_tx`]).
const REQUEST_QUEUE: usize = 8;

/// Default width of the tray DBusMenu popup. Menus are narrower than the
/// generic popup default (300); overridable via `[module_popup:tray] width`,
/// as is the height (`[module_popup:tray] height`, which otherwise falls back
/// to the shared [`PopupConfig`] height).
const MENU_POPUP_WIDTH: i32 = 250;

/// Process-wide system-tray client, created exactly once.
static SYSTEM_TRAY_CLIENT: OnceCell<Option<Client>> = OnceCell::const_new();

/// Convert an SNI `IconPixmap` pixel buffer from ARGB32 (network byte order,
/// `[A, R, G, B]` per pixel) into the RGBA8 (`[R, G, B, A]`) layout expected by
/// [`image::Handle::from_rgba`].
fn argb32_to_rgba(pixels: &[u8]) -> Vec<u8> {
    let mut rgba = Vec::with_capacity(pixels.len());
    for px in pixels.as_chunks::<4>().0 {
        // px == [A, R, G, B]; emit [R, G, B, A].
        rgba.extend_from_slice(&[px[1], px[2], px[3], px[0]]);
    }
    rgba
}

/// Build an [`image::Handle`] from an SNI icon pixmap, using the first
/// resolution offered. Returns `None` when no pixmap is available.
///
/// Theme-name (`icon_name`) icons are resolved separately by
/// [`resolve_theme_icon`]; callers prefer the pixmap and fall back to the
/// theme lookup.
fn pixmap_to_handle(pixmaps: Option<&[IconPixmap]>) -> Option<image::Handle> {
    let pixmap = pixmaps?.first()?;
    if pixmap.width <= 0 || pixmap.height <= 0 {
        return None;
    }
    Some(image::Handle::from_rgba(
        pixmap.width as u32,
        pixmap.height as u32,
        argb32_to_rgba(&pixmap.pixels),
    ))
}

/// `$XDG_DATA_HOME` (defaulting to `~/.local/share`) followed by each entry
/// of `$XDG_DATA_DIRS` (defaulting to `/usr/local/share:/usr/share`).
/// Refer: <https://specifications.freedesktop.org/basedir/latest/>
fn xdg_data_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();

    if let Some(data_home) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        dirs.push(PathBuf::from(data_home));
    } else if let Ok(home) = std::env::var("HOME") {
        dirs.push(PathBuf::from(home).join(".local/share"));
    }

    let data_dirs = std::env::var_os("XDG_DATA_DIRS")
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| "/usr/local/share:/usr/share".into());
    dirs.extend(std::env::split_paths(&data_dirs).filter(|dir| !dir.as_os_str().is_empty()));

    dirs
}

/// The desktop's GTK icon theme name, read from `gtk-4.0/settings.ini` then
/// `gtk-3.0/settings.ini` under `$XDG_CONFIG_HOME` (defaulting to `~/.config`).
/// Refer: <https://docs.gtk.org/gtk4/property.Settings.gtk-icon-theme-name.html>
fn gtk_icon_theme_name() -> Option<String> {
    let config_home = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))?;

    for version in ["gtk-4.0", "gtk-3.0"] {
        let Ok(contents) = std::fs::read_to_string(config_home.join(version).join("settings.ini"))
        else {
            continue;
        };
        for line in contents.lines() {
            let line = line.trim();
            if let Some((key, value)) = line.split_once('=')
                && key.trim() == "gtk-icon-theme-name"
                && !value.trim().is_empty()
            {
                return Some(value.trim().to_string());
            }
        }
    }

    None
}

/// The pixels backing a tray icon: a raster handle (SNI pixmap or a PNG
/// theme file), a vector handle for SVG theme icons (themes like
/// `breeze-dark` ship SVGs only), or a font glyph mapped via `icon_map`.
#[derive(Clone, Debug)]
enum IconSource {
    Raster(image::Handle),
    Vector(svg::Handle),
    /// A single-character font glyph replacing an app-reported icon name.
    Glyph(String),
}

/// Build the [`IconSource`] for a resolved theme file, keyed by its
/// extension. Both PNG and SVG are understood.
fn icon_source_from_path(path: &Path) -> Option<IconSource> {
    match path.extension().and_then(|ext| ext.to_str()) {
        Some("png") => Some(IconSource::Raster(image::Handle::from_path(path))),
        Some("svg") => Some(IconSource::Vector(svg::Handle::from_path(path))),
        _ => None,
    }
}

/// Render an [`IconSource`] at a fixed size. `color` tints glyph sources
/// (raster and vector handles carry their own pixels).
/// The element lifetime is a free parameter (not tied to `icon`'s borrow) so
/// callers can place the result wherever their own elision rules require.
fn icon_source_widget<'a>(icon: &IconSource, size: f32, color: Color) -> Element<'a, Message> {
    match icon {
        IconSource::Raster(handle) => image(handle.clone()).width(size).height(size).into(),
        IconSource::Vector(handle) => svg(handle.clone()).width(size).height(size).into(),
        IconSource::Glyph(glyph) => text(glyph.clone())
            .font(NERD_FONT)
            .size(size)
            .color(color)
            .center()
            .width(size)
            .height(size)
            .into(),
    }
}

/// Find `<name>.svg` and `<name>.png`
/// under an icon theme root. Searches breadth-first over category and size
/// subdirectories (bounded depth) so the shallowest match wins and a huge
/// theme can't stall the lookup. SVG takes priority when a theme ships both
/// formats.
fn find_theme_icon(root: &Path, name: &str) -> Option<PathBuf> {
    // Candidate file names in priority order.
    let mut file_names = Vec::with_capacity(2);
    file_names.push(format!("{name}.svg"));
    file_names.push(format!("{name}.png"));

    // Directory depths: theme root (0), category (1), size (2); icon files
    // live at depth <= 4 under the root. Gajim for example needs at least 3.
    const MAX_DIR_DEPTH: usize = 3;

    let mut queue = VecDeque::from([(root.to_path_buf(), 0usize)]);
    while let Some((dir, depth)) = queue.pop_front() {
        for file_name in &file_names {
            let candidate = dir.join(file_name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
        if depth == MAX_DIR_DEPTH {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut subdirs: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok())
            .map(|entry| entry.path())
            .filter(|path| path.is_dir())
            .collect();
        subdirs.sort();
        queue.extend(subdirs.into_iter().map(|path| (path, depth + 1)));
    }

    None
}

/// Resolve an SNI `icon_name` to an icon via the freedesktop icon theme
/// lookup: the app-provided `theme_path` first (a directory to search, or
/// treated as a theme name), then the desktop's GTK theme, then `hicolor`.
///
/// PNG and SVG theme files are both resolved (the active `breeze-dark`
/// theme, for one, is 100% SVG).
fn resolve_theme_icon(icon_name: Option<&str>, theme_path: Option<&str>) -> Option<IconSource> {
    let name = icon_name?.trim();
    if name.is_empty() {
        return None;
    }

    let mut roots = Vec::new();
    if let Some(path) = theme_path.map(str::trim).filter(|p| !p.is_empty()) {
        let path = PathBuf::from(path);
        if path.is_dir() {
            roots.push(path);
        } else {
            // Some apps put a theme name here instead of a path.
            roots.extend(
                xdg_data_dirs()
                    .into_iter()
                    .map(|dir| dir.join("icons").join(&path)),
            );
        }
    }
    if let Some(theme) = gtk_icon_theme_name() {
        roots.extend(
            xdg_data_dirs()
                .into_iter()
                .map(|dir| dir.join("icons").join(&theme)),
        );
    }
    roots.extend(
        xdg_data_dirs()
            .into_iter()
            .map(|dir| dir.join("icons").join("hicolor")),
    );

    roots
        .into_iter()
        .find_map(|root| find_theme_icon(&root, name))
        .and_then(|path| icon_source_from_path(&path))
}

/// Parse the comma-separated `name=replacement` pairs of the `icon_map`
/// config value: each pair maps an SNI icon name to
///  - a replacement theme icon name
///  - image path, or
///  - font glyph. `\u{…}` decoded by `decode_unicode_escapes`
///
/// Entries without an `=`, empty key or empty value are dropped (with a warning).
fn parse_icon_map(value: Option<&String>) -> Vec<(String, String)> {
    let mut map = Vec::new();
    let Some(value) = value else {
        return map;
    };
    for entry in value.split(',') {
        let entry = entry.trim();
        if entry.is_empty() {
            continue;
        }
        match entry.split_once('=') {
            Some((name, replacement))
                if !name.trim().is_empty() && !replacement.trim().is_empty() =>
            {
                map.push((
                    name.trim().to_string(),
                    decode_unicode_escapes(replacement.trim()),
                ))
            }
            _ => eprintln!(
                "icon_map: ignoring malformed entry {entry:?} (expected name=replacement)"
            ),
        }
    }
    map
}

/// Decode `\u{…}` escape sequences (e.g. `\u{1f4df}`).
/// - Hex digits are case-insensitive;
/// - malformed or out-of-range sequences are kept as-is (with a warning)
fn decode_unicode_escapes(value: &str) -> String {
    const ESCAPE: &str = "\\u{";
    let mut out = String::with_capacity(value.len());
    let mut rest = value;
    while let Some(pos) = rest.find(ESCAPE) {
        out.push_str(&rest[..pos]);
        let after = &rest[pos + ESCAPE.len()..];
        match after.find('}') {
            Some(end) => match u32::from_str_radix(after[..end].trim(), 16)
                .ok()
                .and_then(char::from_u32)
            {
                Some(c) => {
                    out.push(c);
                    rest = &after[end + 1..];
                }
                None => {
                    eprintln!("icon_map: invalid unicode escape in {value:?}");
                    out.push_str(ESCAPE);
                    rest = after;
                }
            },
            None => {
                eprintln!("icon_map: unterminated unicode escape in {value:?}");
                out.push_str(ESCAPE);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn is_path_like(value: &str) -> bool {
    value.starts_with('/')
        || value.starts_with("./")
        || value.starts_with("../")
        || value.starts_with("~/")
}

fn expand_tilde(value: &str) -> PathBuf {
    match value.strip_prefix("~/") {
        Some(rest) => std::env::var_os("HOME")
            .map(|home| PathBuf::from(home).join(rest))
            .unwrap_or_else(|| PathBuf::from(value)),
        None => PathBuf::from(value),
    }
}

/// Resolve an `icon_map` replacement value:
/// - a path-like value loads from disk (PNG or SVG, like theme files)
/// - a single-character value renders as a font glyph
/// - anything else is looked up as a theme icon name.
fn resolve_icon_replacement(replacement: &str) -> Option<IconSource> {
    if !is_path_like(replacement) {
        // A single Unicode scalar is a font glyph …
        if replacement.chars().count() == 1 {
            return Some(IconSource::Glyph(replacement.to_string()));
        }
        return resolve_theme_icon(Some(replacement), None);
    }
    let path = expand_tilde(replacement);
    if !path.is_file() {
        eprintln!("icon_map: {replacement} is not a file");
        return None;
    }
    let source = icon_source_from_path(&path);
    if source.is_none() {
        eprintln!("icon_map: {} is not a .png or .svg file", path.display());
    }
    source
}

/// Strip mnemonic underscores from a DBusMenu label, per the spec: two
/// consecutive underscores render as a single `_`, and any remaining ones
/// (access-key markers) are dropped — access keys aren't rendered.
///
/// NOTE: system-tray 0.8.9 already strips every `_` from `MenuItem::label`
/// while parsing the DBus layout, so this is a no-op for live menus; it stays
/// spec-correct for labels arriving via other paths (and in case the crate
/// ever passes labels through verbatim).
fn strip_mnemonics(label: &str) -> String {
    const ESCAPED: &str = "\u{0}";
    label
        .replace("__", ESCAPED)
        .replace('_', "")
        .replace(ESCAPED, "_")
}

/// Leading glyph for a togglable menu item; `None` for items that can't be
/// toggled. The codepoints are the FontAwesome 4 PUA values Nerd Fonts map
/// their `nf-fa-*` glyphs to (check-square / check-square-o / minus for
/// checkmarks, the circle pair for radios).
fn toggle_glyph(toggle_type: ToggleType, toggle_state: ToggleState) -> Option<&'static str> {
    match toggle_type {
        ToggleType::CannotBeToggled => None,
        ToggleType::Checkmark => match toggle_state {
            ToggleState::On => Some("\u{f14a}"),
            ToggleState::Off => Some("\u{f046}"),
            ToggleState::Indeterminate => Some("\u{f068}"),
        },
        ToggleType::Radio => match toggle_state {
            ToggleState::On => Some("\u{f192}"),
            ToggleState::Off => Some("\u{f111}"),
            ToggleState::Indeterminate => Some("\u{f068}"),
        },
    }
}

/// The menu items the popup renders: the visible ones, in layout order
/// (separators included — they render as rules).
fn visible_menu_items(menu: &TrayMenu) -> Vec<&MenuItem> {
    menu.submenus.iter().filter(|item| item.visible).collect()
}

/// The activation a menu row click sends: `None` for rows that aren't
/// interactive (separators and disabled items render without an `on_press`,
/// so they can't produce a request anyway — keeping the mapping total makes
/// that testable).
fn menu_activation(dest: &str, menu_path: &str, item: &MenuItem) -> Option<ActivateRequest> {
    (item.enabled && !matches!(item.menu_type, MenuType::Separator)).then(|| {
        ActivateRequest::MenuItem {
            address: dest.to_string(),
            menu_path: menu_path.to_string(),
            submenu_id: item.id,
        }
    })
}

/// Whether a menu item carries a submenu: DBusMenu signals that with
/// `children-display: "submenu"` and/or a non-empty nested `submenu`. The
/// popup renders the top level only (submenu-bearing items get a ▸ hint),
/// and this drives the close-after-activate decision: leaf activations
/// close the popup, submenu-bearing items keep it open.
fn has_children(item: &MenuItem) -> bool {
    !item.submenu.is_empty() || item.children_display.as_deref() == Some("submenu")
}

/// Dim a color for non-interactive content (disabled menu rows): halve the
/// alpha, keeping the hue.
fn dimmed(color: Color) -> Color {
    Color {
        a: color.a / 2.0,
        ..color
    }
}

/// The icon for a menu row: the app-provided PNG bytes first, falling back to
/// a theme-name lookup (menu items carry no theme path of their own).
fn menu_icon_source(item: &MenuItem) -> Option<IconSource> {
    item.icon_data
        .as_deref()
        .filter(|bytes| !bytes.is_empty())
        .map(|bytes| IconSource::Raster(image::Handle::from_bytes(bytes.to_vec())))
        .or_else(|| resolve_theme_icon(item.icon_name.as_deref(), None))
}

/// One tray icon rendered by [`TrayMod`].
#[derive(Clone, Debug)]
struct TrayItem {
    /// Bus name of the item's owner, used to activate it.
    dest: String,
    /// SNI `Id`: application-chosen, consistent between sessions. What the
    /// `filter`/`ignore` config keys match on.
    id: String,
    title: String,
    icon: Option<IconSource>,
    /// Whether the app exported icon info (`IconName`/`IconPixmap`) at all.
    icon_provided: bool,
    /// The item's raw SNI `IconName`, kept so [`TrayItem::apply_icon_map`]
    /// can look up `icon_map` replacements and [`TrayMod::read_config`] can
    /// re-resolve the icon on hot reload.
    icon_name: Option<String>,
    /// The item's raw SNI `IconPixmap`, kept for the same reason.
    icon_pixmap: Option<Vec<IconPixmap>>,
    /// The item's `IconThemePath`, kept so `icon_name` can be re-resolved on
    /// [`UpdateEvent::Icon`] updates (which don't carry it).
    theme_path: Option<String>,
    status: Status,
    /// SNI `Menu`: DBus object path of the app's `com.canonical.dbusmenu` export.
    menu_path: Option<String>,
    /// Latest DBusMenu root layout, when the app exports a menu.
    menu_tree: Option<TrayMenu>,
}

impl TrayItem {
    /// Build a tray item from an SNI `StatusNotifierItem`.
    fn from_notifier(dest: String, item: &StatusNotifierItem) -> Self {
        Self {
            dest,
            id: item.id.clone(),
            title: item.title.clone().unwrap_or_default(),
            icon: item_icon(item),
            icon_provided: icon_info_provided(
                item.icon_name.as_deref(),
                item.icon_pixmap.as_deref(),
            ),
            icon_name: item.icon_name.clone(),
            icon_pixmap: item.icon_pixmap.clone(),
            theme_path: item.icon_theme_path.clone(),
            status: item.status,
            menu_path: item.menu.clone(),
            menu_tree: None,
        }
    }

    /// Try replace the resolved icon when the item's SNI `IconName` with
    /// the `icon_map` and resolves replacement
    fn apply_icon_map(&mut self, icon_map: &[(String, String)]) {
        let Some(name) = self
            .icon_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
        else {
            return;
        };
        let Some((_, replacement)) = icon_map.iter().find(|(key, _)| key == name) else {
            return;
        };
        if let Some(icon) = resolve_icon_replacement(replacement) {
            self.icon = Some(icon);
        }
    }

    /// Apply an SNI update event to this item in place.
    fn apply_update(&mut self, update: UpdateEvent) {
        match update {
            UpdateEvent::Icon {
                icon_name,
                icon_pixmap,
            } => {
                self.icon = item_icon_from(
                    icon_name.as_deref(),
                    icon_pixmap.as_deref(),
                    self.theme_path.as_deref(),
                );
                self.icon_provided =
                    icon_info_provided(icon_name.as_deref(), icon_pixmap.as_deref());
                self.icon_name = icon_name; // raw, will resolved when `icon_map` changes.
                self.icon_pixmap = icon_pixmap; // raw, will resolved when `icon_map` changes.
            }
            UpdateEvent::Status(status) => self.status = status,
            UpdateEvent::Title(title) => self.title = title.unwrap_or_default(),
            // DBusMenu trees: `Menu` replaces the root layout,
            // `MenuDiff` patches it in place. `MenuConnect` is redundant — it
            // carries the same object path as `StatusNotifierItem::menu` and
            // is immediately followed by a `Menu` event.
            UpdateEvent::Menu(menu) => self.menu_tree = Some(menu),
            UpdateEvent::MenuDiff(diffs) => {
                if let Some(tree) = self.menu_tree.as_mut() {
                    // NOTE: the crate's `apply_menu_diffs` only patches
                    // top-level items; diffs targeting nested submenu ids are
                    // dropped (the popup renders the top level only).
                    apply_menu_diffs(tree, &diffs);
                }
            }
            // `Tooltip`, `AttentionIcon` and `OverlayIcon` have no corresponding
            // field yet.
            _ => {}
        }
    }
}

/// Resolve the icon for an SNI item: the pixmap takes priority, falling back
/// to a theme-name lookup.
fn item_icon(item: &StatusNotifierItem) -> Option<IconSource> {
    item_icon_from(
        item.icon_name.as_deref(),
        item.icon_pixmap.as_deref(),
        item.icon_theme_path.as_deref(),
    )
}

/// Whether an SNI item carries any icon info at all: a non-empty `IconName`
/// or a non-empty `IconPixmap`. Empty/absent on both means the app exports no
/// icon, which is the only case [`FALLBACK_GLYPH`] stands in for.
fn icon_info_provided(icon_name: Option<&str>, icon_pixmap: Option<&[IconPixmap]>) -> bool {
    icon_name.is_some_and(|name| !name.trim().is_empty())
        || icon_pixmap.is_some_and(|pixmap| !pixmap.is_empty())
}

/// Resolve an icon from its individual parts: pixmap first, then theme name.
fn item_icon_from(
    icon_name: Option<&str>,
    icon_pixmap: Option<&[IconPixmap]>,
    theme_path: Option<&str>,
) -> Option<IconSource> {
    pixmap_to_handle(icon_pixmap)
        .map(IconSource::Raster)
        .or_else(|| resolve_theme_icon(icon_name, theme_path))
}

/// Build the SNI activation request for a left/right click
fn activate_request(dest: &str, secondary: bool, x: i32, y: i32) -> ActivateRequest {
    if secondary {
        ActivateRequest::Secondary {
            address: dest.to_string(),
            x,
            y,
        }
    } else {
        ActivateRequest::Default {
            address: dest.to_string(),
            x,
            y,
        }
    }
}

/// The `(x, y)` hint for an activation request
fn cursor_xy(cursor: mouse::Cursor) -> (i32, i32) {
    cursor
        .position()
        .map(|position| (position.x as i32, position.y as i32))
        .unwrap_or((0, 0))
}

/// A client-bound request queued by the UI and drained by the tray
/// subscription task, which exclusively owns the `system_tray::Client`.
///
/// Click handlers can only `try_send` (no runtime context to await a DBus
/// call), so everything client-bound funnels through here; the task turns
/// each request into DBus calls plus — for opening/closing the popup — the
/// `Message::Popup` toggle that `Bar::update` interprets.
#[derive(Debug, Clone)]
enum TrayRequest {
    /// SNI/DBusMenu activation. `close_popup` carries the close-after-activate
    /// decision: leaf menu items close the popup on activation, submenu-bearing
    /// items keep it open.
    Activate {
        request: ActivateRequest,
        close_popup: bool,
    },
    /// Right-click on a menu-bearing tray icon: the task calls DBusMenu
    /// `AboutToShow(id = 0)`, marks [`TrayMod::menu_popup_dest`], and toggles
    /// the popup window using `dimension` (computed from the click's layout).
    OpenMenu {
        dest: String,
        menu_path: String,
        dimension: Rectangle<i32>,
    },
}

/// The request a tray-icon right click produces: items exporting a DBusMenu
/// open the popup (the task fetches the layout via `AboutToShow`), menu-less
/// items fall back to SNI `Secondary` activation. Left-click always stays
/// `Default` activation, popup or not.
fn right_click_request(
    dest: &str,
    menu_path: Option<&str>,
    dimension: Rectangle<i32>,
    x: i32,
    y: i32,
) -> TrayRequest {
    match menu_path {
        Some(menu_path) => TrayRequest::OpenMenu {
            dest: dest.to_string(),
            menu_path: menu_path.to_string(),
            dimension,
        },
        None => TrayRequest::Activate {
            request: activate_request(dest, true, x, y),
            close_popup: false,
        },
    }
}

/// The `Message::Popup` toggle for the tray module's popup window. `main.rs`
/// keys the toggle off the module `TypeId`: closed → open, open → close
/// (clicking a different tray icon while a menu is open therefore closes the
/// popup rather than switching menus). The `dimension` only matters when
/// opening — it positions the window — so the close-after-activate path passes
/// a zero rectangle, which the same-`TypeId` close branch ignores.
fn tray_popup_toggle(dimension: Rectangle<i32>) -> Message {
    Message::Popup {
        type_id: TypeId::of::<TrayMod>(),
        dimension,
    }
}

/// The zero-dimension toggle that closes the tray popup (the same-`TypeId`
/// close branch in `Bar::update` ignores the dimension).
fn tray_popup_close() -> Message {
    tray_popup_toggle(Rectangle {
        x: 0,
        y: 0,
        width: 0,
        height: 0,
    })
}

/// The popup-window transition a right-click on a menu-bearing tray icon
/// produces, given the popup's open state as tracked by the subscription
/// task (`None` closed, `Some(dest)` open showing that item's menu).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PopupTransition {
    /// The popup is closed — open it under the clicked item.
    Open,
    /// The clicked item's menu is already open — close the popup (toggle).
    Close,
    /// A different item's menu is open — switch: close the open window and
    /// reopen it under the clicked item, so the popup repositions beneath the
    /// new icon instead of disappearing.
    Switch,
}

/// Classify a right-click on `dest` against the popup's tracked open state.
fn menu_popup_transition(open_dest: Option<&str>, dest: &str) -> PopupTransition {
    match open_dest {
        None => PopupTransition::Open,
        Some(current) if current == dest => PopupTransition::Close,
        Some(_) => PopupTransition::Switch,
    }
}

/// Cancel the icon padding's effect on the popup's placement.
fn compensate_popup_padding(
    dimension: Rectangle<i32>,
    anchor: BarAnchor,
    padding: Padding,
) -> Rectangle<i32> {
    match anchor {
        BarAnchor::Top => Rectangle {
            y: dimension.y + padding.top as i32 - padding.bottom as i32,
            ..dimension
        },
        BarAnchor::Left => Rectangle {
            x: dimension.x + padding.left as i32 - padding.right as i32,
            ..dimension
        },
        BarAnchor::Bottom | BarAnchor::Right => dimension,
    }
}

/// Message queueing a client-bound request for the tray subscription task.
/// Dropped when the subscription isn't up (client failed to initialize, or
/// is being torn down).
fn tray_request_message(request: TrayRequest) -> Message {
    Message::action(move |registry| {
        let Some(tray) = registry.try_get_module::<TrayMod>() else {
            return;
        };
        let Some(sender) = &tray.request_tx else {
            return;
        };
        if sender.try_send(request).is_err() {
            eprintln!("Failed to queue tray request: queue full or closed");
        }
    })
}

/// Sort key recovering connection order, `:1.10` will after `:1.2`
fn bus_connection_order(dest: &str) -> (u64, &str) {
    let connection = dest
        .rsplit_once('.')
        .and_then(|(_, connection)| connection.parse().ok())
        .unwrap_or(u64::MAX);
    (connection, dest)
}

/// Convert a client snapshot into the event sequence the module folds: one
/// `Event::Add` per item, plus an `Event::Update(UpdateEvent::Menu)` for
/// items that carry a DBusMenu tree (the snapshot pairs each item with its
/// menu, which the live event stream delivers as `Menu` updates).
fn seed_events(items: &BaseMap) -> Vec<Event> {
    let mut entries: Vec<_> = items.iter().collect();
    entries.sort_by_key(|(dest, _)| bus_connection_order(dest));
    entries
        .into_iter()
        .flat_map(|(dest, (item, menu))| {
            let add = Event::Add(dest.clone(), Box::new(item.clone()));
            match menu {
                Some(menu) => vec![
                    add,
                    Event::Update(dest.clone(), UpdateEvent::Menu(menu.clone())),
                ],
                None => vec![add],
            }
        })
        .collect()
}

/// A single bar module rendering a row of StatusNotifierItem icons.
#[derive(Default, Debug, Builder)]
pub struct TrayMod {
    /// Tray icons ordered by bus registration order.
    items: Vec<TrayItem>,
    cfg_override: ModuleConfigOverride,
    /// Styling of the DBusMenu popup window, from `[module_popup:tray]`.
    popup_cfg_override: PopupConfigOverride,
    /// Queues client-bound requests (activations, menu opens) for the
    /// subscription task.
    request_tx: Option<mpsc::Sender<TrayRequest>>,
    /// Bus name of the item whose DBusMenu the popup window shows; set by the
    /// subscription task on every [`TrayRequest::OpenMenu`]. Stale-but-harmless
    /// while the popup is closed: [`TrayMod::popup_view`] only renders while
    /// the window exists, and every open is preceded by an `OpenMenu`.
    menu_popup_dest: Option<String>,
    /// SNI ids shown when `filter` is set; empty shows all.
    filter: Vec<String>,
    /// SNI ids hidden by `ignore`.
    ignore: Vec<String>,
    /// `(icon name, replacement)` pairs:
    /// 0: SNI `IconName` as a key
    /// 1: replacement (another theme icon name, an image path, or glyph)
    icon_map: Vec<(String, String)>,
}

/// Split a comma-separated config value into trimmed, non-empty entries.
fn parse_id_list(value: Option<&String>) -> Vec<String> {
    value
        .map(|value| {
            value
                .split(',')
                .map(str::trim)
                .filter(|entry| !entry.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

impl TrayMod {
    fn render_item(
        &self,
        item: &TrayItem,
        config: &LocalModuleConfig,
        popup_config: &PopupConfig,
        anchor: &BarAnchor,
    ) -> Element<'_, Message> {
        let size = self.cfg_override.icon_size.unwrap_or(config.icon_size);
        let padding = self.cfg_override.icon_margin.unwrap_or(config.icon_margin);
        let icon_color = self.cfg_override.icon_color.unwrap_or(config.icon_color);

        let icon: Element<'_, Message> = match &item.icon {
            Some(icon) => icon_source_widget(icon, size, icon_color),
            // The app exported icon info but it doesn't resolve here, emtpy text keeps the slot's geometry
            None if item.icon_provided => text("").height(size).width(size).into(),
            None => text(FALLBACK_GLYPH)
                .height(size)
                .width(size)
                .font(NERD_FONT)
                .color(icon_color)
                .center()
                .into(),
        };

        let dest_left = item.dest.clone();
        let dest_right = item.dest.clone();
        let menu_path = item.menu_path.clone();
        // Captured by value so the click closures borrow nothing. The popup
        // window defaults to [`MENU_POPUP_WIDTH`] wide and the shared
        // [`PopupConfig`] height tall; `[module_popup:tray]` overrides both.
        let width = self.popup_cfg_override.width.unwrap_or(MENU_POPUP_WIDTH);
        let height = self
            .popup_cfg_override
            .height
            .unwrap_or(popup_config.height);
        let anchor = *anchor;
        button(container(icon).padding(padding))
            .style(|_, _| Style::default())
            .on_press_with_context(move |_, _, cursor, _, _| {
                let (x, y) = cursor_xy(cursor);
                tray_request_message(TrayRequest::Activate {
                    request: activate_request(&dest_left, false, x, y),
                    close_popup: false,
                })
            })
            .on_right_press_with_context(move |event, layout, cursor, clipboard, bounds| {
                let (x, y) = cursor_xy(cursor);
                // Position the popup exactly like the media/battery popups:
                // reuse the shared `Message::popup` factory, then lift its
                // dimension into the request the subscription task turns into
                // the window toggle.
                let popup = Message::popup::<TrayMod>(width, height, &anchor)(
                    event, layout, cursor, clipboard, bounds,
                );
                let dimension = match popup {
                    Message::Popup { dimension, .. } => dimension,
                    _ => unreachable!("Message::popup always builds a Popup message"),
                };
                let dimension = compensate_popup_padding(dimension, anchor, padding);
                tray_request_message(right_click_request(
                    &dest_right,
                    menu_path.as_deref(),
                    dimension,
                    x,
                    y,
                ))
            })
            .into()
    }

    /// The items to render: `ignore` hides listed SNI ids, `filter` (when
    /// set) shows only listed ones.
    fn visible_items(&self) -> Vec<&TrayItem> {
        self.items
            .iter()
            .filter(|item| !self.ignore.contains(&item.id))
            .filter(|item| self.filter.is_empty() || self.filter.contains(&item.id))
            .collect()
    }

    /// Fold one SNI event into the rendered item list.
    fn apply_event(&mut self, event: Event) {
        match event {
            // Upsert by bus name so a re-registered item (or a duplicate Add racing
            // the seed snapshot) never produces a second row.
            Event::Add(dest, item) => {
                let mut tray_item = TrayItem::from_notifier(dest, &item);
                tray_item.apply_icon_map(&self.icon_map);
                match self.items.iter_mut().find(|i| i.dest == tray_item.dest) {
                    Some(existing) => *existing = tray_item,
                    None => self.items.push(tray_item),
                }
            }
            Event::Update(dest, update) => {
                if let Some(item) = self.items.iter_mut().find(|i| i.dest == dest) {
                    item.apply_update(update);
                    item.apply_icon_map(&self.icon_map);
                }
            }
            Event::Remove(dest) => {
                self.items.retain(|i| i.dest != dest);
            }
        }
    }

    /// Reconcile the rendered list against a full client snapshot after the
    /// broadcast stream lagged
    fn resync(&mut self, snapshot: &BaseMap) {
        self.items.retain(|item| snapshot.contains_key(&item.dest));
        for event in seed_events(snapshot) {
            self.apply_event(event);
        }
    }

    /// The tray item whose DBusMenu the popup window shows, together with its
    /// root layout — `None` when there's no menu to show (popup closed, the
    /// app hasn't pushed a layout yet, or the item vanished).
    fn popup_menu_item(&self) -> Option<(&TrayItem, &TrayMenu)> {
        let dest = self.menu_popup_dest.as_deref()?;
        let tray_item = self.items.iter().find(|item| item.dest == dest)?;
        Some((tray_item, tray_item.menu_tree.as_ref()?))
    }

    /// One DBusMenu row: separators render as rules; standard items as a
    /// button row (optional icon, toggle-state glyph, mnemonic-stripped
    /// label, submenu hint). Disabled items get no `on_press` (the vendored
    /// button renders that as disabled) and a dimmed label.
    fn render_menu_row<'a>(
        &self,
        tray_item: &'a TrayItem,
        item: &'a MenuItem,
        config: &'a PopupConfig,
    ) -> Element<'a, Message> {
        let text_color = self
            .popup_cfg_override
            .text_color
            .unwrap_or(config.text_color);
        match item.menu_type {
            MenuType::Separator => rule::horizontal(1)
                .style(move |_| rule::Style {
                    color: text_color,
                    radius: Default::default(),
                    fill_mode: rule::FillMode::Full,
                    snap: false,
                })
                .into(),
            MenuType::Standard => {
                let font_size = self
                    .popup_cfg_override
                    .font_size
                    .unwrap_or(config.font_size);
                let label_color = if item.enabled {
                    text_color
                } else {
                    dimmed(text_color)
                };

                let mut cells: Vec<Element<'a, Message>> = Vec::with_capacity(4);
                if let Some(icon) = menu_icon_source(item) {
                    cells.push(icon_source_widget(
                        &icon,
                        self.popup_cfg_override
                            .icon_size
                            .unwrap_or(config.icon_size),
                        text_color,
                    ));
                }
                if let Some(glyph) = toggle_glyph(item.toggle_type, item.toggle_state) {
                    cells.push(
                        text(glyph)
                            .font(NERD_FONT)
                            .size(font_size)
                            .color(label_color)
                            .into(),
                    );
                }
                cells.push(
                    text(strip_mnemonics(item.label.as_deref().unwrap_or_default()))
                        .size(font_size)
                        .color(label_color)
                        .into(),
                );
                if has_children(item) {
                    cells.push(
                        text(SUBMENU_HINT)
                            .font(NERD_FONT)
                            .size(font_size)
                            .color(dimmed(text_color))
                            .into(),
                    );
                }

                let on_press = menu_activation(
                    &tray_item.dest,
                    tray_item.menu_path.as_deref().unwrap_or_default(),
                    item,
                )
                .map(|request| {
                    tray_request_message(TrayRequest::Activate {
                        request,
                        close_popup: !has_children(item),
                    })
                });

                button(
                    row(cells).spacing(self.popup_cfg_override.spacing.unwrap_or(config.spacing)),
                )
                .on_press_maybe(on_press)
                .style(|_, _| Style::default())
                .into()
            }
        }
    }
}

impl Module for TrayMod {
    fn name(&self) -> String {
        "tray".to_string()
    }

    fn active(&self) -> bool {
        !self.visible_items().is_empty()
    }

    fn view(
        &self,
        config: &LocalModuleConfig,
        popup_config: &PopupConfig,
        anchor: &BarAnchor,
        _handlebars: &Handlebars,
    ) -> Element<'_, Message> {
        let items = self.visible_items();

        let content: Vec<Element<'_, Message>> = items
            .iter()
            .map(|item| self.render_item(item, config, popup_config, anchor))
            .collect();

        button(
            container(row(content).spacing(self.cfg_override.spacing.unwrap_or(config.spacing)))
                .fill(anchor),
        )
        .style(|_, _| Style::default())
        .into()
    }

    fn popup_view<'a>(
        &'a self,
        config: &'a PopupConfig,
        _template: &Handlebars,
    ) -> Element<'a, Message> {
        // Rows of the popup's menu: the visible items of the item marked by
        // `menu_popup_dest`, in layout order. The tree arrives asynchronously —
        // a right-click opens the window and queues `AboutToShow`, and the
        // app's subsequent `LayoutChanged` becomes a `Menu` event — so until
        // then (or permanently, if the app stays quiet) the placeholder shows.
        let content: Element<'a, Message> = match self.popup_menu_item() {
            Some((tray_item, menu)) => scrollable(
                column(
                    visible_menu_items(menu)
                        .into_iter()
                        .map(|item| self.render_menu_row(tray_item, item, config)),
                )
                .spacing(self.popup_cfg_override.spacing.unwrap_or(config.spacing)),
            )
            .into(),
            None => text("No menu available")
                .size(
                    self.popup_cfg_override
                        .font_size
                        .unwrap_or(config.font_size),
                )
                .color(
                    self.popup_cfg_override
                        .text_color
                        .unwrap_or(config.text_color),
                )
                .into(),
        };
        container(content)
            .padding(self.popup_cfg_override.padding.unwrap_or(config.padding))
            .style(|_| container::Style {
                background: Some(
                    self.popup_cfg_override
                        .background
                        .unwrap_or(config.background),
                ),
                border: self.popup_cfg_override.border.unwrap_or(config.border),
                ..Default::default()
            })
            .fill_maybe(
                self.popup_cfg_override
                    .fill_content_to_size
                    .unwrap_or(config.fill_content_to_size),
            )
            .into()
    }

    impl_wrapper!();

    fn read_config(
        &mut self,
        config: &HashMap<String, Option<String>>,
        popup_config: &HashMap<String, Option<String>>,
        _templates: &mut Handlebars,
    ) {
        self.cfg_override = config.into();
        self.popup_cfg_override.update(popup_config);

        self.filter = parse_id_list(config.get("filter").and_then(|v| v.as_ref()));
        self.ignore = parse_id_list(config.get("ignore").and_then(|v| v.as_ref()));
        self.icon_map = parse_icon_map(config.get("icon_map").and_then(|v| v.as_ref()));

        for item in &mut self.items {
            item.icon = item_icon_from(
                item.icon_name.as_deref(),
                item.icon_pixmap.as_deref(),
                item.theme_path.as_deref(),
            );
            item.apply_icon_map(&self.icon_map);
        }
    }

    fn subscription(&self) -> Option<Subscription<Message>> {
        Some(Subscription::run(|| {
            stream::channel(1, |mut sender: Sender<Message>| async move {
                let Some(client) = SYSTEM_TRAY_CLIENT
                    .get_or_init(|| async {
                        match Client::new().await {
                            Ok(client) => Some(client),
                            Err(err) => {
                                eprintln!("Failed to initialize system-tray client: {err}");
                                None
                            }
                        }
                    })
                    .await
                else {
                    return;
                };

                let mut rx = client.subscribe();

                // Client-bound requests are queued by the message handler and
                // drained below — only this task can reach the client.
                let (request_tx, mut request_rx) = mpsc::channel(REQUEST_QUEUE);

                // The popup's open state,`None` closed, `Some(dest)` for that item's menu.
                let mut menu_open_dest: Option<String> = None;

                let seeded = seed_events(
                    &client
                        .items()
                        .lock()
                        .expect("tray snapshot mutex should not be poisoned"),
                );

                if sender
                    .send(Message::update(move |reg| {
                        let tray = reg.get_module_mut::<TrayMod>();
                        for event in seeded {
                            tray.apply_event(event);
                        }
                        tray.request_tx = Some(request_tx);
                    }))
                    .await
                    .is_err()
                {
                    return;
                }

                loop {
                    tokio::select! {
                        event = rx.recv() => match event {
                            Ok(event) => {
                                if sender
                                    .send(Message::update(move |reg| {
                                        reg.get_module_mut::<TrayMod>().apply_event(event);
                                    }))
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                            Err(RecvError::Closed) => return,
                            Err(RecvError::Lagged(_)) => {
                                let snapshot: BaseMap = client
                                    .items()
                                    .lock()
                                    .expect("tray snapshot mutex should not be poisoned")
                                    .clone();
                                if sender
                                    .send(Message::update(move |reg| {
                                        reg.get_module_mut::<TrayMod>()
                                            .resync(&snapshot);
                                    }))
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                            }
                        },
                        request = request_rx.recv() => match request {
                            Some(TrayRequest::Activate { request, close_popup }) => {
                                if let Err(err) = client.activate(request).await {
                                    eprintln!("Failed to activate tray item: {err}");
                                }
                                if close_popup {
                                    menu_open_dest = None;
                                    if sender.send(tray_popup_close()).await.is_err() {
                                        return;
                                    }
                                }
                            }
                            Some(TrayRequest::OpenMenu {
                                dest,
                                menu_path,
                                dimension,
                            }) => {
                                let transition =
                                    menu_popup_transition(menu_open_dest.as_deref(), &dest);
                                menu_open_dest = match transition {
                                    PopupTransition::Close => None,
                                    PopupTransition::Open | PopupTransition::Switch => {
                                        Some(dest.clone())
                                    }
                                };

                                // Mark which item's menu the popup should
                                // render …
                                let dest_for_state = dest.clone();
                                if sender
                                    .send(Message::update(move |reg| {
                                        reg.get_module_mut::<TrayMod>().menu_popup_dest =
                                            Some(dest_for_state);
                                    }))
                                    .await
                                    .is_err()
                                {
                                    return;
                                }
                                match transition {
                                    PopupTransition::Open => {
                                        if sender.send(tray_popup_toggle(dimension)).await.is_err()
                                        {
                                            return;
                                        }
                                    }
                                    PopupTransition::Close => {
                                        if sender.send(tray_popup_close()).await.is_err() {
                                            return;
                                        }
                                    }
                                    PopupTransition::Switch => {
                                        // Close-then-reopen across two updates
                                        if sender.send(tray_popup_close()).await.is_err() {
                                            return;
                                        }
                                        if sender
                                            .send(tray_popup_toggle(dimension))
                                            .await
                                            .is_err()
                                        {
                                            return;
                                        }
                                    }
                                }
                                // DBusMenu spec: ask the app to refresh the
                                // layout before showing the root menu. The
                                // returned bool says whether a LayoutChanged
                                // (and thus a `Menu` event) will follow; the
                                // crate debounces those, so nothing to act on.
                                if let Err(err) = client
                                    .about_to_show_menuitem(dest, menu_path, 0)
                                    .await
                                {
                                    eprintln!("Failed to fetch tray menu layout: {err}");
                                }
                            }
                            // Every sender is gone: the module state holding
                            // one has been replaced, so nothing can queue
                            // requests anymore.
                            None => return,
                        },
                    }
                }
            })
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use system_tray::menu::{MenuDiff, MenuItem, MenuItemUpdate};

    #[test]
    fn clicks_map_to_the_matching_activate_request() {
        assert_eq!(
            activate_request("foo", false, 1, 2),
            ActivateRequest::Default {
                address: "foo".to_string(),
                x: 1,
                y: 2
            }
        );
        assert_eq!(
            activate_request("foo", true, 3, 4),
            ActivateRequest::Secondary {
                address: "foo".to_string(),
                x: 3,
                y: 4
            }
        );
    }

    #[test]
    fn right_click_request_routes_menus_to_open_menu() {
        let dimension = Rectangle {
            x: 1,
            y: 2,
            width: MENU_POPUP_WIDTH,
            height: 300,
        };

        // Menu-bearing item → OpenMenu carrying the path + dimension.
        match right_click_request(":1.a", Some("/org/dbusmenu"), dimension, 3, 4) {
            TrayRequest::OpenMenu {
                dest,
                menu_path,
                dimension: d,
            } => {
                assert_eq!(dest, ":1.a");
                assert_eq!(menu_path, "/org/dbusmenu");
                assert_eq!(d, dimension);
            }
            other => panic!("expected OpenMenu, got {other:?}"),
        }

        // Menu-less item → Secondary activation, no popup involved.
        match right_click_request(":1.b", None, dimension, 5, 6) {
            TrayRequest::Activate {
                request,
                close_popup,
            } => {
                assert_eq!(
                    request,
                    ActivateRequest::Secondary {
                        address: ":1.b".to_string(),
                        x: 5,
                        y: 6,
                    }
                );
                assert!(!close_popup);
            }
            other => panic!("expected Secondary activation, got {other:?}"),
        }
    }

    #[test]
    fn tray_popup_toggle_targets_the_tray_module() {
        // `main.rs` interprets the toggle by TypeId; a mismatch would route the
        // popup window to the wrong module (and panic in `get_module_by_id`).
        let dimension = Rectangle {
            x: 0,
            y: 0,
            width: MENU_POPUP_WIDTH,
            height: 300,
        };
        match tray_popup_toggle(dimension) {
            Message::Popup {
                type_id,
                dimension: d,
            } => {
                assert_eq!(type_id, TypeId::of::<TrayMod>());
                assert_eq!(d, dimension);
            }
            other => panic!("expected a Popup message, got {other:?}"),
        }
    }

    #[test]
    fn tray_popup_close_targets_the_tray_module_with_a_zero_rectangle() {
        // The close path (same-item toggle, close-after-activate) shares the
        // zero-dimension close toggle; `main.rs` ignores its dimension.
        match tray_popup_close() {
            Message::Popup { type_id, dimension } => {
                assert_eq!(type_id, TypeId::of::<TrayMod>());
                assert_eq!(
                    dimension,
                    Rectangle {
                        x: 0,
                        y: 0,
                        width: 0,
                        height: 0
                    }
                );
            }
            other => panic!("expected a Popup message, got {other:?}"),
        }
    }

    #[test]
    fn menu_popup_transition_classifies_open_close_switch() {
        // Popup closed → the click opens it under the clicked item.
        assert_eq!(menu_popup_transition(None, ":1.a"), PopupTransition::Open);
        // The clicked item's menu is already open → the click closes it.
        assert_eq!(
            menu_popup_transition(Some(":1.a"), ":1.a"),
            PopupTransition::Close
        );
        // A different item's menu is open → the click switches to it …
        assert_eq!(
            menu_popup_transition(Some(":1.a"), ":1.b"),
            PopupTransition::Switch
        );
        // … whichever direction the pair goes.
        assert_eq!(
            menu_popup_transition(Some(":1.b"), ":1.a"),
            PopupTransition::Switch
        );
    }

    #[test]
    fn popup_padding_compensation_cancels_the_icon_padding() {
        // The `horizontal.ini` example: `icon_margin = -2 0 -5 0` shrinks the
        // button by 3px vertically.
        // Compensating restores the zero-padding placement when open popup.
        let dimension = Rectangle {
            x: 100,
            y: 13,
            width: MENU_POPUP_WIDTH,
            height: 300,
        };
        let padding = Padding {
            top: -2.,
            right: 0.,
            bottom: -5.,
            left: 0.,
        };
        assert_eq!(
            compensate_popup_padding(dimension, BarAnchor::Top, padding).y,
            16
        );

        // Horizontal padding shifts a left-anchored bar's placement (x =
        // bounds.width) the same way.
        let horizontal = Padding {
            top: 0.,
            right: -3.,
            bottom: 0.,
            left: -2.,
        };
        assert_eq!(
            compensate_popup_padding(dimension, BarAnchor::Left, horizontal).x,
            101
        );

        // Bottom/right anchors place the popup off its own dimensions, which
        // the button's padding doesn't touch.
        assert_eq!(
            compensate_popup_padding(dimension, BarAnchor::Bottom, padding),
            dimension
        );
        assert_eq!(
            compensate_popup_padding(dimension, BarAnchor::Right, padding),
            dimension
        );
    }

    fn tray_item(id: &str) -> TrayItem {
        TrayItem {
            dest: format!(":1.{id}"),
            id: id.to_string(),
            title: String::new(),
            icon: None,
            icon_provided: false,
            icon_name: None,
            icon_pixmap: None,
            theme_path: None,
            status: Status::default(),
            menu_path: None,
            menu_tree: None,
        }
    }

    fn status_notifier_item(id: &str) -> StatusNotifierItem {
        serde_json::from_str(&format!(
            r#"{{"id":"{id}","category":"ApplicationStatus","title":null,"status":"Active","window_id":0,"icon_theme_path":null,"icon_name":null,"icon_pixmap":null,"overlay_icon_name":null,"overlay_icon_pixmap":null,"attention_icon_name":null,"attention_icon_pixmap":null,"attention_movie_name":null,"tool_tip":null,"item_is_menu":false,"menu":null}}"#
        ))
        .unwrap()
    }

    fn menu_item(id: i32, label: &str) -> MenuItem {
        MenuItem {
            id,
            label: Some(label.to_string()),
            ..Default::default()
        }
    }

    fn tray_menu(id: u32, items: Vec<MenuItem>) -> TrayMenu {
        TrayMenu {
            id,
            submenus: items,
        }
    }

    fn visible_ids(tray: &TrayMod) -> Vec<&str> {
        tray.visible_items()
            .iter()
            .map(|item| item.id.as_str())
            .collect()
    }

    #[test]
    fn parse_id_list_splits_comma_separated_values() {
        assert_eq!(
            parse_id_list(Some(&"a, b,,  c".to_string())),
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );
        assert!(parse_id_list(None).is_empty());
        assert!(parse_id_list(Some(&" , ".to_string())).is_empty());
    }

    #[test]
    fn filter_ignore_arranges_items() {
        let mut tray = TrayMod::default();
        tray.items = vec![tray_item("a"), tray_item("b"), tray_item("c")];

        // No config: everything shows, in registration order.
        assert_eq!(visible_ids(&tray), ["a", "b", "c"]);

        // `ignore` hides listed ids.
        tray.ignore = vec!["b".into()];
        assert_eq!(visible_ids(&tray), ["a", "c"]);

        // `filter` shows only listed ids.
        tray.filter = vec!["a".into(), "c".into()];
        assert_eq!(visible_ids(&tray), ["a", "c"]);

        // `ignore` wins over `filter`.
        tray.ignore = vec!["a".into()];
        assert_eq!(visible_ids(&tray), ["c"]);
    }

    #[test]
    fn parse_icon_map_splits_pairs() {
        let value = "spotify-linux-32=spotify-linux-64, foo = /tmp/foo.png, bar=".to_string();
        assert_eq!(
            parse_icon_map(Some(&value)),
            vec![
                (
                    "spotify-linux-32".to_string(),
                    "spotify-linux-64".to_string()
                ),
                ("foo".to_string(), "/tmp/foo.png".to_string()),
            ]
        );
        assert!(parse_icon_map(None).is_empty());
        // Entries with an empty key or replacement are dropped …
        assert!(parse_icon_map(Some(&"foo=".to_string())).is_empty());
        assert!(parse_icon_map(Some(&"=bar".to_string())).is_empty());
        // … while a replacement containing further `=` signs keeps them
        // (only the first `=` separates key from value).
        assert_eq!(
            parse_icon_map(Some(&"foo=a=b".to_string())),
            vec![("foo".to_string(), "a=b".to_string())]
        );
        // `\u{…}` escapes in replacements are decoded at parse time.
        assert_eq!(
            parse_icon_map(Some(&"foo=\\u{41}\\u{42}".to_string())),
            vec![("foo".to_string(), "AB".to_string())]
        );
    }

    #[test]
    fn decode_unicode_escapes_handles_valid_and_malformed_sequences() {
        assert_eq!(decode_unicode_escapes(r"\u{1f4df}"), "📟");
        // Hex digits are case-insensitive …
        assert_eq!(decode_unicode_escapes(r"\u{F0C9}"), "\u{f0c9}");
        // … and escapes may sit inside plain text.
        assert_eq!(decode_unicode_escapes("a\\u{41}b"), "aAb");
        // Malformed or out-of-range sequences are kept verbatim …
        assert_eq!(decode_unicode_escapes(r"\u{zzz}"), r"\u{zzz}");
        assert_eq!(decode_unicode_escapes(r"\u{110000}"), r"\u{110000}");
        assert_eq!(decode_unicode_escapes(r"\u{"), r"\u{");
        // … while escape-free values pass through unchanged.
        assert_eq!(
            decode_unicode_escapes("spotify-linux-64"),
            "spotify-linux-64"
        );
    }

    #[test]
    fn path_like_values_and_tilde_expansion() {
        assert!(is_path_like("/abs/path.png"));
        assert!(is_path_like("./rel.png"));
        assert!(is_path_like("../up.png"));
        assert!(is_path_like("~/tilde.png"));
        assert!(!is_path_like("theme-icon-name"));
        assert!(!is_path_like(""));

        if let Ok(home) = std::env::var("HOME") {
            assert_eq!(
                expand_tilde("~/foo.png"),
                PathBuf::from(home).join("foo.png")
            );
        }
        assert_eq!(expand_tilde("/abs/foo.png"), PathBuf::from("/abs/foo.png"));
    }

    #[test]
    fn icon_map_overrides_item_icons() {
        let dir = std::env::temp_dir().join(format!("bar-rs-icon-map-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let icon_path = dir.join("custom.png");
        std::fs::write(&icon_path, b"fake png").unwrap();
        let svg_path = dir.join("custom.svg");
        std::fs::write(&svg_path, b"<svg/>").unwrap();

        let png_map = parse_icon_map(Some(&format!("some-app-icon={}", icon_path.display())));
        let svg_map = parse_icon_map(Some(&format!("some-app-icon={}", svg_path.display())));
        let missing_map = parse_icon_map(Some(&format!(
            "some-app-icon={}",
            dir.join("missing.png").display()
        )));
        let unknown_name_map =
            parse_icon_map(Some(&"some-app-icon=bar-rs-no-such-icon-xyz".to_string()));

        // A path replacement fills in an item that exports no icon at all …
        let mut item = tray_item("a");
        item.icon_name = Some("some-app-icon".to_string());
        item.apply_icon_map(&png_map);
        assert!(matches!(item.icon, Some(IconSource::Raster(_))));

        // … and wins over an icon the app exported as a pixmap (a .svg
        // replacement swaps the Raster source for a Vector one).
        let mut item = tray_item("b");
        item.icon_name = Some("some-app-icon".to_string());
        item.icon = Some(IconSource::Raster(image::Handle::from_rgba(
            1,
            1,
            vec![0; 4],
        )));
        item.apply_icon_map(&svg_map);
        assert!(matches!(item.icon, Some(IconSource::Vector(_))));

        // Unmapped names are left alone …
        let mut item = tray_item("c");
        item.icon_name = Some("another-app-icon".to_string());
        item.apply_icon_map(&png_map);
        assert!(item.icon.is_none());

        // … and so are items whose replacement doesn't resolve (missing file,
        // unknown theme name): the override degrades to the item's own icon.
        let mut item = tray_item("d");
        item.icon_name = Some("some-app-icon".to_string());
        item.apply_icon_map(&missing_map);
        assert!(item.icon.is_none());
        let mut item = tray_item("e");
        item.icon_name = Some("some-app-icon".to_string());
        item.apply_icon_map(&unknown_name_map);
        assert!(item.icon.is_none());

        // A single-character replacement renders as a font glyph — written
        // either as a `\u{…}` escape or as a raw character.
        let glyph_map = parse_icon_map(Some(&"some-app-icon=\\u{1f4df}".to_string()));
        let mut item = tray_item("f");
        item.icon_name = Some("some-app-icon".to_string());
        item.apply_icon_map(&glyph_map);
        assert!(matches!(item.icon, Some(IconSource::Glyph(_))));
        let raw_glyph_map = parse_icon_map(Some(&"some-app-icon=🌡".to_string()));
        let mut item = tray_item("g");
        item.icon_name = Some("some-app-icon".to_string());
        item.apply_icon_map(&raw_glyph_map);
        assert!(matches!(item.icon, Some(IconSource::Glyph(_))));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn icon_map_applies_on_registration_and_hot_reload() {
        let dir = std::env::temp_dir().join(format!("bar-rs-icon-map-e2e-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let icon_path = dir.join("custom.png");
        std::fs::write(&icon_path, b"fake png").unwrap();
        let icon_map_value = format!("spotify-linux-32={}", icon_path.display());

        // An item registering while `icon_map` is configured shows the override …
        let mut tray = TrayMod {
            icon_map: parse_icon_map(Some(&icon_map_value)),
            ..Default::default()
        };
        let mut notifier = status_notifier_item("a");
        notifier.icon_name = Some("spotify-linux-32".to_string());
        tray.apply_event(Event::Add(":1.a".to_string(), Box::new(notifier)));
        assert!(matches!(tray.items[0].icon, Some(IconSource::Raster(_))));

        // … while an item registered before the config arrived only picks the
        // override up on the reload that reads it.
        let mut tray = TrayMod::default();
        let mut notifier = status_notifier_item("a");
        notifier.icon_name = Some("spotify-linux-32".to_string());
        tray.apply_event(Event::Add(":1.a".to_string(), Box::new(notifier)));
        assert!(tray.items[0].icon.is_none());

        let config = HashMap::from([("icon_map".to_string(), Some(icon_map_value))]);
        let empty = HashMap::new();
        let mut templates = Handlebars::new();
        tray.read_config(&config, &empty, &mut templates);
        assert!(matches!(tray.items[0].icon, Some(IconSource::Raster(_))));

        // An SNI icon update keeps the stored raw parts in sync, so later
        // overrides match the app's current icon name: the old mapping stops
        // applying and the (unmapped, pixmap-less) new name resolves to none.
        tray.items[0].apply_update(UpdateEvent::Icon {
            icon_name: Some("bar-rs-no-such-icon-xyz".to_string()),
            icon_pixmap: None,
        });
        assert_eq!(
            tray.items[0].icon_name.as_deref(),
            Some("bar-rs-no-such-icon-xyz")
        );
        assert!(tray.items[0].icon.is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn menu_update_replaces_the_tree() {
        let mut item = tray_item("a");
        item.apply_update(UpdateEvent::Menu(tray_menu(0, vec![menu_item(1, "old")])));
        assert_eq!(item.menu_tree.as_ref().map(|m| m.id), Some(0));
        assert_eq!(item.menu_tree.as_ref().map(|m| m.submenus.len()), Some(1));

        // A subsequent full layout replaces the tree.
        item.apply_update(UpdateEvent::Menu(tray_menu(
            7,
            vec![menu_item(2, "new-a"), menu_item(3, "new-b")],
        )));
        let tree = item.menu_tree.unwrap();
        assert_eq!(tree.id, 7);
        assert_eq!(tree.submenus.len(), 2);
        assert_eq!(tree.submenus[0].label.as_deref(), Some("new-a"));
    }

    #[test]
    fn menu_diff_patches_top_level_items_only() {
        let mut item = tray_item("a");
        item.apply_update(UpdateEvent::Menu(tray_menu(
            0,
            vec![menu_item(1, "old"), menu_item(2, "keep")],
        )));

        item.apply_update(UpdateEvent::MenuDiff(vec![MenuDiff {
            id: 1,
            update: MenuItemUpdate {
                label: Some(Some("patched".to_string())),
                ..Default::default()
            },
            remove: vec![],
        }]));

        let tree = item.menu_tree.as_ref().unwrap();
        assert_eq!(tree.submenus[0].label.as_deref(), Some("patched"));
        assert_eq!(tree.submenus[1].label.as_deref(), Some("keep"));

        // Diffs targeting ids that aren't top-level items are dropped: the
        // crate's `apply_menu_diffs` is shallow by design.
        item.apply_update(UpdateEvent::MenuDiff(vec![MenuDiff {
            id: 99,
            update: MenuItemUpdate {
                label: Some(Some("nested".to_string())),
                ..Default::default()
            },
            remove: vec![],
        }]));
        assert_eq!(
            item.menu_tree.as_ref().unwrap().submenus[0]
                .label
                .as_deref(),
            Some("patched")
        );
    }

    #[test]
    fn seed_events_fold_menus_from_the_snapshot() {
        let mut map = BaseMap::new();
        map.insert(
            ":1.a".to_string(),
            (
                status_notifier_item("a"),
                Some(tray_menu(0, vec![menu_item(1, "one")])),
            ),
        );
        map.insert(":1.b".to_string(), (status_notifier_item("b"), None));

        let events = seed_events(&map);
        // Every item yields an Add; items with a menu also yield an Update(Menu).
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Event::Add(..)))
                .count(),
            2
        );
        assert_eq!(
            events
                .iter()
                .filter(|e| matches!(e, Event::Update(_, UpdateEvent::Menu(_))))
                .count(),
            1
        );

        let mut tray = TrayMod::default();
        for event in events {
            tray.apply_event(event);
        }
        assert_eq!(tray.items.len(), 2);
        let with_menu = tray.items.iter().find(|i| i.id == "a").unwrap();
        assert_eq!(
            with_menu.menu_tree.as_ref().map(|m| m.submenus.len()),
            Some(1)
        );
        let without = tray.items.iter().find(|i| i.id == "b").unwrap();
        assert!(without.menu_tree.is_none());
    }

    #[test]
    fn remove_drops_the_item_and_its_menu() {
        let mut tray = TrayMod::default();
        tray.apply_event(Event::Add(
            ":1.a".to_string(),
            Box::new(status_notifier_item("a")),
        ));
        tray.apply_event(Event::Update(
            ":1.a".to_string(),
            UpdateEvent::Menu(tray_menu(0, vec![menu_item(1, "one")])),
        ));
        assert_eq!(tray.items.len(), 1);
        assert!(tray.items[0].menu_tree.is_some());

        tray.apply_event(Event::Remove(":1.a".to_string()));
        assert!(tray.items.is_empty());
    }

    #[test]
    fn resync_reconciles_the_list_against_the_snapshot() {
        let mut tray = TrayMod::default();
        for id in ["a", "b", "c"] {
            tray.apply_event(Event::Add(
                format!(":1.{id}"),
                Box::new(status_notifier_item(id)),
            ));
        }
        assert_eq!(visible_ids(&tray), vec!["a", "b", "c"]);

        // The stream lagged and dropped events: ":1.b" vanished upstream,
        // ":1.a" was re-registered under a new SNI id, and ":1.d" appeared
        // carrying a menu tree.
        let mut snapshot = BaseMap::new();
        snapshot.insert(":1.a".to_string(), (status_notifier_item("a2"), None));
        snapshot.insert(
            ":1.d".to_string(),
            (
                status_notifier_item("d"),
                Some(tray_menu(0, vec![menu_item(1, "one")])),
            ),
        );

        tray.resync(&snapshot);

        // Vanished items are dropped, the changed one is replaced in place
        // (order preserved), the new one appends …
        assert_eq!(visible_ids(&tray), vec!["a2", "d"]);
        // … and the resynced menu tree is attached like a live Menu update.
        let d = tray.items.iter().find(|i| i.dest == ":1.d").unwrap();
        assert_eq!(d.menu_tree.as_ref().map(|m| m.id), Some(0));
        assert_eq!(d.menu_tree.as_ref().map(|m| m.submenus.len()), Some(1));

        // Resyncing twice is a no-op beyond upserts: the list stays stable.
        tray.resync(&snapshot);
        assert_eq!(visible_ids(&tray), vec!["a2", "d"]);
    }

    #[test]
    fn snapshot_seeds_land_in_connection_order_not_hash_order() {
        let mut map = BaseMap::new();
        for connection in [12, 2, 10, 1, 20, 3] {
            map.insert(
                format!(":1.{connection}"),
                (status_notifier_item(&connection.to_string()), None),
            );
        }

        let seeded: Vec<String> = seed_events(&map)
            .into_iter()
            .filter_map(|event| match event {
                Event::Add(dest, _) => Some(dest),
                _ => None,
            })
            .collect();
        assert_eq!(
            seeded,
            vec![":1.1", ":1.2", ":1.3", ":1.10", ":1.12", ":1.20"]
        );

        // Lag resync folds the same snapshot: a pre-existing item keeps its
        // position, the resynced ones append in connection order.
        let mut tray = TrayMod::default();
        tray.apply_event(Event::Add(
            ":1.20".to_string(),
            Box::new(status_notifier_item("20")),
        ));
        tray.resync(&map);
        assert_eq!(visible_ids(&tray), vec!["20", "1", "2", "3", "10", "12"]);
    }

    #[test]
    fn strip_mnemonics_follows_the_dbusmenu_label_spec() {
        // Lone underscores mark access keys and vanish …
        assert_eq!(strip_mnemonics("_File"), "File");
        assert_eq!(strip_mnemonics("_"), "");
        assert_eq!(strip_mnemonics("_a_b_"), "ab");
        // … while doubled ones collapse to a single literal underscore.
        assert_eq!(strip_mnemonics("Na__me"), "Na_me");
        assert_eq!(strip_mnemonics("___"), "_");
        // Underscore-free labels pass through untouched.
        assert_eq!(strip_mnemonics("Plain label"), "Plain label");
        assert_eq!(strip_mnemonics(""), "");
    }

    #[test]
    fn visible_menu_items_keeps_only_visible_rows_in_order() {
        let mut hidden = menu_item(2, "hidden");
        hidden.visible = false;
        let mut first = menu_item(1, "first");
        first.visible = true;
        let mut second = menu_item(3, "second");
        second.visible = true;

        let menu = tray_menu(0, vec![first, hidden, second]);
        let labels: Vec<&str> = visible_menu_items(&menu)
            .iter()
            .map(|item| item.label.as_deref().unwrap_or_default())
            .collect();
        assert_eq!(labels, ["first", "second"]);
    }

    #[test]
    fn menu_activation_maps_only_enabled_standard_rows() {
        let mut enabled = menu_item(5, "Go");
        enabled.enabled = true;
        assert_eq!(
            menu_activation(":1.a", "/org/dbusmenu", &enabled),
            Some(ActivateRequest::MenuItem {
                address: ":1.a".to_string(),
                menu_path: "/org/dbusmenu".to_string(),
                submenu_id: 5,
            })
        );

        // Disabled rows render without an `on_press`, so they must not map.
        let mut disabled = menu_item(6, "No");
        disabled.enabled = false;
        assert_eq!(menu_activation(":1.a", "/org/dbusmenu", &disabled), None);

        // Separators are not interactive either.
        let mut separator = menu_item(7, "");
        separator.menu_type = MenuType::Separator;
        separator.enabled = true;
        assert_eq!(menu_activation(":1.a", "/org/dbusmenu", &separator), None);

        // `has_children` drives the close-after-activate decision.
        assert!(!has_children(&enabled));
        let mut with_submenu = menu_item(8, "More");
        with_submenu.children_display = Some("submenu".to_string());
        assert!(has_children(&with_submenu));
        let mut with_nested = menu_item(9, "More");
        with_nested.submenu = vec![menu_item(10, "nested")];
        assert!(has_children(&with_nested));
    }

    #[test]
    fn resolve_theme_icon_finds_png_in_theme_dirs() {
        let root = std::env::temp_dir().join(format!("bar-rs-tray-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);

        // Fake XDG data dir: <root>/data/icons/<theme>/<category>/<size>/<name>.png
        let data = root.join("data");
        let status_icon = data.join("icons/testtheme/status/16");
        std::fs::create_dir_all(&status_icon).unwrap();
        std::fs::write(status_icon.join("foo.png"), b"fake png").unwrap();
        let apps_icon = data.join("icons/hicolor/apps");
        std::fs::create_dir_all(&apps_icon).unwrap();
        std::fs::write(apps_icon.join("bar.png"), b"fake png").unwrap();

        // Fake XDG config dir naming the desktop icon theme.
        let config = root.join("config");
        std::fs::create_dir_all(config.join("gtk-3.0")).unwrap();
        std::fs::write(
            config.join("gtk-3.0/settings.ini"),
            "[Settings]\ngtk-icon-theme-name=testtheme\n",
        )
        .unwrap();

        // An app-provided theme path (a directory) holding its own icon.
        let app_theme = root.join("app-theme");
        std::fs::create_dir_all(app_theme.join("places")).unwrap();
        std::fs::write(app_theme.join("places/baz.png"), b"fake png").unwrap();

        // SVG fixtures: `foo.svg` sits next to `foo.png` (SVG must take
        // priority), `qux.svg` is SVG-only.
        std::fs::write(status_icon.join("foo.svg"), b"<svg/>").unwrap();
        std::fs::write(status_icon.join("qux.svg"), b"<svg/>").unwrap();
        std::fs::write(app_theme.join("places/quux.svg"), b"<svg/>").unwrap();

        unsafe {
            std::env::set_var("XDG_DATA_HOME", &data);
            std::env::set_var("XDG_CONFIG_HOME", &config);
        }

        // Resolved via the desktop's GTK theme.
        assert!(resolve_theme_icon(Some("foo"), None).is_some());
        // Resolved via the hicolor fallback (the GTK theme has no "bar").
        assert!(resolve_theme_icon(Some("bar"), None).is_some());
        // Resolved via an explicit app-provided theme directory.
        assert!(resolve_theme_icon(Some("baz"), Some(app_theme.to_str().unwrap())).is_some());
        // Unknown or missing names resolve to nothing.
        assert!(resolve_theme_icon(Some("nope"), None).is_none());
        assert!(resolve_theme_icon(None, None).is_none());

        // SVG-only names resolve …
        assert!(resolve_theme_icon(Some("qux"), None).is_some());
        assert!(resolve_theme_icon(Some("quux"), Some(app_theme.to_str().unwrap())).is_some());
        // … and SVG takes priority when a theme ships both formats.
        assert!(matches!(
            resolve_theme_icon(Some("foo"), None),
            Some(IconSource::Vector(_))
        ));
        assert!(matches!(
            resolve_theme_icon(Some("qux"), None),
            Some(IconSource::Vector(_))
        ));

        unsafe {
            std::env::remove_var("XDG_DATA_HOME");
            std::env::remove_var("XDG_CONFIG_HOME");
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
