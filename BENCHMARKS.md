# Benchmarks

```
cargo bench -p payam-core
cargo bench -p payam-core -- --latency 100 --big 128 --files 1000 --tools payam,rsync
cargo bench -p payam-core -- --help
```

This starts a private OpenSSH server on your own machine, copies the same data
with Payam, `sftp` and `rsync -a`, and compares every copy with the original.
A small proxy adds the latency, so no special rights are needed. Times include
logging in. The data goes to the temporary folder, which is often kept in
memory; use `--dir` to choose a folder on a real disk.

## Results

2026-12-25, OpenSSH 10.6, client and server on the same 12-thread computer, data
on an NVMe disk with btrfs. Large file without latency: median of 3 runs.
Everything else: a single run.

| Test | Direction | Payam | `sftp` | `rsync` |
|---|---|---|---|---|
| One 1 GiB file | upload | 524 MiB/s | 476 MiB/s | 477 MiB/s |
| | download | 538 MiB/s | 493 MiB/s | 481 MiB/s |
| 10,000 files of 4 KiB | upload | 1.9 s | 11.0 s | 2.3 s |
| | download | 2.0 s | 14.0 s | 2.3 s |
| One 128 MiB file, 100 ms latency | upload | 30 MiB/s | 15 MiB/s | 15 MiB/s |
| | download | 32 MiB/s | 14 MiB/s | 15 MiB/s |
| Files of 4 KiB, 100 ms latency | upload | 186 files/s | 2 files/s | 557 files/s |
| | download | 212 files/s | 2 files/s | 542 files/s |

With latency the samples are smaller than the targets in the
[proposal](proposal.md) ask for, because `sftp` would need more than an hour for
10,000 files: 128 MiB instead of 1 GiB, and 1,000 small files, or 20 for `sftp`.

`rsync` is still faster for small files on a slow network. It runs its own
program on the server and sends files as one stream; SFTP needs about ten
answers from the server for each file.

## What made the difference

- **Many files at once.** Up to 256 small files are under way at the same time,
  over up to 4 sessions of one login.
- **Large files over several sessions.** `ssh` lets about 2 MiB per session be
  on its way. With 100 ms of latency, that limit is lower than the network's.
- **No extra copies of the data**, and no waiting to collect requests, in the
  SFTP library. This doubled the speed of uploads.
- **Saving to disk (`fsync`) only when a file is replaced.** Doing it for every
  new file made small uploads about 20 times slower.

## Decision: keep `openssh-sftp-client`

It meets every target once it is used as described above. In the large file test
without latency all three tools are about equally fast, so the library is not
what limits the speed.
