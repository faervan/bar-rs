#!/usr/bin/env bash
# List the StatusNotifierItems (system tray icons) registered on the session
# bus, printing each item's bus name, object path, and Id.

set -euo pipefail

busctl_user=(busctl --user)
watcher_service="org.kde.StatusNotifierWatcher"
watcher_path="/StatusNotifierWatcher"
item_interface="org.kde.StatusNotifierItem"

# The watcher keeps registered items in an array-of-strings property that
# busctl prints as:  as 2 ":1.16/StatusNotifierItem" ":1.42/StatusNotifierItem"
mapfile -t items < <(
    "${busctl_user[@]}" get-property "$watcher_service" "$watcher_path" "$watcher_service" \
        RegisteredStatusNotifierItems |
        grep -oE '"[^"]+"' | tr -d '"'
)

if ((${#items[@]} == 0)); then
    echo "no tray items registered" >&2
    exit 1
fi

for item in "${items[@]}"; do
    # Each entry is "<unique bus name>/<object path>", e.g. ":1.16/StatusNotifierItem"
    name=${item%%/*}
    path=/${item#*/}

    printf '\n%s - %s\n' "$name" "$path"

    # The Id lives on the item's own connection; tolerate apps that vanish mid-loop.
    id=$("${busctl_user[@]}" get-property "$name" "$path" "$item_interface" Id | cut -d '"' -f 2) \
        || id="<unavailable>"
    printf '    Id: %s\n' "$id"
done
