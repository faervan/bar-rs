use std::collections::HashMap;

use bar_rs_derive::Builder;
use handlebars::Handlebars;
use iced::{Element, futures::SinkExt, futures::channel::mpsc::Sender, stream};
use tokio::sync::broadcast;

use iced::widget::{container, image, row, text};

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

use image::Handle;

// Priority order for icon rendering (from highest to lowest)
const ICON_PRIORITY: [&str; 3] = ["pixmap", "icon_name", "fallback"];

#[derive(Clone, Debug)]
struct TrayItem {
    dest: String,
    title: String,
    icon: Option<Vec<u8>>,
    status: String, // Simplified status
    menu: Option<String>,
}

impl TrayItem {
    fn get_icon(&self) -> Option<Handle> {
        // Try to get icon in priority order
        for icon_type in ICON_PRIORITY {
            match icon_type {
                "pixmap" => {
                    if self.icon.is_some() {
                        return self.icon.clone().map(Handle::from_bytes);
                    }
                }
                "icon_name" => {
                    if let Some(name) = self.icon_name() {
                        return load_icon_from_theme(name);
                    }
                }
                _ => {}
            }
        }
        None
    }

    fn icon_name(&self) -> Option<&str> {
        // Placeholder - will be filled with actual icon name
        None
    }
}

#[derive(Default, Debug, Builder)]
pub struct TrayMod {
    items: Vec<TrayItem>,
    cfg_override: ModuleConfigOverride,
}

impl TrayMod {
    fn render_item(
        &self,
        item: &TrayItem,
        config: &LocalModuleConfig,
        anchor: &BarAnchor,
    ) -> iced::Element<'_, Message> {
        let icon = item.get_icon();

        if let Some(bytes) = &icon {
            let width = self.cfg_override.icon_size.unwrap_or(config.icon_size) as u32;
            let height = self.cfg_override.icon_size.unwrap_or(config.icon_size) as u32;

            let padding = if let Some(margin) = self.cfg_override.icon_margin {
                iced::Padding::from(margin)
            } else {
                iced::Padding::from(config.icon_margin)
            };

            let item = iced::widget::container(iced::widget::image::Image::new(bytes))
                .width(width)
                .height(height);

            return button(iced::widget::container(item).padding(padding))
                .style(|_, _| iced::widget::button::Style::default())
                .into();
        }

        // Fallback to nerd font if no icon
        let fallback = ""; // Default fallback icon
        let padding = if let Some(margin) = self.cfg_override.icon_margin {
            iced::Padding::from(margin)
        } else {
            iced::Padding::from(config.icon_margin)
        };

        button(
            iced::widget::container(iced::widget::text(fallback).font(crate::NERD_FONT))
                .padding(padding),
        )
        .style(|_, _| iced::widget::button::Style::default())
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
    ) -> iced::Element<'_, Message> {
        if self.items.is_empty() {
            return container(text("")).into();
        }

        let content = self
            .items
            .iter()
            .map(|item| self.render_item(item, config, anchor))
            .collect::<Vec<_>>();

        button(
            container(
                row(content).spacing(if let Some(spacing) = self.cfg_override.spacing {
                    spacing
                } else {
                    config.spacing
                }),
            )
            .fill(anchor),
        )
        .style(|_, _| iced::widget::button::Style::default())
        .into()
    }

    impl_wrapper!();

    fn read_config(
        &mut self,
        config: &HashMap<String, Option<String>>,
        _popup_config: &HashMap<String, Option<String>>,
        _templates: &mut Handlebars,
    ) {
        // Initialize default values first
        self.cfg_override = ModuleConfigOverride::default();

        // Override with custom values
        for (key, value) in config {
            match key.as_str() {
                "icon_size" | "text_color" | "icon_color" | "font_size" | "spacing" => {
                    if let Some(val) = value {
                        // Parse and apply the value
                        // TODO: Implement proper parsing for each field type
                    }
                }
                _ => {}
            }
        }
    }

    fn subscription(&self) -> Option<iced::Subscription<Message>> {
        Some(iced::Subscription::run(|| {
            stream::channel(1, |mut sender: Sender<Message>| async move {
                // Placeholder: System tray subscription
                // TODO: Implement proper system-tray client integration
                eprintln!("Tray module subscription placeholder");

                // Sleep to simulate event processing
                tokio::time::sleep(std::time::Duration::from_secs(60)).await;

                // Send a mock update to demonstrate functionality
                if sender
                    .send(Message::update(move |reg| {
                        let m: &mut TrayMod = reg.get_module_mut();
                        // Add a mock tray item
                        m.items.push(TrayItem {
                            dest: "mock-item-1".to_string(),
                            title: "Mock Tray Item".to_string(),
                            icon: Some(vec![0u8; 0]),
                            status: "Available".to_string(),
                            menu: None,
                        });
                    }))
                    .await
                    .is_ok()
                {
                    eprintln!("Mock tray item added");
                }

                // The subscription would continue here in production
                // For now, we exit after one update
            })
        }))
    }
}

// Helper function to load icon from theme
fn load_icon_from_theme(name: &str) -> Option<Handle> {
    // TODO: Implement proper icon theme loading
    // For now, return None and use the pixmap or fallback
    None
}
