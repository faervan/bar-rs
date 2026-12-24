# Tray
Name: `tray`

Shows one icon per system tray item, reported over the [StatusNotifierItem (SNI)](https://www.freedesktop.org/wiki/Specifications/StatusNotifierItem/StatusNotifierItem/) protocol. Items appear in the order their applications register them; a left click sends the default activation and a right click the secondary one (what that does depends on the tray app — many open their menu on one of the two).

Icons are resolved per item: an SNI pixmap is used when the item carries one, otherwise the icon name is looked up in the icon theme (preferring the theme path the item advertises). A placeholder glyph is shown when neither resolves to an image. Rendering SVG theme icons requires building bar-rs with the `svg` feature.

You can override the default settings defined in [Module Styling](./Modules.md) by setting them in this section: `module:tray`.
| Option | Description | Data type | Default |
|--------|-----------------------------------------------------------------------------------------------------------------------------|-------------|---|
| filter | Comma-separated list of SNI ids. When set, only items whose id is listed are shown.                                         | String list | / |
| ignore | Comma-separated list of SNI ids. Items with a listed id are hidden; this wins over `filter`.                                | String list | / |

The SNI id is the item's `Id` property: application-chosen, consistent between sessions, usually an app id like `org.kde.kdeconnect`. A standard watcher (e.g. Plasma's) exposes the bus name of every registered item as its `RegisteredStatusNotifierItems` property; each item's id can then be inspected with:
```sh
busctl --user introspect :1.123 /StatusNotifierItem org.kde.StatusNotifierItem
```
