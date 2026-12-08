use std::{
    any::TypeId,
    collections::{HashMap, HashSet},
    fs::{File, create_dir_all},
    io::Write,
    path::PathBuf,
    sync::Arc,
};

use anchor::BarAnchor;
use configparser::ini::{Ini, IniDefault};
use directories::ProjectDirs;
pub use enabled_modules::EnabledModules;
use handlebars::Handlebars;
use iced::{
    futures::{SinkExt, channel::mpsc::Sender},
    platform_specific::shell::commands::layer_surface::KeyboardInteractivity,
};
use module_config::ModuleConfig;
use popup_config::PopupConfig;
use tokio::sync::mpsc;

use crate::{Message, registry::Registry};
pub use thrice::Thrice;

pub mod anchor;
mod enabled_modules;
mod insets;
pub mod module_config;
pub mod parse;
pub mod popup_config;
mod thrice;

#[derive(Debug)]
pub struct Config {
    pub hard_reload: bool,
    pub enabled_modules: EnabledModules,
    pub enabled_listeners: HashSet<TypeId>,
    pub module_config: ModuleConfig,
    pub popup_config: PopupConfig,
    pub anchor: BarAnchor,
    pub monitor: Option<String>,
    pub kb_focus: KeyboardInteractivity,
}

impl Config {
    fn default(registry: &Registry) -> Self {
        let enabled_modules = EnabledModules::default();
        Self {
            hard_reload: false,
            enabled_listeners: registry
                .enabled_listeners(&enabled_modules, &None)
                .chain(
                    registry
                        .all_listeners()
                        .flat_map(|(l_id, l)| {
                            l.config().into_iter().map(move |option| (l_id, option))
                        })
                        .filter_map(|(l_id, option)| option.default.then_some(*l_id)),
                )
                .collect(),
            enabled_modules,
            module_config: ModuleConfig::default(),
            popup_config: PopupConfig::default(),
            anchor: BarAnchor::default(),
            monitor: None,
            kb_focus: KeyboardInteractivity::None,
        }
    }

    pub fn exclusive_zone(&self) -> i32 {
        (match self.anchor {
            BarAnchor::Left | BarAnchor::Right => self.module_config.global.width.unwrap_or(30),
            BarAnchor::Top | BarAnchor::Bottom => self.module_config.global.height.unwrap_or(30),
        }) as i32
    }
}

pub fn get_config_dir() -> PathBuf {
    let config_dir = ProjectDirs::from("fun.killarchive", "faervan", "bar-rs")
        .map(|dirs| dirs.config_local_dir().to_path_buf())
        .unwrap_or_else(|| {
            eprintln!("Failed to get config directory");
            PathBuf::from("")
        });
    let _ = create_dir_all(&config_dir);
    let config_file = config_dir.join("bar-rs.ini");

    if let Ok(mut file) = File::create_new(&config_file) {
        file.write_all(include_bytes!("../../default_config/horizontal.ini"))
            .unwrap_or_else(|e| {
                eprintln!(
                    "Failed to write default config to {}: {e}",
                    config_file.to_string_lossy()
                )
            });
    }

    config_file
}

pub fn read_config(path: &PathBuf, registry: &mut Registry, templates: &mut Handlebars) -> Config {
    let mut ini = Ini::new();
    let mut defaults = IniDefault::default();
    defaults.delimiters = vec!['='];
    ini.load_defaults(defaults);
    let expanded = std::fs::read_to_string(path)
        .map(|content| expand_subsections(&content))
        .map_err(|err| err.to_string());
    let Ok(_) = expanded.and_then(|content| ini.load_from_stream(std::io::Cursor::new(content)))
    else {
        eprintln!("Failed to read config from {}", path.to_string_lossy());
        return Config::default(registry);
    };
    let config: Config = (&ini, &*registry).into();
    let empty_config = HashMap::new();
    registry
        .get_modules_mut(config.enabled_modules.get_all(), &config)
        .map(|m| {
            let name = m.name();
            let cfg_map = ini
                .get_map_ref()
                .get(&format!("module:{}", name))
                .unwrap_or(&empty_config);
            let popup_cfg_map = ini
                .get_map_ref()
                .get(&format!("module_popup:{}", name))
                .unwrap_or(&empty_config);
            (m, cfg_map, popup_cfg_map)
        })
        .for_each(|(m, cfg_map, popup_cfg_map)| m.read_config(cfg_map, popup_cfg_map, templates));
    config
}

/// Expand `[.subsection]` headers into the section they appear under.
///
/// The INI parser used here (`configparser`) has no notion of subsections: a header
/// like `[.known_ip]` would be treated as a top-level section literally named
/// `.known_ip`, which modules never see (they only receive their own `module:<name>`
/// section map). To support the subsection syntax, the config file is preprocessed
/// before parsing: a `[.name]` header is replaced by the header of the section it
/// appears under, and every key inside it is prefixed with `name.`, making
///
/// ```ini
/// [module:net.public_ip]
/// [.known_ip]
/// 203.0.113.25 = Home
/// ```
///
/// equivalent to the flat form
///
/// ```ini
/// [module:net.public_ip]
/// known_ip.203.0.113.25 = Home
/// ```
fn expand_subsections(content: &str) -> String {
    const COMMENT_SYMBOLS: [char; 2] = [';', '#'];

    let mut out = String::with_capacity(content.len());
    let mut parent: Option<&str> = None;
    let mut subsection: Option<&str> = None;

    for line in content.lines() {
        let trimmed = line.trim_start();

        // Section header: configparser treats a line whose first non-whitespace
        // character is '[' as a header, with the section name taken from the first
        // '[' to the last ']'.
        if let Some(rest) = trimmed.strip_prefix('[') {
            if let Some(end) = rest.rfind(']') {
                let name = rest[..end].trim();
                match name.strip_prefix('.') {
                    Some(sub) => {
                        subsection = Some(sub);
                        match parent {
                            Some(parent) => {
                                out.push('[');
                                out.push_str(parent);
                                out.push(']');
                            }
                            None => out.push_str(line),
                        }
                        out.push('\n');
                    }
                    None => {
                        parent = Some(name);
                        subsection = None;
                        out.push_str(line);
                        out.push('\n');
                    }
                }
                continue;
            }
            out.push_str(line);
            out.push('\n');
            continue;
        }

        // Key inside a subsection: prefix the key with the subsection name.
        if let Some(sub) = subsection {
            let is_comment = trimmed
                .chars()
                .next()
                .is_some_and(|c| COMMENT_SYMBOLS.contains(&c));
            if !trimmed.is_empty() && !is_comment {
                // The key is everything before the first delimiter ('='), matching
                // the delimiter configured above.
                let (key, value) = match trimmed.find('=') {
                    Some(idx) => (&trimmed[..idx], &trimmed[idx..]),
                    None => (trimmed, ""),
                };
                out.push_str(sub);
                out.push('.');
                out.push_str(key);
                out.push_str(value);
                out.push('\n');
                continue;
            }
        }

        out.push_str(line);
        out.push('\n');
    }

    out
}

pub async fn get_config(sender: &mut Sender<Message>) -> (Arc<PathBuf>, Arc<Config>) {
    let (sx, mut rx) = mpsc::channel(1);
    sender
        .send(Message::GetConfig(sx))
        .await
        .unwrap_or_else(|err| {
            eprintln!("Trying to request config failed with err: {err}");
        });
    rx.recv().await.unwrap()
}

pub struct ConfigEntry {
    pub section: String,
    pub name: String,
    pub default: bool,
}

impl ConfigEntry {
    pub fn new<S: ToString>(section: S, name: S, default: bool) -> Self {
        Self {
            section: section.to_string(),
            name: name.to_string(),
            default,
        }
    }
}

#[cfg(test)]
mod tests {
    use configparser::ini::Ini;

    use super::expand_subsections;

    fn parse(input: &str) -> Ini {
        let mut ini = Ini::new();
        ini.load_from_stream(std::io::Cursor::new(expand_subsections(input)))
            .expect("failed to parse expanded config");
        ini
    }

    #[test]
    fn subsection_keys_are_merged_into_their_parent_section() {
        let ini = parse(
            "\
[module:net.public_ip]
[.known_ip]
203.0.113.25 = Home
198.51.100.7 = Office
",
        );
        assert_eq!(
            ini.get("module:net.public_ip", "known_ip.203.0.113.25")
                .as_deref(),
            Some("Home")
        );
        assert_eq!(
            ini.get("module:net.public_ip", "known_ip.198.51.100.7")
                .as_deref(),
            Some("Office")
        );
    }

    #[test]
    fn flat_form_still_works() {
        let ini = parse(
            "\
[module:net.public_ip]
known_ip.203.0.113.25 = Home
",
        );
        assert_eq!(
            ini.get("module:net.public_ip", "known_ip.203.0.113.25")
                .as_deref(),
            Some("Home")
        );
    }

    #[test]
    fn comments_and_blank_lines_are_not_prefixed() {
        let ini = parse(
            "\
[module:net.public_ip]
[.known_ip]
# comment
; another comment

203.0.113.25 = Home
",
        );
        let section = ini.get_map_ref().get("module:net.public_ip").unwrap();
        assert_eq!(section.len(), 1);
        assert_eq!(
            section.get("known_ip.203.0.113.25"),
            Some(&Some("Home".to_string()))
        );
    }

    #[test]
    fn subsection_ends_at_the_next_section_header() {
        let ini = parse(
            "\
[module:net.public_ip]
[.known_ip]
203.0.113.25 = Home
[module:cpu]
icon = x
",
        );
        assert_eq!(
            ini.get("module:net.public_ip", "known_ip.203.0.113.25")
                .as_deref(),
            Some("Home")
        );
        assert_eq!(ini.get("module:cpu", "icon").as_deref(), Some("x"));
    }

    #[test]
    fn subsection_without_a_parent_is_kept_as_is() {
        let ini = parse(
            "\
[.known_ip]
203.0.113.25 = Home
",
        );
        assert_eq!(
            ini.get(".known_ip", "known_ip.203.0.113.25").as_deref(),
            Some("Home")
        );
    }
}
