# Payam

**A file transfer app for Linux, built on SSH, with a terminal attached.**

Status: draft proposal, 2026-12-24

## The name

*Payam* (پیام) is the Persian word for "message". The app's job is to carry
things safely from one machine to another, as a messenger would.

- Command and package name: `payam`
- Pronounced: *pa-YAHM*

## The problem

Existing Linux SSH managers treat file transfer as a side feature.

- **RustConn** has no file browser of its own. It opens the system file manager
  or Midnight Commander, so it has no transfer queue of its own.
- **SSH Pilot** has a dual-pane file manager. Its open issues include trouble
  with FIDO2 and passphrase-protected keys, no memory of the last folder, and
  no way to show two remote folders side by side.

This comes from reading their documentation, code and issue trackers in
December 2026. We have not benchmarked either app.

## The goal

Moving files to and from a server should be reliable, quick and easy to follow.
Payam is for developers, sysadmins and self-hosters on Linux who already use
SSH.

### Principles

1. **Never damage a file.** An interrupted transfer must not leave a partial
   file under the final name.
2. **Never freeze.** Network and disk work stays off the UI thread.
3. **Never hide a failure.** Every failed file is listed with its reason and a
   retry button.
4. **Respect the existing setup.** `~/.ssh/config`, ssh-agent, hardware keys
   and `known_hosts` work as they do in a terminal.

## Scope of v1

### Included

**File transfer**
- Two panes, each showing a local or remote folder
- Upload and download of files and whole folders
- Queue with progress, speed, pause, cancel, retry and resume
- Clear choices when a file exists: overwrite, skip, rename, or keep the newer
- Rename, delete, create folder, change permissions
- Drag and drop between panes and with the desktop's file manager
- Edit a remote file in a local editor and upload it on save, with a warning if
  the remote copy changed in the meantime
- Copy between two servers, with the data passing through this computer
- Last folder remembered for each host
- SCP fallback for servers without SFTP

**SSH**
- Terminal tabs that share the login used by the file panes
- Host list read from `~/.ssh/config`, with search; hosts can be added, edited
  and removed there
- Host passwords saved in the desktop's keyring, if the user enters them
- Host key, password and passphrase prompts in the app

### Not included

- Windows and macOS
- RDP, VNC, Telnet, serial, Kubernetes and Docker
- FTP, S3 and WebDAV
- Folder synchronisation, cloud sync and plugins

Some of these may come later. Keeping them out of v1 protects the focus on file
transfer.

## Technical design

| Part | Choice | Reason |
|---|---|---|
| Language | Rust | Speed, memory safety, good async support |
| Connection | System OpenSSH (`ssh`) | Existing config, agents, hardware keys and jump hosts keep working; we write no cryptography |
| File protocol | SFTP | Supports listing, resuming and renaming |
| SFTP library | `openssh-sftp-client`, confirmed by [benchmarks](BENCHMARKS.md) | Works over an existing `ssh` process |
| GUI | GTK4 + libadwaita | Native on GNOME, large lists, drag and drop |
| Terminal | VTE | Mature GTK terminal widget |
| License | GPL-3.0-or-later | Improvements stay open |

### Structure

```
crates/
  payam-core/   connections, transfers, queue, resume; no GUI code
  payam-cli/    command-line tool for testing and benchmarks
  payam-gui/    GTK4 application, added in phase 4
```

### Shared login

One OpenSSH master connection is opened per host. File panes, transfers and
terminals run as sessions over it, so the user authenticates once. Servers limit
sessions per connection (`MaxSessions`, 10 by default in OpenSSH), so the app
must cap its use. The queue takes up to 4, and works with fewer if the server
refuses.

### Safe uploads

1. Upload to a temporary name in the destination folder.
2. Check the final size and apply the permissions.
3. Rename it over the destination.

Cases that need care:

- Basic SFTP rename may refuse to replace an existing file. We use OpenSSH's
  `posix-rename` extension where available and need a safe fallback elsewhere.
- If the destination is a symbolic link, we update its target and keep the link.
- Replacing a file can change its owner. We warn when it cannot be kept.
- If the folder does not allow new files, we ask before writing in place.
- If the server loses power right after a copy, a file that was not yet saved to
  its disk can end up empty. We make sure of that (`fsync`) when replacing a file,
  but not for new files, where it would make many small files far slower.

### Resume

A transfer resumes only if the source still has the same size and modification
time as when it started. Otherwise it starts again. This catches ordinary
changes but not every possible one; an optional checksum can come later.

### SCP fallback

SCP cannot list folders or resume. In this mode the app offers simple upload and
download, and says clearly what is unavailable.

## Phases

The work is split into seven phases, from the foundation to version 1.0. See
[PHASES.md](PHASES.md) for the tasks and progress.

## How we measure success

| Test | Target |
|---|---|
| One 1 GiB file | At least as fast as OpenSSH `sftp` |
| 10,000 files of 4 KiB | Clearly faster than `sftp -r` |
| Both of the above with 100 ms of added latency | Same targets |
| Folder with 50,000 entries | First rows appear quickly and scrolling stays smooth |
| Connection cut during a transfer | Resumes, and the final checksum matches |
| App killed during an upload | The original remote file is unchanged |

These are targets, not results. `rsync` is measured too, as a reference.

## Risks

| Risk | Response |
|---|---|
| The SFTP library is too slow or limited | Test it first; the engine hides it behind our own interface |
| Login prompts are awkward when driving `ssh` | Prototype passwords, passphrases, host keys and FIDO2 in phase 1 |
| Flatpak restricts access to SSH keys and the agent | Test a sandboxed build during phase 4 |
| Scope grows | Anything not listed under v1 waits |

## Open questions

- Which file transfer problems bother us most today? The answer sets what gets
  optimised first.
- What is the oldest Linux distribution we support? This sets the minimum GTK
  and libadwaita versions.
