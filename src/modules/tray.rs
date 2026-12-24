use std::any::TypeId;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};

use bar_rs_derive::Builder;
use handlebars::Handlebars;
use iced::futures::channel::mpsc::Sender;
use iced::widget::{column, container, image, row, rule, scrollable, svg, text};
use iced::{
    Color, Element, Rectangle, Subscription, futures::SinkExt, mouse, stream, widget::button::Style,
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
        popup_config::PopupConfig,
    },
};

use super::Module;

/// Placeholder glyph rendered for tray items whose icon can't be displayed.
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
    for px in pixels.chunks_exact(4) {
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
/// theme file) or a vector handle for SVG theme icons (themes like
/// `breeze-dark` ship SVGs only).
#[derive(Clone, Debug)]
enum IconSource {
    Raster(image::Handle),
    Vector(svg::Handle),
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

/// Render an [`IconSource`] at a fixed size.
/// The element lifetime is a free parameter (not tied to `icon`'s borrow) so
/// callers can place the result wherever their own elision rules require.
fn icon_source_widget<'a>(icon: &IconSource, size: f32) -> Element<'a, Message> {
    match icon {
        IconSource::Raster(handle) => image(handle.clone()).width(size).height(size).into(),
        IconSource::Vector(handle) => svg(handle.clone()).width(size).height(size).into(),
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
            theme_path: item.icon_theme_path.clone(),
            status: item.status,
            menu_path: item.menu.clone(),
            menu_tree: None,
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
            }
            UpdateEvent::Status(status) => self.status = status,
            UpdateEvent::Title(title) => self.title = title.unwrap_or_default(),
            // DBusMenu trees (phase 2): `Menu` replaces the root layout,
            // `MenuDiff` patches it in place. `MenuConnect` is redundant — it
            // carries the same object path as `StatusNotifierItem::menu` and
            // is immediately followed by a `Menu` event.
            UpdateEvent::Menu(menu) => self.menu_tree = Some(menu),
            UpdateEvent::MenuDiff(diffs) => {
                if let Some(tree) = self.menu_tree.as_mut() {
                    // NOTE: the crate's `apply_menu_diffs` only patches
                    // top-level items; diffs targeting nested submenu ids are
                    // dropped (submenus are deferred — see plan).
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
/// to a theme-name lookup (design point 3).
fn item_icon(item: &StatusNotifierItem) -> Option<IconSource> {
    item_icon_from(
        item.icon_name.as_deref(),
        item.icon_pixmap.as_deref(),
        item.icon_theme_path.as_deref(),
    )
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
    /// items keep it open (menu-row buttons land with the popup rendering).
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

/// Convert a client snapshot into the event sequence the module folds: one
/// `Event::Add` per item, plus an `Event::Update(UpdateEvent::Menu)` for
/// items that carry a DBusMenu tree (the snapshot pairs each item with its
/// menu, which the live event stream delivers as `Menu` updates).
fn seed_events(items: &BaseMap) -> Vec<Event> {
    items
        .iter()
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
    /// Queues client-bound requests (activations, menu opens) for the
    /// subscription task.
    request_tx: Option<mpsc::Sender<TrayRequest>>,
    /// Bus name of the item whose DBusMenu the popup window shows; set by the
    /// subscription task on every [`TrayRequest::OpenMenu`]. Stale-but-harmless
    /// while the popup is closed: `popup_view` only renders while the window
    /// exists, and every open is preceded by an `OpenMenu`.
    #[allow(dead_code)] // read by `popup_view` once menu rendering lands
    menu_popup_dest: Option<String>,
    /// SNI ids shown when `filter` is set; empty shows all.
    filter: Vec<String>,
    /// SNI ids hidden by `ignore`.
    ignore: Vec<String>,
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

        let icon: Element<'_, Message> = match &item.icon {
            Some(IconSource::Raster(handle)) => {
                image(handle.clone()).width(size).height(size).into()
            }
            #[cfg(feature = "svg")]
            Some(IconSource::Vector(handle)) => svg(handle.clone()).width(size).height(size).into(),
            None => text(FALLBACK_GLYPH)
                .font(NERD_FONT)
                .color(self.cfg_override.icon_color.unwrap_or(config.icon_color))
                .size(size)
                .into(),
        };

        let dest_left = item.dest.clone();
        let dest_right = item.dest.clone();
        let menu_path = item.menu_path.clone();
        // Captured by value so the click closures borrow nothing.
        let height = popup_config.height;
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
                let popup = Message::popup::<TrayMod>(MENU_POPUP_WIDTH, height, &anchor)(
                    event, layout, cursor, clipboard, bounds,
                );
                let dimension = match popup {
                    Message::Popup { dimension, .. } => dimension,
                    _ => unreachable!("Message::popup always builds a Popup message"),
                };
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
                let tray_item = TrayItem::from_notifier(dest, &item);
                match self.items.iter_mut().find(|i| i.dest == tray_item.dest) {
                    Some(existing) => *existing = tray_item,
                    None => self.items.push(tray_item),
                }
            }
            Event::Update(dest, update) => {
                if let Some(item) = self.items.iter_mut().find(|i| i.dest == dest) {
                    item.apply_update(update);
                }
            }
            Event::Remove(dest) => {
                self.items.retain(|i| i.dest != dest);
            }
        }
    }
}

impl Module for TrayMod {
    fn name(&self) -> String {
        "tray".to_string()
    }

    fn view(
        &self,
        config: &LocalModuleConfig,
        popup_config: &PopupConfig,
        anchor: &BarAnchor,
        _handlebars: &Handlebars,
    ) -> Element<'_, Message> {
        let items = self.visible_items();
        if items.is_empty() {
            return container(text("")).into();
        }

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

    impl_wrapper!();

    fn read_config(
        &mut self,
        config: &HashMap<String, Option<String>>,
        _popup_config: &HashMap<String, Option<String>>,
        _templates: &mut Handlebars,
    ) {
        self.cfg_override = config.into();
        self.filter = parse_id_list(self.cfg_override.filter.as_ref());
        self.ignore = parse_id_list(self.cfg_override.ignore.as_ref());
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
                            // Fell behind; later events resync the list.
                            Err(RecvError::Lagged(_)) => continue,
                        },
                        request = request_rx.recv() => match request {
                            Some(TrayRequest::Activate { request, close_popup }) => {
                                if let Err(err) = client.activate(request).await {
                                    eprintln!("Failed to activate tray item: {err}");
                                }
                                if close_popup {
                                    // Close-after-activate: toggle the tray
                                    // popup closed (the same-`TypeId` branch in
                                    // `Bar::update` ignores the dimension).
                                    if sender
                                        .send(tray_popup_toggle(Rectangle {
                                            x: 0,
                                            y: 0,
                                            width: 0,
                                            height: 0,
                                        }))
                                        .await
                                        .is_err()
                                    {
                                        return;
                                    }
                                }
                            }
                            Some(TrayRequest::OpenMenu {
                                dest,
                                menu_path,
                                dimension,
                            }) => {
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
                                // … then toggle the popup window: closed →
                                // open, open → close (see `tray_popup_toggle`).
                                if sender.send(tray_popup_toggle(dimension)).await.is_err() {
                                    return;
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
    fn request_queue_accepts_requests_without_a_runtime() {
        // The message handler queues requests via `try_send`, which must work
        // outside any async runtime context.
        let (tx, mut rx) = mpsc::channel(REQUEST_QUEUE);
        tx.try_send(TrayRequest::Activate {
            request: activate_request("foo", false, 0, 0),
            close_popup: false,
        })
        .unwrap();
        tx.try_send(TrayRequest::OpenMenu {
            dest: ":1.a".to_string(),
            menu_path: "/org/dbusmenu".to_string(),
            dimension: Rectangle {
                x: 0,
                y: 0,
                width: MENU_POPUP_WIDTH,
                height: 300,
            },
        })
        .unwrap();
        assert!(matches!(rx.try_recv(), Ok(TrayRequest::Activate { .. })));
        assert!(matches!(rx.try_recv(), Ok(TrayRequest::OpenMenu { .. })));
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

    fn tray_item(id: &str) -> TrayItem {
        TrayItem {
            dest: format!(":1.{id}"),
            id: id.to_string(),
            title: String::new(),
            icon: None,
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
