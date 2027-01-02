# Tray
Name: `tray`

Shows one icon per system tray item, reported over the [StatusNotifierItem (SNI)](https://www.freedesktop.org/wiki/Specifications/StatusNotifierItem/StatusNotifierItem/) protocol. Items appear in the order their applications register them; a left click sends the default activation and a right click the secondary one (what that does depends on the tray app — many open their menu on one of the two).

Icons are resolved per item: an SNI pixmap is used when the item carries one, otherwise the icon name is looked up in the icon theme (preferring the theme path the item advertises). A placeholder glyph is shown when neither resolves to an image. SVG theme icons are rendered natively.

You can override the default settings defined in [Module Styling](./Modules.md) by setting them in this section: `module:tray`.
| Option   | Description                                                                                          | Data type   | Default |
|----------|------------------------------------------------------------------------------------------------------|-------------|---------|
| filter   | Comma-separated list of SNI ids. When set, only items whose id is listed are shown.                  | String list | /       |
| ignore   | Comma-separated list of SNI ids. Items with a listed id are hidden; this wins over `filter`.         | String list | /       |
| icon_map | Comma-separated list of `name=replacement` pairs replacing the icon name an app exports (see below). | String list | /       |

The SNI id is the item's `Id` property: application-chosen, consistent between sessions, usually an app id like `org.kde.kdeconnect`. A standard watcher (e.g. Plasma's) exposes the bus name of every registered item as its `RegisteredStatusNotifierItems` property; each item's id can then be inspected with:
```sh
# Get ids
busctl --user get-property org.kde.StatusNotifierWatcher /StatusNotifierWatcher org.kde.StatusNotifierWatcher RegisteredStatusNotifierItems
# Inspect this id, and get SNIs
busctl --user introspect :1.123 /StatusNotifierItem org.kde.StatusNotifierItem
```
We can use `/scripts/list-sni.sh` to list all SNIs with their ids.<br>
Alternatively, this one liner can show us every SNI Id registered on `org.kde.StatusNotifierWatcher`:
```sh
for entry in $(busctl --user get-property org.kde.StatusNotifierWatcher /StatusNotifierWatcher org.kde.StatusNotifierWatcher RegisteredStatusNotifierItems | grep -oE '"[^"]+"' | cut -d \" -f 2); do echo -e "\n${entry%%/*} - "/${entry#*/}"\nId: $(busctl --user get-property ${entry%%/*} "/${entry#*/}" org.kde.StatusNotifierItem Id | cut -d \" -f 2)\n"; done
```

`icon_map` overrides the `IconName` an app exports — useful when the app registers an icon name your theme doesn't carry (or one you'd rather not show), e.g. Spotify's `spotify-linux-32`:
```ini
[module:tray]
icon_map = spotify-linux-32=spotify-linux-64, some-app-icon=/home/you/.local/share/icons/custom.png, another-app=\u{1f4df}
```
- The key is matched against the app-reported `IconName` (whitespace-trimmed, exact match).
- A replacement starting with `/`, `./`, `../` or `~/` is loaded as an image file (PNG or SVG, like theme icons; `~/` expands to your home directory).
- A replacement that is a single character renders as a font glyph (Nerd Font, sized to `icon_size`, tinted with `icon_color`) — e.g. a raw `📟`, or written as a `\u{…}` escape like `\u{1f4df}`. `\u{…}` escapes are decoded wherever they appear in a replacement value.
- Any other replacement is looked up as a theme icon name.
- A mapped icon wins over an app-provided pixmap; if the replacement doesn't resolve (missing file, unknown name), the app's own icon is kept.
- Takes effect immediately on hot reload. It applies to the bar's tray icons, not to icons inside right-click popup menus.
