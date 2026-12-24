# Payam

A file transfer app for Linux, built on SSH, with a terminal attached.

**Early development.** So far there is only a command-line tool that lists
remote folders and copies single files. See the [proposal](proposal.md) for the plan and
[PHASES.md](PHASES.md) for progress.

## Try it

You need Rust 1.85 or later and the OpenSSH client.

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
