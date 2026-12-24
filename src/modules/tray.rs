use std::collections::HashMap;

use bar_rs_derive::Builder;
use handlebars::Handlebars;
use iced::futures::channel::mpsc::Sender;
use iced::widget::{container, image, row, text};
use iced::{Element, Subscription, futures::SinkExt, stream, widget::button::Style};
use system_tray::client::{Client, Event, UpdateEvent};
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
/// Theme-name (`icon_name`) icons are not resolved here; that is deferred to the
/// icon-rendering pass (design point 3).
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

/// One tray icon rendered by [`TrayMod`].
#[derive(Clone, Debug)]
struct TrayItem {
    /// Bus name of the item's owner, used to activate it.
    dest: String,
    title: String,
    icon: Option<image::Handle>,
    status: Status,
    menu: Option<String>,
}

impl TrayItem {
    /// Build a tray item from an SNI `StatusNotifierItem`.
    fn from_notifier(dest: String, item: &StatusNotifierItem) -> Self {
        Self {
            dest,
            title: item.title.clone().unwrap_or_default(),
            icon: pixmap_to_handle(item.icon_pixmap.as_deref()),
            status: item.status,
            menu: item.menu.clone(),
        }
    }

    /// Apply an SNI update event to this item in place.
    fn apply_update(&mut self, update: UpdateEvent) {
        match update {
            UpdateEvent::Icon { icon_pixmap, .. } => {
                self.icon = pixmap_to_handle(icon_pixmap.as_deref());
            }
            UpdateEvent::Status(status) => self.status = status,
            UpdateEvent::Title(title) => self.title = title.unwrap_or_default(),
            // `Tooltip`, `AttentionIcon` and `OverlayIcon` have no corresponding
            // field yet, and `Menu`/`MenuDiff`/`MenuConnect` are stored for the
            // DBusMenu popup phase (design point 6).
            _ => {}
        }
    }
}

/// A single bar module rendering a row of StatusNotifierItem icons.
#[derive(Default, Debug, Builder)]
pub struct TrayMod {
    /// Tray icons ordered by bus registration order.
    items: Vec<TrayItem>,
    cfg_override: ModuleConfigOverride,
}

impl TrayMod {
    fn render_item(&self, item: &TrayItem, config: &LocalModuleConfig) -> Element<'_, Message> {
        let size = self.cfg_override.icon_size.unwrap_or(config.icon_size);
        let padding = self.cfg_override.icon_margin.unwrap_or(config.icon_margin);

        let icon: Element<'_, Message> = match &item.icon {
            Some(handle) => image(handle.clone()).width(size).height(size).into(),
            None => text(FALLBACK_GLYPH)
                .font(NERD_FONT)
                .color(self.cfg_override.icon_color.unwrap_or(config.icon_color))
                .size(size)
                .into(),
        };

        button(container(icon).padding(padding))
            .style(|_, _| Style::default())
            .into()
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
        _popup_config: &PopupConfig,
        anchor: &BarAnchor,
        _handlebars: &Handlebars,
    ) -> Element<'_, Message> {
        if self.items.is_empty() {
            return container(text("")).into();
        }

        let content: Vec<Element<'_, Message>> = self
            .items
            .iter()
            .map(|item| self.render_item(item, config))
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

                // Subscribe before seeding so no events between registration
                // and the snapshot are missed.
                let mut rx = client.subscribe();

                // Seed the item list from the client's current snapshot.
                // Seeding goes through `apply_event`, whose upsert-by-bus-name
                // makes a later duplicate `Add` for the same item harmless.
                let seeded: Vec<Event> = client
                    .items()
                    .lock()
                    .expect("tray snapshot mutex should not be poisoned")
                    .iter()
                    .map(|(dest, (item, _menu))| Event::Add(dest.clone(), Box::new(item.clone())))
                    .collect();

                if sender
                    .send(Message::update(move |reg| {
                        let tray = reg.get_module_mut::<TrayMod>();
                        for event in seeded {
                            tray.apply_event(event);
                        }
                    }))
                    .await
                    .is_err()
                {
                    return;
                }

                // Fold SNI events into the tray items until the stream is torn
                // down.
                loop {
                    let event = match rx.recv().await {
                        Ok(event) => event,
                        // The client (and its bus connection) is gone.
                        Err(RecvError::Closed) => return,
                        // Fell behind; later events resync the list.
                        Err(RecvError::Lagged(_)) => continue,
                    };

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
            })
        }))
    }
}
