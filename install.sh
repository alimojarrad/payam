#!/bin/sh
# Builds Payam and installs it for the current user, with its icon and an entry
# in the app menu. Run it again to update. "./install.sh --remove" undoes it.
set -eu
cd "$(dirname "$0")"

id=io.github.alimojarrad.Payam
data=${XDG_DATA_HOME:-$HOME/.local/share}
program=$HOME/.local/bin/payam
icon=$data/icons/hicolor/scalable/apps/$id.svg
entry=$data/applications/$id.desktop

case ${1-} in
"")
    cargo build --release --locked -p payam-gui
    install -Dm755 target/release/payam-gui "$program"
    install -Dm644 "data/$id.svg" "$icon"
    mkdir -p "$(dirname "$entry")"
    # The full path also works if ~/.local/bin is not in the desktop's PATH.
    sed "s|^Exec=payam$|Exec=\"$program\"|" "data/$id.desktop" >"$entry"
    echo "Installed. Look for Payam in your app menu."
    ;;
--remove)
    rm -f "$program" "$icon" "$entry"
    echo "Removed. Your settings were kept."
    ;;
*)
    echo "usage: $0 [--remove]" >&2
    exit 2
    ;;
esac
# Makes the desktop notice the change right away.
update-desktop-database -q "$data/applications" 2>/dev/null || true
touch "$data/icons/hicolor" 2>/dev/null || true
