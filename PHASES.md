# Phases

We work on one phase at a time. A phase is finished only when every box under
it is ticked and its "done when" check passes. New ideas go to
[Later](#later), not into the current phase.

Scope and design are in [proposal.md](proposal.md).

| Phase | Result | Status |
|---|---|---|
| 0. Foundation | Project builds, tests run, CI is set up | Done |
| 1. Connect and list | List a remote folder from the command line | Works on a real server; hardware key login still to try |
| 2. Safe file transfer | Upload, download and resume one file | Works on a real server; resume tested only locally |
| 3. Folders, queue and speed | Many files, measured against `sftp` | Done; see [BENCHMARKS.md](BENCHMARKS.md) |
| 4. File browser | First version of the GTK4 app | In progress |
| 5. Terminal and hosts | Host list and terminal on the shared login | Built; reconnect and last folder still to try by hand |
| 6. Version 1.0 | Remaining features, packaging, documentation | Not started |

## Phase 0: Foundation

- [x] Rust workspace with `payam-core` and `payam-cli`
- [x] GPL-3.0 license, README and `.gitignore`
- [x] Tests that start a private, temporary OpenSSH server
- [x] CI workflow for formatting, lints and tests

**Done when** CI passes on GitHub.

## Phase 1: Connect and list

- [x] Connect through the system `ssh`, using the existing SSH config
- [x] One login shared by several sessions
- [x] List a folder with type, size, permissions and modification time
- [x] Useful errors for failed logins, unknown hosts and missing folders
- [x] Try new host key, passphrase and password logins by hand
- [ ] Try a hardware key login by hand (skipped for now; does not hold up other phases)

**Done when** `payam-cli ls host:/path` works against a real server.

## Phase 2: Safe file transfer

- [x] Download and upload one file, with progress and cancel
- [x] Temporary name first, then rename over the destination
- [x] Resume after a lost connection, only if the source is unchanged
- [x] Symbolic links, permissions and read-only folders handled
- [x] Conflict choices: overwrite, skip, rename, keep the newer
- [x] Tests that cut the connection and kill the app during a transfer

**Done when** no test can leave a damaged file under the final name.

## Phase 3: Folders, queue and speed

- [x] Transfer whole folders
- [x] Queue with pause, cancel, retry and a reason for every failure
- [x] Many small files sent in parallel, within the server's session limit
- [x] Repeatable benchmarks against `sftp` and `rsync`, with and without latency
- [x] Keep or replace `openssh-sftp-client`, based on the results: kept

**Done when** the speed targets in the proposal are met or revised with reasons.

## Phase 4: File browser

Started before phase 3, to try the app and its login prompts early.

- [x] Connect from a window and browse remote folders
- [x] Two panes, each local or remote
- [x] Copy files, with progress, cancel and conflict choices
- [x] Transfer queue view, with whole folders
- [x] Password, passphrase and host key prompts in the app
- [x] Rename, delete, create folder, change permissions
- [x] Drag and drop between the panes, and with the desktop's file manager for
      files on this computer
- [ ] Drag files from a server straight to the desktop's file manager
- [x] Search the open folder by typing
- [x] Parent folder and back again with the side buttons of the mouse
- [ ] Folders with 50,000 entries stay smooth
- [ ] Early Flatpak build to test access to keys and the agent (skipped for
      now; the GNOME runtime itself can reach both)
- [x] Icon, app menu entry and a script that installs them for one user

**Done when** it can replace `sftp` for daily use.

## Phase 5: Terminal and hosts

- [x] Host list from `~/.ssh/config`, including `Include`, with search
- [x] Add, edit and remove hosts in `~/.ssh/config`
- [x] Passwords of hosts saved in the desktop's keyring
- [x] Terminal tabs that reuse the file pane's login
- [x] Reconnect after a lost connection
- [x] Last folder remembered for each host
- [ ] Try reconnect and last folder by hand in the window

**Done when** opening a host's files and terminal needs one login.

## Phase 6: Version 1.0

- [ ] Edit remote files, with a warning if the remote copy changed
- [ ] Copy between two servers
- [ ] SCP fallback
- [ ] Flatpak release, user guide and screenshots

**Done when** version 1.0 is released.

## Later

Ideas that are not part of version 1.0:

- Folder synchronisation
