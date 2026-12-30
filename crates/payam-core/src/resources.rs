//! How busy a server is. Linux reports this in files, so nothing has to be
//! installed there.

use std::collections::HashMap;
use std::ffi::OsString;
use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

use crate::Error;
use crate::shell::new_marker;

/// How long a server may take to answer.
const TIMEOUT: Duration = Duration::from_secs(15);
/// How many of the busiest processes are reported.
const PROCESSES: usize = 5;
/// The length of the identifiers that Docker gives to containers.
const CONTAINER_ID: usize = 64;

/// Answers each line of input, so that the server does nothing in between. It
/// ends by itself with the connection. `MARKER` ends every answer.
const SCRIPT: &str = r#"export LC_ALL=C
if [ -r /proc/stat ] && [ -r /proc/meminfo ]; then
    echo; echo MARKER; getconf PAGESIZE 2>/dev/null; echo MARKER
else
    echo; echo MARKER; echo unknown; echo MARKER; exit
fi
while read -r what ids; do
    case $what in
    sample)
        echo @cpu; grep '^cpu' /proc/stat
        echo @processes
        sed -n -E 's/^([0-9]+) \((.*)\) . ([-0-9]+ ){10}([0-9]+ [0-9]+) ([-0-9]+ ){6}([0-9]+) [0-9]+ ([-0-9]+) .*/\1 \4 \6 \7 \2/p' /proc/[0-9]*/stat
        echo @memory; cat /proc/meminfo
        echo @time; cat /proc/uptime
        echo @network; cat /proc/net/dev
        echo @devices; ls -d /sys/class/net/*/device
        echo @disks; df -kPlT || df -kPT || df -kP
        ;;
    containers)
        echo @groups
        for id in $ids; do echo "=$id"; cat "/proc/$id/cgroup"; done
        echo @names; timeout 3 docker ps --no-trunc --format '{{.ID}} {{.Names}}'
        ;;
    esac </dev/null 2>/dev/null
    echo; echo MARKER
done
"#;

/// Shares are between 0 and 1.
#[derive(Debug, Clone, PartialEq)]
pub struct Resources {
    /// The share of all cores that is busy.
    pub cpu: f64,
    pub cores: usize,
    pub memory: Space,
    /// `None` if the server has no swap.
    pub swap: Option<Space>,
    /// The disk of the root folder comes first, then the fullest ones.
    pub disks: Vec<Disk>,
    /// Bytes per second.
    pub received: f64,
    pub sent: f64,
    /// The busiest ones, the busiest first.
    pub processes: Vec<Process>,
}

/// In bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Space {
    pub used: u64,
    /// What can still be used. On disks, some space may be reserved.
    pub free: u64,
    pub total: u64,
}

impl Space {
    pub fn share(&self) -> f64 {
        self.used as f64 / (self.used + self.free).max(1) as f64
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Disk {
    /// The folder where it is mounted.
    pub folder: String,
    pub space: Space,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Process {
    pub name: String,
    /// The Docker container it runs in, if the user may know its name.
    pub container: Option<String>,
    /// The share of all cores that it uses.
    pub cpu: f64,
    /// In bytes.
    pub memory: u64,
}

/// Identifiers are used again, but not with the same start time.
type ProcessId = (u32, u64);

/// Counters that only ever grow, so that a rate needs two of them.
#[derive(Debug, Default)]
struct Counters {
    /// In ticks, for all cores together.
    busy: u64,
    total: u64,
    /// Seconds since the server started.
    time: f64,
    /// Bytes received and sent, by network interface.
    network: HashMap<String, (u64, u64)>,
    processes: HashMap<ProcessId, u64>,
}

/// A script on the server that reports how busy it is, whenever it is asked.
#[derive(Debug)]
pub struct ResourceMonitor {
    host: String,
    input: ChildStdin,
    output: BufReader<ChildStdout>,
    marker: String,
    page_size: u64,
    last: Counters,
    /// The containers of the busiest processes, also when there is none.
    containers: HashMap<ProcessId, Option<String>>,
    /// Ended when this is dropped.
    _ssh: Child,
}

impl ResourceMonitor {
    /// `ssh` has the arguments up to and including the host.
    pub(crate) async fn start(host: &str, ssh: &[OsString]) -> Result<Self, Error> {
        let mut child = Command::new("ssh")
            .args(ssh)
            // See `Shell` for why the script is sent as input.
            .arg("sh")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(Error::SshNotRunnable)?;
        let mut this = Self {
            host: host.to_owned(),
            input: child.stdin.take().expect("stdin is piped"),
            output: BufReader::new(child.stdout.take().expect("stdout is piped")),
            marker: new_marker(),
            page_size: 4096,
            last: Counters::default(),
            containers: HashMap::new(),
            _ssh: child,
        };
        let script = SCRIPT.replace("MARKER", &this.marker);
        // Startup files of the user's shell may print something first.
        this.ask(&script).await?;
        let system = this.answer().await?;
        if system.trim() == "unknown" {
            return Err(Error::NotLinux {
                host: this.host.clone(),
            });
        }
        if let Ok(size) = system.trim().parse() {
            this.page_size = size;
        }
        let first = this.ask("sample\n").await?;
        this.last = read(&first, this.page_size)
            .ok_or_else(|| this.unreadable())?
            .0;
        Ok(this)
    }

    /// The use since the last call, or since the start. Do not call this again
    /// after a failure, or if the future was dropped.
    pub async fn sample(&mut self) -> Result<Resources, Error> {
        let answer = self.ask("sample\n").await?;
        let (now, mut resources, found) =
            read(&answer, self.page_size).ok_or_else(|| self.unreadable())?;
        let last = std::mem::replace(&mut self.last, now);
        let now = &self.last;

        let ticks = now.total.saturating_sub(last.total).max(1) as f64;
        let share = |ticks_used: u64| (ticks_used as f64 / ticks).min(1.0);
        resources.cpu = share(now.busy.saturating_sub(last.busy));
        let seconds = (now.time - last.time).max(0.01);
        for (name, (received, sent)) in &now.network {
            // One that is new may have counted for long.
            if let Some((received_before, sent_before)) = last.network.get(name) {
                resources.received += received.saturating_sub(*received_before) as f64 / seconds;
                resources.sent += sent.saturating_sub(*sent_before) as f64 / seconds;
            }
        }

        let mut busiest: Vec<_> = found
            .into_iter()
            .map(|(id, process)| {
                let before = last.processes.get(&id).copied().unwrap_or(0);
                (now.processes[&id].saturating_sub(before), id, process)
            })
            .collect();
        busiest.sort_by_key(|(ticks, _, process)| std::cmp::Reverse((*ticks, process.memory)));
        busiest.truncate(PROCESSES);
        let ids: Vec<_> = busiest.iter().map(|(_, id, _)| *id).collect();
        let with_share = |(ticks_used, _, process)| Process {
            cpu: share(ticks_used),
            ..process
        };
        resources.processes = busiest.into_iter().map(with_share).collect();

        self.find_containers(&ids).await?;
        for (id, process) in ids.iter().zip(&mut resources.processes) {
            process.container = self.containers.get(id).cloned().flatten();
        }
        Ok(resources)
    }

    /// Asks only about processes that were not among the busiest before.
    async fn find_containers(&mut self, ids: &[ProcessId]) -> Result<(), Error> {
        let running = &self.last.processes;
        self.containers.retain(|id, _| running.contains_key(id));
        let new: Vec<_> = ids
            .iter()
            .filter(|id| !self.containers.contains_key(id))
            .collect();
        if new.is_empty() {
            return Ok(());
        }
        let numbers: Vec<_> = new.iter().map(|(number, _)| number.to_string()).collect();
        let answer = self
            .ask(&format!("containers {}\n", numbers.join(" ")))
            .await?;
        let mut found = read_containers(&answer);
        for id in new {
            self.containers.insert(*id, found.remove(&id.0));
        }
        Ok(())
    }

    /// Sends a line, or the script, and returns what comes before the marker.
    async fn ask(&mut self, question: &str) -> Result<String, Error> {
        let sent = tokio::time::timeout(TIMEOUT, self.input.write_all(question.as_bytes())).await;
        match sent {
            Ok(Ok(())) => self.answer().await,
            Ok(Err(_)) => Err(self.failure("the connection has ended")),
            Err(_) => Err(self.failure("the server does not answer")),
        }
    }

    async fn answer(&mut self) -> Result<String, Error> {
        let marker = self.marker.as_bytes();
        let output = &mut self.output;
        let reading = async {
            let (mut answer, mut line) = (Vec::new(), Vec::new());
            while output.read_until(b'\n', &mut line).await.ok()? > 0 {
                if line.trim_ascii() == marker {
                    return Some(String::from_utf8_lossy(&answer).into_owned());
                }
                answer.append(&mut line);
            }
            None
        };
        match tokio::time::timeout(TIMEOUT, reading).await {
            Ok(Some(answer)) => Ok(answer),
            Ok(None) => Err(self.failure("the connection has ended")),
            Err(_) => Err(self.failure("the server does not answer")),
        }
    }

    fn unreadable(&self) -> Error {
        self.failure("the server's answer could not be understood")
    }

    fn failure(&self, reason: &str) -> Error {
        Error::Resources {
            host: self.host.clone(),
            reason: reason.to_owned(),
        }
    }
}

/// The lines of an answer below `@name`.
fn section<'a>(answer: &'a str, name: &str) -> impl Iterator<Item = &'a str> {
    let is_start = move |line: &&str| line.strip_prefix('@') != Some(name);
    answer
        .lines()
        .skip_while(is_start)
        .skip(1)
        .take_while(|line| !line.starts_with('@'))
}

/// Splits an answer into counters, what is known without the ones before, and
/// all processes. `None` if something essential is missing.
#[allow(clippy::type_complexity)]
fn read(answer: &str, page_size: u64) -> Option<(Counters, Resources, Vec<(ProcessId, Process)>)> {
    let mut counters = Counters::default();
    let mut cpu = section(answer, "cpu");
    // User, nice, system, idle, waiting for a disk, two kinds of interrupts, and
    // stolen by other machines. Guests, which follow, are counted in user.
    let ticks: Vec<u64> = numbers(cpu.next()?.strip_prefix("cpu ")?).take(8).collect();
    counters.total = ticks.iter().sum();
    counters.busy = counters.total - ticks.get(3)? - ticks.get(4).unwrap_or(&0);
    let cores = cpu.filter(|line| line.starts_with("cpu")).count().max(1);
    counters.time = section(answer, "time")
        .next()?
        .split_whitespace()
        .next()?
        .parse()
        .ok()?;
    counters.network = read_network(answer);

    let mut processes = Vec::new();
    for line in section(answer, "processes") {
        if let Some((id, ticks, process)) = read_process(line, page_size) {
            counters.processes.insert(id, ticks);
            processes.push((id, process));
        }
    }
    let (memory, swap) = read_memory(answer)?;
    let resources = Resources {
        cpu: 0.0,
        cores,
        memory,
        swap,
        disks: read_disks(answer),
        received: 0.0,
        sent: 0.0,
        processes: Vec::new(),
    };
    Some((counters, resources, processes))
}

fn numbers(text: &str) -> impl Iterator<Item = u64> {
    text.split_whitespace().map_while(|word| word.parse().ok())
}

/// The identifier, the ticks in user and system mode, the start time, the pages
/// in memory, and the name, which can contain anything.
fn read_process(line: &str, page_size: u64) -> Option<(ProcessId, u64, Process)> {
    let mut parts = line.splitn(6, ' ');
    let number = parts.next()?.parse().ok()?;
    let user: u64 = parts.next()?.parse().ok()?;
    let system: u64 = parts.next()?.parse().ok()?;
    let start = parts.next()?.parse().ok()?;
    let pages: i64 = parts.next()?.parse().ok()?;
    let process = Process {
        name: parts.next()?.replace(char::is_control, "?"),
        container: None,
        cpu: 0.0,
        memory: u64::try_from(pages).unwrap_or(0) * page_size,
    };
    Some(((number, start), user + system, process))
}

fn read_memory(answer: &str) -> Option<(Space, Option<Space>)> {
    let values: HashMap<&str, u64> = section(answer, "memory")
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            Some((name, numbers(value).next()? * 1024))
        })
        .collect();
    let get = |name| values.get(name).copied();
    let space = |total: u64, free: u64| Space {
        used: total.saturating_sub(free),
        free,
        total,
    };
    // Very old systems do not say how much is available.
    let available = get("MemAvailable").or_else(|| {
        let unused = get("MemFree")?;
        Some(unused + get("Buffers").unwrap_or(0) + get("Cached").unwrap_or(0))
    })?;
    let swap = get("SwapTotal").filter(|total| *total > 0);
    let swap = swap.map(|total| space(total, get("SwapFree").unwrap_or(0)));
    Some((space(get("MemTotal")?, available), swap))
}

/// Leaves out what would count the same bytes twice, such as the networks
/// between containers.
fn read_network(answer: &str) -> HashMap<String, (u64, u64)> {
    let devices: Vec<&str> = section(answer, "devices")
        .filter_map(|path| path.strip_suffix("/device")?.rsplit('/').next())
        .collect();
    let is_real = |name: &str| match devices.is_empty() {
        false => devices.contains(&name),
        // Inside a container, no interface has a device.
        true => {
            let virtual_ones = ["docker", "veth", "br-", "virbr"];
            name != "lo" && !virtual_ones.iter().any(|start| name.starts_with(start))
        }
    };
    section(answer, "network")
        .filter_map(|line| {
            let (name, values) = line.rsplit_once(':')?;
            let values: Vec<u64> = numbers(values).collect();
            Some((name.trim(), (*values.first()?, *values.get(8)?)))
        })
        .filter(|(name, _)| is_real(name))
        .map(|(name, bytes)| (name.to_owned(), bytes))
        .collect()
}

fn read_disks(answer: &str) -> Vec<Disk> {
    let mut disks: Vec<(String, Disk)> = Vec::new();
    for line in section(answer, "disks") {
        let words: Vec<&str> = line.split_whitespace().collect();
        // Some systems do not print the type, which is the second column.
        let has_type = words
            .get(1)
            .is_some_and(|word| word.parse::<u64>().is_err());
        let kind = if has_type { words[1] } else { "" };
        let rest = &words[(1 + usize::from(has_type)).min(words.len())..];
        let [total, used, free, _, folder @ ..] = rest else {
            continue;
        };
        let (Ok(total), Ok(used), Ok(free)) = (
            total.parse::<u64>(),
            used.parse::<u64>(),
            // Below zero when even the reserved space is used.
            free.parse::<i64>(),
        ) else {
            continue;
        };
        let folder = folder.join(" ");
        // Not what is only in memory, always full, or for starting up.
        let is_disk = (words[0].starts_with("/dev/") || kind == "zfs")
            && !["squashfs", "iso9660", "vfat", "devtmpfs"].contains(&kind)
            && !words[0].starts_with("/dev/loop");
        if total == 0 || folder.is_empty() || !(is_disk || folder == "/") {
            continue;
        }
        // All parts of a ZFS pool share its space.
        let device = match kind {
            "zfs" => words[0].split('/').next().unwrap_or_default(),
            _ => words[0],
        };
        let disk = Disk {
            folder,
            space: Space {
                used: used * 1024,
                free: u64::try_from(free).unwrap_or(0) * 1024,
                total: total * 1024,
            },
        };
        match disks.iter_mut().find(|(other, _)| other == device) {
            None => disks.push((device.to_owned(), disk)),
            Some((_, other)) if disk.folder.len() < other.folder.len() => *other = disk,
            Some(_) => {}
        }
    }
    let mut disks: Vec<Disk> = disks.into_iter().map(|(_, disk)| disk).collect();
    disks.sort_by(|a, b| {
        let is_root = |disk: &Disk| disk.folder == "/";
        let by_share = b.space.share().total_cmp(&a.space.share());
        is_root(b).cmp(&is_root(a)).then(by_share)
    });
    disks
}

/// The names of the containers that processes run in.
fn read_containers(answer: &str) -> HashMap<u32, String> {
    let names: HashMap<&str, &str> = section(answer, "names")
        .filter_map(|line| line.split_once(' '))
        .collect();
    let mut found = HashMap::new();
    let mut process = None;
    for line in section(answer, "groups") {
        if let Some(id) = line.strip_prefix('=') {
            process = id.parse().ok();
        } else if let Some(process) = process {
            let ids = line.split(|c: char| !c.is_ascii_hexdigit());
            let mut names = ids
                .filter(|id| id.len() == CONTAINER_ID)
                .filter_map(|id| names.get(id));
            if let Some(name) = names.next() {
                found.insert(process, (*name).to_owned());
            }
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    const ANSWER: &str = "@cpu
cpu  100 0 50 800 50 0 0 0 30 0
cpu0 50 0 25 400 25 0 0 0 15 0
cpu1 50 0 25 400 25 0 0 0 15 0
@processes
1 5 6 10 3 systemd
42 100 20 900 -1 a (b) c
@memory
MemTotal:       1000 kB
MemFree:         100 kB
MemAvailable:    400 kB
SwapTotal:         0 kB
SwapFree:          0 kB
@time
123.45 99.00
@network
Inter-|   Receive  |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes
    lo: 7 1 0 0 0 0 0 0 7 1 0 0 0 0 0 0
  eth0:1000 1 0 0 0 0 0 0 2000 1 0 0 0 0 0 0
docker0: 5 1 0 0 0 0 0 0 5 1 0 0 0 0 0 0
@devices
/sys/class/net/eth0/device
@disks
Filesystem     Type     1024-blocks  Used Available Capacity Mounted on
tmpfs          tmpfs            100     0       100       0% /run
/dev/sdb1      ext4             100    20        80      20% /srv/my files
/dev/sda2      btrfs            100    60        30      67% /home
/dev/sda2      btrfs            100    60        30      67% /
/dev/sda1      vfat             100    99         1      99% /boot/efi
/dev/loop1     squashfs         100   100         0     100% /snap/x
tank/a         zfs              100    50        50      50% /tank/a
tank           zfs              100    50        50      50% /tank

";

    #[test]
    fn reads_an_answer() {
        let (counters, resources, processes) = read(ANSWER, 4096).unwrap();
        assert_eq!((counters.busy, counters.total), (150, 1000));
        assert_eq!(resources.cores, 2);
        assert_eq!(counters.time, 123.45);
        assert_eq!(resources.memory.used, 600 * 1024);
        assert_eq!(resources.swap, None);
        assert_eq!(
            counters.network,
            HashMap::from([("eth0".into(), (1000, 2000))])
        );
        assert_eq!(processes[0].1.memory, 3 * 4096);
        assert_eq!(processes[1].1.name, "a (b) c");
        assert_eq!(counters.processes[&(42, 900)], 120);
        let folders: Vec<_> = resources.disks.iter().map(|d| d.folder.as_str()).collect();
        assert_eq!(folders, ["/", "/tank", "/srv/my files"]);
        // As df counts, without the space that is reserved.
        assert!((resources.disks[0].space.share() - 60.0 / 90.0).abs() < 0.001);
    }

    #[test]
    fn disks_are_read_without_types() {
        let disks = read_disks("@disks\nFilesystem 1024-blocks Used\n/dev/vda 100 95 -5 100% /\n");
        assert_eq!(disks.len(), 1);
        assert_eq!(disks[0].space.free, 0);
        assert_eq!(disks[0].space.share(), 1.0);
    }

    #[test]
    fn an_incomplete_answer_is_refused() {
        assert!(read("", 4096).is_none());
        assert!(read(&ANSWER.replace("MemTotal", "Other"), 4096).is_none());
    }

    #[test]
    fn finds_containers() {
        let (a, b) = ("a1".repeat(32), "b2".repeat(32));
        let answer = format!(
            "@groups\n=7\n0::/system.slice/docker-{a}.scope\n=8\n0::/user.slice\n\
             =9\n12:pids:/docker/{b}\n1:cpu:/docker/{b}\n=10\n0::/kube/{}\n\
             @names\n{a} shop-web\n{b} shop-db\n\n",
            "c3".repeat(32)
        );
        let expected = HashMap::from([(7, "shop-web".to_owned()), (9, "shop-db".to_owned())]);
        assert_eq!(read_containers(&answer), expected);
    }
}
