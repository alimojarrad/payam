//! How busy a server is. Linux reports this in files, so nothing has to be
//! installed there.

use std::collections::HashMap;
use std::ffi::OsString;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::task::JoinSet;

use crate::Error;
use crate::shell::new_marker;

/// How long a server may take to answer.
const TIMEOUT: Duration = Duration::from_secs(15);
/// How many of the busiest processes are reported.
const PROCESSES: usize = 5;
/// The length of the identifiers that Docker gives to containers.
const CONTAINER_ID: usize = 64;

/// Two samples at the start, so that a rate is known after one answer. Then one
/// for each line of input, so that the server does nothing in between. It ends
/// by itself with the connection. `MARKER` ends every answer.
///
/// Reading all processes takes most of the time, so not every sample has them.
const SCRIPT: &str = r#"export LC_ALL=C
sample() {
    echo @cpu; grep '^cpu' /proc/stat
    if [ "$1" = full ]; then
        echo @processes
        sed -n -E 's/^([0-9]+) \((.*)\) . ([-0-9]+ ){10}([0-9]+ [0-9]+) ([-0-9]+ ){6}([0-9]+) [0-9]+ ([-0-9]+) .*/\1 \4 \6 \7 \2/p' /proc/[0-9]*/stat
        echo @disks; df -kPlT || df -kPT || df -kP
    fi
    echo @memory; cat /proc/meminfo
    echo @time; cat /proc/uptime
    echo @network; cat /proc/net/dev
    echo @devices; ls -d /sys/class/net/*/device
    shift
    echo @groups
    for id in "$@"; do echo "=$id"; cat "/proc/$id/cgroup"; done
    echo; echo MARKER
}
echo; echo MARKER
if ! [ -r /proc/stat ] || ! [ -r /proc/meminfo ]; then
    echo @unknown; echo MARKER; exit
fi
echo @page; getconf PAGESIZE 2>/dev/null
sample full </dev/null 2>/dev/null
sleep 0.3 2>/dev/null || sleep 1
sample full </dev/null 2>/dev/null
while read -r what; do
    sample $what </dev/null 2>/dev/null
done
"#;

/// Can take long, so it runs apart from the script.
const LIST_CONTAINERS: &str = "docker ps --no-trunc --format '{{.ID}} {{.Names}}'";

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

/// The names of containers by identifier, also of those without a known name.
type ContainerNames = Arc<Mutex<HashMap<String, Option<String>>>>;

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
}

/// The ticks of each process, and of all cores at the same time.
#[derive(Debug, Default)]
struct ProcessTicks {
    total: u64,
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
    last_processes: ProcessTicks,
    /// Whether an answer is on its way without having been asked for.
    is_coming: bool,
    /// Whether the next sample should have the processes and disks.
    is_full: bool,
    disks: Vec<Disk>,
    busiest: Vec<(ProcessId, Process)>,
    /// The identifiers of the containers that the busiest processes run in.
    containers: HashMap<ProcessId, Option<String>>,
    names: ContainerNames,
    /// Finds names. Stopped when this is dropped.
    search: JoinSet<()>,
    ssh: Vec<OsString>,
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
            last_processes: ProcessTicks::default(),
            is_coming: true,
            is_full: false,
            disks: Vec::new(),
            busiest: Vec::new(),
            containers: HashMap::new(),
            names: ContainerNames::default(),
            search: JoinSet::new(),
            ssh: ssh.to_vec(),
            _ssh: child,
        };
        let script = SCRIPT.replace("MARKER", &this.marker);
        // Startup files of the user's shell may print something first.
        this.ask(&script).await?;
        let first = this.answer().await?;
        if first.trim() == "@unknown" {
            return Err(Error::NotLinux {
                host: this.host.clone(),
            });
        }
        let page_size = section(&first, "page").next();
        if let Some(size) = page_size.and_then(|size| size.trim().parse().ok()) {
            this.page_size = size;
        }
        this.last = read(&first).ok_or_else(|| this.unreadable())?.0;
        this.update_processes(&first);
        Ok(this)
    }

    /// The use since the last call, or a first impression right after the start.
    /// Processes and disks are only updated every other time. Do not call this
    /// again after a failure, or if the future was dropped.
    pub async fn sample(&mut self) -> Result<Resources, Error> {
        let unknown: Vec<ProcessId> = self
            .busiest
            .iter()
            .map(|(id, _)| *id)
            .filter(|id| !self.containers.contains_key(id))
            .collect();
        let answer = if std::mem::take(&mut self.is_coming) {
            self.answer().await?
        } else {
            let mut question = if self.is_full { "full" } else { "quick" }.to_owned();
            self.is_full = !self.is_full;
            for (number, _) in &unknown {
                question.push_str(&format!(" {number}"));
            }
            question.push('\n');
            let answer = self.ask(&question).await?;
            let mut found = read_groups(&answer);
            for id in unknown {
                self.containers.insert(id, found.remove(&id.0));
            }
            answer
        };
        let (now, mut resources) = read(&answer).ok_or_else(|| self.unreadable())?;
        let last = std::mem::replace(&mut self.last, now);
        let now = &self.last;

        resources.cpu = share(now.busy, last.busy, now.total, last.total);
        let seconds = (now.time - last.time).max(0.01);
        for (name, (received, sent)) in &now.network {
            // One that is new may have counted for long.
            if let Some((received_before, sent_before)) = last.network.get(name) {
                resources.received += received.saturating_sub(*received_before) as f64 / seconds;
                resources.sent += sent.saturating_sub(*sent_before) as f64 / seconds;
            }
        }

        self.update_processes(&answer);
        self.find_names();
        resources.disks.clone_from(&self.disks);
        let names = self.names.lock().expect("no thread panics with it");
        let with_container = |(id, process): &(ProcessId, Process)| {
            let container = self.containers.get(id).and_then(Option::as_ref);
            Process {
                container: container.and_then(|id| names.get(id).cloned().flatten()),
                ..process.clone()
            }
        };
        resources.processes = self.busiest.iter().map(with_container).collect();
        Ok(resources)
    }

    /// Finds the busiest processes, if the answer has any.
    fn update_processes(&mut self, answer: &str) {
        let mut found: Vec<_> = section(answer, "processes")
            .filter_map(|line| read_process(line, self.page_size))
            .collect();
        if found.is_empty() {
            return;
        }
        self.disks = read_disks(answer);
        let now = ProcessTicks {
            total: self.last.total,
            processes: found.iter().map(|(id, ticks, _)| (*id, *ticks)).collect(),
        };
        let last = std::mem::replace(&mut self.last_processes, now);
        for (id, ticks, process) in &mut found {
            let before = last.processes.get(id).copied().unwrap_or(0);
            process.cpu = share(*ticks, before, self.last.total, last.total);
        }
        found.sort_by(|(_, _, a), (_, _, b)| b.cpu.total_cmp(&a.cpu).then(b.memory.cmp(&a.memory)));
        found.truncate(PROCESSES);
        self.busiest = found.into_iter().map(|(id, _, p)| (id, p)).collect();
        let running = &self.last_processes.processes;
        self.containers.retain(|id, _| running.contains_key(id));
    }

    /// Starts to look for names of containers that are new. They are used once
    /// they are there, because Docker can take long to answer.
    fn find_names(&mut self) {
        while self.search.try_join_next().is_some() {}
        let names = self.names.lock().expect("no thread panics with it");
        let new: Vec<String> = self
            .containers
            .values()
            .flatten()
            .filter(|id| !names.contains_key(*id))
            .cloned()
            .collect();
        drop(names);
        if new.is_empty() || !self.search.is_empty() {
            return;
        }
        let mut command = Command::new("ssh");
        command
            .args(&self.ssh)
            .arg(LIST_CONTAINERS)
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let names = self.names.clone();
        self.search.spawn(async move {
            let output = tokio::time::timeout(TIMEOUT, command.output()).await;
            let output = output.ok().and_then(Result::ok);
            let output = output.map(|output| output.stdout).unwrap_or_default();
            let output = String::from_utf8_lossy(&output);
            let mut names = names.lock().expect("no thread panics with it");
            for (id, name) in output.lines().filter_map(|line| line.split_once(' ')) {
                names.insert(id.to_owned(), Some(name.to_owned()));
            }
            // Not asked for again.
            for id in new {
                names.entry(id).or_insert(None);
            }
        });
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

/// The part of all ticks that was used between two samples.
fn share(used: u64, used_before: u64, total: u64, total_before: u64) -> f64 {
    let total = total.saturating_sub(total_before).max(1) as f64;
    (used.saturating_sub(used_before) as f64 / total).min(1.0)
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

/// Splits an answer into counters, and what is known without the ones before.
/// `None` if something essential is missing.
fn read(answer: &str) -> Option<(Counters, Resources)> {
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

    let (memory, swap) = read_memory(answer)?;
    let resources = Resources {
        cpu: 0.0,
        cores,
        memory,
        swap,
        disks: Vec::new(),
        received: 0.0,
        sent: 0.0,
        processes: Vec::new(),
    };
    Some((counters, resources))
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

/// The identifiers of the containers that processes run in.
fn read_groups(answer: &str) -> HashMap<u32, String> {
    let mut found = HashMap::new();
    let mut process = None;
    for line in section(answer, "groups") {
        if let Some(id) = line.strip_prefix('=') {
            process = id.parse().ok();
        } else if let Some(process) = process {
            let mut ids = line.split(|c: char| !c.is_ascii_hexdigit());
            if let Some(id) = ids.find(|id| id.len() == CONTAINER_ID) {
                found.insert(process, id.to_owned());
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
        let (counters, resources) = read(ANSWER).unwrap();
        let processes: Vec<_> = section(ANSWER, "processes")
            .map(|line| read_process(line, 4096).unwrap())
            .collect();
        let disks = read_disks(ANSWER);
        assert_eq!((counters.busy, counters.total), (150, 1000));
        assert_eq!(resources.cores, 2);
        assert_eq!(counters.time, 123.45);
        assert_eq!(resources.memory.used, 600 * 1024);
        assert_eq!(resources.swap, None);
        assert_eq!(
            counters.network,
            HashMap::from([("eth0".into(), (1000, 2000))])
        );
        assert_eq!(processes[0].2.memory, 3 * 4096);
        assert_eq!(processes[1].2.name, "a (b) c");
        assert_eq!((processes[1].0, processes[1].1), ((42, 900), 120));
        let folders: Vec<_> = disks.iter().map(|d| d.folder.as_str()).collect();
        assert_eq!(folders, ["/", "/tank", "/srv/my files"]);
        // As df counts, without the space that is reserved.
        assert!((disks[0].space.share() - 60.0 / 90.0).abs() < 0.001);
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
        assert!(read("").is_none());
        assert!(read(&ANSWER.replace("MemTotal", "Other")).is_none());
    }

    #[test]
    fn finds_containers() {
        let (a, b) = ("a1".repeat(32), "b2".repeat(32));
        let answer = format!(
            "@groups\n=7\n0::/system.slice/docker-{a}.scope\n=8\n0::/user.slice\n\
             =9\n12:pids:/docker/{b}\n1:cpu:/docker/{b}\n\n"
        );
        assert_eq!(read_groups(&answer), HashMap::from([(7, a), (9, b)]));
    }
}
