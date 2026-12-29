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

# Sets "missing" to what has to be installed first, and "from_system" if some of
# that comes from the system's packages.
find_missing() {
    missing=
    from_system=
    need() { missing="$missing  - $1
"; }
    need_package() {
        need "$1"
        from_system=yes
    }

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
    command -v cc >/dev/null || need_package "a C compiler, such as gcc"
    command -v ssh >/dev/null || need_package "the OpenSSH client"
    if ! command -v pkg-config >/dev/null; then
        need_package "pkg-config, and the development files of GTK 4, libadwaita and VTE"
    else
        pkg-config --atleast-version=4.14 gtk4 || need_package "GTK 4.14 or later, with development files"
        pkg-config --atleast-version=1.5 libadwaita-1 || need_package "libadwaita 1.5 or later, with development files"
        pkg-config --atleast-version=0.76 vte-2.91-gtk4 || need_package "VTE 0.76 or later for GTK 4, with development files"
    fi
}

# Reports everything that is missing at once, instead of failing halfway.
check_requirements() {
    find_missing
    [ -n "$missing" ] || return 0
    printf 'Payam needs these to be installed first:\n%s' "$missing" >&2

    if command -v dnf >/dev/null; then
        install="dnf install gcc pkgconf-pkg-config openssh-clients gtk4-devel libadwaita-devel vte291-gtk4-devel"
    elif command -v apt-get >/dev/null; then
        install="apt-get install gcc pkg-config openssh-client libgtk-4-dev libadwaita-1-dev libvte-2.91-gtk4-dev"
    else
        install=
    fi
    [ -n "$from_system" ] && [ -n "$install" ] || exit 1
    [ "$(id -u)" -eq 0 ] || install="sudo $install"
    printf '\nThis installs everything except Rust:\n  %s\n' "$install" >&2

    # Without a terminal there is nobody to ask.
    [ -t 0 ] || exit 1
    printf '\nRun it now? [y/N] ' >&2
    read -r answer || exit 1
    case $answer in
    [Yy] | [Yy][Ee][Ss]) ;;
    *) exit 1 ;;
    esac
    # Split into words on purpose.
    $install || exit 1

    find_missing
    [ -n "$missing" ] || return 0
    printf '\nStill missing:\n%s' "$missing" >&2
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
