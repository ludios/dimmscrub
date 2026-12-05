//! dimmscrub: test physical RAM in the background and report bits that unexpectedly flipped.
//!
//! RAM is visited one memory block (/sys/devices/system/memory/memoryN) at a time. Offlining a
//! block makes the kernel migrate everyone else's pages out of it; re-onlining it as ZONE_MOVABLE
//! makes it the first place our next anonymous allocation is served from. That allocation, the
//! window, is filled with a pattern, evicted from the CPU caches, left alone, and compared.
//! Blocks that cannot be offlined get an unclaimed window instead, which tests whichever free
//! frames the kernel hands out.

mod watch;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::hash::{BuildHasher, RandomState};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const PAGE: usize = 4096;
const WORD: usize = 8;
const CACHE_LINE: usize = 64;
/// The most bytes per second that filling or comparing a window may go through, so that other
/// programs keep nearly all of the memory bandwidth.
const PACE: f64 = 512.0 * 1024.0 * 1024.0;
/// Bytes of a window filled or compared between pauses that keep to PACE.
const CHUNK: usize = 256 * 1024;
/// How long the machine is watched at a time while a block waits for it to be idle.
const IDLE_SAMPLE: Duration = Duration::from_secs(60);
const MEMORY_SYSFS: &str = "/sys/devices/system/memory";
const NODE_SYSFS: &str = "/sys/devices/system/node";
const RESCTRL: &str = "/sys/fs/resctrl";
/// Names the block we have claimed, so that a later run can undo a claim we died holding.
const CLAIM_FILE: &str = "/run/dimmscrub.claim";
/// Locked for as long as dimmscrub runs, so that only one dimmscrub runs at a time.
const LOCK_FILE: &str = "/run/dimmscrub.lock";
/// Where the scanner tells viewers what it is doing: a `Status`.
const STATUS_FILE: &str = "/run/dimmscrub.status";
/// The frames tested so far in the pass, as `Coverage::to_bytes` gives them.
const TESTED_FILE: &str = "/run/dimmscrub.tested";
/// The frames of the window that the last scan began on, in the same form.
const WINDOW_FILE: &str = "/run/dimmscrub.window";
/// Offlining may retry forever inside the kernel; a signal is the only way out.
const STATE_TIMEOUT_SECS: libc::time_t = 60;
const MAX_FLIPS_LOGGED: usize = 32;
/// The most flips whose addresses `Status` keeps.
const MAX_FLIPS_PUBLISHED: usize = 256;
/// More frames than this with a wrong value in one window point at unstable memory settings
/// (timings, voltage, temperature) rather than at bad cells, so none of them are retired.
const MAX_RETIRED: usize = 16;
/// The /proc/kpageflags bit of a frame in a hugetlb page.
const KPF_HUGE: u64 = 1 << 17;
/// The /proc/kpageflags bit of a frame that the kernel has taken out of use.
const KPF_HWPOISON: u64 = 1 << 19;
/// The bit of CAP_IPC_LOCK in a capability set: it lets a process lock any amount of memory.
const CAP_IPC_LOCK: u32 = 14;

const DEBUG: u8 = 7;
const INFO: u8 = 6;
const WARNING: u8 = 4;
const CRITICAL: u8 = 2;

/// Set by SIGTERM, SIGINT and SIGHUP: finish the current step, put everything back, exit.
static STOP: AtomicBool = AtomicBool::new(false);
/// Set by SIGALRM: the memory block state change in progress has taken too long.
static TIMED_OUT: AtomicBool = AtomicBool::new(false);

/// Run-time settings, from the command line.
struct Config {
    /// How long each pattern sits in RAM before it is compared.
    hold: Duration,
    /// Exit after this many passes over all blocks; 0 means never.
    passes: u32,
    /// Start a pass at most this often, except that a boot ends the wait for the next one.
    every: Duration,
    /// Finish each pass this long after its start, scanning while the machine is busy if need be.
    within: Duration,
    /// The machine is idle while DRAM traffic stays below this many bytes per second.
    idle_traffic: f64,
    /// Where DRAM traffic can't be counted: the machine is idle while less than this percentage
    /// of its CPU time is busy.
    idle_cpu: f64,
    /// Don't start a window while the 10 s memory pressure average (PSI "some", in percent) is
    /// above this.
    max_pressure: f64,
    /// Offline and re-online memory blocks to reach their frames; false tests free frames only.
    claim: bool,
    /// Flip one bit in the first claimed window (the first window where dimmscrub doesn't claim
    /// blocks), to exercise everything that happens after a real flip.
    inject: bool,
}

/// Print one line to stderr with a syslog priority prefix, which journald maps to a log level.
/// A failed write (e.g. EIO once the terminal has hung up) is ignored, so that it can't
/// interrupt undoing a claim, as eprintln!'s panic would.
fn log(priority: u8, message: &str) {
    let _ = writeln!(io::stderr(), "<{priority}>dimmscrub: {message}");
}

extern "C" fn on_signal(signal: libc::c_int) {
    let flag = if signal == libc::SIGALRM { &TIMED_OUT } else { &STOP };
    flag.store(true, Ordering::Relaxed);
}

/// Deliver SIGALRM after `seconds`, and then every second; 0 cancels.
/// The repeats matter when a SIGALRM arrives just before a write that `set_state` retries, or
/// while the kernel restarts the write on its own (see restart_syscall): otherwise, the write
/// could wait forever.
fn set_alarm(seconds: libc::time_t) {
    let mut timer: libc::itimerval = unsafe { std::mem::zeroed() };
    timer.it_value.tv_sec = seconds;
    timer.it_interval.tv_sec = if seconds == 0 { 0 } else { 1 };
    let status = unsafe { libc::setitimer(libc::ITIMER_REAL, &timer, std::ptr::null_mut()) };
    assert_eq!(status, 0, "setitimer failed");
}

/// Handle termination and alarm signals without SA_RESTART, so that a blocked write to a
/// memory block's state file returns EINTR and `set_state` gets to decide whether to go on.
/// A termination signal that our parent made us ignore (as nohup does with SIGHUP) stays ignored.
fn install_signal_handlers() {
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP, libc::SIGALRM] {
        let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
        let status = unsafe { libc::sigaction(signal, std::ptr::null(), &mut old) };
        assert_eq!(status, 0, "sigaction({signal}) failed");
        if signal != libc::SIGALRM && old.sa_sigaction == libc::SIG_IGN {
            continue;
        }
        let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
        action.sa_sigaction = on_signal as extern "C" fn(libc::c_int) as usize;
        let status = unsafe { libc::sigaction(signal, &action, std::ptr::null_mut()) };
        assert_eq!(status, 0, "sigaction({signal}) failed");
    }
}

/// Sleep for `duration` in short slices. Returns false if we were asked to stop meanwhile.
fn pause(duration: Duration) -> bool {
    let end = Instant::now() + duration;
    while !STOP.load(Ordering::Relaxed) {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        std::thread::sleep(left.min(Duration::from_secs(1)));
    }
    false
}

fn invalid(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// Give `file` the contents `bytes` all at once, by way of `file` with ".new" after its name: a
/// reader can't get half of them, and if we die halfway, `file` keeps what it had. (A power cut
/// can still lose them: nothing is synced to disk.) We must be the only writer of `file`.
/// Only the file's owner may read or write it, whatever our umask.
fn replace(file: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut temporary = file.as_os_str().to_owned();
    temporary.push(".new");
    // A dimmscrub that died here left the temporary file behind; it may be open elsewhere, so it
    // isn't used again.
    match fs::remove_file(&temporary) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error),
        _ => {}
    }
    let mut staged = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temporary)?;
    staged.write_all(bytes)?;
    fs::rename(&temporary, file)
}

/// Give `file`, which viewers read, the contents `bytes`. Only root may read it (see `replace`),
/// because the kernel keeps physical frame numbers, which some of these files tell, from other
/// users. A failure leaves viewers with old news and nothing worse, so it is only logged.
fn publish(file: &str, bytes: &[u8]) {
    if let Err(error) = replace(Path::new(file), bytes) {
        log(DEBUG, &format!("{file}: not written: {error}"));
    }
}

/// A small text file's contents; errors name the file.
fn read_trimmed(path: impl Into<PathBuf>) -> io::Result<String> {
    let path = path.into();
    match fs::read_to_string(&path) {
        Ok(text) => Ok(text.trim().to_string()),
        Err(error) => Err(io::Error::new(error.kind(), format!("{}: {error}", path.display()))),
    }
}

/// A /proc/meminfo field such as "MemAvailable", in bytes.
fn meminfo(field: &str) -> u64 {
    let text = fs::read_to_string("/proc/meminfo").expect("cannot read /proc/meminfo");
    let line = text
        .lines()
        .find(|line| line.split(':').next() == Some(field))
        .unwrap_or_else(|| panic!("/proc/meminfo has no {field}"));
    let kilobytes: u64 = line.split_whitespace().nth(1).and_then(|kb| kb.parse().ok()).expect("bad meminfo");
    kilobytes * 1024
}

/// Percentage of the last 10 s in which some task stalled on memory; 0 if the kernel lacks PSI.
fn memory_pressure() -> f64 {
    let Ok(text) = fs::read_to_string("/proc/pressure/memory") else {
        return 0.0;
    };
    let avg10 = text.split_whitespace().find_map(|field| field.strip_prefix("avg10="));
    avg10.and_then(|percent| percent.parse().ok()).expect("bad /proc/pressure/memory")
}

/// True when taking `extra` more bytes would still leave the machine a tenth of its RAM
/// available.
fn memory_to_spare(extra: u64) -> bool {
    meminfo("MemAvailable") >= extra + meminfo("MemTotal") / 10
}

/// True when `memory_to_spare(extra)`, and nothing is currently stalling on memory.
fn calm(config: &Config, extra: u64) -> bool {
    memory_pressure() <= config.max_pressure && memory_to_spare(extra)
}

/// Mount resctrl unless it is mounted already, so that `dram_traffic` can read the CPU's memory
/// bandwidth counters. Where the kernel or CPU doesn't have resctrl at all, nothing changes; where
/// the CPU has resctrl without those counters, it stays mounted all the same. Returns an error if
/// the mount failed.
fn mount_resctrl() -> io::Result<()> {
    let root = Path::new(RESCTRL);
    // The kernel makes the mount point only where both it and the CPU have resctrl.
    if !root.exists() || root.join("info").exists() {
        return Ok(());
    }
    let status = unsafe { libc::mount(c"resctrl".as_ptr(), c"/sys/fs/resctrl".as_ptr(), c"resctrl".as_ptr(), 0, std::ptr::null()) };
    if status != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Bytes moved so far between DRAM and the L3 caches, as counted by the resctrl group whose
/// directory is `group`, summed over all L3 caches; None where the group doesn't have such
/// counters, or a counter reads something other than a number, such as "Unavailable" or
/// "Unassigned".
fn group_traffic(group: &Path) -> Option<u64> {
    let mut bytes = None;
    for domain in fs::read_dir(group.join("mon_data")).ok()? {
        let domain = domain.ok()?;
        // Resources other than L3 can have monitoring domains too.
        if !domain.file_name().to_string_lossy().starts_with("mon_L3_") {
            continue;
        }
        let count: u64 = read_trimmed(domain.path().join("mbm_total_bytes")).ok()?.parse().ok()?;
        bytes = Some(bytes.unwrap_or(0u64).checked_add(count)?);
    }
    bytes
}

/// Whether the resctrl group whose directory is `group` has neither tasks nor CPUs, so that its
/// counters aren't counting anything.
fn group_is_empty(group: &Path) -> bool {
    ["tasks", "cpus_list"].iter().all(|file| read_trimmed(group.join(file)).is_ok_and(|text| text.is_empty()))
}

/// What resctrl counted of the traffic between DRAM and the L3 caches.
#[derive(Debug, PartialEq)]
struct Traffic {
    /// Bytes moved so far on behalf of all tasks, summed over all L3 caches.
    bytes: u64,
    /// The directories of the groups whose counters were read. A group's count goes away with the
    /// group, and also leaves the count of its control group.
    groups: BTreeSet<PathBuf>,
}

/// What resctrl mounted on `root` counts of the traffic between DRAM and the L3 caches, leaving
/// out a group that can't be counted if `group_is_empty`; None where resctrl isn't mounted
/// there, the CPU can't count the traffic, or a group with tasks or CPUs can't be counted.
fn dram_traffic(root: &Path) -> Option<Traffic> {
    // The root and each directory in it, other than these three, is a control group, whose count
    // covers its monitoring groups (in its mon_groups) too, but silently leaves out any of them
    // whose counter can't be read; so each monitoring group is read as well, just to find out.
    let mut controls = vec![root.to_path_buf()];
    for entry in fs::read_dir(root).ok()? {
        let entry = entry.ok()?;
        if entry.file_type().ok()?.is_dir() && !matches!(entry.file_name().to_str(), Some("info" | "mon_data" | "mon_groups")) {
            controls.push(entry.path());
        }
    }
    let mut traffic = Traffic { bytes: 0, groups: BTreeSet::new() };
    for control in controls {
        let mut groups = vec![control.clone()];
        for monitor in fs::read_dir(control.join("mon_groups")).ok()? {
            groups.push(monitor.ok()?.path());
        }
        for group in groups {
            let Some(bytes) = group_traffic(&group) else {
                if group_is_empty(&group) {
                    continue;
                }
                return None;
            };
            if group == control {
                traffic.bytes = traffic.bytes.checked_add(bytes)?;
            }
            traffic.groups.insert(group);
        }
    }
    Some(traffic)
}

/// CPU time since boot in clock ticks, summed over all CPUs: (busy, total), where busy is
/// neither idle nor waiting for IO.
fn cpu_ticks() -> (u64, u64) {
    let text = fs::read_to_string("/proc/stat").expect("cannot read /proc/stat");
    let line = text.lines().next().and_then(|line| line.strip_prefix("cpu ")).expect("bad /proc/stat");
    // user nice system idle iowait irq softirq steal
    let ticks: Vec<u64> = line.split_whitespace().take(8).map(|ticks| ticks.parse().expect("bad /proc/stat")).collect();
    let total = ticks.iter().sum::<u64>();
    (total - ticks[3] - ticks[4], total)
}

/// How busy the machine was for some time.
#[derive(Clone, Debug, PartialEq)]
struct Load {
    /// Whether that counts as idle.
    idle: bool,
    /// What was measured, and the limit that it was held against.
    text: String,
}

/// How busy the machine has been since boot, to be compared with a later reading.
struct Activity {
    at: Instant,
    /// From `dram_traffic`.
    traffic: Option<Traffic>,
    /// From `cpu_ticks`.
    cpu: (u64, u64),
}

impl Activity {
    fn now() -> Activity {
        Activity { at: Instant::now(), traffic: dram_traffic(Path::new(RESCTRL)), cpu: cpu_ticks() }
    }

    /// How busy the machine has been since this reading: by DRAM traffic where both readings
    /// counted it, the second from every group of the first, and the count didn't go down;
    /// otherwise by CPU use. This means the other programs only if we slept meanwhile. Less than a
    /// second after this reading, as after `--hold 0`, the machine doesn't count as idle: so short
    /// a time says too little.
    fn load_since(&self, config: &Config) -> Load {
        let now = Activity::now();
        let seconds = now.at.duration_since(self.at).as_secs_f64();
        if seconds < 1.0 {
            return Load { idle: false, text: "watched for less than a second, which says too little".to_string() };
        }
        let traffic = match (&self.traffic, &now.traffic) {
            // A group made meanwhile started at 0.
            (Some(before), Some(after)) if before.groups.is_subset(&after.groups) => after.bytes.checked_sub(before.bytes),
            _ => None,
        };
        if let Some(bytes) = traffic {
            let rate = bytes as f64 / seconds;
            let text = format!("DRAM traffic {:.0} MB/s (idle below {:.0})", rate / 1e6, config.idle_traffic / 1e6);
            return Load { idle: rate < config.idle_traffic, text };
        }
        // The kernel's iowait can go down, and so can idle when a CPU goes offline.
        let busy  = now.cpu.0.saturating_sub(self.cpu.0);
        let total = now.cpu.1.saturating_sub(self.cpu.1);
        let text = format!("{:.1}% of CPU time busy (idle below {}%)", busy as f64 * 100.0 / total.max(1) as f64, config.idle_cpu);
        Load { idle: (busy as f64) < config.idle_cpu / 100.0 * total as f64, text }
    }
}

/// Sleep until the wall clock reaches `time`. Returns false if we were asked to stop meanwhile.
fn sleep_until(time: SystemTime) -> bool {
    while let Ok(left) = time.duration_since(SystemTime::now()) {
        if !pause(left.min(Duration::from_secs(60))) {
            return false;
        }
    }
    true
}

/// When the next block is due even if the machine is busy: the blocks still to scan, `left` of
/// them counting the next one, are spread evenly over the time from `previous`, when the last one
/// ended, until `deadline`, so that the last one starts a share of that time before `deadline`.
fn due(previous: SystemTime, deadline: SystemTime, left: usize) -> SystemTime {
    assert!(left > 0, "a block must be left to be due");
    previous + deadline.duration_since(previous).unwrap_or_default() / (left as u32 + 1)
}

/// How far the walk over all blocks has got.
#[derive(Debug, PartialEq)]
struct Progress {
    /// When the pass started, or will start once the rest after the previous pass is over.
    started: SystemTime,
    /// Every online block below this index has been scanned in this pass.
    next: u64,
    /// The boot (as /proc/sys/kernel/random/boot_id names it) that this belongs to; empty if none
    /// does yet.
    boot: String,
}

impl Progress {
    /// `text` as `save` writes it; None if it isn't that.
    fn parse(text: &str) -> Option<Progress> {
        let fields: Vec<&str> = text.split_whitespace().collect();
        let [started, next, boot] = fields[..] else {
            return None;
        };
        let started = UNIX_EPOCH.checked_add(Duration::from_secs(started.parse().ok()?))?;
        Some(Progress { started, next: next.parse().ok()?, boot: boot.to_string() })
    }

    /// What `save` last stored in `file`; without that (no `file`, no such file, or a damaged
    /// one), a pass that starts now.
    fn load(file: Option<&Path>) -> Progress {
        let fresh = Progress { started: SystemTime::now(), next: 0, boot: String::new() };
        let Some(file) = file else {
            return fresh;
        };
        let text = match fs::read_to_string(file) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return fresh,
            Err(error) => {
                log(WARNING, &format!("{}: {error}; starting a new pass", file.display()));
                return fresh;
            }
        };
        Progress::parse(&text).unwrap_or_else(|| {
            log(WARNING, &format!("{}: {text:?} isn't a start time, a block and a boot; starting a new pass", file.display()));
            fresh
        })
    }

    /// Store this in `file`, if there is one, as the start time in seconds since 1970, `next`
    /// and `boot`.
    fn save(&self, file: Option<&Path>) {
        let Some(file) = file else {
            return;
        };
        assert!(!self.boot.is_empty() && !self.boot.contains(char::is_whitespace), "the boot must be one word, for `parse`: {:?}", self.boot);
        let started = self.started.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        if let Err(error) = replace(file, format!("{started} {} {}\n", self.next, self.boot).as_bytes()) {
            log(WARNING, &format!("{}: progress not saved: {error}", file.display()));
        }
    }
}

/// What the scanner is doing.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    /// Between passes, until `Status::until` if that is set.
    Resting,
    /// The block at `Status::next` waits until the machine is idle, or until `Status::until`.
    AwaitingIdle,
    /// That block waits until the machine has memory to spare.
    AwaitingMemory,
    /// Claiming that block if it can be, then mapping and locking a window.
    Preparing,
    /// Writing pattern `Status::pattern` to the window.
    Writing,
    /// Leaving that pattern in RAM.
    Holding,
    /// Comparing the window with that pattern.
    Comparing,
    /// Freeing the window and undoing the claim.
    Releasing,
    /// The scanner has ended, or is about to.
    Stopped,
}

impl Step {
    const ALL: [Step; 9] = [Step::Resting, Step::AwaitingIdle, Step::AwaitingMemory, Step::Preparing, Step::Writing, Step::Holding, Step::Comparing, Step::Releasing, Step::Stopped];
}

/// The value of the field called `name` in `fields`; None if the field is missing or isn't a `T`.
fn field<T: std::str::FromStr>(fields: &BTreeMap<&str, &str>, name: &str) -> Option<T> {
    fields.get(name)?.parse().ok()
}

/// What the scanner tells viewers through STATUS_FILE.
#[derive(Clone, Debug, PartialEq)]
struct Status {
    /// The scanner's process; once it's gone, the rest is old news. A scanner that is killed
    /// can't publish `Step::Stopped`.
    pid: u32,
    /// The pass in progress, or the last one while resting, counted from 1 since the scanner
    /// started; 0 before its first pass.
    pass: u32,
    /// When that pass started (before the scanner did, if a restart continued the pass).
    started: SystemTime,
    /// When that pass should be over: --within after `started`.
    deadline: SystemTime,
    /// When this process began that pass or continued it; TESTED_FILE counts from then.
    counted_since: SystemTime,
    /// The first block that this process visits in that pass: above 0 if a restart continued it.
    first: u64,
    /// The block that the pass is at; it has visited every block below this one.
    next: u64,
    /// How many blocks this process visits in that pass.
    blocks: usize,
    /// How many of them it has visited so far.
    visited: usize,
    /// How many of those it claimed and scanned.
    claimed: usize,
    step: Step,
    /// When the step began; for several of the same step in a row, when the first one did.
    since: SystemTime,
    /// When the step is expected to end, or will end at the latest, if that is known.
    until: Option<SystemTime>,
    /// Whether the block of the window in WINDOW_FILE was claimed.
    window_claimed: bool,
    /// Which of a scan's two patterns is in the window: 1 or 2.
    pattern: usize,
    /// How busy the machine was when last watched.
    load: Option<Load>,
    /// Words that read back wrong, since the scanner started.
    flips: usize,
    /// The physical addresses of those of them that the scanner logged (MAX_FLIPS_LOGGED of
    /// each window at most): the latest MAX_FLIPS_PUBLISHED. Where a word's page moved during
    /// the scan, this is its address before the scan, and the other frame may be the one at
    /// fault.
    flip_addresses: Vec<u64>,
}

impl Status {
    /// The status of a scanner that has just started.
    fn new() -> Status {
        let now = SystemTime::now();
        Status {
            pid: std::process::id(),
            pass: 0,
            started: now,
            deadline: now,
            counted_since: now,
            first: 0,
            next: 0,
            blocks: 0,
            visited: 0,
            claimed: 0,
            step: Step::Resting,
            since: now,
            until: None,
            window_claimed: false,
            pattern: 1,
            load: None,
            flips: 0,
            flip_addresses: Vec::new(),
        }
    }

    /// The contents of STATUS_FILE: a line for each field, as its name, a space, and its value.
    /// Times are in seconds since 1970. A field that is None, or empty, doesn't get a line.
    fn to_text(&self) -> String {
        let seconds = |time: SystemTime| format!("{:.3}", time.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64());
        let mut fields = vec![
            ("pid",            self.pid.to_string()),
            ("pass",           self.pass.to_string()),
            ("started",        seconds(self.started)),
            ("deadline",       seconds(self.deadline)),
            ("counted_since",  seconds(self.counted_since)),
            ("first",          self.first.to_string()),
            ("next",           self.next.to_string()),
            ("blocks",         self.blocks.to_string()),
            ("visited",        self.visited.to_string()),
            ("claimed",        self.claimed.to_string()),
            ("step",           format!("{:?}", self.step)),
            ("since",          seconds(self.since)),
            ("window_claimed", self.window_claimed.to_string()),
            ("pattern",        self.pattern.to_string()),
            ("flips",          self.flips.to_string()),
        ];
        if let Some(until) = self.until {
            fields.push(("until", seconds(until)));
        }
        if let Some(load) = &self.load {
            fields.push(("idle", load.idle.to_string()));
            fields.push(("load", load.text.clone()));
        }
        if !self.flip_addresses.is_empty() {
            let addresses: Vec<String> = self.flip_addresses.iter().map(|address| format!("0x{address:x}")).collect();
            fields.push(("flip_addresses", addresses.join(" ")));
        }
        fields.iter().map(|(name, value)| format!("{name} {value}\n")).collect()
    }

    /// The status that `to_text` gave as `text`; None if `text` is anything else.
    fn parse(text: &str) -> Option<Status> {
        let fields: BTreeMap<&str, &str> = text.lines().filter_map(|line| line.split_once(' ')).collect();
        let time = |name: &str| UNIX_EPOCH.checked_add(Duration::try_from_secs_f64(field(&fields, name)?).ok()?);
        let step: String = field(&fields, "step")?;
        let mut until = None;
        if fields.contains_key("until") {
            until = Some(time("until")?);
        }
        let mut load = None;
        if let Some(text) = fields.get("load") {
            load = Some(Load { idle: field(&fields, "idle")?, text: text.to_string() });
        }
        let mut flip_addresses = Vec::new();
        for address in fields.get("flip_addresses").unwrap_or(&"").split_whitespace() {
            flip_addresses.push(u64::from_str_radix(address.strip_prefix("0x")?, 16).ok()?);
        }
        Some(Status {
            pid:            field(&fields, "pid")?,
            pass:           field(&fields, "pass")?,
            started:        time("started")?,
            deadline:       time("deadline")?,
            counted_since:  time("counted_since")?,
            first:          field(&fields, "first")?,
            next:           field(&fields, "next")?,
            blocks:         field(&fields, "blocks")?,
            visited:        field(&fields, "visited")?,
            claimed:        field(&fields, "claimed")?,
            step:           *Step::ALL.iter().find(|known| format!("{known:?}") == step)?,
            since:          time("since")?,
            until,
            window_claimed: field(&fields, "window_claimed")?,
            pattern:        field(&fields, "pattern")?,
            load,
            flips:          field(&fields, "flips")?,
            flip_addresses,
        })
    }

    /// Write this to STATUS_FILE.
    fn publish(&self) {
        publish(STATUS_FILE, self.to_text().as_bytes());
    }

    /// Go on to `step`, which is expected to end at `until`, and publish that.
    fn begin(&mut self, step: Step, until: Option<SystemTime>) {
        if step != self.step {
            self.since = SystemTime::now();
        }
        self.step = step;
        self.until = until;
        self.publish();
    }
}

/// One hot-pluggable unit of physical RAM: /sys/devices/system/memory/memory<index>.
#[derive(Clone, Copy)]
struct Block {
    /// Physical start address divided by the block size.
    index: u64,
}

impl Block {
    fn path(self, file: &str) -> PathBuf {
        PathBuf::from(format!("{MEMORY_SYSFS}/memory{}/{file}", self.index))
    }

    /// "online", "offline", or "going-offline".
    fn state(self) -> io::Result<String> {
        read_trimmed(self.path("state"))
    }

    /// The zone an online block belongs to ("Normal", "DMA32", "Movable"), or "none" when it
    /// straddles zones.
    fn zone(self) -> io::Result<String> {
        let zones = read_trimmed(self.path("valid_zones"))?;
        Ok(zones.split_whitespace().next().unwrap_or("none").to_string())
    }

    /// Ask the kernel for `state`: "offline", "online_movable" or "online_kernel".
    /// The timeout abandons the attempt (with an error of kind TimedOut), and so does a stop
    /// request if `stoppable` (with an error of kind Interrupted). An abandoned offline leaves
    /// the block online, minus the pages that the kernel has already moved out.
    fn set_state(self, state: &str, stoppable: bool) -> io::Result<()> {
        let abandoned = || io::Error::new(io::ErrorKind::Interrupted, format!("{state} abandoned, because we are stopping"));
        // A stop request that came before the write would go unnoticed by the kernel.
        if stoppable && STOP.load(Ordering::Relaxed) {
            return Err(abandoned());
        }
        let mut file = fs::OpenOptions::new().write(true).open(self.path("state"))?;
        TIMED_OUT.store(false, Ordering::Relaxed);
        set_alarm(STATE_TIMEOUT_SECS);
        let mut result = file.write(state.as_bytes());
        let interrupted = |result: &io::Result<usize>| matches!(result, Err(error) if error.kind() == io::ErrorKind::Interrupted);
        while interrupted(&result) && !TIMED_OUT.load(Ordering::Relaxed) && !(stoppable && STOP.load(Ordering::Relaxed)) {
            result = file.write(state.as_bytes());
        }
        set_alarm(0);
        if !interrupted(&result) {
            return result.map(|_| ());
        }
        if TIMED_OUT.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::TimedOut, format!("{state} did not finish within {STATE_TIMEOUT_SECS} s")));
        }
        Err(abandoned())
    }
}

/// Bytes per memory block.
fn block_size() -> io::Result<u64> {
    let hex = read_trimmed(format!("{MEMORY_SYSFS}/block_size_bytes"))?;
    u64::from_str_radix(&hex, 16).map_err(|error| invalid(format!("block_size_bytes {hex:?}: {error}")))
}

/// Fail unless one NUMA node has memory, as `has_memory` in `node_sysfs` (NODE_SYSFS, or another
/// directory in tests) tells. Where several have memory, a claimed block's window often comes from
/// another node, a claim moves the block's pages to another node, and a DMA32 block beside another
/// node's DMA32 can end up in zone Normal until reboot.
/// The error names the nodes, as `has_memory` lists them (e.g. "0-1" or "0,2").
fn require_one_memory_node(node_sysfs: &Path) -> io::Result<()> {
    // A kernel without CONFIG_NUMA doesn't make `node_sysfs`, and has one node.
    if !node_sysfs.try_exists()? {
        return Ok(());
    }
    let list = read_trimmed(node_sysfs.join("has_memory"))?;
    if list.contains([',', '-']) {
        return Err(io::Error::new(io::ErrorKind::Unsupported, format!("NUMA nodes {list} have memory")));
    }
    Ok(())
}

/// All memory blocks, online or not, in address order.
fn all_blocks() -> io::Result<Vec<Block>> {
    let mut blocks = Vec::new();
    for entry in fs::read_dir(MEMORY_SYSFS)? {
        let name = entry?.file_name();
        let index = name.to_str().and_then(|name| name.strip_prefix("memory")).and_then(|index| index.parse().ok());
        if let Some(index) = index {
            blocks.push(Block { index });
        }
    }
    blocks.sort_by_key(|block| block.index);
    Ok(blocks)
}

/// All memory blocks that are online, in address order.
fn online_blocks() -> io::Result<Vec<Block>> {
    let mut blocks = Vec::new();
    for block in all_blocks()? {
        if block.state()? == "online" {
            blocks.push(block);
        }
    }
    Ok(blocks)
}

/// The page flags (KPF_* in /proc/kpageflags) that at least one frame of `block` has.
fn block_flags(block: Block) -> io::Result<u64> {
    let frames = block_size()? / PAGE as u64;
    let mut kpageflags = fs::File::open("/proc/kpageflags")?;
    kpageflags.seek(SeekFrom::Start(block.index * frames * 8))?;
    // The read stops early at the last frame of RAM, which a block may extend beyond.
    let mut raw = Vec::new();
    kpageflags.take(frames * 8).read_to_end(&mut raw)?;
    Ok(raw.chunks_exact(8).fold(0, |flags, entry| flags | u64::from_ne_bytes(entry.try_into().unwrap())))
}

/// Return `block` to `zone` from whatever state a claim left it in, then forget the claim.
fn unclaim(block: Block, zone: &str) -> io::Result<()> {
    if block.state()? == "online" && block.zone()? != zone {
        if block_flags(block)? & KPF_HWPOISON != 0 {
            log(WARNING, &format!("block {} stays in zone Movable: it has a retired frame, which keeps the kernel from onlining it again after an offline", block.index));
            return fs::remove_file(CLAIM_FILE);
        }
        block.set_state("offline", false)?;
    }
    if block.state()? != "online" {
        match block.set_state(if zone == "Movable" { "online_movable" } else { "online_kernel" }, false) {
            // The kernel refuses to online a block containing frames it has marked as failed.
            Err(error) if error.raw_os_error() == Some(libc::EHWPOISON) => {
                log(CRITICAL, &format!("block {} stays offline: the kernel has poisoned frames in it", block.index));
                return fs::remove_file(CLAIM_FILE);
            }
            result => result?,
        }
    }
    let zone_now = block.zone()?;
    if zone_now != zone {
        log(WARNING, &format!("block {} was in zone {zone}, is now in {zone_now}", block.index));
    }
    fs::remove_file(CLAIM_FILE)
}

/// Undo a claim recorded in CLAIM_FILE that its owner could not release.
fn recover() -> io::Result<()> {
    let record = match fs::read_to_string(CLAIM_FILE) {
        Ok(record) => record,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let fields = record.split_once(' ').and_then(|(index, zone)| Some((index.parse().ok()?, zone)));
    let Some((index, zone)) = fields else {
        return Err(invalid(format!("{CLAIM_FILE}: {record:?}")));
    };
    log(WARNING, &format!("returning block {index} to zone {zone} after an unreleased claim"));
    unclaim(Block { index }, zone)
}

/// A block emptied of other users' pages and made the preferred source of movable pages.
/// Invariant: CLAIM_FILE exists exactly while some block is not back where it came from, and
/// names that block and its zone. Hence at most one Claim at a time.
struct Claim {
    block: Block,
    /// The zone the block was in before we claimed it.
    zone: String,
}

impl Claim {
    fn new(block: Block) -> io::Result<Claim> {
        // The list of online blocks may be old, and someone else may have offlined this one since.
        if block.state()? != "online" {
            return Err(invalid("block isn't online".to_string()));
        }
        let zone = block.zone()?;
        if zone == "none" {
            return Err(invalid("block straddles zones".to_string()));
        }
        // online_kernel returns a block to the lowest zone whose span intersects it, or else to
        // Normal. Offlining the first or last block of DMA32 (or DMA) shrinks that zone's span,
        // so the block would come back as Normal.
        if zone != "Normal" && zone != "Movable" {
            let in_zone = |index| {
                let neighbour = Block { index };
                neighbour.state().is_ok_and(|state| state == "online") && neighbour.zone().is_ok_and(|other| other == zone)
            };
            if block.index == 0 || !in_zone(block.index - 1) || !in_zone(block.index + 1) {
                return Err(invalid(format!("block is at an end of zone {zone}, which online_kernel would not give it back to")));
            }
        }
        let flags = block_flags(block)?;
        // Offlining dissolves the free huge pages in the block, which shrinks their pool for
        // good (dissolve_free_hugetlb_folio()), and has to move the others.
        if flags & KPF_HUGE != 0 {
            return Err(invalid("block holds hugetlb pages, which an offline could take out of their pool".to_string()));
        }
        // The kernel can offline such a block, but then refuses to online it again.
        if flags & KPF_HWPOISON != 0 {
            return Err(invalid("block has a retired frame, which keeps the kernel from onlining it again after an offline".to_string()));
        }
        // A crash must not leave half a record, so write all of it before it gets its name. Unlike
        // rename, link fails if a record exists already (another claim that isn't undone yet).
        let temporary = format!("{CLAIM_FILE}.new");
        fs::write(&temporary, format!("{} {zone}", block.index))?;
        fs::hard_link(&temporary, CLAIM_FILE)?;
        fs::remove_file(&temporary)?;
        let claim = Claim { block, zone };
        block.set_state("offline", true)?;
        block.set_state("online_movable", false)?;
        Ok(claim)
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        if let Err(error) = unclaim(self.block, &self.zone) {
            log(WARNING, &format!("block {}: claim not released yet, will retry: {error}", self.block.index));
        }
    }
}

/// What a scan writes into each 64-bit word of a window: a hash of the word's position, so that
/// two addresses decoding to one cell disagree, or the complement of that hash.
/// Memory controllers scramble data on its way to the DIMM, so a pattern written here doesn't
/// put a known layout of charge in the cells. But scrambling XORs, so a pattern and its
/// complement still put both values in every cell.
#[derive(Clone, Copy, Debug)]
struct Pattern {
    /// Changes every word's hash, so that each cell and its neighbours hold new data.
    seed: u64,
    inverted: bool,
}

impl Pattern {
    /// The patterns of one scan: the hash for `seed`, then its complement.
    fn pair(seed: u64) -> [Pattern; 2] {
        [Pattern { seed, inverted: false }, Pattern { seed, inverted: true }]
    }

    /// The value this pattern stores in word `index` of a window.
    fn word(self, index: usize) -> u64 {
        // splitmix64 finalizer
        let mut hash = (index as u64 ^ self.seed).wrapping_add(0x9E37_79B9_7F4A_7C15);
        hash = (hash ^ (hash >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        hash = (hash ^ (hash >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        hash ^= hash >> 31;
        if self.inverted { !hash } else { hash }
    }
}

/// A number that is different and unpredictable in each call, though not secret: std seeds
/// RandomState without waiting for the kernel's entropy pool at boot.
fn random() -> u64 {
    RandomState::new().hash_one(0)
}

/// One word that read back differently from what was written.
struct Flip {
    /// Position of the word in its window.
    word: usize,
    pattern: Pattern,
    found: u64,
    /// A second read, from RAM rather than from the CPU cache; equal to the pattern if RAM holds
    /// the right value and only the first read went wrong.
    reread: u64,
}

impl Flip {
    /// The physical address of the word, given the frame numbers of its window.
    fn address(&self, frames: &[u64]) -> u64 {
        frames[self.word * WORD / PAGE] * PAGE as u64 + (self.word * WORD % PAGE) as u64
    }
}

/// The pages of a window that have a word which still read wrong from RAM. More than MAX_RETIRED
/// of them point at unstable memory settings rather than at bad cells, so once there are more
/// than MAX_RETIRED, further pages aren't noted.
#[derive(Default)]
struct BadPages {
    /// Each page's position in the window; MAX_RETIRED + 1 of them at most.
    pages: BTreeSet<usize>,
}

impl BadPages {
    /// Whether there are more than MAX_RETIRED.
    fn too_many(&self) -> bool {
        self.pages.len() > MAX_RETIRED
    }

    /// Note the page at position `page` in the window, unless there are `too_many` already.
    fn note(&mut self, page: usize) {
        if !self.too_many() {
            self.pages.insert(page);
        }
    }
}

/// Push `bytes` at `start` out of the CPU caches, so the next read comes from the DIMM.
#[cfg(target_arch = "x86_64")]
fn evict_from_cache(start: *const u8, bytes: usize) {
    // A non-temporal store isn't ordered before a later clflush of its line without a fence, and
    // a store that went to a cached line could otherwise stay in the cache.
    unsafe { std::arch::x86_64::_mm_mfence() };
    for offset in (0..bytes).step_by(CACHE_LINE) {
        unsafe { std::arch::x86_64::_mm_clflush(start.add(offset)) };
    }
    unsafe { std::arch::x86_64::_mm_mfence() };
}

/// No portable eviction here: on a quiet machine part of a window may be verified from cache.
#[cfg(not(target_arch = "x86_64"))]
fn evict_from_cache(_start: *const u8, _bytes: usize) {}

/// Store `value` in `word` without first reading the word's cache line from DRAM, as a normal
/// store to a line that isn't cached would. `evict_from_cache` makes sure that the value has
/// reached the DIMM. `word` must be valid for writes and aligned to 8 bytes.
#[cfg(target_arch = "x86_64")]
unsafe fn store(word: *mut u64, value: u64) {
    unsafe { std::arch::x86_64::_mm_stream_si64(word.cast(), value as i64) };
}

#[cfg(not(target_arch = "x86_64"))]
unsafe fn store(word: *mut u64, value: u64) {
    unsafe { word.write(value) };
}

/// Anonymous memory locked into RAM, addressed as 64-bit words.
struct Window {
    start: *mut u64,
    words: usize,
}

impl Window {
    /// Map and lock `bytes` (a multiple of the page size) of small pages.
    fn new(bytes: usize) -> io::Result<Window> {
        assert!(bytes > 0 && bytes % PAGE == 0, "window of {bytes} bytes");
        let protection = libc::PROT_READ | libc::PROT_WRITE;
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS;
        let start = unsafe { libc::mmap(std::ptr::null_mut(), bytes, protection, flags, -1, 0) };
        if start == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let window = Window { start: start.cast(), words: bytes / WORD };
        // Huge pages would drag compaction in; a kernel without them rejects the advice.
        unsafe { libc::madvise(start, bytes, libc::MADV_NOHUGEPAGE) };
        if unsafe { libc::mlock(start, bytes) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(window)
    }

    fn bytes(&self) -> usize {
        self.words * WORD
    }

    /// The physical frame number behind each of `count` pages starting at page `first`.
    /// While the kernel moves a page to another frame (as compaction may, even for locked pages),
    /// pagemap shows the page without a frame, so this reads pagemap up to 3 times, 10 ms apart,
    /// and takes each page's frame from the first read that shows one. A page that none of the
    /// reads showed with a frame has None.
    fn frames(&self, first: usize, count: usize) -> io::Result<Vec<Option<u64>>> {
        assert!((first + count) * PAGE <= self.bytes(), "pages {first}+{count} outside window");
        let mut frames = vec![None; count];
        let mut raw = vec![0u8; count * 8];
        let mut pagemap = fs::File::open("/proc/self/pagemap")?;
        for attempt in 1..=3 {
            if attempt > 1 {
                std::thread::sleep(Duration::from_millis(10));
            }
            pagemap.seek(SeekFrom::Start(((self.start as usize / PAGE + first) * 8) as u64))?;
            pagemap.read_exact(&mut raw)?;
            for (frame, entry) in frames.iter_mut().zip(raw.chunks_exact(8)) {
                let entry = u64::from_ne_bytes(entry.try_into().unwrap());
                if frame.is_some() || entry >> 63 == 0 {
                    continue;
                }
                let number = entry & ((1 << 55) - 1);
                if number == 0 {
                    return Err(io::Error::new(io::ErrorKind::PermissionDenied, "pagemap hides frame numbers without CAP_SYS_ADMIN"));
                }
                *frame = Some(number);
            }
            if frames.iter().all(Option::is_some) {
                break;
            }
        }
        Ok(frames)
    }

    /// Run `work` on each CHUNK bytes' worth of the window's word indices in turn, at PACE.
    fn paced(&self, mut work: impl FnMut(Range<usize>)) {
        let mut due = Instant::now();
        for first in (0..self.words).step_by(CHUNK / WORD) {
            let words = first..self.words.min(first + CHUNK / WORD);
            due += Duration::from_secs_f64((words.len() * WORD) as f64 / PACE);
            work(words);
            let now = Instant::now();
            if now < due {
                std::thread::sleep(due - now);
            } else {
                // A late chunk, as after being preempted, doesn't let the next ones catch up at
                // full speed.
                due = now;
            }
        }
    }

    /// Store `pattern` in every word and make sure it reaches the DIMM.
    fn fill(&mut self, pattern: Pattern) {
        let start = self.start;
        self.paced(|words| {
            for index in words.clone() {
                unsafe { store(start.add(index), pattern.word(index)) };
            }
            evict_from_cache(unsafe { start.add(words.start) }.cast(), words.len() * WORD);
        });
    }

    /// Invert bit `bit` of word `word`, as a failing cell would.
    fn flip(&mut self, word: usize, bit: u32) {
        assert!(word < self.words && bit < 64, "word {word} bit {bit} outside window");
        unsafe { *self.start.add(word) ^= 1 << bit };
    }

    /// The words that no longer hold what `fill(pattern)` stored: the first `limit` of them,
    /// and how many there are in all. Notes in `bad_pages` each page with a word that still reads
    /// wrong from RAM, until `bad_pages` has too many.
    fn compare(&self, pattern: Pattern, limit: usize, bad_pages: &mut BadPages) -> (Vec<Flip>, usize) {
        let mut flips = Vec::new();
        let mut count = 0;
        // Flushing what has been compared would cost as much DRAM bandwidth again, while at PACE
        // the window pushes almost nothing that other programs use out of the caches.
        self.paced(|words| {
            for word in words {
                let pointer = unsafe { self.start.add(word) };
                let found = unsafe { pointer.read_volatile() };
                if found == pattern.word(word) {
                    continue;
                }
                count += 1;
                // The second read is only for the list of flips and for `bad_pages`, and neither
                // takes more.
                if flips.len() == limit && bad_pages.too_many() {
                    continue;
                }
                // The first read left the line in the cache.
                evict_from_cache(pointer.cast(), WORD);
                let reread = unsafe { pointer.read_volatile() };
                if reread != pattern.word(word) {
                    bad_pages.note(word * WORD / PAGE);
                }
                if flips.len() < limit {
                    flips.push(Flip { word, pattern, found, reread });
                }
            }
        });
        (flips, count)
    }
}

impl Drop for Window {
    fn drop(&mut self) {
        let status = unsafe { libc::munmap(self.start.cast(), self.bytes()) };
        assert_eq!(status, 0, "munmap failed");
    }
}

/// Log each flip with its physical address. `frames` holds the window's frame numbers as they
/// were before the scan.
fn report(window: &Window, frames: &[u64], flips: &[Flip]) {
    for flip in flips {
        let page = flip.word * WORD / PAGE;
        let frame = frames[page];
        let expected = flip.pattern.word(flip.word);
        let mut message = format!(
            "FLIP at physical 0x{:x}: wrote 0x{expected:016x}, read 0x{:016x} (bits 0x{:016x}), reread 0x{:016x}, {:x?}",
            flip.address(frames),
            flip.found,
            flip.found ^ expected,
            flip.reread,
            flip.pattern,
        );
        match window.frames(page, 1).map(|now| now[0]) {
            Err(error) => message += &format!("; could not look up the page's frame again: {error}"),
            Ok(None) => message += "; pagemap kept showing the page without a frame when it was looked up again",
            Ok(Some(now)) if now != frame => {
                message += &format!("; the page moved to physical 0x{:x} during the scan, and either frame may be at fault", now as usize * PAGE)
            }
            Ok(Some(_)) if flip.reread == expected => message += "; RAM held the right value when reread, so the first read went wrong",
            Ok(Some(_)) => {}
        }
        log(CRITICAL, &message);
    }
}

/// The frames to retire after a scan, given the window's `bad_pages`, its frame numbers `before`
/// the scan, and those `after` it as `Window::frames` gives them (None for a page that pagemap
/// kept showing without a frame). Logs why the frames of the other bad pages are left in use.
fn frames_to_retire(bad_pages: &BadPages, before: &[u64], after: &[Option<u64>]) -> Vec<u64> {
    if bad_pages.too_many() {
        log(CRITICAL, &format!("more than {MAX_RETIRED} frames of the window hold wrong values; that points at unstable memory settings rather than at bad cells, so none are retired"));
        return Vec::new();
    }
    let mut frames = Vec::new();
    for &page in &bad_pages.pages {
        let address = before[page] as usize * PAGE;
        match after[page] {
            Some(frame) if frame == before[page] => frames.push(frame),
            Some(frame) => {
                log(CRITICAL, &format!("physical 0x{address:x} isn't retired: its page moved to physical 0x{:x} during the scan, and either frame may be at fault", frame as usize * PAGE))
            }
            None => {
                log(CRITICAL, &format!("physical 0x{address:x} isn't retired: after the scan, pagemap kept showing its page without a frame"))
            }
        }
    }
    frames
}

/// Ask the kernel never to use frame `frame` again until reboot (soft-offlining: it first moves
/// whatever the frame holds elsewhere), and log the outcome.
fn retire(frame: u64) {
    let address = frame as usize * PAGE;
    let exclude = format!("to exclude it at boot: memmap=4K$0x{address:x}");
    match fs::write(format!("{MEMORY_SYSFS}/soft_offline_page"), format!("0x{address:x}")) {
        Ok(()) => log(CRITICAL, &format!("physical 0x{address:x} retired until reboot; {exclude}")),
        Err(error) => log(CRITICAL, &format!("could not retire physical 0x{address:x}: {error}; {exclude}")),
    }
}

/// Wait `config.hold`, and watch how busy the machine is meanwhile. Returns None if the wait
/// was cut short by a stop request or by a shortage of available memory, otherwise how busy the
/// machine was. Memory pressure alone doesn't cut the wait short: stalls such as those of
/// swap-ins go on whether or not the window is freed.
fn hold(config: &Config) -> Option<Load> {
    let activity = Activity::now();
    let end = Instant::now() + config.hold;
    while Instant::now() < end {
        if !pause(end.saturating_duration_since(Instant::now()).min(Duration::from_secs(1))) || !memory_to_spare(0) {
            return None;
        }
    }
    Some(activity.load_since(config))
}

/// How the waits of a scan went; there is one after each pattern is written.
#[derive(PartialEq)]
enum Waits {
    /// None was cut short, and the machine counted as idle (`Load::idle`) during each.
    Idle,
    /// None was cut short, and the machine didn't count as idle during at least one.
    Busy,
    /// A stop request or a shortage of available memory cut one short, and the scan ended with
    /// the comparison after it.
    CutShort,
}

/// What a scan of one window found.
struct Scanned {
    /// How many words read back wrong.
    flips: usize,
    bad_pages: BadPages,
    waits: Waits,
}

/// Run both patterns for `seed` through `window`, waiting `config.hold` between write and
/// compare, and report the first MAX_FLIPS_LOGGED flips as soon as a comparison finds them.
/// `frames` holds the window's frame numbers as they were before the scan. If `inject`, one bit
/// is flipped after the first pattern is written, as a failing cell would. `status` is told each
/// step, the flips with the addresses of the reported ones, and how busy the machine was during
/// each wait that wasn't cut short.
/// Returns what the scan found. A wait that is cut short ends the scan after that pattern's
/// comparison, so the second pattern may not run.
fn scan(window: &mut Window, frames: &[u64], config: &Config, seed: u64, inject: bool, status: &mut Status) -> Scanned {
    // Idle until a wait says otherwise.
    let mut scanned = Scanned { flips: 0, bad_pages: BadPages::default(), waits: Waits::Idle };
    // How long a fill or a comparison takes at PACE.
    let paced = Duration::from_secs_f64(window.bytes() as f64 / PACE);
    for (round, pattern) in Pattern::pair(seed).into_iter().enumerate() {
        status.pattern = round + 1;
        status.begin(Step::Writing, Some(SystemTime::now() + paced));
        window.fill(pattern);
        if inject && round == 0 {
            window.flip(window.words / 2, 13);
        }
        status.begin(Step::Holding, Some(SystemTime::now() + config.hold));
        let held = hold(config);
        if held.is_some() {
            status.load = held.clone();
        }
        status.begin(Step::Comparing, Some(SystemTime::now() + paced));
        // A wait that was cut short may still have been long enough for a word to flip.
        let (listed, all) = window.compare(pattern, MAX_FLIPS_LOGGED.saturating_sub(scanned.flips), &mut scanned.bad_pages);
        report(window, frames, &listed);
        status.flip_addresses.extend(listed.iter().map(|flip| flip.address(frames)));
        let excess = status.flip_addresses.len().saturating_sub(MAX_FLIPS_PUBLISHED);
        status.flip_addresses.drain(..excess);
        status.flips += all;
        scanned.flips += all;
        let Some(load) = held else {
            scanned.waits = Waits::CutShort;
            return scanned;
        };
        if !load.idle {
            scanned.waits = Waits::Busy;
        }
    }
    scanned
}

/// Which physical frames have been through a complete scan.
#[derive(Default)]
struct Coverage {
    /// One bit per frame number.
    bits: Vec<u64>,
}

impl Coverage {
    fn mark(&mut self, frame: u64) {
        let slot = (frame / 64) as usize;
        if slot >= self.bits.len() {
            self.bits.resize(slot + 1, 0);
        }
        self.bits[slot] |= 1 << (frame % 64);
    }

    fn has(&self, frame: u64) -> bool {
        self.bits.get((frame / 64) as usize).is_some_and(|bits| bits & 1 << (frame % 64) != 0)
    }

    fn frames(&self) -> u64 {
        self.bits.iter().map(|bits| u64::from(bits.count_ones())).sum()
    }

    /// How many of `frames` are marked.
    fn count(&self, frames: Range<u64>) -> u64 {
        let mut count = 0;
        let mut frame = frames.start;
        while frame < frames.end {
            let Some(&bits) = self.bits.get((frame / 64) as usize) else {
                break;
            };
            // As many of this slot's frames as are in `frames`, from `frame` on.
            let end = frames.end.min((frame / 64 + 1) * 64);
            let mask = (u64::MAX >> (64 - (end - frame))) << (frame % 64);
            count += u64::from((bits & mask).count_ones());
            frame = end;
        }
        count
    }

    /// The bits, 8 to a byte: frame `8 * n + b` is bit `b` of byte `n`.
    fn to_bytes(&self) -> Vec<u8> {
        self.bits.iter().flat_map(|bits| bits.to_le_bytes()).collect()
    }

    /// The coverage that `to_bytes` gave as `bytes`.
    fn from_bytes(bytes: &[u8]) -> Coverage {
        Coverage { bits: bytes.chunks_exact(8).map(|bits| u64::from_le_bytes(bits.try_into().unwrap())).collect() }
    }
}

impl FromIterator<u64> for Coverage {
    /// The coverage that marks exactly `frames`.
    fn from_iter<I: IntoIterator<Item = u64>>(frames: I) -> Coverage {
        let mut coverage = Coverage::default();
        for frame in frames {
            coverage.mark(frame);
        }
        coverage
    }
}

/// The walk over all memory blocks, and what it has learned so far.
struct Scanner<'a> {
    config: &'a Config,
    block_bytes: u64,
    /// Frames scanned during the current pass.
    coverage: Coverage,
    /// What viewers are told; it also keeps the pass's count of claimed blocks, and the count
    /// of flips since start.
    status: Status,
    /// The seed of the current pass's patterns.
    seed: u64,
    /// Where `Progress` is kept across restarts, if anywhere.
    progress_file: Option<PathBuf>,
    /// `--inject` was given, and no window has been chosen for the flip yet.
    inject_pending: bool,
    /// Whether the machine was idle when last watched: while the last window sat in RAM, or
    /// while a block waited for its turn.
    idle: bool,
    /// Blocks whose offlining timed out; trying again would burn a minute of kernel time each.
    stubborn: BTreeSet<u64>,
}

impl Scanner<'_> {
    /// Empty `block` for our use if we may and can.
    fn claim(&mut self, block: Block) -> Option<Claim> {
        if !self.config.claim || self.stubborn.contains(&block.index) {
            return None;
        }
        if let Err(error) = recover() {
            log(WARNING, &format!("block {}: not claimed, an earlier claim is still stuck: {error}", block.index));
            return None;
        }
        match require_one_memory_node(Path::new(NODE_SYSFS)).and_then(|()| Claim::new(block)) {
            Ok(claim) => Some(claim),
            Err(error) => {
                if error.kind() == io::ErrorKind::TimedOut {
                    self.stubborn.insert(block.index);
                }
                log(DEBUG, &format!("block {}: not claimed: {error}", block.index));
                None
            }
        }
    }

    /// Scan one window's worth of frames, taken from `block` when it can be claimed.
    /// Returns whether the block has had its turn: true if the scan was completed, or skipped
    /// because an unclaimed window had too few frames that are new in this pass; false if the scan
    /// was abandoned, because memory is wanted elsewhere or we are stopping.
    fn scan_block(&mut self, block: Block) -> io::Result<bool> {
        self.status.begin(Step::Preparing, None);
        let claim      = self.claim(block);
        let mut window = Window::new(self.block_bytes as usize)?;
        let frames     = window.frames(0, self.block_bytes as usize / PAGE)?.into_iter().collect::<Option<Vec<u64>>>();
        let Some(frames) = frames else {
            return Err(io::Error::other("pagemap kept showing a page of the window without a frame"));
        };
        // An unclaimed window gets mostly the same free frames as the one before it.
        if claim.is_none() {
            let new = frames.iter().filter(|&&frame| !self.coverage.has(frame)).count();
            if new < frames.len() / 2 {
                log(DEBUG, &format!("block {}: unclaimed, skipped: only {new}/{} frames are new in this pass", block.index, frames.len()));
                return Ok(true);
            }
        }
        // A temporary, so that the bitmap is freed before the scan rather than after it.
        publish(WINDOW_FILE, &frames.iter().copied().collect::<Coverage>().to_bytes());
        self.status.window_claimed = claim.is_some();
        // Wait for a claimed window, so that the flip also tests retiring a frame after a claim is
        // released; where dimmscrub doesn't claim blocks, take the first window.
        let inject = self.inject_pending && (claim.is_some() || !self.config.claim || require_one_memory_node(Path::new(NODE_SYSFS)).is_err());
        if inject {
            self.inject_pending = false;
        }
        let scanned = scan(&mut window, &frames, self.config, self.seed, inject, &mut self.status);
        if scanned.flips > MAX_FLIPS_LOGGED {
            log(CRITICAL, &format!("{} further flips in this window not listed", scanned.flips - MAX_FLIPS_LOGGED));
        }
        self.idle = scanned.waits == Waits::Idle;
        // The kernel may have moved some pages to other frames meanwhile, or be moving them now, as
        // far as a second lookup can tell.
        let after = window.frames(0, frames.len())?;
        let doomed = frames_to_retire(&scanned.bad_pages, &frames, &after);
        let completed = scanned.waits != Waits::CutShort;
        if completed {
            // Here, and not at each attempt, so that a block whose scan was retried counts once.
            self.status.claimed += usize::from(claim.is_some());
            // Credit only the frames that kept their page through the scan.
            let mut moved = 0;
            for (&frame, &now) in frames.iter().zip(&after) {
                if now == Some(frame) {
                    self.coverage.mark(frame);
                } else {
                    moved += 1;
                }
            }
            publish(TESTED_FILE, &self.coverage.to_bytes());
            let first  = block.index * self.block_bytes / PAGE as u64;
            let inside = frames.iter().filter(|&&frame| frame >= first && frame < first + frames.len() as u64).count();
            let how    = if claim.is_some() { "claimed" } else { "unclaimed" };
            log(DEBUG, &format!("block {}: {how}, {inside}/{} frames inside, {moved} moved, {} flips", block.index, frames.len(), scanned.flips));
        } else {
            log(DEBUG, &format!("block {}: scan abandoned, memory is wanted elsewhere or we are stopping", block.index));
        }
        // The block must be empty again to be offlined, so `window` goes before `claim`. Frames are
        // retired only after that: the kernel won't online a block with a retired frame again, and
        // a block left in ZONE_MOVABLE would serve later windows instead of their claimed blocks.
        self.status.begin(Step::Releasing, None);
        drop(window);
        drop(claim);
        for frame in doomed {
            retire(frame);
        }
        Ok(completed)
    }

    /// Wait until the machine is idle or `due` has come, and has memory to spare for a window.
    /// Returns false if we were asked to stop, before or during the wait.
    fn wait_for_turn(&mut self, block: Block, due: SystemTime) -> bool {
        let waits = !self.idle && SystemTime::now() < due;
        if waits {
            let minutes = due.duration_since(SystemTime::now()).unwrap_or_default().as_secs() / 60;
            log(DEBUG, &format!("block {}: waiting until the machine is idle, for at most {minutes} min", block.index));
        }
        let mut told = false;
        loop {
            // A scan whose holds take no time never sleeps, so it never sees a stop request.
            if STOP.load(Ordering::Relaxed) {
                return false;
            }
            let now = SystemTime::now();
            if self.idle || now >= due {
                if calm(self.config, self.block_bytes) {
                    if waits && !self.idle {
                        log(DEBUG, &format!("block {}: due, so scanning although the machine is busy", block.index));
                    }
                    return true;
                }
                if !told {
                    log(INFO, &format!("block {}: waiting until the machine has memory to spare", block.index));
                    told = true;
                }
                self.status.begin(Step::AwaitingMemory, None);
            } else {
                self.status.begin(Step::AwaitingIdle, Some(due));
            }
            let wait = match due.duration_since(now) {
                Ok(left) if !left.is_zero() => left.min(IDLE_SAMPLE),
                _ => Duration::from_secs(10),
            };
            let activity = Activity::now();
            if !pause(wait) {
                return false;
            }
            let load = activity.load_since(self.config);
            self.idle = load.idle;
            self.status.load = Some(load);
        }
    }

    /// Scan each online block from `progress.next` on: as soon as the machine is idle, or else
    /// when the block is due, the blocks left being spread evenly until `config.within` after
    /// `progress.started`. Then log the coverage of pass `number`. Returns false if we were asked
    /// to stop. After an error, `progress` doesn't count the block that failed as done.
    fn pass(&mut self, number: u32, progress: &mut Progress) -> io::Result<bool> {
        self.coverage = Coverage::default();
        publish(TESTED_FILE, &self.coverage.to_bytes());
        self.seed = random();
        // Whether the machine was idle before the rest says nothing about now.
        self.idle = false;
        self.status.load = None;
        let deadline = progress.started + self.config.within;
        let continued_from = progress.next;
        let blocks: Vec<Block> = online_blocks()?.into_iter().filter(|block| block.index >= progress.next).collect();
        let mut previous = SystemTime::now();
        self.status.pass          = number;
        self.status.started       = progress.started;
        self.status.deadline      = deadline;
        self.status.counted_since = previous;
        self.status.first         = continued_from;
        self.status.blocks        = blocks.len();
        self.status.claimed       = 0;
        for (scanned, &block) in blocks.iter().enumerate() {
            self.status.next = block.index;
            self.status.visited = scanned;
            loop {
                if !self.wait_for_turn(block, due(previous, deadline, blocks.len() - scanned)) {
                    return Ok(false);
                }
                let result = self.scan_block(block);
                // A stop request can cut a claim short and leave the block to an unclaimed window
                // that is then skipped, so a block scanned while we are stopping counts for nothing.
                if STOP.load(Ordering::Relaxed) {
                    return Ok(false);
                }
                match result {
                    Ok(true) => break,
                    // Memory was wanted elsewhere: try again once there is some to spare.
                    Ok(false) => {}
                    // Not saved as done, so that a restart tries the block again.
                    Err(error) => return Err(io::Error::new(error.kind(), format!("block {}: {error}", block.index))),
                }
            }
            progress.next = block.index + 1;
            progress.save(self.progress_file.as_deref());
            previous = SystemTime::now();
        }
        self.status.next = progress.next;
        self.status.visited = blocks.len();
        self.status.begin(Step::Resting, None);
        let tested = self.coverage.frames() * PAGE as u64;
        let total  = meminfo("MemTotal");
        let now    = SystemTime::now();
        let hours  = |time: Duration| time.as_secs_f64() / 3600.0;
        let mut message = format!(
            "pass {number}: tested {} of {} MiB ({}%) in {:.1} h, claimed {} of {} blocks, {} flips since start",
            tested >> 20,
            total >> 20,
            tested * 100 / total,
            hours(now.duration_since(progress.started).unwrap_or_default()),
            self.status.claimed,
            blocks.len(),
            self.status.flips
        );
        let late = now.duration_since(deadline).unwrap_or_default();
        // With --within 0, every block is due at once, and a pass is late by design.
        if !self.config.within.is_zero() && hours(late) >= 0.1 {
            message += &format!("; {:.1} h past its deadline", hours(late));
        }
        if continued_from > 0 {
            message += &format!("; counted from block {continued_from} on, where a restart continued the pass");
        }
        log(INFO, &message);
        Ok(true)
    }

    /// Make passes over all online blocks until stopped or `config.passes` is reached. A pass
    /// starts at most every `config.every`, except that a boot ends the wait for the next one.
    fn run(&mut self) -> io::Result<()> {
        let mut progress = Progress::load(self.progress_file.as_deref());
        let boot = read_trimmed("/proc/sys/kernel/random/boot_id")?;
        let now = SystemTime::now();
        // A pass in progress goes on at once. The next pass starts at once if the machine has
        // booted since the last save, and otherwise within `config.every`, even if the clock has
        // been set back.
        let max_rest = if progress.next > 0 || progress.boot != boot { Duration::ZERO } else { self.config.every };
        progress.started = progress.started.min(now + max_rest);
        progress.boot = boot;
        // A deadline that went by while dimmscrub wasn't running would make all the blocks left due
        // at once, on a machine that has just started; they get a whole `config.within` instead.
        if progress.started + self.config.within < now {
            progress.started = now;
        }
        // Saved at once, so that a restart before the first block is done keeps the pass's start.
        progress.save(self.progress_file.as_deref());
        if progress.next > 0 {
            log(INFO, &format!("continuing the current pass from block {}", progress.next));
        }
        // What an earlier scanner tested isn't part of any pass that `status` tells of, and its
        // window is gone.
        publish(TESTED_FILE, &[]);
        publish(WINDOW_FILE, &[]);
        let mut pass = 0;
        loop {
            if let Ok(rest) = progress.started.duration_since(SystemTime::now()) {
                log(INFO, &format!("next pass in {:.1} h", rest.as_secs_f64() / 3600.0));
                self.status.begin(Step::Resting, Some(progress.started));
            }
            if !sleep_until(progress.started) || !self.pass(pass + 1, &mut progress)? {
                return Ok(());
            }
            pass += 1;
            progress.started = SystemTime::now().max(progress.started + self.config.every);
            progress.next = 0;
            progress.save(self.progress_file.as_deref());
            if pass == self.config.passes {
                return Ok(());
            }
        }
    }
}

fn usage() -> ! {
    eprintln!(
        "usage: dimmscrub [--hold SECONDS] [--passes N] [--every HOURS] [--within HOURS] [--idle-traffic MB/S] \
         [--idle-cpu PERCENT] [--max-pressure PERCENT] [--no-claim] [--inject]\n       \
         dimmscrub watch     show what a running dimmscrub is doing, until q is pressed\n       \
         dimmscrub status    print that once"
    );
    std::process::exit(2);
}

/// `text` as a number from 0 to `max`; exits with the usage if it's anything else.
fn number(text: &str, max: f64) -> f64 {
    match text.parse::<f64>() {
        Ok(number) if (0.0..=max).contains(&number) => number,
        _ => usage(),
    }
}

fn parse_args() -> Config {
    let mut config = Config {
        hold: Duration::from_secs(30),
        passes: 0,
        every: Duration::from_secs(11 * 3600),
        within: Duration::from_secs(72 * 3600),
        idle_traffic: 2e9,
        idle_cpu: 5.0,
        max_pressure: 1.0,
        claim: true,
        inject: false,
    };
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let mut value = || args.next().unwrap_or_else(|| usage());
        // The upper bounds (a million seconds or hours) keep every time that dimmscrub computes
        // within what Duration and SystemTime can hold.
        match arg.as_str() {
            "--hold"         => config.hold   = Duration::from_secs_f64(number(&value(), 1e6)),
            "--passes"       => config.passes = value().parse().unwrap_or_else(|_| usage()),
            "--every"        => config.every  = Duration::from_secs_f64(number(&value(), 1e6) * 3600.0),
            "--within"       => config.within = Duration::from_secs_f64(number(&value(), 1e6) * 3600.0),
            "--idle-traffic" => config.idle_traffic = number(&value(), 1e9) * 1e6,
            "--idle-cpu"     => config.idle_cpu     = number(&value(), 100.0),
            "--max-pressure" => config.max_pressure = number(&value(), 100.0),
            "--no-claim"     => config.claim  = false,
            "--inject"       => config.inject = true,
            _ => usage(),
        }
    }
    config
}

/// Lock LOCK_FILE, or fail if another dimmscrub has. A second dimmscrub would take this one's
/// claim for a claim that its owner died holding, and undo it.
/// Returns the file, which keeps the lock until it is closed.
fn lock() -> io::Result<fs::File> {
    // Whoever can open the file can lock it, and so keep dimmscrub from starting.
    let file = fs::OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(LOCK_FILE)?;
    if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let error = io::Error::last_os_error();
        return Err(io::Error::new(error.kind(), format!("{LOCK_FILE}: {error}; is another dimmscrub running?")));
    }
    Ok(file)
}

/// Where to keep `Progress`: in the first of the directories that systemd's StateDirectory= gives
/// us (it joins them with ':'), if any.
fn progress_file() -> Option<PathBuf> {
    let directories = std::env::var("STATE_DIRECTORY").ok()?;
    let first = directories.split(':').next().filter(|first| !first.is_empty())?;
    Some(Path::new(first).join("progress"))
}

/// Whether this process may lock `bytes` of memory: any amount with CAP_IPC_LOCK, otherwise as
/// much as RLIMIT_MEMLOCK allows.
fn may_lock(bytes: u64) -> io::Result<bool> {
    let status = read_trimmed("/proc/self/status")?;
    let effective = status.lines().find_map(|line| line.strip_prefix("CapEff:")).and_then(|hex| u64::from_str_radix(hex.trim(), 16).ok());
    let Some(effective) = effective else {
        return Err(invalid("/proc/self/status doesn't give CapEff".to_string()));
    };
    if effective & 1 << CAP_IPC_LOCK != 0 {
        return Ok(true);
    }
    let mut limit: libc::rlimit = unsafe { std::mem::zeroed() };
    let status = unsafe { libc::getrlimit(libc::RLIMIT_MEMLOCK, &mut limit) };
    assert_eq!(status, 0, "getrlimit failed");
    // RLIM_INFINITY is u64::MAX.
    Ok(limit.rlim_cur >= bytes)
}

/// Check what dimmscrub needs from the kernel and from its privileges: 4 KiB pages, the memory
/// blocks' sysfs, frame numbers in pagemap, and the locking of a whole block's worth of memory.
/// Returns the bytes per memory block.
fn check() -> io::Result<u64> {
    let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
    if page != PAGE as libc::c_long {
        return Err(io::Error::new(io::ErrorKind::Unsupported, format!("pages here are {page} bytes, but dimmscrub supports only 4 KiB pages")));
    }
    let block_bytes = block_size()?;
    // If pagemap hides frame numbers, or mlock fails, find out before claiming a block.
    Window::new(PAGE)?.frames(0, 1)?;
    if !may_lock(block_bytes)? {
        let message = format!("without CAP_IPC_LOCK, RLIMIT_MEMLOCK must let dimmscrub lock a whole memory block ({} MiB)", block_bytes >> 20);
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, message));
    }
    Ok(block_bytes)
}

/// Scan memory blocks of `block_bytes` each until stopped or `config.passes` is reached.
fn start(config: &Config, block_bytes: u64) -> io::Result<()> {
    if let Err(error) = mount_resctrl() {
        log(WARNING, &format!("could not mount resctrl on {RESCTRL}: {error}"));
    }
    if dram_traffic(Path::new(RESCTRL)).is_some() {
        log(INFO, &format!("the machine counts as idle while DRAM traffic stays under {} MB/s", config.idle_traffic / 1e6));
    } else {
        log(INFO, &format!("DRAM traffic can't be counted; the machine counts as idle while CPU use stays under {}%", config.idle_cpu));
    }
    let mut scanner = Scanner {
        config,
        block_bytes,
        coverage: Coverage::default(),
        status: Status::new(),
        seed: 0,
        progress_file: progress_file(),
        inject_pending: config.inject,
        idle: false,
        stubborn: BTreeSet::new(),
    };
    let result = scanner.run();
    scanner.status.begin(Step::Stopped, None);
    result
}

/// Log `error`, and exit with status 1, after which our units don't start dimmscrub again.
fn give_up(error: io::Error) -> ! {
    log(CRITICAL, &format!("giving up: {error}"));
    std::process::exit(1);
}

/// Log `error`, and exit with status 75 (EX_TEMPFAIL of sysexits.h), after which our units start
/// dimmscrub again 5 minutes later.
fn stop_for_now(error: io::Error) -> ! {
    log(WARNING, &format!("stopping for now: {error}"));
    std::process::exit(75);
}

fn main() {
    install_signal_handlers();
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let mut shown = None;
    if arguments == ["watch"] {
        shown = Some(watch::watch());
    } else if arguments == ["status"] {
        shown = Some(watch::status());
    }
    if let Some(result) = shown {
        if let Err(error) = result {
            eprintln!("dimmscrub: {error}");
            std::process::exit(1);
        }
        return;
    }
    let config = parse_args();
    // Be the first process that the OOM killer picks, and the last one that the scheduler does.
    if let Err(error) = fs::write("/proc/self/oom_score_adj", "1000") {
        give_up(io::Error::new(error.kind(), format!("can't set oom_score_adj: {error}")));
    }
    unsafe { libc::setpriority(libc::PRIO_PROCESS, 0, 19) };
    let _lock = lock().unwrap_or_else(|error| stop_for_now(error));
    // Before the checks, so that a claim that a killed dimmscrub left goes back even if they fail.
    recover().unwrap_or_else(|error| stop_for_now(error));
    let block_bytes = check().unwrap_or_else(|error| give_up(error));
    start(&config, block_bytes).unwrap_or_else(|error| stop_for_now(error));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn every_pattern_notices_one_flipped_bit() {
        for pattern in Pattern::pair(12345) {
            let mut window = Window::new(4 * PAGE).unwrap();
            let mut bad_pages = BadPages::default();
            window.fill(pattern);
            assert_eq!(window.compare(pattern, 1, &mut bad_pages).1, 0);
            window.flip(700, 63);
            let (flips, count) = window.compare(pattern, 1, &mut bad_pages);
            assert_eq!(count, 1);
            assert_eq!((flips[0].word, flips[0].found ^ pattern.word(700)), (700, 1 << 63));
            assert_eq!(flips[0].reread, flips[0].found);
            assert_eq!(bad_pages.pages, BTreeSet::from([700 * WORD / PAGE]));
        }
    }

    #[test]
    fn compare_lists_at_most_limit_flips_but_counts_all_and_finds_their_pages() {
        let mut window = Window::new(4 * PAGE).unwrap();
        let pattern = Pattern::pair(12345)[0];
        let mut bad_pages = BadPages::default();
        window.fill(pattern);
        for word in [3, 400, 2000] {
            window.flip(word, 0);
        }
        let (flips, count) = window.compare(pattern, 2, &mut bad_pages);
        assert_eq!(flips.iter().map(|flip| flip.word).collect::<Vec<_>>(), [3, 400]);
        assert_eq!(count, 3);
        assert_eq!(bad_pages.pages, BTreeSet::from([0, 3]));
    }

    #[test]
    fn only_frames_that_kept_their_page_are_retired() {
        let bad_pages = BadPages { pages: BTreeSet::from([1, 2, 3]) };
        assert_eq!(frames_to_retire(&bad_pages, &[10, 11, 12, 13], &[Some(10), Some(11), None, Some(99)]), [11]);
    }

    #[test]
    fn bad_pages_beyond_the_limit_are_not_noted_and_then_no_frame_is_retired() {
        let frames: Vec<u64> = (100..140).collect();
        let after: Vec<Option<u64>> = frames.iter().copied().map(Some).collect();
        let mut bad_pages = BadPages::default();
        for page in 0..MAX_RETIRED {
            bad_pages.note(page);
            bad_pages.note(page);
        }
        assert!(!bad_pages.too_many());
        assert_eq!(frames_to_retire(&bad_pages, &frames, &after), frames[..MAX_RETIRED]);
        for page in MAX_RETIRED..frames.len() {
            bad_pages.note(page);
        }
        assert!(bad_pages.too_many());
        assert_eq!(bad_pages.pages.len(), MAX_RETIRED + 1);
        assert!(frames_to_retire(&bad_pages, &frames, &after).is_empty());
    }

    #[test]
    fn patterns_put_both_values_in_every_bit() {
        for seed in [0, 1, random()] {
            let [pattern, complement] = Pattern::pair(seed);
            for index in [0, 1, 12345] {
                assert_eq!(pattern.word(index) ^ complement.word(index), u64::MAX);
            }
        }
    }

    #[test]
    fn seeds_change_every_word() {
        let [one, two] = [1, 2].map(|seed| Pattern::pair(seed)[0]);
        assert!((0..1000).all(|index| one.word(index) != two.word(index)));
    }

    #[test]
    fn blocks_are_spread_evenly_until_the_deadline() {
        let previous = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
        let deadline = previous + Duration::from_secs(300);
        assert_eq!(due(previous, deadline, 3), previous + Duration::from_secs(75));
        assert_eq!(due(previous, deadline, 1), previous + Duration::from_secs(150));
        assert_eq!(due(deadline, previous, 5), deadline, "a late block is due at once");
    }

    #[test]
    fn progress_survives_a_restart() {
        let file = std::env::temp_dir().join(format!("dimmscrub-progress-{}", std::process::id()));
        let progress = Progress { started: UNIX_EPOCH + Duration::from_secs(1_800_000_000), next: 17, boot: "8f2c41d0-5e0b-4c7a-9d36-0b1e7a5f3c29".to_string() };
        // A temporary file that was left behind, open to everyone, doesn't become the saved file.
        let left_behind = file.with_extension("new");
        fs::write(&left_behind, "old").unwrap();
        fs::set_permissions(&left_behind, fs::Permissions::from_mode(0o644)).unwrap();
        progress.save(Some(&file));
        assert_eq!(Progress::load(Some(&file)), progress);
        assert_eq!(fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(!left_behind.exists());
        for damaged in ["17", "1 2", "1 2 b c", "1 x b", "18446744073709551615 17 b"] {
            fs::write(&file, damaged).unwrap();
            assert_eq!(Progress::load(Some(&file)).next, 0, "{damaged:?} starts a new pass");
        }
        fs::remove_file(&file).unwrap();
        assert_eq!(Progress::load(Some(&file)).next, 0);
    }

    #[test]
    fn claims_require_one_node_with_memory() {
        let root = std::env::temp_dir().join(format!("dimmscrub-node-{}", std::process::id()));
        // A failed run may have left it.
        let _ = fs::remove_dir_all(&root);
        assert!(require_one_memory_node(&root).is_ok(), "a kernel without CONFIG_NUMA");
        fs::create_dir_all(&root).unwrap();
        assert!(require_one_memory_node(&root).is_err(), "a directory without has_memory");
        for (list, one) in [("0", true), ("12", true), ("0-1", false), ("0,2", false)] {
            fs::write(root.join("has_memory"), format!("{list}\n")).unwrap();
            assert_eq!(require_one_memory_node(&root).is_ok(), one, "{list}");
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn dram_traffic_counts_every_group_once() {
        let root = std::env::temp_dir().join(format!("dimmscrub-resctrl-{}", std::process::id()));
        // A failed run may have left it.
        let _ = fs::remove_dir_all(&root);
        // Makes the counter of L3 cache `domain` in the group at `group` (under `root`) read `value`.
        let count = |group: &str, domain: &str, value: &str| {
            let directory = root.join(group).join("mon_data").join(domain);
            fs::create_dir_all(&directory).unwrap();
            fs::write(directory.join("mbm_total_bytes"), format!("{value}\n")).unwrap();
        };
        assert_eq!(dram_traffic(&root), None, "nothing is mounted");
        fs::create_dir_all(root.join("info/L3_MON")).unwrap();
        fs::create_dir_all(root.join("control/mon_groups")).unwrap();
        // A monitoring group may be called mon_data, which doesn't make mon_groups a control group.
        for (group, l3_0, l3_1) in [("", "100", "20"), ("mon_groups/mon_data", "5", "1"), ("control", "1000", "300")] {
            count(group, "mon_L3_00", l3_0);
            count(group, "mon_L3_01", l3_1);
        }
        fs::create_dir_all(root.join("mon_data/mon_MB_00")).unwrap();
        let groups = ["", "mon_groups/mon_data", "control"].map(|group| root.join(group)).into();
        assert_eq!(dram_traffic(&root), Some(Traffic { bytes: 1420, groups }), "a control group's count covers its monitoring groups");
        let traffic = dram_traffic(&root);
        // An empty group, such as a new one, may read "Unavailable" in every L3 cache.
        count("control/mon_groups/new", "mon_L3_00", "Unavailable");
        count("control/mon_groups/new", "mon_L3_01", "Unavailable");
        fs::write(root.join("control/mon_groups/new/tasks"), "").unwrap();
        fs::write(root.join("control/mon_groups/new/cpus_list"), "\n").unwrap();
        assert_eq!(dram_traffic(&root), traffic, "an empty group is left out");
        fs::write(root.join("control/mon_groups/new/tasks"), "1234\n").unwrap();
        assert_eq!(dram_traffic(&root), None, "a control group's count may leave out a monitoring group");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn filling_and_comparing_keep_to_the_pace() {
        let mut window = Window::new(1 << 20).unwrap();
        let pattern = Pattern::pair(12345)[0];
        let started = Instant::now();
        window.fill(pattern);
        assert_eq!(window.compare(pattern, 1, &mut BadPages::default()).1, 0);
        assert!(started.elapsed().as_secs_f64() >= 2.0 * window.bytes() as f64 / PACE);
    }

    #[test]
    fn coverage_counts_each_frame_once() {
        let coverage: Coverage = [5, 5, 64, 1 << 24].into_iter().collect();
        assert_eq!(coverage.frames(), 3);
        assert!(coverage.has(64) && !coverage.has(65) && !coverage.has(1 << 30));
    }

    #[test]
    fn coverage_counts_the_marked_frames_of_a_range() {
        let coverage: Coverage = [0, 5, 63, 64, 127, 128, 200].into_iter().collect();
        for (frames, count) in [(0..0, 0), (0..1, 1), (1..5, 0), (0..64, 3), (5..65, 3), (63..129, 4), (64..128, 2), (129..1 << 40, 1), (0..u64::MAX, 7)] {
            assert_eq!(coverage.count(frames.clone()), count, "{frames:?}");
        }
        let published = Coverage::from_bytes(&coverage.to_bytes());
        assert_eq!(published.bits, coverage.bits);
        assert_eq!(coverage.to_bytes()[..2], [0b0010_0001, 0]);
    }

    #[test]
    fn status_survives_publishing() {
        let time = |seconds: f64| UNIX_EPOCH + Duration::from_secs_f64(seconds);
        let mut status = Status::new();
        for at in [&mut status.started, &mut status.deadline, &mut status.counted_since, &mut status.since] {
            *at = time(1_800_000_000.25);
        }
        assert_eq!(Status::parse(&status.to_text()), Some(status.clone()));
        status.step = Step::Holding;
        status.until = Some(time(1_800_000_030.5));
        status.load = Some(Load { idle: true, text: "DRAM traffic 812 MB/s (idle below 2000)".to_string() });
        status.flip_addresses = vec![0x1234_5678, 0xf_0000_0008];
        assert_eq!(Status::parse(&status.to_text()), Some(status.clone()));
        for damaged in ["", "pid 1\n", &status.to_text().replace("Holding", "Dozing"), &status.to_text().replace("0x1234", "1234")] {
            assert_eq!(Status::parse(damaged), None, "{damaged:?}");
        }
    }
}
