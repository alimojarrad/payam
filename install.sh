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

# Reports everything that is missing at once, instead of failing halfway.
check_requirements() {
    missing=
    need() { missing="$missing  - $1
"; }

    if ! command -v cargo >/dev/null || ! version=$(cargo --version 2>/dev/null); then
        need "Rust 1.85 or later: https://rustup.rs"
    else
        version=${version#cargo }
        major=${version%%.*}
        minor=${version#*.}
        minor=${minor%%.*}
        if [ "$major" -eq 1 ] && [ "$minor" -lt 85 ]; then
            need "Rust 1.85 or later, not $major.$minor: run \"rustup update\""
        fi
    fi
    command -v cc >/dev/null || need "a C compiler, such as gcc"
    command -v ssh >/dev/null || need "the OpenSSH client"
    if ! command -v pkg-config >/dev/null; then
        need "pkg-config, and the development files of GTK 4, libadwaita and VTE"
    else
        pkg-config --atleast-version=4.14 gtk4 || need "GTK 4.14 or later, with development files"
        pkg-config --atleast-version=1.5 libadwaita-1 || need "libadwaita 1.5 or later, with development files"
        pkg-config --atleast-version=0.76 vte-2.91-gtk4 || need "VTE 0.76 or later for GTK 4, with development files"
    fi

    [ -n "$missing" ] || return 0
    printf 'Payam needs these to be installed first:\n%s' "$missing" >&2
    if command -v dnf >/dev/null; then
        packages="dnf install gcc pkgconf-pkg-config openssh-clients gtk4-devel libadwaita-devel vte291-gtk4-devel"
    elif command -v apt-get >/dev/null; then
        packages="apt-get install gcc pkg-config openssh-client libgtk-4-dev libadwaita-1-dev libvte-2.91-gtk4-dev"
    else
        packages=
    fi
    if [ -n "$packages" ]; then
        printf '\nFor everything except Rust, run:\n  sudo %s\n' "$packages" >&2
    fi
    exit 1
}

case ${1-} in
"")
    check_requirements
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
