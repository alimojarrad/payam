# Payam

A file transfer app for Linux, built on SSH, with a terminal attached.

**Early development.** So far there is a command-line tool that lists
remote folders and copies single files, and a first window that browses them. See the [proposal](proposal.md) for the plan and
[PHASES.md](PHASES.md) for progress.

## Try it

You need Rust 1.85 or later and the OpenSSH client, version 8.4 or later. The
app also needs GTK 4.14 and libadwaita 1.5 or later, with their development
files: `gtk4-devel libadwaita-devel` on Fedora, `libgtk-4-dev libadwaita-1-dev`
on Debian and Ubuntu.

```
cargo run -p payam-gui
```

The command-line tool can do more for now:

```
cargo run -p payam-cli -- ls myserver:/var/log
cargo run -p payam-cli -- get myserver:/var/log/syslog
cargo run -p payam-cli -- put notes.txt myserver:Documents/
```

`myserver` can be any host from your `~/.ssh/config`, or `user@host`.

If a copy is interrupted, run the same command again to resume it. Until it is
complete, the data is in a hidden file named `.payam-….part` next to the
destination. If you don't resume, or the source changes, you can delete it.

## Test

The tests start a temporary OpenSSH server on your own machine, so they also
need `sshd` and `ssh-keygen`. They do not touch your SSH configuration.

```
cargo test --workspace
```

## License

[GPL-3.0-or-later](LICENSE)
