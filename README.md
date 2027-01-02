# Payam

A file transfer app for Linux, built on SSH, with a terminal attached.

**Early development.** So far there is a window with two panes, each showing
folders on this computer or a server, that copies files and whole folders between
them, also from one server to another. It also opens terminals on those servers. A command-line tool copies files
too, for testing.

## Install

Each [release](https://github.com/alimojarrad/payam/releases) has a `.deb` for
Ubuntu 24.04, Debian 13 or later, and an `.rpm` for Fedora 44 or later, both for
x86-64. Download the file and install it with its path:

```
sudo apt install ./payam_*.deb
sudo dnf install ./payam-*.rpm
```

## Build it

You need Rust 1.85 or later and the OpenSSH client, version 8.4 or later. The
app also needs GTK 4.14, libadwaita 1.5 and VTE 0.76 or later, with their
development files: `gtk4-devel libadwaita-devel vte291-gtk4-devel` on Fedora,
`libgtk-4-dev libadwaita-1-dev libvte-2.91-gtk4-dev` on Debian and Ubuntu.

```
cargo run -p payam-gui
```

To install it for your user, with an entry in the app menu, run `./install.sh`.
Run it again to update, or `./install.sh --remove` to remove it.

The hosts from your `~/.ssh/config` are listed; type to search them. You can add,
edit and remove hosts there, which changes that file for `ssh` too. Comments and
options that Payam does not know are kept. A password you enter there is saved in
your desktop's keyring, not in that file, and only Payam's window uses it.
If a server does not answer within 10 seconds, Payam gives up. You can change the
timeout below the host name, or set `ConnectTimeout` for a host in the SSH
configuration, which comes first. Hosts behind a jump host or proxy have no limit
unless you set one there.

Payam opens the folder you last used on each host. If the connection is lost, a
pane offers to reconnect and go on where you were, and a terminal starts again
when you press Enter. A server that falls silent is noticed after about a minute,
unless you set `ServerAliveInterval` in the SSH configuration.

Drag a file or folder to the other pane to copy it, or select it and press
Ctrl+Enter. You can also drop files from your file manager.
Between two servers, or two folders of one server, the data passes through this
computer, so the servers need not reach each other. Nothing is stored here on the
way.
To find something in the open folder, just start typing. The back button on the
side of a mouse opens the parent folder, and the forward button returns.
Right-click it to rename it, delete it or change its permissions.

While a pane shows a server, F4 opens a terminal there without logging in again.
It stays open if the pane is disconnected.

F7 shows how busy a Linux server is: its processor, memory, network, disks and
busiest processes. Nothing has to be installed there. The numbers are updated
every second, or every five seconds while the tab is hidden or closed, until you
disconnect. Processes in Docker
containers show the container's name if you may use Docker on that server.

F6 lists the Docker containers of a server, if it has Docker. You can start, stop,
restart and delete them, follow their logs and open a shell inside. Deleting asks
first, and keeps the image and named volumes. The list is updated after each
action, when you return to the tab and with F5. The user you log in as must be
allowed to run `docker` without `sudo`.

Ctrl+Q quits Payam, and asks first if that would interrupt something. In a
terminal, Ctrl+Q goes to the program running there instead.

The command-line tool works without a window:

```
cargo run -p payam-cli -- ls myserver:/var/log
cargo run -p payam-cli -- get myserver:/var/log/syslog
cargo run -p payam-cli -- put notes.txt myserver:Documents/
cargo run --release -p payam-cli -- put photos myserver:Pictures/
cargo run --release -p payam-cli -- copy myserver:Pictures/photos otherserver:
```

`myserver` can be any host from your `~/.ssh/config`, or `user@host`.

If a copy is interrupted, copy the file again to resume it. For a
folder, add `--if-exists skip` to leave out what is already there. Until it is
complete, the data is in a hidden file named `.payam-….part` next to the
destination. If you don't resume, or the source changes, you can delete it.

## Release

Set `version` in `Cargo.toml`, run `cargo check` to update `Cargo.lock`, and
commit both. Then push a tag with the same version, such as `v0.1.0`. GitHub
Actions builds the packages, tries to install them and publishes the release.

## Test

The tests start a temporary OpenSSH server on your own machine, so they also
need `sshd` and `ssh-keygen`. They do not touch your SSH configuration.

```
cargo test --workspace
```

To compare the speed with `sftp` and `rsync`, see [BENCHMARKS.md](BENCHMARKS.md).

## License

[GPL-3.0-or-later](LICENSE)
