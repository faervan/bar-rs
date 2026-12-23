use std::collections::HashMap;

use bar_rs_derive::Builder;
use handlebars::Handlebars;
use iced::widget::{container, image, row, text};
use iced::{Element, Subscription, widget::button::Style};
use system_tray::item::Status;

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
        // TODO(plan point 2): wire up the system-tray client event stream here.
        None
    }
}
