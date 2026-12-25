//! dimmscrub: test physical RAM in the background and report bits that unexpectedly flipped.
//!
//! RAM is visited one window at a time: a stretch of physical addresses, aligned to its size,
//! that has a part of an online memory block (/sys/devices/system/memory/memoryN). The size is
//! picked at start (`window_bytes`). The kernel's ramclaim driver lets us claim the window's
//! frames a pageblock (2 MiB) at a time: it moves everyone else's pages out of the pageblock and
//! hands us its frames. If something in the pageblock can't be moved, it hands us the runs of
//! frames around that, which we claim one by one. The frames that we got are filled with a
//! pattern, evicted from the CPU caches, left alone, and compared.

#[cfg(not(target_arch = "x86_64"))]
compile_error!("dimmscrub is for x86-64 only, as the kernel's ramclaim driver is");

mod sixel;
mod watch;

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::hash::{BuildHasher, RandomState};
use std::io::{self, Write};
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Bytes per page, which on x86-64 is always 4 KiB.
const PAGE: usize = 4096;
const WORD: usize = 8;
const CACHE_LINE: usize = 64;
/// The most bytes per second that filling or comparing a window may go through, so that other
/// programs keep nearly all of the memory bandwidth; `Speed::Speedrun` goes faster.
const PACE: f64 = 512.0 * 1024.0 * 1024.0;
/// Bytes of a window filled or compared between pauses that keep to PACE.
const CHUNK: usize = 256 * 1024;
/// How long the machine is watched at a time while a window waits for it to be idle.
const IDLE_SAMPLE: Duration = Duration::from_secs(60);
/// How long the wait before the next look for memory to spare is, for a window that is due or was
/// given up.
const MEMORY_SAMPLE: Duration = Duration::from_secs(10);
/// However few CPUs the machine has, it counts as idle by CPU use while under this many are busy.
const MIN_IDLE_CPUS: f64 = 0.5;
/// Clock ticks per second in /proc/stat, which on x86-64 is always 100.
const USER_HZ: f64 = 100.0;
const MEMORY_SYSFS: &str = "/sys/devices/system/memory";
const RESCTRL: &str = "/sys/fs/resctrl";
/// The kernel's ramclaim driver, through which we claim frames by their number. It isn't in
/// mainline Linux: see Documentation/misc-devices/ramclaim.rst in github.com/ludios/linux.
const RAMCLAIM: &str = "/dev/ramclaim";
/// Its ioctls, as <linux/ramclaim.h> defines them: _IOR(0xC1, 0, __u64), _IOW(0xC1, 1, struct
/// ramclaim_range), _IOW(0xC1, 2, __u64) and _IOW(0xC1, 3, struct ramclaim_unmovable).
const RAMCLAIM_IOC_PAGEBLOCK_PAGES: u32 = 0x8008_C100;
const RAMCLAIM_IOC_CLAIM:           u32 = 0x4010_C101;
const RAMCLAIM_IOC_RETIRE:          u32 = 0x4008_C102;
const RAMCLAIM_IOC_UNMOVABLE:       u32 = 0x4018_C103;
/// The kernel's flags of each frame: a u64, which for frame n is at byte 8 * n.
const FRAME_FLAGS: &str = "/proc/kpageflags";
/// Two of them, from <linux/kernel-page-flags.h>. KPF_BUDDY: the frame is free, and in the lists
/// that the kernel hands out memory from.
const FREE: u64 = 1 << 10;
/// KPF_COMPOUND_TAIL: the frame holds a page of a large folio (such as a transparent huge page),
/// but not its first page. The kernel refuses every claim that starts at such a frame.
const TAIL: u64 = 1 << 16;
/// The kernel empties a run from its first frame on, this many pages at a time
/// (COMPACT_CLUSTER_MAX), and gives up at the first batch with a page that it fails to move.
/// Pages that it sees to be pinned before it tries don't count: it passes over them.
const BATCH: usize = 32;
/// The fewest frames of a run that gets a claim of its own, in a pageblock that the kernel
/// doesn't give whole. A claim costs the kernel the same work on every CPU whatever the run's
/// length (see `Window::claim_pageblock`), and each claimed run is a mapping of its own. On a
/// machine of 124 GiB after 1.5 days of use, the runs of 8 frames or more held 96% of all frames
/// in runs, and were 61% of the runs.
const SHORTEST_RUN: usize = 8;
/// How many stretches of claimed frames a window may have before only whole pageblocks are
/// claimed in the rest of it. Each stretch is a mapping, and cuts the window's reserved address
/// space into one piece more; the kernel allows a process 65530 mappings unless
/// `vm.max_map_count` says otherwise. A window of 512 MiB can't have this many (a pageblock of
/// 512 frames has at most 57 runs of SHORTEST_RUN frames, and the window 256 pageblocks), but
/// `--max-window` allows larger windows.
const MOST_STRETCHES: usize = 16000;
/// Locked for as long as dimmscrub runs, so that only one dimmscrub runs at a time.
const LOCK_FILE: &str = "/run/dimmscrub.lock";
/// Where the scanner tells viewers what it is doing: a `Status`.
const STATUS_FILE: &str = "/run/dimmscrub.status";
/// The frames tested so far in the pass, as `Coverage::to_bytes` gives them.
const TESTED_FILE: &str = "/run/dimmscrub.tested";
/// The claimed frames of the window that the last scan began on, in the same form.
const WINDOW_FILE: &str = "/run/dimmscrub.window";
/// How many passes the state directory keeps a `Record` of, the current one among them.
const PASSES_KEPT: u32 = 32;
/// A viewer makes this file to ask a scanner that rests between passes for its next pass at once.
const RESCAN_FILE: &str = "/run/dimmscrub.rescan";
/// A viewer writes the name of a `Speed` here, to set it for the current pass, or for the next one
/// while the scanner rests, and the scanner does for a boot's first pass; without the file, the
/// speed is Normal.
const SPEED_FILE: &str = "/run/dimmscrub.speed";
const MAX_FLIPS_LOGGED: usize = 32;
/// The most flips whose addresses `Status` keeps.
const MAX_FLIPS_PUBLISHED: usize = 256;
/// More frames than this with a wrong value in one window point at unstable memory settings
/// (timings, voltage, temperature) rather than at bad cells, so dimmscrub doesn't retire any more of them.
const MAX_RETIRED: usize = 16;

const DEBUG: u8 = 7;
const INFO: u8 = 6;
const WARNING: u8 = 4;
const CRITICAL: u8 = 2;

/// Set by SIGTERM, SIGINT and SIGHUP: finish the current step, give the window back, exit.
static STOP: AtomicBool = AtomicBool::new(false);
/// Set when the kernel's ramclaim driver has turned out to be from before
/// RAMCLAIM_IOC_UNMOVABLE: it isn't asked again which frames of a pageblock can't be moved.
static OLD_DRIVER: AtomicBool = AtomicBool::new(false);
/// Whether the log has an error of RAMCLAIM_IOC_UNMOVABLE that `note_unanswered` doesn't know.
static UNANSWERED_LOGGED: AtomicBool = AtomicBool::new(false);
/// Whether the log has an error of reading FRAME_FLAGS.
static FLAGS_ERROR_LOGGED: AtomicBool = AtomicBool::new(false);
/// The status that we published last, kept open so that it stays locked (see `Status::publish`).
static PUBLISHED_STATUS: Mutex<Option<fs::File>> = Mutex::new(None);
/// The speed that the scanner goes at (see `Speed::look`), as its place in `Speed::ALL`.
static SPEED: AtomicU8 = AtomicU8::new(0);

/// Run-time settings, from the command line.
struct Config {
    /// How long each pattern sits in RAM before it is compared.
    hold: Duration,
    /// Exit after this many passes over all windows; 0 means never.
    passes: u32,
    /// Start a pass at most this often, except that a boot, or a viewer's request, ends the wait
    /// for the next one, and that the pass after a boot's first one follows it at once.
    every: Duration,
    /// Finish each pass this long after its start, scanning while the machine is busy if need be.
    within: Duration,
    /// The machine is idle while DRAM traffic stays below this many bytes per second.
    idle_traffic: f64,
    /// Where DRAM traffic can't be counted: the machine is idle while less than this percentage
    /// of its CPUs are busy, or less than MIN_IDLE_CPUS (`idle_cpus`).
    idle_cpu: f64,
    /// Don't start a window while the 10 s memory pressure average (PSI "some", in percent) is
    /// above this.
    max_pressure: f64,
    /// The most bytes that a window may have; None for the lesser of 512 MiB and 1% of RAM.
    max_window: Option<u64>,
    /// Flip one bit in the first window that is tested, to exercise everything that happens after
    /// a real flip.
    inject: bool,
}

/// Print one line to stderr with a syslog priority prefix, which journald maps to a log level.
/// A failed write (e.g. EIO once the terminal has hung up) is ignored, so that it can't
/// interrupt a scan, as eprintln!'s panic would.
fn log(priority: u8, message: &str) {
    let _ = writeln!(io::stderr(), "<{priority}>dimmscrub: {message}");
}

extern "C" fn on_signal(_signal: libc::c_int) {
    STOP.store(true, Ordering::Relaxed);
}

/// Handle the termination signals by setting STOP.
/// A termination signal that our parent made us ignore (as nohup does with SIGHUP) stays ignored.
fn install_signal_handlers() {
    for signal in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
        let mut old: libc::sigaction = unsafe { std::mem::zeroed() };
        let status = unsafe { libc::sigaction(signal, std::ptr::null(), &mut old) };
        assert_eq!(status, 0, "sigaction({signal}) failed");
        if old.sa_sigaction == libc::SIG_IGN {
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
/// Only the file's owner may read or write it, whatever our umask. If `lock`, the new file gets
/// an exclusive lock (flock) that lasts until it is closed.
/// Returns the new `file`, open.
fn replace(file: &Path, bytes: &[u8], lock: bool) -> io::Result<fs::File> {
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
    if lock {
        // Before it gets the name, so that whoever opens `file` finds it locked until we close it.
        staged.try_lock()?;
    }
    fs::rename(&temporary, file)?;
    Ok(staged)
}

/// Give `file` the contents `text` all at once, so that a reader doesn't find half of them. Unlike
/// with `replace`, other processes may do the same at the same moment. Errors name the file.
fn replace_shared(file: &str, text: &str) -> io::Result<()> {
    // Named after this process, for the others' sake.
    let temporary = format!("{file}.{}", std::process::id());
    let mut result = fs::write(&temporary, text);
    if result.is_ok() {
        result = fs::rename(&temporary, file);
    }
    if let Err(error) = result {
        let _ = fs::remove_file(&temporary);
        return Err(io::Error::new(error.kind(), format!("{file}: {error}")));
    }
    Ok(())
}

/// Give `file`, which viewers read, the contents `bytes`. Only root may read it (see `replace`),
/// because the kernel keeps physical frame numbers, which some of these files tell, from other
/// users. A failure leaves viewers with old news and nothing worse, so it is only logged.
fn publish(file: &str, bytes: &[u8]) {
    if let Err(error) = replace(Path::new(file), bytes, false) {
        log(DEBUG, &format!("{file}: not written: {error}"));
    }
}

/// Which of its waits a scan skips. A viewer sets the speed through SPEED_FILE, as the scanner
/// does for a boot's first pass, and the scanner goes back to Normal when the pass ends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Speed {
    /// None of them.
    Normal,
    /// The wait for the machine to be idle, which a window otherwise keeps up until it is due.
    Fast,
    /// The holds as well: each pattern is compared as soon as it is written.
    VeryFast,
    /// The sleeps that keep work on memory to PACE as well.
    Speedrun,
}

impl Speed {
    const ALL: [Speed; 4] = [Speed::Normal, Speed::Fast, Speed::VeryFast, Speed::Speedrun];

    /// What SPEED_FILE, viewers and the log call this speed.
    fn name(self) -> String {
        format!("{self:?}").to_lowercase()
    }

    /// What a scan skips at this speed, as viewers and the log say it; empty for Normal.
    fn skips(self) -> &'static str {
        match self {
            Speed::Normal   => "",
            Speed::Fast     => "no wait for idle",
            Speed::VeryFast => "no wait for idle or holds",
            Speed::Speedrun => "no wait for idle, holds, or pacing",
        }
    }

    /// The speed called `name`; None if `name` isn't a speed's name.
    fn named(name: &str) -> Option<Speed> {
        Speed::ALL.into_iter().find(|speed| speed.name() == name)
    }

    /// The speed that SPEED_FILE names; Normal if the file isn't there, or doesn't name a speed.
    fn read() -> Speed {
        Speed::named(fs::read_to_string(SPEED_FILE).unwrap_or_default().trim()).unwrap_or(Speed::Normal)
    }

    /// Name this speed in SPEED_FILE, for the scanner to go at (see `look`).
    fn write(self) -> io::Result<()> {
        replace_shared(SPEED_FILE, &self.name())
    }

    /// The next higher speed if `faster`, and else the next lower one; this speed, if it is the
    /// last one that way.
    fn stepped(self, faster: bool) -> Speed {
        let place = if faster { self as usize + 1 } else { (self as usize).saturating_sub(1) };
        Speed::ALL[place.min(Speed::ALL.len() - 1)]
    }

    /// The speed that the scanner goes at: what `look` last found.
    fn current() -> Speed {
        Speed::ALL[usize::from(SPEED.load(Ordering::Relaxed))]
    }

    /// Go at the speed that SPEED_FILE names now (see `read`), and log a change. Returns that
    /// speed.
    fn look() -> Speed {
        let speed = Speed::read();
        if speed != Speed::current() {
            SPEED.store(speed as u8, Ordering::Relaxed);
            let mut message = format!("speed is now {}", speed.name());
            if speed != Speed::Normal {
                message += &format!(" ({}), until the pass ends", speed.skips());
            }
            log(INFO, &message);
        }
        speed
    }

    /// Go back to Normal, by deleting SPEED_FILE: the speed that it names was for a pass that has
    /// ended, or that this scanner doesn't continue. A raised speed that is deleted before this
    /// scanner took it up is logged here, because `look` doesn't see it.
    fn reset() {
        let named = Speed::read();
        match fs::remove_file(SPEED_FILE) {
            Err(error) if error.kind() != io::ErrorKind::NotFound => log(WARNING, &format!("{SPEED_FILE}: not deleted, so the speed that it names stays: {error}")),
            Ok(()) if named != Speed::Normal && named != Speed::current() => {
                log(INFO, &format!("{SPEED_FILE}: deleted the speed {}, which this scanner hadn't taken up", named.name()));
            }
            _ => {}
        }
        Speed::look();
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

/// Clock ticks (USER_HZ) since boot during which a CPU was neither idle nor waiting for IO, summed
/// over all CPUs, including those that have gone offline.
fn busy_ticks() -> u64 {
    let text = fs::read_to_string("/proc/stat").expect("cannot read /proc/stat");
    let line = text.lines().next().and_then(|line| line.strip_prefix("cpu ")).expect("bad /proc/stat");
    let ticks: Vec<u64> = line.split_whitespace().take(8).map(|ticks| ticks.parse().expect("bad /proc/stat")).collect();
    let [user, nice, system, _idle, _iowait, irq, softirq, steal] = ticks[..] else {
        panic!("bad /proc/stat");
    };
    user + nice + system + irq + softirq + steal
}

fn online_cpus() -> u64 {
    let count = unsafe { libc::sysconf(libc::_SC_NPROCESSORS_ONLN) };
    assert!(count > 0, "sysconf(_SC_NPROCESSORS_ONLN) failed");
    count as u64
}

/// How many busy CPUs a machine with `online` CPUs must stay under to count as idle by CPU use:
/// `percent` (`--idle-cpu`) of them, but at least MIN_IDLE_CPUS.
fn idle_cpus(percent: f64, online: u64) -> f64 {
    (percent / 100.0 * online as f64).max(MIN_IDLE_CPUS)
}

/// How busy the machine was for some time.
#[derive(Clone, Debug, PartialEq)]
struct Load {
    /// Whether that counts as idle.
    idle: bool,
    /// What viewers show for it: "idle", "busy" or "unknown", then what was measured and the limit
    /// that it was held against, such as "idle  0.83 < 3.20 CPUs busy".
    text: String,
}

impl Load {
    /// The load `measured`, which counts as idle below `limit`; `text` shows both with `decimals`
    /// decimals, after `what` (empty, or a name and a space) and before `unit`.
    fn measured(measured: f64, limit: f64, decimals: usize, what: &str, unit: &str) -> Load {
        let idle = measured < limit;
        let verdict = if idle { "idle" } else { "busy" };
        let sign    = if idle { "<" } else { "≥" };
        Load { idle, text: format!("{verdict}  {what}{measured:.decimals$} {sign} {limit:.decimals$} {unit}") }
    }
}

/// How busy the machine has been since boot, to be compared with a later reading.
struct Activity {
    at: Instant,
    /// From `dram_traffic`.
    traffic: Option<Traffic>,
    /// From `busy_ticks`.
    busy_ticks: u64,
}

impl Activity {
    fn now() -> Activity {
        Activity { at: Instant::now(), traffic: dram_traffic(Path::new(RESCTRL)), busy_ticks: busy_ticks() }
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
            return Load { idle: false, text: "unknown  watched under 1 s".to_string() };
        }
        let traffic = match (&self.traffic, &now.traffic) {
            // A group made meanwhile started at 0.
            (Some(before), Some(after)) if before.groups.is_subset(&after.groups) => after.bytes.checked_sub(before.bytes),
            _ => None,
        };
        if let Some(bytes) = traffic {
            return Load::measured(bytes as f64 / seconds / 1e6, config.idle_traffic / 1e6, 0, "DRAM ", "MB/s");
        }
        let busy = now.busy_ticks.saturating_sub(self.busy_ticks) as f64 / USER_HZ / seconds;
        Load::measured(busy, idle_cpus(config.idle_cpu, online_cpus()), 2, "", "CPUs busy")
    }
}

/// When the next window is due even if the machine is busy: the windows still to scan, `left` of
/// them counting the next one, are spread evenly over the time from `previous`, when the last one
/// ended, until `deadline`, so that the last one starts a share of that time before `deadline`.
fn due(previous: SystemTime, deadline: SystemTime, left: usize) -> SystemTime {
    assert!(left > 0, "a window must be left to be due");
    previous + deadline.duration_since(previous).unwrap_or_default() / (left as u32 + 1)
}

/// How far the walk over all windows has got.
#[derive(Debug, PartialEq)]
struct Progress {
    /// When the pass started, or will start once the rest after the previous pass is over.
    started: SystemTime,
    /// The physical address below which the pass has scanned every window. An address rather
    /// than a window's number, so that it keeps its meaning when the window size changes.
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
            log(WARNING, &format!("{}: {text:?} isn't a start time, an address and a boot; starting a new pass", file.display()));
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
        if let Err(error) = replace(file, format!("{started} {} {}\n", self.next, self.boot).as_bytes(), false) {
            log(WARNING, &format!("{}: progress not saved: {error}", file.display()));
        }
    }
}

/// What the scanner is doing.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Step {
    /// Between passes, until `Status::until` if that is set.
    Resting,
    /// The window at `Status::next` waits until the machine is idle, or until `Status::until`,
    /// or until the speed is above Normal.
    AwaitingIdle,
    /// That window waits until the machine has memory to spare.
    AwaitingMemory,
    /// Claiming what can be claimed of that window.
    Preparing,
    /// Writing pattern `Status::pattern` to the window.
    Writing,
    /// Leaving that pattern in RAM.
    Holding,
    /// Comparing the window with that pattern.
    Comparing,
    /// Giving the window's frames back.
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
    /// The pass in progress, or the last one while resting, as `Status::records` numbers them
    /// (without them, counted from 1 since the scanner started); 0 before the first pass.
    pass: u32,
    /// When that pass started (before the scanner did, if a restart continued the pass).
    started: SystemTime,
    /// When that pass should be over: --within after it started, or after the restart that found
    /// it overdue; None with --within 0, with which every window is due at once.
    deadline: Option<SystemTime>,
    /// When this process began that pass or continued it.
    counted_since: SystemTime,
    /// The frames that this process has tested in that pass since then, each as often as it
    /// tested it.
    counted_frames: u64,
    /// Bytes per window.
    window_bytes: u64,
    /// The physical address from which the process that is at the pass (or ended it) visits
    /// windows: above 0 if a restart continued the pass.
    first: u64,
    /// The physical address of the window that the pass is at; it has visited every window below.
    next: u64,
    /// How many windows this process visits in that pass.
    windows: usize,
    /// How many of them it has visited so far.
    visited: usize,
    step: Step,
    /// When the step began; for several of the same step in a row, when the first one did.
    since: SystemTime,
    /// When the step is expected to end, or will end at the latest, if that is known.
    until: Option<SystemTime>,
    /// Which of a scan's two patterns is in the window: 1 or 2.
    pattern: usize,
    /// How busy the machine was when last watched.
    load: Option<Load>,
    /// The highest speed that the scanner has gone at in that pass.
    fastest: Speed,
    /// Words that read back wrong in that pass.
    flips: usize,
    /// The physical addresses of those of them that the scanner logged (MAX_FLIPS_LOGGED of
    /// each window at most): the latest MAX_FLIPS_PUBLISHED.
    flip_addresses: Vec<u64>,
    /// The directory of the passes' records (see `Record`), if the scanner keeps any.
    records: Option<PathBuf>,
}

impl Status {
    /// The status of a scanner that has just started.
    fn new() -> Status {
        let now = SystemTime::now();
        Status {
            pass: 0,
            started: now,
            deadline: None,
            counted_since: now,
            counted_frames: 0,
            window_bytes: 0,
            first: 0,
            next: 0,
            windows: 0,
            visited: 0,
            step: Step::Resting,
            since: now,
            until: None,
            pattern: 1,
            load: None,
            fastest: Speed::Normal,
            flips: 0,
            flip_addresses: Vec::new(),
            records: None,
        }
    }

    /// The contents of STATUS_FILE: a line for each field, as its name, a space, and its value.
    /// Times are in seconds since 1970. A field that is None, or empty, doesn't get a line, and
    /// neither does `fastest` while it is Normal.
    fn to_text(&self) -> String {
        let seconds = |time: SystemTime| format!("{:.3}", time.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs_f64());
        let mut fields = vec![
            ("pass",           self.pass.to_string()),
            ("started",        seconds(self.started)),
            ("counted_since",  seconds(self.counted_since)),
            ("counted_frames", self.counted_frames.to_string()),
            ("window_bytes",   self.window_bytes.to_string()),
            ("first",          self.first.to_string()),
            ("next",           self.next.to_string()),
            ("windows",        self.windows.to_string()),
            ("visited",        self.visited.to_string()),
            ("step",           format!("{:?}", self.step)),
            ("since",          seconds(self.since)),
            ("pattern",        self.pattern.to_string()),
            ("flips",          self.flips.to_string()),
        ];
        if let Some(deadline) = self.deadline {
            fields.push(("deadline", seconds(deadline)));
        }
        if let Some(until) = self.until {
            fields.push(("until", seconds(until)));
        }
        if let Some(load) = &self.load {
            fields.push(("idle", load.idle.to_string()));
            fields.push(("load", load.text.clone()));
        }
        if self.fastest > Speed::Normal {
            fields.push(("fastest", self.fastest.name()));
        }
        if !self.flip_addresses.is_empty() {
            let addresses: Vec<String> = self.flip_addresses.iter().map(|address| format!("0x{address:x}")).collect();
            fields.push(("flip_addresses", addresses.join(" ")));
        }
        if let Some(records) = &self.records {
            fields.push(("records", records.display().to_string()));
        }
        fields.iter().map(|(name, value)| format!("{name} {value}\n")).collect()
    }

    /// The status that `to_text` gave as `text`; None if `text` is anything else.
    fn parse(text: &str) -> Option<Status> {
        let fields: BTreeMap<&str, &str> = text.lines().filter_map(|line| line.split_once(' ')).collect();
        let time = |name: &str| UNIX_EPOCH.checked_add(Duration::try_from_secs_f64(field(&fields, name)?).ok()?);
        // Some(None) for a time that is left out; None for one that is there but isn't a time.
        let optional_time = |name: &str| if fields.contains_key(name) { time(name).map(Some) } else { Some(None) };
        let step: String = field(&fields, "step")?;
        let mut load = None;
        if let Some(text) = fields.get("load") {
            load = Some(Load { idle: field(&fields, "idle")?, text: text.to_string() });
        }
        let mut fastest = Speed::Normal;
        if let Some(name) = fields.get("fastest") {
            fastest = Speed::named(name)?;
        }
        let mut flip_addresses = Vec::new();
        for address in fields.get("flip_addresses").unwrap_or(&"").split_whitespace() {
            flip_addresses.push(u64::from_str_radix(address.strip_prefix("0x")?, 16).ok()?);
        }
        Some(Status {
            pass:           field(&fields, "pass")?,
            started:        time("started")?,
            deadline:       optional_time("deadline")?,
            counted_since:  time("counted_since")?,
            counted_frames: field(&fields, "counted_frames")?,
            window_bytes:   field(&fields, "window_bytes")?,
            first:          field(&fields, "first")?,
            next:           field(&fields, "next")?,
            windows:        field(&fields, "windows")?,
            visited:        field(&fields, "visited")?,
            step:           *Step::ALL.iter().find(|known| format!("{known:?}") == step)?,
            since:          time("since")?,
            until:          optional_time("until")?,
            pattern:        field(&fields, "pattern")?,
            load,
            fastest,
            flips:          field(&fields, "flips")?,
            flip_addresses,
            records:        fields.get("records").map(PathBuf::from),
        })
    }

    /// Write this to STATUS_FILE, as `publish` would, and keep the file open, and so locked, until
    /// a newer status has replaced it. The kernel lets go of the lock when we die, however we die,
    /// so a viewer that can lock the file that has the name STATUS_FILE knows that the scanner
    /// that wrote it is gone, even where the scanner couldn't publish `Step::Stopped`.
    fn publish(&self) {
        match replace(Path::new(STATUS_FILE), self.to_text().as_bytes(), true) {
            Ok(file) => *PUBLISHED_STATUS.lock().unwrap() = Some(file),
            Err(error) => log(DEBUG, &format!("{STATUS_FILE}: not written: {error}")),
        }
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
}

/// Bytes per memory block.
fn block_size() -> io::Result<u64> {
    let hex = read_trimmed(format!("{MEMORY_SYSFS}/block_size_bytes"))?;
    u64::from_str_radix(&hex, 16).map_err(|error| invalid(format!("block_size_bytes {hex:?}: {error}")))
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

/// The windows that have a part of a memory block in `online` (blocks of `block_bytes` each, in
/// address order), in address order, as their physical addresses. A window is `window_bytes` long
/// and begins at a multiple of that, so it can have parts of several blocks, or of a block and a
/// gap.
fn windows(online: &[Block], block_bytes: u64, window_bytes: u64) -> Vec<u64> {
    assert!(window_bytes > 0, "windows of 0 bytes");
    assert!(online.is_sorted_by_key(|block| block.index), "blocks out of order");
    let mut windows: Vec<u64> = Vec::new();
    for block in online {
        let start = block.index * block_bytes;
        let mut window = start / window_bytes * window_bytes;
        // An earlier block may have a part of this window too.
        if windows.last() == Some(&window) {
            window += window_bytes;
        }
        windows.extend((window..start + block_bytes).step_by(window_bytes as usize));
    }
    windows
}

/// Seconds that claiming, writing twice and comparing twice `ram` bytes take at PACE.
fn paced(ram: u64) -> f64 {
    5.0 * ram as f64 / PACE
}

/// About how many seconds a pass over `ram` bytes of RAM, in windows of `window_bytes` each, takes
/// on a machine that stays idle: two holds of `hold` for each window, plus `paced(ram)`, which
/// doesn't depend on the window size. A hold under a second is too short to tell whether the
/// machine is idle, so each window then also waits for a watch of IDLE_SAMPLE before its turn, or
/// until it is due, if that comes first. Where the watches would take the pass beyond `within`,
/// the windows are scanned as they come due instead, and the estimate is `within`, or the holds
/// and `paced(ram)` alone if those take longer. The real pass then ends near `within`: earlier
/// with few windows, later where the holds and `paced(ram)` are a large part of `within`.
/// It counts `ram / window_bytes` windows, a few fewer than a pass visits where windows have
/// parts of gaps. A larger window never makes the result larger.
fn idle_pass(ram: u64, hold: Duration, within: Duration, window_bytes: u64) -> f64 {
    let windows = ram as f64 / window_bytes as f64;
    let work = windows * 2.0 * hold.as_secs_f64() + paced(ram);
    if hold >= Duration::from_secs(1) {
        return work;
    }
    let watched = work + windows * IDLE_SAMPLE.as_secs_f64();
    watched.min(within.as_secs_f64()).max(work)
}

/// Bytes per window: the fewest whole pageblocks with which `idle_pass` takes at most half of
/// `every`, so that a machine that is idle only half the time still gets a pass every `every`.
/// But at most `max`, the most RAM that the machine is to give up for a window (rounded down to
/// whole pageblocks), and at least one pageblock.
/// `ram`: bytes of RAM. `hold`: how long each of a scan's patterns sits in a window. `every`: how
/// often a pass starts at most. `within`: how long after its start a pass is to end.
/// `pageblock`: bytes per pageblock.
fn window_bytes(ram: u64, hold: Duration, every: Duration, within: Duration, max: u64, pageblock: u64) -> u64 {
    assert!(pageblock > 0, "pageblocks of 0 bytes");
    // The answer is from `fewest` to `most` pageblocks. A larger window never makes `idle_pass`
    // larger, so the range can be halved until one count is left; that is the cap if even the cap
    // doesn't meet the target.
    let mut fewest = 1;
    let mut most = (max / pageblock).max(1);
    while fewest < most {
        let middle = fewest.midpoint(most);
        if idle_pass(ram, hold, within, middle * pageblock) <= every.as_secs_f64() / 2.0 {
            most = middle;
        } else {
            fewest = middle + 1;
        }
    }
    fewest * pageblock
}

/// What a scan writes into each 64-bit word of a window: a hash of the word's position, so that
/// two addresses decoding to the same cells mostly disagree, or the complement of that hash.
/// Memory controllers scramble data on its way to the DIMM, so a pattern written here doesn't
/// put a known layout of charge in the cells. But scrambling XORs, so a pattern and its
/// complement still put both values in every cell. Memory encryption (Intel TME, AMD SME)
/// doesn't preserve complements: there, a scan puts both values in a given cell only half the
/// time, and later passes, with new seeds, make up for it.
#[derive(Clone, Copy, Debug)]
struct Pattern {
    /// Changes every word's hash, so that cells and their neighbours get new data.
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

/// The pages of a window that have a word which still read wrong from RAM. More than MAX_RETIRED
/// of them point at unstable memory settings rather than at bad cells, so once there are more
/// than MAX_RETIRED, further pages aren't noted.
#[derive(Default)]
struct BadPages {
    /// Each page's position in the window; MAX_RETIRED + 1 of them at most.
    pages: BTreeSet<usize>,
    /// Those of them that `take_new` hasn't given yet.
    new: Vec<usize>,
}

impl BadPages {
    /// Whether there are more than MAX_RETIRED.
    fn too_many(&self) -> bool {
        self.pages.len() > MAX_RETIRED
    }

    /// Note the page at position `page` in the window, unless there are `too_many` already.
    fn note(&mut self, page: usize) {
        if !self.too_many() && self.pages.insert(page) {
            self.new.push(page);
        }
    }

    /// The pages noted since the last call, whose frames are to be retired now. None, instead, on
    /// the first call after there are `too_many`; as further pages aren't noted, later calls give
    /// an empty list.
    fn take_new(&mut self) -> Option<Vec<usize>> {
        let new = std::mem::take(&mut self.new);
        (new.is_empty() || !self.too_many()).then_some(new)
    }
}

/// Push `bytes` at `start` out of the CPU caches, so the next read comes from the DIMM. The
/// `bytes` at `start` must all be valid for reads.
unsafe fn evict_from_cache(start: *const u8, bytes: usize) {
    // Where `start` isn't at the start of a line, the loop below would flush the line of `start`,
    // which needn't be valid for reads when there are 0 bytes.
    if bytes == 0 {
        return;
    }
    // A non-temporal store isn't ordered before a later clflush of its line without a fence, and
    // a store that went to a cached line could otherwise stay in the cache.
    unsafe { std::arch::x86_64::_mm_mfence() };
    // Each line that has any of the bytes. A mapping is of whole pages, so all of the line of a
    // byte that is valid for reads is valid for reads too.
    for line in start.addr() / CACHE_LINE..(start.addr() + bytes).div_ceil(CACHE_LINE) {
        unsafe { std::arch::x86_64::_mm_clflush(start.with_addr(line * CACHE_LINE)) };
    }
    unsafe { std::arch::x86_64::_mm_mfence() };
}

/// Store `value` in `word` without first reading the word's cache line from DRAM, as a normal
/// store to a line that isn't cached would. `evict_from_cache` makes sure that the value has
/// reached the DIMM. `word` must be valid for writes and aligned to 8 bytes.
unsafe fn store(word: *mut u64, value: u64) {
    unsafe { std::arch::x86_64::_mm_stream_si64(word.cast(), value as i64) };
}

/// Keeps work on memory to PACE: after each piece of work, `wait` sleeps for as long as the piece
/// came early, except at `Speed::Speedrun`.
struct Pacer {
    /// When the work so far would have ended at PACE.
    due: Instant,
}

impl Pacer {
    fn new() -> Pacer {
        Pacer { due: Instant::now() }
    }

    /// Sleep until work on `bytes` more bytes may end; at `Speed::Speedrun`, don't sleep.
    fn wait(&mut self, bytes: usize) {
        if Speed::current() == Speed::Speedrun {
            return;
        }
        self.due += Duration::from_secs_f64(bytes as f64 / PACE);
        let now = Instant::now();
        if now < self.due {
            std::thread::sleep(self.due - now);
        } else {
            // A late piece, as after being preempted, doesn't let the next ones catch up at full
            // speed.
            self.due = now;
        }
    }
}

/// Open RAMCLAIM, for a window's claims. The error says what dimmscrub needs, if the kernel
/// lacks the driver.
fn open_ramclaim() -> io::Result<fs::File> {
    match fs::OpenOptions::new().read(true).write(true).open(RAMCLAIM) {
        Ok(claims) => Ok(claims),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            let message = format!("{RAMCLAIM} is missing: dimmscrub needs a kernel with the ramclaim driver (github.com/ludios/linux), built in or loaded with `modprobe ramclaim`");
            Err(io::Error::new(io::ErrorKind::NotFound, message))
        }
        Err(error) => Err(io::Error::new(error.kind(), format!("{RAMCLAIM}: {error}"))),
    }
}

/// Bytes per pageblock: the unit in which the kernel keeps movable and unmovable pages apart,
/// and so the unit in which we claim frames through `claims` (an open RAMCLAIM).
fn pageblock_bytes(claims: &fs::File) -> io::Result<usize> {
    let mut pages = 0u64;
    if unsafe { libc::ioctl(claims.as_raw_fd(), RAMCLAIM_IOC_PAGEBLOCK_PAGES as _, &mut pages) } != 0 {
        return Err(io::Error::other(format!("{RAMCLAIM} doesn't tell the size of a pageblock: {}", io::Error::last_os_error())));
    }
    if pages == 0 {
        return Err(invalid(format!("{RAMCLAIM} says that a pageblock has 0 pages")));
    }
    Ok(pages as usize * PAGE)
}

/// The argument of RAMCLAIM_IOC_CLAIM: `struct ramclaim_range`, a run of frames.
#[repr(C)]
struct RamclaimRange {
    /// The first frame's number.
    pfn: u64,
    nr_pages: u64,
}

/// The argument of RAMCLAIM_IOC_UNMOVABLE: `struct ramclaim_unmovable`.
#[repr(C)]
struct RamclaimUnmovable {
    /// The number of a pageblock's first frame.
    pfn: u64,
    /// The address of an array of u64 with a bit for each frame of the pageblock, which the
    /// kernel fills: bit `i % 64` of element `i / 64` is set if the kernel can't move what
    /// frame `pfn + i` holds.
    bitmap: u64,
    bitmap_bytes: u64,
}

/// The runs of neighbouring positions in `range` for which `wanted` holds, each as long as it can
/// be, in order.
fn runs(range: Range<usize>, wanted: impl Fn(usize) -> bool) -> Vec<Range<usize>> {
    let mut runs: Vec<Range<usize>> = Vec::new();
    for position in range {
        if !wanted(position) {
            continue;
        }
        match runs.last_mut() {
            Some(last) if last.end == position => last.end += 1,
            _ => runs.push(position..position + 1),
        }
    }
    runs
}

/// The parts of a run of frames that may be worth a claim after the kernel tried to empty the run
/// and failed: ranges of positions in the run, in order. They are the stretches of free frames,
/// which include what the kernel emptied, up to the first frame in use that it probably didn't
/// get to; and one part from that frame to the end of the run, whatever its frames hold, because
/// one claim can take free frames and movable pages together.
/// `flags`: the FRAME_FLAGS of the run's frames, read just after the kernel failed.
fn parts_after_failure(flags: &[u64]) -> Vec<Range<usize>> {
    // Probably a page that the kernel failed to move, or passed over. The page's batch began at
    // this frame or before it, so the frames from `stuck + BATCH` on are probably in later
    // batches. (Free frames and pages that it passed over don't count towards a batch.)
    let stuck = flags.iter().position(|flags| flags & FREE == 0).unwrap_or(flags.len());
    let mut parts = Vec::new();
    let mut start = 0;
    for stretch in flags.chunk_by(|one, next| one & FREE == next & FREE) {
        let end = start + stretch.len();
        if stretch[0] & FREE != 0 {
            parts.push(start..end);
        } else if let Some(untried) = (start.max(stuck + BATCH)..end).find(|&frame| flags[frame] & TAIL == 0) {
            parts.push(untried..flags.len());
            break;
        }
        start = end;
    }
    parts
}

/// Take note that the kernel didn't tell which frames of a pageblock can't be moved, with
/// `error`: the pageblock is then left out whole. A driver from before RAMCLAIM_IOC_UNMOVABLE
/// (ENOTTY) and an error that isn't known are each logged once; memory hotplug in progress
/// (EBUSY) passes, and isn't logged.
fn note_unanswered(error: &io::Error) {
    match error.raw_os_error() {
        Some(libc::EBUSY) => {}
        Some(libc::ENOTTY) => {
            if !OLD_DRIVER.swap(true, Ordering::Relaxed) {
                log(WARNING, &format!("{RAMCLAIM} doesn't tell which frames of a pageblock can't be moved ({error}), so a pageblock with one such frame is left out whole; a newer kernel of github.com/ludios/linux reaches more RAM"));
            }
        }
        _ => {
            if !UNANSWERED_LOGGED.swap(true, Ordering::Relaxed) {
                log(WARNING, &format!("{RAMCLAIM} didn't tell which frames of a pageblock can't be moved: {error}; such a pageblock is left out whole"));
            }
        }
    }
}

/// Why pageblocks of a window weren't claimed whole: how many for each reason.
#[derive(Debug, Default, PartialEq)]
struct Unclaimed {
    /// The kernel can't empty the pageblock now (EBUSY), nor a run of SHORTEST_RUN frames of it:
    /// something in it can't be moved, it has a huge page of a hugetlb pool, or memory is being
    /// offlined.
    busy: usize,
    /// The kernel gave some runs of the pageblock's frames, around frames that hold what it
    /// can't move.
    part: usize,
    /// The pageblock isn't all online memory of one zone (ENXIO).
    absent: usize,
    /// Memory was too short: this pageblock's claim failed for that (ENOMEM), or the pageblock
    /// came after one whose claim did.
    short: usize,
    /// The claim failed for a reason that this program doesn't know.
    other: usize,
}

impl std::fmt::Display for Unclaimed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(formatter, "pageblocks left out: {} that the kernel can't empty, {} not all online memory, {} for lack of memory", self.busy, self.absent, self.short)?;
        if self.other > 0 {
            write!(formatter, ", {} for reasons unknown", self.other)?;
        }
        if self.part > 0 {
            write!(formatter, "; {} more claimed only in part", self.part)?;
        }
        Ok(())
    }
}

/// The frames of a window that the kernel let us claim, addressed as 64-bit words by their
/// position in the window. They are mapped at their place in a stretch of address space as long
/// as the window; the rest of the stretch can't be accessed. The frames are ours alone, and stay
/// where they are, until this is dropped.
struct Window {
    /// The open RAMCLAIM that owns the frames: closing it gives them back. None for a test's
    /// window of anonymous memory.
    claims: Option<fs::File>,
    /// Where the window's first word is mapped, or would be.
    start: *mut u64,
    /// How many words the window has.
    words: usize,
    /// The number of the window's first frame.
    first_frame: u64,
    /// The mapped parts of the window, as ranges of word positions: in order, apart from one
    /// another, and each made of whole pages.
    mapped: Vec<Range<usize>>,
    unclaimed: Unclaimed,
}

impl Window {
    /// Claim the frames at page positions `pages` of the window, which must lie in one
    /// pageblock and come after every claimed page, and note them in `mapped`; `map_claimed`
    /// maps them later.
    /// Returns the error with which the kernel refused the claim, if it did.
    fn claim_run(&mut self, pages: Range<usize>) -> Option<io::Error> {
        let descriptor = self.claims.as_ref().expect("a claimed window has an open RAMCLAIM").as_raw_fd();
        let words = pages.start * PAGE / WORD..pages.end * PAGE / WORD;
        assert!(!pages.is_empty() && words.end <= self.words, "pages {pages:?} of a window of {} words", self.words);
        assert!(self.mapped.last().is_none_or(|last| last.end <= words.start), "pages {pages:?} after {:?}", self.mapped.last());
        let range = RamclaimRange { pfn: self.first_frame + pages.start as u64, nr_pages: pages.len() as u64 };
        if unsafe { libc::ioctl(descriptor, RAMCLAIM_IOC_CLAIM as _, &range) } != 0 {
            return Some(io::Error::last_os_error());
        }
        match self.mapped.last_mut() {
            Some(last) if last.end == words.start => last.end = words.end,
            _ => self.mapped.push(words),
        }
        None
    }

    /// The parts of the pageblock at page positions `pageblock` of the window whose frames don't
    /// hold anything that the kernel takes for unmovable now: ranges of page positions in the
    /// window, in order. A claim of such a part can still fail.
    /// Fails if the kernel doesn't answer, as a driver from before RAMCLAIM_IOC_UNMOVABLE doesn't.
    fn movable_parts(&self, pageblock: &Range<usize>) -> io::Result<Vec<Range<usize>>> {
        let descriptor = self.claims.as_ref().expect("a claimed window has an open RAMCLAIM").as_raw_fd();
        let mut unmovable = vec![0u64; pageblock.len().div_ceil(64)];
        let question = RamclaimUnmovable {
            pfn: self.first_frame + pageblock.start as u64,
            bitmap: unmovable.as_mut_ptr() as u64,
            bitmap_bytes: (unmovable.len() * 8) as u64,
        };
        if unsafe { libc::ioctl(descriptor, RAMCLAIM_IOC_UNMOVABLE as _, &question) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(runs(pageblock.clone(), |page| {
            let bit = page - pageblock.start;
            unmovable[bit / 64] >> (bit % 64) & 1 == 0
        }))
    }

    /// The FRAME_FLAGS of the frames at page positions `run` of the window.
    /// Fails if they can't be read, as on a kernel without CONFIG_PROC_PAGE_MONITOR.
    fn frame_flags(&self, run: &Range<usize>) -> io::Result<Vec<u64>> {
        let mut bytes = vec![0u8; run.len() * 8];
        fs::File::open(FRAME_FLAGS)?.read_exact_at(&mut bytes, (self.first_frame + run.start as u64) * 8)?;
        Ok(bytes.as_chunks().0.iter().map(|&flags| u64::from_ne_bytes(flags)).collect())
    }

    /// The parts of `run` that are worth a claim of their own, just after the kernel refused to
    /// give all of `run` (EBUSY): ranges of page positions in the window, in order, each of
    /// SHORTEST_RUN frames or more, and shorter than `run`. Empty if the window has MOST_STRETCHES
    /// stretches of claimed frames already.
    /// `pageblock`: the page positions of the pageblock that `run` lies in.
    fn parts_to_claim(&self, pageblock: &Range<usize>, run: &Range<usize>) -> Vec<Range<usize>> {
        if self.mapped.len() >= MOST_STRETCHES || OLD_DRIVER.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let mut parts = vec![run.clone()];
        // The kernel is asked only once for each pageblock. Pages that it has just failed to move
        // can show as unmovable too, but often just one of many does, and splitting runs there
        // would take hundreds of claims to get past a pageblock's worth of pinned pages.
        if run == pageblock {
            parts = self.movable_parts(pageblock).unwrap_or_else(|error| {
                note_unanswered(&error);
                Vec::new()
            });
        }
        // Nothing in the run looked unmovable, so the kernel went on to empty the run, and found
        // out only then that it can't move something, such as a pinned page.
        if parts == [run.clone()] {
            match self.frame_flags(run) {
                Ok(flags) => {
                    let found = parts_after_failure(&flags).into_iter();
                    parts = found.map(|part| run.start + part.start..run.start + part.end).collect();
                }
                Err(error) => {
                    parts.clear();
                    if !FLAGS_ERROR_LOGGED.swap(true, Ordering::Relaxed) {
                        log(WARNING, &format!("{FRAME_FLAGS}: {error}; without it, a page that the kernel fails to move can cost all the frames of its pageblock"));
                    }
                }
            }
        }
        parts.retain(|part| part.len() >= SHORTEST_RUN && part.len() < run.len());
        parts
    }

    /// Claim the pageblock at page positions `pageblock` of the window: all of it, or else, as
    /// often as the kernel refuses a run of its frames, the parts of the run that
    /// `parts_to_claim` gives. `pacer` keeps the claims to PACE.
    /// Returns how many frames were claimed, and, unless that is all of them, an error: that of
    /// the last claim that the kernel refused, which is EBUSY where it couldn't empty the
    /// pageblock or a run; after another error, the pageblock's other runs weren't tried.
    fn claim_pageblock(&mut self, pageblock: Range<usize>, pacer: &mut Pacer) -> (usize, Option<io::Error>) {
        let mut claimed = 0;
        let mut refusal = None;
        // What to claim next, from the last to the first: `claim_run` takes runs in order.
        let mut left = vec![pageblock.clone()];
        while let Some(run) = left.pop() {
            if let Some(error) = self.claim_run(run.clone()) {
                let busy = error.raw_os_error() == Some(libc::EBUSY);
                refusal = Some(error);
                if !busy {
                    break;
                }
                // Asked before any wait, because the frames that the kernel has just emptied don't
                // stay free for long.
                left.extend(self.parts_to_claim(&pageblock, &run).into_iter().rev());
            } else {
                claimed += run.len();
            }
            // A claim makes the kernel flush every CPU's batches of pages, and wait for all CPUs
            // once more if it gets as far as moving pages, however short its run is: it counts
            // as a CHUNK at least, which keeps the claims of runs under 2100 a second.
            pacer.wait((run.len() * PAGE).max(CHUNK));
            if STOP.load(Ordering::Relaxed) {
                break;
            }
        }
        (claimed, refusal)
    }

    /// Map the claimed frames, which `mapped` lists, at their place in the window's stretch of
    /// address space: each stretch of them with one mapping.
    /// Fails if the kernel refuses a mapping, as it does for a process that has
    /// `vm.max_map_count` of them.
    fn map_claimed(&self) -> io::Result<()> {
        let descriptor = self.claims.as_ref().expect("a claimed window has an open RAMCLAIM").as_raw_fd();
        for words in &self.mapped {
            // A mapping of RAMCLAIM at a frame's physical address is of that frame.
            let physical = self.address(words.start);
            let address = unsafe { self.start.add(words.start) };
            let protection = libc::PROT_READ | libc::PROT_WRITE;
            let mapped = unsafe { libc::mmap(address.cast(), words.len() * WORD, protection, libc::MAP_SHARED | libc::MAP_FIXED, descriptor, physical as libc::off_t) };
            if mapped == libc::MAP_FAILED {
                let error = io::Error::last_os_error();
                return Err(io::Error::new(error.kind(), format!("mapping {} bytes at physical 0x{physical:x}: {error}", words.len() * WORD)));
            }
        }
        Ok(())
    }

    /// Claim what can be claimed of the window of `bytes` bytes whose first frame is
    /// `first_frame`, a pageblock at a time (see `claim_pageblock`), and map it. A `Pacer` keeps
    /// the claims to PACE, because the kernel moves the old contents of the frames elsewhere,
    /// even of some that it then refuses.
    /// Returns None, and gives back what it has claimed, if we were asked to stop, or if the
    /// machine doesn't have memory to spare any more. A claim that fails for lack of memory while
    /// the machine has some to spare only ends the claiming early: the pageblocks that weren't
    /// tried, or of which nothing was claimed, then count as `Unclaimed::short`.
    /// Fails if RAMCLAIM can't be used, or if the kernel refuses the address space or a mapping.
    fn claim(first_frame: u64, bytes: usize) -> io::Result<Option<Window>> {
        let claims = open_ramclaim()?;
        let pageblock = pageblock_bytes(&claims)?;
        assert!(bytes > 0 && bytes.is_multiple_of(pageblock), "window of {bytes} bytes, pageblocks of {pageblock}");
        assert!((first_frame * PAGE as u64).is_multiple_of(pageblock as u64), "window at frame {first_frame}, pageblocks of {pageblock} bytes");
        // Address space only: nothing can be read or written here until a claim is mapped over it.
        let flags = libc::MAP_PRIVATE | libc::MAP_ANONYMOUS | libc::MAP_NORESERVE;
        let start = unsafe { libc::mmap(std::ptr::null_mut(), bytes, libc::PROT_NONE, flags, -1, 0) };
        if start == libc::MAP_FAILED {
            return Err(io::Error::last_os_error());
        }
        let mut window = Window { claims: Some(claims), start: start.cast(), words: bytes / WORD, first_frame, mapped: Vec::new(), unclaimed: Unclaimed::default() };
        let mut pacer = Pacer::new();
        let mut warned = false;
        for offset in (0..bytes).step_by(pageblock) {
            let pages = offset / PAGE..(offset + pageblock) / PAGE;
            let (claimed, refusal) = window.claim_pageblock(pages.clone(), &mut pacer);
            // A stop request ends the claiming of the pageblock early. Other programs may have
            // taken what the machine had to spare when the window's turn came.
            if STOP.load(Ordering::Relaxed) || !memory_to_spare(0) {
                return Ok(None);
            }
            let Some(refusal) = refusal else {
                continue;
            };
            // A pageblock counts once: as claimed in part, or else under the reason for nothing.
            let part = usize::from(claimed > 0);
            window.unclaimed.part += part;
            match refusal.raw_os_error() {
                Some(libc::EBUSY) => window.unclaimed.busy += 1 - part,
                Some(libc::ENXIO) => window.unclaimed.absent += 1 - part,
                Some(libc::ENOMEM) => {
                    if !memory_to_spare((bytes - offset) as u64) {
                        return Ok(None);
                    }
                    // Memory is back, or it is short only where the kernel looked for it, such as
                    // in a NUMA node or our cgroup, and may stay so: a window that is given up
                    // for that could keep the pass from ever ending. Each further claim would
                    // make the kernel look for memory again.
                    window.unclaimed.short += (bytes - offset) / pageblock - part;
                    break;
                }
                _ => {
                    if !warned {
                        log(WARNING, &format!("claiming in the pageblock at physical 0x{:x}: {refusal}; what wasn't claimed of it yet is left out, as it is in the window's other pageblocks that fail in unknown ways", window.address(pages.start * PAGE / WORD)));
                        warned = true;
                    }
                    window.unclaimed.other += 1 - part;
                }
            }
        }
        window.map_claimed()?;
        Ok(Some(window))
    }

    /// A window of `bytes` (a multiple of the page size) of anonymous memory, all of it mapped,
    /// whose first frame is `first_frame`.
    #[cfg(test)]
    fn anonymous(first_frame: u64, bytes: usize) -> Window {
        assert!(bytes > 0 && bytes.is_multiple_of(PAGE), "window of {bytes} bytes");
        let protection = libc::PROT_READ | libc::PROT_WRITE;
        let start = unsafe { libc::mmap(std::ptr::null_mut(), bytes, protection, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, -1, 0) };
        assert_ne!(start, libc::MAP_FAILED, "mmap failed");
        let all = 0..bytes / WORD;
        Window { claims: None, start: start.cast(), words: bytes / WORD, first_frame, mapped: vec![all], unclaimed: Unclaimed::default() }
    }

    /// How many bytes of the window are mapped.
    fn bytes(&self) -> usize {
        self.mapped.iter().map(|words| words.len() * WORD).sum()
    }

    /// The numbers of the mapped frames, in order.
    fn frames(&self) -> impl Iterator<Item = u64> + '_ {
        let pages = self.mapped.iter().flat_map(|words| words.start * WORD / PAGE..words.end * WORD / PAGE);
        pages.map(|page| self.first_frame + page as u64)
    }

    /// The physical address of the word at position `word`.
    fn address(&self, word: usize) -> u64 {
        self.first_frame * PAGE as u64 + (word * WORD) as u64
    }

    /// The position of the mapped word that has as many mapped words before it as after it (or
    /// one more); None if nothing is mapped.
    fn middle_word(&self) -> Option<usize> {
        let mut before = self.bytes() / WORD / 2;
        for words in &self.mapped {
            if before < words.len() {
                return Some(words.start + before);
            }
            before -= words.len();
        }
        None
    }

    /// Run `work` on each CHUNK bytes' worth of the mapped words' positions in turn, kept to PACE
    /// by a `Pacer`.
    fn paced(&self, mut work: impl FnMut(Range<usize>)) {
        let mut pacer = Pacer::new();
        for mapped in &self.mapped {
            for first in mapped.clone().step_by(CHUNK / WORD) {
                let words = first..mapped.end.min(first + CHUNK / WORD);
                let bytes = words.len() * WORD;
                work(words);
                pacer.wait(bytes);
            }
        }
    }

    /// Store `pattern` in every mapped word and make sure it reaches the DIMM.
    fn fill(&mut self, pattern: Pattern) {
        let start = self.start;
        self.paced(|words| {
            for index in words.clone() {
                unsafe { store(start.add(index), pattern.word(index)) };
            }
            unsafe { evict_from_cache(start.add(words.start).cast(), words.len() * WORD) };
        });
    }

    /// Invert bit `bit` of the mapped word at position `word`, as a failing cell would.
    fn flip(&mut self, word: usize, bit: u32) {
        assert!(self.mapped.iter().any(|words| words.contains(&word)) && bit < 64, "word {word} bit {bit} outside window");
        unsafe { *self.start.add(word) ^= 1 << bit };
    }

    /// What RAM holds in the mapped word at position `word`, whatever the CPU caches hold. This
    /// replaces all of the word's cache line in the caches with what RAM holds.
    fn reread(&self, word: usize) -> u64 {
        let pointer = unsafe { self.start.add(word) };
        unsafe { evict_from_cache(pointer.cast(), WORD) };
        unsafe { pointer.read_volatile() }
    }

    /// The mapped words that no longer hold what `fill(pattern)` stored: the first `limit` of
    /// them, and how many there are in all. Notes in `bad_pages` each page with a word that still
    /// reads wrong from RAM, until `bad_pages` has too many.
    /// `reread` gives the second read of the mapped word at a position: `Window::reread`, except
    /// in tests.
    fn compare(&self, pattern: Pattern, limit: usize, bad_pages: &mut BadPages, reread: impl Fn(&Window, usize) -> u64) -> (Vec<Flip>, usize) {
        const LINE_WORDS: usize = CACHE_LINE / WORD;
        let mut flips = Vec::new();
        let mut count = 0;
        // Flushing what has been compared would cost as much DRAM bandwidth again, while at PACE
        // the window pushes almost nothing that other programs use out of the caches.
        self.paced(|words| {
            assert!(words.start.is_multiple_of(LINE_WORDS) && words.len().is_multiple_of(LINE_WORDS), "words {words:?} aren't whole cache lines");
            for line in words.step_by(LINE_WORDS) {
                // All of the line's words before any second read, which would replace the ones
                // that aren't read yet: where only the first read went wrong, their flips would be
                // lost.
                let found: [u64; LINE_WORDS] = std::array::from_fn(|index| unsafe { self.start.add(line + index).read_volatile() });
                // Nearly every line is right, and this tells so faster than a branch for each word.
                if (line..).zip(found).fold(0, |wrong, (word, found)| wrong | (found ^ pattern.word(word))) == 0 {
                    continue;
                }
                for (word, found) in (line..).zip(found) {
                    if found == pattern.word(word) {
                        continue;
                    }
                    count += 1;
                    // The second read is only for the list of flips and for `bad_pages`, and
                    // neither takes more.
                    if flips.len() == limit && bad_pages.too_many() {
                        continue;
                    }
                    let reread = reread(self, word);
                    if reread != pattern.word(word) {
                        bad_pages.note(word * WORD / PAGE);
                    }
                    if flips.len() < limit {
                        flips.push(Flip { word, pattern, found, reread });
                    }
                }
            }
        });
        (flips, count)
    }

    /// Have the kernel keep the frame of the mapped page at position `page` in the window out of
    /// use until reboot, and log the outcome. The frame is ours until then, so nothing else can
    /// get it first. (A test's window of anonymous memory only logs.)
    fn retire(&self, page: usize) {
        let frame = self.first_frame + page as u64;
        let address = frame * PAGE as u64;
        let exclude = format!("to exclude it at boot: memmap=4K$0x{address:x}");
        let mut result = Ok(());
        if let Some(claims) = &self.claims
            && unsafe { libc::ioctl(claims.as_raw_fd(), RAMCLAIM_IOC_RETIRE as _, &frame) } != 0
        {
            result = Err(io::Error::last_os_error());
        }
        match result {
            Ok(()) => log(CRITICAL, &format!("physical 0x{address:x} retired until reboot; {exclude}")),
            Err(error) => log(CRITICAL, &format!("could not retire physical 0x{address:x}: {error}; {exclude}")),
        }
    }
}

impl Drop for Window {
    /// Unmaps the frames; `claims` is closed after that, which gives them back to the kernel,
    /// except the retired ones.
    fn drop(&mut self) {
        let status = unsafe { libc::munmap(self.start.cast(), self.words * WORD) };
        assert_eq!(status, 0, "munmap failed");
    }
}

/// Log each flip with its physical address.
fn report(window: &Window, flips: &[Flip]) {
    for flip in flips {
        let expected = flip.pattern.word(flip.word);
        let mut message = format!(
            "FLIP at physical 0x{:x}: wrote 0x{expected:016x}, read 0x{:016x} (bits 0x{:016x}), reread 0x{:016x}, {:x?}",
            window.address(flip.word),
            flip.found,
            flip.found ^ expected,
            flip.reread,
            flip.pattern,
        );
        if flip.reread == expected {
            message += "; RAM held the right value when reread, so the first read went wrong";
        }
        log(CRITICAL, &message);
    }
}

/// Retire the frames of the pages of `window` that `bad_pages` has noted since the last call, or
/// log that there are too many bad pages for that.
fn retire_bad_pages(window: &Window, bad_pages: &mut BadPages) {
    let Some(new) = bad_pages.take_new() else {
        log(CRITICAL, &format!("more than {MAX_RETIRED} frames of the window hold wrong values; that points at unstable memory settings rather than at bad cells, so dimmscrub doesn't retire any more of them"));
        return;
    };
    for page in new {
        window.retire(page);
    }
}

/// Wait `config.hold`, or only until the speed is one that skips the holds, and watch how busy
/// the machine is meanwhile. Returns None if we were asked to stop, or available memory was
/// short, by the wait's end (even of a wait that took no time), which cuts the wait short;
/// otherwise how busy the machine was. Memory pressure alone doesn't cut the wait short: stalls
/// such as those of swap-ins go on whether or not the window is freed.
fn hold(config: &Config) -> Option<Load> {
    let activity = Activity::now();
    let end = Instant::now() + config.hold;
    loop {
        let mut left = end.saturating_duration_since(Instant::now());
        if Speed::look() >= Speed::VeryFast {
            left = Duration::ZERO;
        }
        if !pause(left.min(Duration::from_secs(1))) || !memory_to_spare(0) {
            return None;
        }
        if left.is_zero() {
            return Some(activity.load_since(config));
        }
    }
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
    waits: Waits,
}

/// Which physical frames have been through a complete scan.
#[derive(Default)]
struct Coverage {
    /// One bit per frame number.
    bits: Vec<u64>,
}

/// The slots of `Coverage::bits` that `frames` touch, in order, each with the mask of its bits
/// that stand for frames in `frames`.
fn masks(frames: Range<u64>) -> impl Iterator<Item = (usize, u64)> {
    let mut frame = frames.start;
    std::iter::from_fn(move || {
        if frame >= frames.end {
            return None;
        }
        // As many of this slot's frames as are in `frames`, from `frame` on.
        let end = frames.end.min((frame / 64 + 1) * 64);
        let mask = (u64::MAX >> (64 - (end - frame))) << (frame % 64);
        let slot = (frame / 64) as usize;
        frame = end;
        Some((slot, mask))
    })
}

impl Coverage {
    /// Mark each of `frames`.
    fn mark(&mut self, frames: Range<u64>) {
        if frames.is_empty() {
            return;
        }
        let slots = ((frames.end - 1) / 64 + 1) as usize;
        if slots > self.bits.len() {
            self.bits.resize(slots, 0);
        }
        for (slot, mask) in masks(frames) {
            self.bits[slot] |= mask;
        }
    }

    fn frames(&self) -> u64 {
        self.bits.iter().map(|bits| u64::from(bits.count_ones())).sum()
    }

    /// How many of `frames` are marked.
    fn count(&self, frames: Range<u64>) -> u64 {
        let mut count = 0;
        for (slot, mask) in masks(frames) {
            let Some(&bits) = self.bits.get(slot) else {
                break;
            };
            count += u64::from((bits & mask).count_ones());
        }
        count
    }

    /// The first frame from `frame` on that is marked if `marked`, or unmarked if not. Frames past
    /// the bitmap are unmarked, so where none is marked, the answer is past the bitmap.
    fn next(&self, mut frame: u64, marked: bool) -> u64 {
        while let Some(&bits) = self.bits.get((frame / 64) as usize) {
            let wanted = if marked { bits } else { !bits } >> (frame % 64);
            if wanted != 0 {
                return frame + u64::from(wanted.trailing_zeros());
            }
            frame = (frame / 64 + 1) * 64;
        }
        frame
    }

    /// The marked frames as runs, such as "0-511 1024-1535": the first and the last frame of each
    /// run, in order.
    fn to_ranges(&self) -> String {
        let end = self.bits.len() as u64 * 64;
        let mut runs = Vec::new();
        let mut first = self.next(0, true);
        while first < end {
            let stop = self.next(first, false);
            runs.push(format!("{first}-{}", stop - 1));
            first = self.next(stop, true);
        }
        runs.join(" ")
    }

    /// The coverage that `to_ranges` gave as `text`; None if `text` is anything else, or marks a
    /// frame from `frames` on, which a damaged record could do with a number big enough to make
    /// the bitmap take all of RAM.
    fn from_ranges(text: &str, frames: u64) -> Option<Coverage> {
        let mut coverage = Coverage::default();
        for run in text.split_whitespace() {
            let (first, last) = run.split_once('-')?;
            let first: u64 = first.parse().ok()?;
            let last: u64 = last.parse().ok()?;
            if last < first || last >= frames {
                return None;
            }
            coverage.mark(first..last + 1);
        }
        Some(coverage)
    }

    /// The bits, 8 to a byte: frame `8 * n + b` is bit `b` of byte `n`.
    fn to_bytes(&self) -> Vec<u8> {
        self.bits.iter().flat_map(|bits| bits.to_le_bytes()).collect()
    }

    /// The coverage that `to_bytes` gave as `bytes`.
    fn from_bytes(bytes: &[u8]) -> Coverage {
        Coverage { bits: bytes.as_chunks::<8>().0.iter().map(|bits| u64::from_le_bytes(*bits)).collect() }
    }
}

impl FromIterator<u64> for Coverage {
    /// The coverage that marks exactly `frames`.
    fn from_iter<I: IntoIterator<Item = u64>>(frames: I) -> Coverage {
        let mut coverage = Coverage::default();
        for frame in frames {
            coverage.mark(frame..frame + 1);
        }
        coverage
    }
}

/// What a pass did: the scanner's status at the pass when it was saved (after a comparison that
/// found flips, after a window, or when the pass ended), and the frames that the pass tested. The
/// state directory keeps one for each of the latest PASSES_KEPT passes, as `Status::records` / the
/// pass's number, for viewers, and so that a restart can continue the pass.
struct Record {
    status: Status,
    tested: Coverage,
}

impl Record {
    /// The text of the record of `status` and `tested`: the lines of `status` (see
    /// `Status::to_text`), then, unless `tested` is empty, "tested", a space, and its ranges (see
    /// `Coverage::to_ranges`).
    fn text(status: &Status, tested: &Coverage) -> String {
        let mut text = status.to_text();
        let ranges = tested.to_ranges();
        if !ranges.is_empty() {
            text += &format!("tested {ranges}\n");
        }
        text
    }

    /// The record that `Record::text` gave as `text`; None if `text` is anything else, or tells
    /// of a frame from `frames` on (frames that the machine doesn't have).
    fn parse(text: &str, frames: u64) -> Option<Record> {
        let ranges = text.lines().find_map(|line| line.strip_prefix("tested ")).unwrap_or("");
        Some(Record { status: Status::parse(text)?, tested: Coverage::from_ranges(ranges, frames)? })
    }

    /// Whether the pass ended. A scanner that stops in the middle of a pass leaves it to a restart.
    fn ended(&self) -> bool {
        self.status.step == Step::Resting
    }

    /// The record of pass `number` in `directory`; None if there isn't one that this version of
    /// dimmscrub can read, that tells of that pass, and only of frames below `frames`.
    fn load(directory: &Path, number: u32, frames: u64) -> Option<Record> {
        let record = Record::parse(&fs::read_to_string(directory.join(number.to_string())).ok()?, frames)?;
        (record.status.pass == number).then_some(record)
    }
}

/// The numbers of the passes whose records `directory` has, in order; none if it can't be read.
fn recorded_passes(directory: &Path) -> Vec<u32> {
    let mut numbers = Vec::new();
    for entry in fs::read_dir(directory).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let number = name.to_str().and_then(|name| name.parse::<u32>().ok());
        // Only a name such as `Scanner::save_record` gives, so that "05" or "+5" isn't pass 5.
        if let Some(number) = number && name.to_str() == Some(&number.to_string()) {
            numbers.push(number);
        }
    }
    numbers.sort_unstable();
    numbers
}

/// The walk over all windows, and what it has learned so far.
struct Scanner<'a> {
    config: &'a Config,
    /// Bytes per memory block.
    block_bytes: u64,
    /// Bytes per window.
    window_bytes: u64,
    /// Frames scanned during the current pass.
    coverage: Coverage,
    /// What viewers are told; it also keeps the pass's number, its start and its flips.
    status: Status,
    /// The seed of the current pass's patterns.
    seed: u64,
    /// Where `Progress` is kept across restarts, if anywhere.
    progress_file: Option<PathBuf>,
    /// `--inject` was given, and a window hasn't got the flip yet.
    inject_pending: bool,
    /// Whether the machine was idle when last watched: while the last window sat in RAM, or
    /// while a window waited for its turn. False once a window was given up after that.
    idle: bool,
}

impl Scanner<'_> {
    /// Run both patterns for the pass's seed through `window`, with a hold (see `hold`) between write
    /// and compare. As soon as a comparison finds flips, report the first MAX_FLIPS_LOGGED of the
    /// scan, save the pass's record, and retire the bad frames (see `retire_bad_pages`).
    /// If `inject`, one bit of the window's middle word is flipped after the first pattern is
    /// written, as a failing cell would. The status is told each step, the flips with the addresses
    /// of the reported ones, and how busy the machine was during each wait that wasn't cut short;
    /// after a wait that ends at a speed which skips the holds, it is left without a load.
    /// Returns what the scan found. A wait that is cut short ends the scan after that pattern's
    /// comparison, so the second pattern may not run.
    fn scan(&mut self, window: &mut Window, inject: bool) -> Scanned {
        // Idle until a wait says otherwise.
        let mut scanned = Scanned { flips: 0, waits: Waits::Idle };
        let mut bad_pages = BadPages::default();
        // How long a fill or a comparison takes at PACE.
        let paced = Duration::from_secs_f64(window.bytes() as f64 / PACE);
        // When a step that begins now ends, if it takes `time`: unknown from the speed that skips
        // what takes the time.
        let ends = |time: Duration, skipped_from: Speed| (Speed::current() < skipped_from).then(|| SystemTime::now() + time);
        for (round, pattern) in Pattern::pair(self.seed).into_iter().enumerate() {
            self.status.pattern = round + 1;
            self.status.begin(Step::Writing, ends(paced, Speed::Speedrun));
            window.fill(pattern);
            if inject && round == 0 {
                window.flip(window.middle_word().expect("a scanned window has frames"), 13);
            }
            self.status.begin(Step::Holding, ends(self.config.hold, Speed::VeryFast));
            let held = hold(self.config);
            // The speed as the hold left it: a higher one, if one was set meanwhile.
            self.status.fastest = self.status.fastest.max(Speed::current());
            if Speed::current() >= Speed::VeryFast {
                // A skipped hold had too little time to measure in, and an earlier load is old.
                self.status.load = None;
            } else if held.is_some() {
                self.status.load = held.clone();
            }
            self.status.begin(Step::Comparing, ends(paced, Speed::Speedrun));
            // A wait that was cut short may still have been long enough for a word to flip.
            let (listed, all) = window.compare(pattern, MAX_FLIPS_LOGGED.saturating_sub(scanned.flips), &mut bad_pages, Window::reread);
            report(window, &listed);
            self.status.flip_addresses.extend(listed.iter().map(|flip| window.address(flip.word)));
            let excess = self.status.flip_addresses.len().saturating_sub(MAX_FLIPS_PUBLISHED);
            self.status.flip_addresses.drain(..excess);
            self.status.flips += all;
            scanned.flips += all;
            // Not only after the second pattern: if we are killed before that, the kernel gets back
            // every frame that isn't retired, and the pass keeps only the flips that were saved.
            if all > 0 {
                // First, because no later scan could find the flips of a retired frame again.
                self.save_record();
                retire_bad_pages(window, &mut bad_pages);
            }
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

    /// Scan the frames that the kernel lets us claim of the window at physical address `address`.
    /// Returns whether the window has had its turn: true if the scan was completed, or none of
    /// the window's frames could be claimed; false if the claim or the scan was abandoned,
    /// because memory is wanted elsewhere or we are stopping.
    fn scan_window(&mut self, address: u64) -> io::Result<bool> {
        self.status.begin(Step::Preparing, None);
        let Some(mut window) = Window::claim(address / PAGE as u64, self.window_bytes as usize)? else {
            log(DEBUG, &format!("window {address:#x}: claim abandoned, memory is wanted elsewhere or we are stopping"));
            return Ok(false);
        };
        if window.mapped.is_empty() {
            log(DEBUG, &format!("window {address:#x}: nothing to test; {}", window.unclaimed));
            return Ok(true);
        }
        // A temporary, so that the bitmap is freed before the scan rather than after it.
        publish(WINDOW_FILE, &window.frames().collect::<Coverage>().to_bytes());
        let inject = self.inject_pending;
        self.inject_pending = false;
        let scanned = self.scan(&mut window, inject);
        if scanned.flips > MAX_FLIPS_LOGGED {
            log(CRITICAL, &format!("{} further flips in this window not listed", scanned.flips - MAX_FLIPS_LOGGED));
        }
        self.idle = scanned.waits == Waits::Idle;
        let completed = scanned.waits != Waits::CutShort;
        if completed {
            for frame in window.frames() {
                self.coverage.mark(frame..frame + 1);
            }
            self.status.counted_frames += (window.bytes() / PAGE) as u64;
            publish(TESTED_FILE, &self.coverage.to_bytes());
            log(DEBUG, &format!("window {address:#x}: tested {} of {} MiB, {} flips; {}", window.bytes() >> 20, self.window_bytes >> 20, scanned.flips, window.unclaimed));
        } else {
            log(DEBUG, &format!("window {address:#x}: scan abandoned, memory is wanted elsewhere or we are stopping"));
        }
        self.status.begin(Step::Releasing, None);
        drop(window);
        Ok(completed)
    }

    /// Wait until the machine is idle or `due` has come, and has memory to spare for a window.
    /// At a higher speed than Normal, the window is due at once. Returns false if we were asked
    /// to stop, before or during the wait.
    fn wait_for_turn(&mut self, address: u64, due: SystemTime) -> bool {
        // Whether the log has been told of a wait for the machine to be idle, and of one for memory.
        let mut told_idle = false;
        let mut told_memory = false;
        loop {
            // A scan whose holds take no time never sleeps, so it never sees a stop request.
            if STOP.load(Ordering::Relaxed) {
                return false;
            }
            let now = SystemTime::now();
            let hurried = Speed::look() > Speed::Normal;
            let due = if hurried { now } else { due };
            if self.idle || now >= due {
                if calm(self.config, self.window_bytes) {
                    if told_idle && !self.idle && !hurried {
                        log(DEBUG, &format!("window {address:#x}: due, so scanning although the machine is busy"));
                    }
                    return true;
                }
                if !told_memory {
                    log(INFO, &format!("window {address:#x}: waiting until the machine has memory to spare"));
                    told_memory = true;
                }
                self.status.begin(Step::AwaitingMemory, None);
            } else {
                if !told_idle {
                    let left = watch::span(due.duration_since(now).unwrap_or_default());
                    log(DEBUG, &format!("window {address:#x}: waiting until the machine is idle, for at most {left}"));
                    told_idle = true;
                }
                self.status.begin(Step::AwaitingIdle, Some(due));
            }
            let wait = match due.duration_since(now) {
                Ok(left) if !left.is_zero() => left.min(IDLE_SAMPLE),
                _ => MEMORY_SAMPLE,
            };
            let activity = Activity::now();
            let end = Instant::now() + wait;
            // A wait for the machine to be idle ends within a second of a raised speed.
            while Instant::now() < end && !(self.status.step == Step::AwaitingIdle && Speed::look() > Speed::Normal) {
                if !pause(end.saturating_duration_since(Instant::now()).min(Duration::from_secs(1))) {
                    return false;
                }
            }
            let load = activity.load_since(self.config);
            self.idle = load.idle;
            self.status.load = Some(load);
        }
    }

    /// Keep the record of the current pass (see `Record`) in `directory`.
    fn try_save_record(&self, directory: &Path) -> io::Result<()> {
        fs::create_dir_all(directory)?;
        replace(&directory.join(self.status.pass.to_string()), Record::text(&self.status, &self.coverage).as_bytes(), false)?;
        Ok(())
    }

    /// Keep the record of the current pass, if we keep records. A failure is only logged: after a
    /// restart, the pass then lacks what it found since its last record. Returns false after a
    /// failure.
    fn save_record(&self) -> bool {
        if let Some(directory) = &self.status.records
            && let Err(error) = self.try_save_record(directory)
        {
            log(WARNING, &format!("{}: record of pass {} not saved: {error}", directory.display(), self.status.pass));
            return false;
        }
        true
    }

    /// Begin pass `number`, which starts at `started`: forget what the last pass did, and delete
    /// the records of passes too old to keep.
    fn begin_pass(&mut self, number: u32, started: SystemTime) {
        self.status = Status { pass: number, started, records: self.status.records.take(), ..Status::new() };
        self.coverage = Coverage::default();
        publish(TESTED_FILE, &[]);
        let Some(directory) = &self.status.records else {
            return;
        };
        for old in recorded_passes(directory) {
            if old.saturating_add(PASSES_KEPT) <= number {
                let file = directory.join(old.to_string());
                if let Err(error) = fs::remove_file(&file) {
                    log(WARNING, &format!("{}: old record not deleted: {error}", file.display()));
                }
            }
        }
    }

    /// Scan each window of pass `self.status.pass` that ends after `progress.next`: as soon as the
    /// machine is idle, or else when the window is due, the windows left being spread evenly until
    /// `config.within` after `progress.started`. Then put the speed back to Normal, and log the
    /// pass's coverage. Returns false if we were asked to stop. After an error, `progress` doesn't
    /// count the window that failed as done.
    fn pass(&mut self, progress: &mut Progress) -> io::Result<bool> {
        self.seed = random();
        // Whether the machine was idle before the rest says nothing about now.
        self.idle = false;
        self.status.load = None;
        let deadline = progress.started + self.config.within;
        let window_bytes = self.window_bytes;
        let mut windows = windows(&online_blocks()?, self.block_bytes, window_bytes);
        // `progress.next` can fall inside a window if it was saved with another window size; that
        // window is scanned again.
        windows.retain(|&address| address + window_bytes > progress.next);
        // Where this process begins the pass: 0, unless a restart continued it.
        let continued_from = windows.first().map_or(progress.next, |&first| first.min(progress.next));
        let mut previous = SystemTime::now();
        self.status.deadline      = (!self.config.within.is_zero()).then_some(deadline);
        self.status.counted_since = previous;
        self.status.counted_frames = 0;
        self.status.window_bytes  = window_bytes;
        self.status.first         = continued_from;
        self.status.windows       = windows.len();
        for (scanned, &address) in windows.iter().enumerate() {
            self.status.next = address;
            self.status.visited = scanned;
            loop {
                if !self.wait_for_turn(address, due(previous, deadline, windows.len() - scanned)) {
                    return Ok(false);
                }
                // The speed that the wait ended at, which the window's scan begins at.
                self.status.fastest = self.status.fastest.max(Speed::current());
                let result = self.scan_window(address);
                // A stop request ends a window's claiming early, so a window scanned while we are
                // stopping counts for nothing.
                if STOP.load(Ordering::Relaxed) {
                    return Ok(false);
                }
                match result {
                    Ok(true) => break,
                    // Memory was wanted elsewhere: try again once there is some to spare. Giving
                    // the window back may be what makes it look so at once, and claiming the
                    // window over and over would then keep the machine short.
                    Ok(false) => {
                        // What took the memory may keep the machine busy too.
                        self.idle = false;
                        self.status.begin(Step::AwaitingMemory, None);
                        if !pause(MEMORY_SAMPLE) {
                            return Ok(false);
                        }
                    }
                    // Not saved as done, so that a restart tries the window again.
                    Err(error) => return Err(io::Error::new(error.kind(), format!("window {address:#x}: {error}"))),
                }
            }
            // The record first: a window that it has, and the progress doesn't, is only scanned
            // again. Without its record, the progress doesn't count the window either: a restart
            // would take the progress for that of the newest record, which is another pass's if
            // this pass doesn't have one yet.
            self.status.next = address + window_bytes;
            self.status.visited = scanned + 1;
            let recorded = self.save_record();
            progress.next = address + window_bytes;
            if recorded {
                progress.save(self.progress_file.as_deref());
            }
            previous = SystemTime::now();
        }
        // A speed that a viewer set was for this pass.
        Speed::reset();
        self.status.next = progress.next;
        self.status.visited = windows.len();
        self.status.begin(Step::Resting, None);
        self.save_record();
        let tested = self.coverage.frames() * PAGE as u64;
        let total  = meminfo("MemTotal");
        let now    = SystemTime::now();
        let mut message = format!(
            "pass {}: tested {} of {} MiB ({}%) in {}, {} flips",
            self.status.pass,
            tested >> 20,
            total >> 20,
            tested * 100 / total,
            watch::span(now.duration_since(self.status.started).unwrap_or_default()),
            self.status.flips
        );
        let late = now.duration_since(deadline).unwrap_or_default();
        // With --within 0, every window is due at once, and a pass is late by design. Otherwise, a
        // few minutes aren't worth telling.
        if !self.config.within.is_zero() && late >= Duration::from_secs(360) {
            message += &format!("; {} past its deadline", watch::span(late));
        }
        if continued_from > 0 {
            message += &format!("; a restart continued it from {continued_from:#x}");
        }
        if self.status.fastest > Speed::Normal {
            message += &format!("; sped up to {}", self.status.fastest.name());
        }
        log(INFO, &message);
        Ok(true)
    }

    /// Rest until `progress.started`, when the next pass is to start, or until a viewer asks for
    /// that pass at once by making RESCAN_FILE, which makes now the pass's start. Returns false if
    /// we were asked to stop meanwhile.
    fn rest(&mut self, progress: &mut Progress) -> bool {
        // A request from before this rest was published wasn't made of it.
        let _ = fs::remove_file(RESCAN_FILE);
        if let Ok(rest) = progress.started.duration_since(SystemTime::now()) {
            log(INFO, &format!("next pass in {}", watch::span(rest)));
            self.status.begin(Step::Resting, Some(progress.started));
        }
        while let Ok(left) = progress.started.duration_since(SystemTime::now()) {
            if fs::remove_file(RESCAN_FILE).is_ok() {
                log(INFO, "starting the next pass now, as a viewer asked");
                progress.started = SystemTime::now();
                progress.save(self.progress_file.as_deref());
                break;
            }
            if !pause(left.min(Duration::from_secs(1))) {
                return false;
            }
        }
        // A pass that began now would only forget what the last one tested.
        !STOP.load(Ordering::Relaxed)
    }

    /// Make passes over all windows until stopped or `config.passes` is reached. Passes start
    /// at least `config.every` apart, except that a viewer's request ends the wait for the next
    /// one, and so does a boot: the first pass of a boot is a new one that starts at once and goes
    /// at Speedrun, while most of RAM can still be claimed, and the pass after it follows at once,
    /// because the first one skipped the holds.
    fn run(&mut self) -> io::Result<()> {
        let mut progress = Progress::load(self.progress_file.as_deref());
        let boot = read_trimmed("/proc/sys/kernel/random/boot_id")?;
        // Whether the next pass is the first of this boot. A scanner that doesn't keep its
        // progress can't tell a boot from a restart.
        let mut first_of_boot = self.progress_file.is_some() && progress.boot != boot;
        // The number of the latest pass that has a record, and whether that pass goes on.
        let mut number = 0;
        let mut continuing = false;
        if let Some(directory) = self.status.records.clone()
            && let Some(&latest) = recorded_passes(&directory).last()
        {
            number = latest;
            let frames = all_blocks()?.last().map_or(0, |block| (block.index + 1) * self.block_bytes / PAGE as u64);
            if let Some(record) = Record::load(&directory, latest, frames) {
                if record.ended() {
                    // A stop between the pass's last record and its last progress leaves the
                    // progress to be finished as the pass's end would have finished it.
                    if progress.next > 0 {
                        progress.started = record.status.since.max(progress.started + self.config.every);
                        progress.next = 0;
                    }
                    // Viewers see the pass as it was when it ended, until the next one begins.
                    self.status = Status { load: None, records: Some(directory), ..record.status };
                    self.coverage = record.tested;
                } else if progress.next > 0 && !first_of_boot {
                    continuing = true;
                    // A window that the progress counts as done, and the record lacks (because
                    // its save failed), is scanned again.
                    progress.next = progress.next.min(record.status.next);
                    // `pass` sets the rest as it continues the pass.
                    self.status.pass           = latest;
                    self.status.started        = record.status.started;
                    self.status.fastest        = record.status.fastest;
                    self.status.flips          = record.status.flips;
                    self.status.flip_addresses = record.status.flip_addresses;
                    self.coverage              = record.tested;
                }
            }
        }
        // A pass in progress that a boot interrupted gives way to the boot's first pass. One
        // without a record, such as one that a dimmscrub which kept none began, gives way to a new
        // pass, which starts now, so that its record tells all that it tested.
        if progress.next > 0 && !continuing {
            let why = if first_of_boot { "the machine has booted since the pass in progress began" } else { "the pass in progress doesn't have a record" };
            log(INFO, &format!("starting a new pass, as {why}"));
            progress.next = 0;
            progress.started = SystemTime::now();
        }
        // A speed that an earlier scanner left behind was for the pass that it was at.
        if !continuing {
            Speed::reset();
        }
        let now = SystemTime::now();
        // A pass in progress goes on at once. The next pass starts within `config.every`, even if
        // the clock has been set back.
        let max_rest = if progress.next > 0 { Duration::ZERO } else { self.config.every };
        progress.started = progress.started.min(now + max_rest);
        // A boot's first pass starts now, not when it was planned to.
        if first_of_boot {
            progress.started = now;
        }
        progress.boot = boot;
        // A deadline that went by while dimmscrub wasn't running would make all the windows left
        // due at once, on a machine that has just started; they get a whole `config.within`
        // instead.
        if progress.started + self.config.within < now {
            progress.started = now;
        }
        // Saved at once, so that another restart doesn't move the start again.
        // A boot's first pass is saved only with its first window: until then, the progress names
        // an earlier boot, so that such a restart begins the pass again, at Speedrun.
        if !first_of_boot {
            progress.save(self.progress_file.as_deref());
        }
        if progress.next > 0 {
            log(INFO, &format!("continuing the current pass from {:#x}", progress.next));
        }
        // What the pass that viewers see has tested; the window of an earlier scanner is gone.
        publish(TESTED_FILE, &self.coverage.to_bytes());
        publish(WINDOW_FILE, &[]);
        // Passes that this process has finished.
        let mut passes = 0;
        loop {
            if !self.rest(&mut progress) {
                return Ok(());
            }
            if !continuing {
                number += 1;
                // Set it again in case the machine was e.g. suspended for some days.
                progress.started = SystemTime::now();
                self.begin_pass(number, progress.started);
                if first_of_boot {
                    // As a viewer sets a speed, so that viewers show it, and can lower it.
                    match Speed::Speedrun.write() {
                        Ok(()) => log(INFO, &format!("pass {number} is the first since boot, so it goes at speedrun")),
                        Err(error) => log(WARNING, &format!("{SPEED_FILE}: not written, so pass {number}, the first since boot, doesn't get the speed speedrun: {error}")),
                    }
                }
            }
            continuing = false;
            if !self.pass(&mut progress)? {
                return Ok(());
            }
            passes += 1;
            let now = SystemTime::now();
            // Within `config.every` from now, even if the clock was set back during the pass.
            progress.started = (progress.started + self.config.every).clamp(now, now + self.config.every);
            // A boot's first pass that skipped the holds is followed at once by the next pass,
            // even if the clock was set back during it.
            if first_of_boot && self.status.fastest >= Speed::VeryFast {
                progress.started = now;
            }
            first_of_boot = false;
            progress.next = 0;
            progress.save(self.progress_file.as_deref());
            if passes == self.config.passes {
                return Ok(());
            }
        }
    }
}

fn usage() -> ! {
    eprintln!(
        "usage: dimmscrub [--hold SECONDS] [--passes N] [--every HOURS] [--within HOURS] [--idle-traffic MB/S] \
         [--idle-cpu PERCENT] [--max-pressure PERCENT] [--max-window MIB] [--inject]\n       \
         dimmscrub watch     show what a running dimmscrub is doing, until q is pressed; the last line\n                           \
         lists the other keys, and ? explains them\n       \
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
        idle_cpu: 10.0,
        max_pressure: 1.0,
        max_window: None,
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
            "--max-window"   => config.max_window   = Some((number(&value(), 1e6) * (1 << 20) as f64) as u64),
            "--inject"       => config.inject = true,
            _ => usage(),
        }
    }
    config
}

/// Lock LOCK_FILE, or fail if another dimmscrub has. Two would test twice as much at a time as
/// the machine was told to spare, and publish over one another's status.
/// Returns the file, which keeps the lock until it is closed.
fn lock() -> io::Result<fs::File> {
    // Whoever can open the file can lock it, and so keep dimmscrub from starting.
    let file = fs::OpenOptions::new().create(true).truncate(false).write(true).mode(0o600).open(LOCK_FILE)?;
    if let Err(error) = file.try_lock() {
        let error = io::Error::from(error);
        return Err(io::Error::new(error.kind(), format!("{LOCK_FILE}: {error}; is another dimmscrub running?")));
    }
    Ok(file)
}

/// Where to keep `Progress`, and the passes' records in "passes": the first of the directories
/// that systemd's StateDirectory= gives us (it joins them with ':'), if any.
fn state_directory() -> Option<PathBuf> {
    let directories = std::env::var("STATE_DIRECTORY").ok()?;
    let first = directories.split(':').next().filter(|first| !first.is_empty())?;
    Some(PathBuf::from(first))
}

/// Check what dimmscrub needs from the kernel: the memory blocks' sysfs, and the ramclaim driver.
/// Returns the bytes per memory block and the bytes per pageblock, in that order.
fn check() -> io::Result<(u64, u64)> {
    let block_bytes = block_size()?;
    if block_bytes == 0 {
        return Err(io::Error::new(io::ErrorKind::Unsupported, "the kernel says that memory blocks have 0 bytes"));
    }
    let pageblock = pageblock_bytes(&open_ramclaim()?)?;
    Ok((block_bytes, pageblock as u64))
}

/// Bytes per window for `config` on this machine (see `window_bytes`), logged with about how long
/// a pass takes on a machine that stays idle. `pageblock`: bytes per pageblock.
/// Fails if a window would never leave a tenth of RAM available, as `memory_to_spare` requires.
fn pick_window(config: &Config, pageblock: u64) -> io::Result<u64> {
    let ram = meminfo("MemTotal");
    let max = config.max_window.unwrap_or((512 << 20).min(ram / 100));
    let window_bytes = window_bytes(ram, config.hold, config.every, config.within, max, pageblock);
    if window_bytes + ram / 10 > ram {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, format!("windows of {} MiB would never leave a tenth of RAM available; lower --max-window", window_bytes >> 20)));
    }
    let pass = Duration::from_secs_f64(idle_pass(ram, config.hold, config.within, window_bytes));
    log(INFO, &format!("windows of {} MiB; a pass takes about {} on a machine that stays idle", window_bytes >> 20, watch::span(pass)));
    Ok(window_bytes)
}

/// Scan the windows (of `window_bytes` each) of the memory blocks (of `block_bytes` each) until
/// stopped or `config.passes` is reached.
fn start(config: &Config, block_bytes: u64, window_bytes: u64) -> io::Result<()> {
    if let Err(error) = mount_resctrl() {
        log(WARNING, &format!("could not mount resctrl on {RESCTRL}: {error}"));
    }
    if dram_traffic(Path::new(RESCTRL)).is_some() {
        log(INFO, &format!("the machine counts as idle while DRAM traffic stays under {} MB/s", config.idle_traffic / 1e6));
    } else {
        log(INFO, &format!("DRAM traffic can't be counted; the machine counts as idle while under {:.2} CPUs are busy", idle_cpus(config.idle_cpu, online_cpus())));
    }
    let state = state_directory();
    let mut status = Status::new();
    status.records = state.as_ref().map(|state| state.join("passes"));
    let mut scanner = Scanner {
        config,
        block_bytes,
        window_bytes,
        coverage: Coverage::default(),
        status,
        seed: 0,
        progress_file: state.map(|state| state.join("progress")),
        inject_pending: config.inject,
        idle: false,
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
    let (block_bytes, pageblock) = check().unwrap_or_else(|error| give_up(error));
    let window_bytes = pick_window(&config, pageblock).unwrap_or_else(|error| give_up(error));
    start(&config, block_bytes, window_bytes).unwrap_or_else(|error| stop_for_now(error));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn runs_end_at_unwanted_positions_and_at_the_ends() {
        assert_eq!(runs(0..64, |_| true), [0..64]);
        assert_eq!(runs(0..64, |_| false), []);
        assert_eq!(runs(5..5, |_| true), []);
        assert_eq!(runs(0..100, |position| ![3, 70].contains(&position)), [0..3, 4..70, 71..100]);
        // The range doesn't begin at 0, and unwanted positions at both ends bound the runs.
        assert_eq!(runs(512..640, |position| ![512, 522, 523, 639].contains(&position)), [513..522, 524..639]);
    }

    #[test]
    fn what_the_kernel_emptied_or_did_not_get_to_is_worth_a_claim() {
        let mut flags = [FREE; 512];
        assert_eq!(parts_after_failure(&flags), [0..512]);
        // The kernel passed over two pinned pages, and emptied the rest. For all that the flags
        // tell, it didn't get to the second page.
        flags[100] = 0;
        flags[300] = 0;
        assert_eq!(parts_after_failure(&flags), [0..100, 101..300, 300..512]);
        // It failed to move the page in frame 100, and gave up after that page's batch.
        flags[132..].fill(0);
        assert_eq!(parts_after_failure(&flags), [0..100, 101..132, 132..512]);
        // It failed to move all of the batch.
        flags[100..].fill(0);
        assert_eq!(parts_after_failure(&flags), [0..100, 132..512]);
        // What it didn't get to is one part, even if some of its frames are free.
        for frame in (140..512).step_by(8) {
            flags[frame..frame + 4].fill(FREE);
        }
        assert_eq!(parts_after_failure(&flags), [0..100, 132..512]);
        // A claim can't start partway into a large folio.
        flags[129..144].fill(TAIL);
        assert_eq!(parts_after_failure(&flags), [0..100, 144..512]);
        // One huge page fills the pageblock.
        flags.fill(TAIL);
        flags[0] = 0;
        assert_eq!(parts_after_failure(&flags), []);
    }

    #[test]
    fn unclaimed_says_how_many_pageblocks_were_claimed_only_in_part() {
        let unclaimed = Unclaimed { busy: 2, part: 0, absent: 1, short: 0, other: 0 };
        assert_eq!(unclaimed.to_string(), "pageblocks left out: 2 that the kernel can't empty, 1 not all online memory, 0 for lack of memory");
        let unclaimed = Unclaimed { busy: 2, part: 5, absent: 0, short: 3, other: 1 };
        assert_eq!(unclaimed.to_string(), "pageblocks left out: 2 that the kernel can't empty, 0 not all online memory, 3 for lack of memory, 1 for reasons unknown; 5 more claimed only in part");
    }

    #[test]
    fn every_pattern_notices_one_flipped_bit() {
        for pattern in Pattern::pair(12345) {
            let mut window = Window::anonymous(0, 4 * PAGE);
            let mut bad_pages = BadPages::default();
            window.fill(pattern);
            assert_eq!(window.compare(pattern, 1, &mut bad_pages, Window::reread).1, 0);
            window.flip(700, 63);
            let (flips, count) = window.compare(pattern, 1, &mut bad_pages, Window::reread);
            assert_eq!(count, 1);
            assert_eq!((flips[0].word, flips[0].found ^ pattern.word(700)), (700, 1 << 63));
            assert_eq!(flips[0].reread, flips[0].found);
            assert_eq!(bad_pages.pages, BTreeSet::from([700 * WORD / PAGE]));
        }
    }

    #[test]
    fn compare_lists_at_most_limit_flips_but_counts_all_and_finds_their_pages() {
        let mut window = Window::anonymous(0, 4 * PAGE);
        let pattern = Pattern::pair(12345)[0];
        let mut bad_pages = BadPages::default();
        window.fill(pattern);
        for word in [3, 400, 2000] {
            window.flip(word, 0);
        }
        let (flips, count) = window.compare(pattern, 2, &mut bad_pages, Window::reread);
        assert_eq!(flips.iter().map(|flip| flip.word).collect::<Vec<_>>(), [3, 400]);
        assert_eq!(count, 3);
        assert_eq!(bad_pages.pages, BTreeSet::from([0, 3]));
    }

    #[test]
    fn flips_of_one_cache_line_are_all_found_when_only_the_first_read_went_wrong() {
        let mut window = Window::anonymous(0, PAGE);
        let pattern = Pattern::pair(12345)[0];
        window.fill(pattern);
        for word in [8, 9, 15, 16] {
            window.flip(word, 5);
        }
        // Like a read of the whole line from RAM that holds the right values.
        let reread = |window: &Window, word: usize| {
            for word in word / 8 * 8..word / 8 * 8 + 8 {
                unsafe { window.start.add(word).write_volatile(pattern.word(word)) };
            }
            pattern.word(word)
        };
        let mut bad_pages = BadPages::default();
        let (flips, count) = window.compare(pattern, 8, &mut bad_pages, reread);
        assert_eq!(count, 4);
        assert_eq!(flips.iter().map(|flip| flip.word).collect::<Vec<_>>(), [8, 9, 15, 16]);
        assert!(flips.iter().all(|flip| flip.found == pattern.word(flip.word) ^ 1 << 5 && flip.reread == pattern.word(flip.word)));
        assert!(bad_pages.pages.is_empty(), "RAM holds the right values");
    }

    #[test]
    fn a_window_reads_and_writes_only_what_is_mapped() {
        // A window of 8 pages at frame 100, of which pages 1, 2 and 5 are claimed.
        let mut window = Window::anonymous(100, 8 * PAGE);
        let page = PAGE / WORD;
        window.mapped = vec![page..3 * page, 5 * page..6 * page];
        assert_eq!(window.bytes(), 3 * PAGE);
        assert_eq!(window.frames().collect::<Vec<_>>(), [101, 102, 105]);
        assert_eq!(window.address(page + 2), 101 * PAGE as u64 + 16);
        // Of 3 pages' words, the one that has half of them before it.
        assert_eq!(window.middle_word(), Some(2 * page + page / 2));
        let pattern = Pattern::pair(12345)[0];
        window.fill(pattern);
        let word = |index: usize| unsafe { window.start.add(index).read() };
        assert_eq!([word(0), word(3 * page), word(8 * page - 1)], [0, 0, 0], "words that aren't mapped are left alone");
        assert_eq!([word(page), word(6 * page - 1)], [pattern.word(page), pattern.word(6 * page - 1)]);
        let mut bad_pages = BadPages::default();
        assert_eq!(window.compare(pattern, 1, &mut bad_pages, Window::reread).1, 0);
        window.flip(5 * page + 1, 7);
        let (flips, count) = window.compare(pattern, 4, &mut bad_pages, Window::reread);
        assert_eq!((count, flips[0].word), (1, 5 * page + 1));
        assert_eq!(bad_pages.pages, BTreeSet::from([5]));
        window.mapped.clear();
        assert_eq!((window.bytes(), window.middle_word()), (0, None));
    }

    #[test]
    fn bad_pages_beyond_the_limit_are_not_noted() {
        let mut bad_pages = BadPages::default();
        for page in 0..MAX_RETIRED {
            bad_pages.note(page);
            bad_pages.note(page);
        }
        assert!(!bad_pages.too_many());
        assert_eq!(bad_pages.pages.len(), MAX_RETIRED);
        for page in MAX_RETIRED..40 {
            bad_pages.note(page);
        }
        assert!(bad_pages.too_many());
        assert_eq!(bad_pages.pages.len(), MAX_RETIRED + 1);
    }

    #[test]
    fn each_bad_page_is_given_once_until_there_are_too_many() {
        let mut bad_pages = BadPages::default();
        for page in [3, 7] {
            bad_pages.note(page);
        }
        assert_eq!(bad_pages.take_new(), Some(vec![3, 7]));
        // The second pattern finds one of them again, and another.
        for page in [7, 100] {
            bad_pages.note(page);
        }
        assert_eq!(bad_pages.take_new(), Some(vec![100]));
        // With the earlier ones, these are one more than the limit.
        for page in 200..200 + MAX_RETIRED - 2 {
            bad_pages.note(page);
        }
        assert_eq!(bad_pages.take_new(), None);
        bad_pages.note(300);
        assert_eq!(bad_pages.take_new(), Some(vec![]));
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
    fn the_words_of_a_pattern_all_differ() {
        // Else two addresses that reach the same cells could hold the same value unnoticed.
        for pattern in Pattern::pair(12345) {
            assert_eq!((0..1 << 16).map(|index| pattern.word(index)).collect::<BTreeSet<_>>().len(), 1 << 16);
        }
    }

    #[test]
    fn seeds_change_every_word() {
        let [one, two] = [1, 2].map(|seed| Pattern::pair(seed)[0]);
        assert!((0..1000).all(|index| one.word(index) != two.word(index)));
    }

    #[test]
    fn windows_are_spread_evenly_until_the_deadline() {
        let previous = SystemTime::UNIX_EPOCH + Duration::from_secs(1000);
        let deadline = previous + Duration::from_secs(300);
        assert_eq!(due(previous, deadline, 3), previous + Duration::from_secs(75));
        assert_eq!(due(previous, deadline, 1), previous + Duration::from_secs(150));
        assert_eq!(due(deadline, previous, 5), deadline, "a late window is due at once");
    }

    #[test]
    fn each_window_with_a_part_of_an_online_block_is_visited_once() {
        // Blocks of 8 bytes; block 2 is offline or missing.
        let online = [0, 1, 3].map(|index| Block { index });
        assert_eq!(windows(&online, 8, 4), [0, 4, 8, 12, 24, 28]);
        // Windows at 6 and 15 have parts of two blocks, or of a block and the gap.
        assert_eq!(windows(&online, 8, 3), [0, 3, 6, 9, 12, 15, 24, 27, 30]);
        // Windows of four blocks.
        assert_eq!(windows(&[0, 1, 3, 4].map(|index| Block { index }), 8, 32), [0, 32]);
        assert!(windows(&[], 8, 4).is_empty());
    }

    #[test]
    fn the_busy_cpus_of_an_idle_machine_are_a_share_of_its_cpus_but_at_least_half_a_cpu() {
        assert_eq!(idle_cpus(10.0, 2),  0.5);
        assert_eq!(idle_cpus(10.0, 5),  0.5);
        assert_eq!(idle_cpus(10.0, 32), 3.2);
        assert_eq!(idle_cpus(0.0,  32), 0.5);
    }

    #[test]
    fn a_window_is_the_smallest_with_which_an_idle_pass_takes_half_of_every() {
        const MIB: u64 = 1 << 20;
        let ram = 128 << 30;
        let hold = Duration::from_secs(30);
        let every = Duration::from_secs(11 * 3600);
        let within = Duration::from_secs(72 * 3600);
        let window = window_bytes(ram, hold, every, within, 512 * MIB, 2 * MIB);
        assert_eq!(window, 426 * MIB);
        assert!(idle_pass(ram, hold, within, window) <= every.as_secs_f64() / 2.0);
        assert!(idle_pass(ram, hold, within, window - 2 * MIB) > every.as_secs_f64() / 2.0);
        // At most `max`, in whole pageblocks, but at least one pageblock.
        assert_eq!(window_bytes(ram, hold, every, within, 301 * MIB, 2 * MIB), 300 * MIB);
        assert_eq!(window_bytes(ram, hold, every, within, MIB, 2 * MIB), 2 * MIB);
        // Claiming, writing and comparing 128 GiB take 1280 s at PACE, so a window can't be large
        // enough.
        for every in [Duration::ZERO, Duration::from_secs(2560)] {
            assert_eq!(window_bytes(ram, hold, every, within, 512 * MIB, 2 * MIB), 512 * MIB, "{every:?}");
        }
    }

    #[test]
    fn a_short_hold_adds_a_watch_to_each_window_until_the_windows_are_due() {
        const MIB: u64 = 1 << 20;
        let ram = 128 << 30;
        let every = Duration::from_secs(11 * 3600);
        let within = Duration::from_secs(72 * 3600);
        // A watch of IDLE_SAMPLE (60 s) for each window.
        assert_eq!(window_bytes(ram, Duration::ZERO, every, within, 512 * MIB, 2 * MIB), 426 * MIB);
        assert_eq!(window_bytes(ram, Duration::from_millis(500), every, within, 512 * MIB, 2 * MIB), 432 * MIB);
        assert_eq!(idle_pass(ram, Duration::ZERO, within, 512 * MIB), 256.0 * 60.0 + 1280.0);
        // Where the watches would take the pass beyond `within`, the estimate is `within`.
        let half = every / 2;
        assert_eq!(idle_pass(ram, Duration::ZERO, half, 2 * MIB), half.as_secs_f64());
        assert_eq!(window_bytes(ram, Duration::ZERO, every, half, 512 * MIB, 2 * MIB), 2 * MIB);
        assert_eq!(window_bytes(ram, Duration::ZERO, every, half + Duration::from_secs(1), 512 * MIB, 2 * MIB), 426 * MIB);
        // With `within` 0, every window is due at once, and windows don't wait for a watch.
        assert_eq!(idle_pass(ram, Duration::ZERO, Duration::ZERO, 2 * MIB), 1280.0);
        assert_eq!(window_bytes(ram, Duration::ZERO, every, Duration::ZERO, 512 * MIB, 2 * MIB), 2 * MIB);
        // A hold of a second or more tells whether the machine is idle, so the model doesn't count
        // watches.
        assert_eq!(idle_pass(ram, Duration::from_secs(1), within, 512 * MIB), 256.0 * 2.0 + 1280.0);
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
    fn filling_and_comparing_keep_to_the_pace_except_at_speedrun() {
        let mut window = Window::anonymous(0, 1 << 20);
        let pattern = Pattern::pair(12345)[0];
        let started = Instant::now();
        window.fill(pattern);
        assert_eq!(window.compare(pattern, 1, &mut BadPages::default(), Window::reread).1, 0);
        assert!(started.elapsed().as_secs_f64() >= 2.0 * window.bytes() as f64 / PACE);
        // The other tests don't change the speed: a change would let the lines above go too fast.
        SPEED.store(Speed::Speedrun as u8, Ordering::Relaxed);
        let started = Instant::now();
        Pacer::new().wait(1 << 36);
        SPEED.store(Speed::Normal as u8, Ordering::Relaxed);
        assert!(started.elapsed() < Duration::from_secs(60), "at PACE, 64 GiB take 128 s");
    }

    #[test]
    fn speeds_are_named_and_kept_in_order() {
        let names: Vec<String> = Speed::ALL.iter().map(|speed| speed.name()).collect();
        assert_eq!(names, ["normal", "fast", "veryfast", "speedrun"]);
        for (place, speed) in Speed::ALL.into_iter().enumerate() {
            assert_eq!(speed as usize, place, "`Speed::current` finds a speed by its place");
            assert_eq!(Speed::named(&speed.name()), Some(speed));
        }
        assert!(Speed::ALL.is_sorted());
        assert_eq!(Speed::named(""), None);
        assert_eq!(Speed::named("Fast"), None);
        assert_eq!(Speed::ALL.map(|speed| speed.stepped(true)), [Speed::Fast, Speed::VeryFast, Speed::Speedrun, Speed::Speedrun]);
        assert_eq!(Speed::ALL.map(|speed| speed.stepped(false)), [Speed::Normal, Speed::Normal, Speed::Fast, Speed::VeryFast]);
    }

    #[test]
    fn coverage_counts_each_frame_once() {
        let coverage: Coverage = [5, 5, 64, 1 << 24].into_iter().collect();
        assert_eq!(coverage.frames(), 3);
        assert_eq!([coverage.count(64..65), coverage.count(65..66), coverage.count(1 << 30..1 << 31)], [1, 0, 0]);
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
    fn coverage_survives_being_written_as_ranges() {
        let mut coverage: Coverage = [5, 63, 64, 200].into_iter().collect();
        coverage.mark(1000..1300);
        assert_eq!(coverage.frames(), 304);
        assert_eq!(coverage.to_ranges(), "5-5 63-64 200-200 1000-1299");
        assert_eq!(Coverage::from_ranges(&coverage.to_ranges(), 1344).unwrap().bits, coverage.bits);
        assert!(Coverage::from_ranges(&coverage.to_ranges(), 1299).is_none());
        // The runs end where the bitmap does, even in its last slot.
        coverage.mark(1300..1344);
        assert_eq!(coverage.to_ranges(), "5-5 63-64 200-200 1000-1343");
        assert_eq!(Coverage::from_bytes(&[0; 16]).to_ranges(), "");
        assert_eq!(Coverage::from_ranges("", 0).unwrap().frames(), 0);
        for damaged in ["5", "7-3", "a-b", "1-2-3", "0-18446744073709551615"] {
            assert!(Coverage::from_ranges(damaged, u64::MAX).is_none(), "{damaged:?}");
        }
    }

    #[test]
    fn a_record_keeps_the_status_and_the_tested_frames() {
        let mut status = Status::new();
        status.pass = 7;
        status.started = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        status.flips = 2;
        status.flip_addresses = vec![0x5000];
        status.records = Some(PathBuf::from("/var/lib/dimmscrub/passes"));
        let tested: Coverage = (512..1024).collect();
        let text = Record::text(&status, &tested);
        assert!(text.ends_with("\ntested 512-1023\n"), "{text}");
        assert!(Record::parse(&text, 1023).is_none());
        let record = Record::parse(&text, 1024).unwrap();
        assert_eq!(record.status.to_text(), status.to_text());
        assert_eq!(record.tested.to_ranges(), "512-1023");
        assert!(record.ended());
        // An empty coverage doesn't get a line.
        assert_eq!(Record::text(&status, &Coverage::default()), status.to_text());
        assert_eq!(Record::parse(&status.to_text(), 0).unwrap().tested.frames(), 0);
        assert!(Record::parse(&format!("{}tested 5\n", status.to_text()), 1024).is_none());
    }

    #[test]
    fn a_record_is_found_by_its_pass_number() {
        let directory = std::env::temp_dir().join(format!("dimmscrub-records-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        let mut status = Status::new();
        status.pass = 3;
        for name in ["3", "12", "05", "+7", "x", "12.new"] {
            fs::write(directory.join(name), Record::text(&status, &Coverage::default())).unwrap();
        }
        assert_eq!(recorded_passes(&directory), [3, 12]);
        assert!(Record::load(&directory, 3, 0).is_some());
        assert!(Record::load(&directory, 12, 0).is_none(), "pass 12's file tells of pass 3");
        fs::remove_dir_all(&directory).unwrap();
        assert!(recorded_passes(&directory).is_empty());
    }

    #[test]
    fn status_survives_publishing() {
        let time = |seconds: f64| UNIX_EPOCH + Duration::from_secs_f64(seconds);
        let mut status = Status::new();
        for at in [&mut status.started, &mut status.counted_since, &mut status.since] {
            *at = time(1_800_000_000.25);
        }
        assert_eq!(Status::parse(&status.to_text()), Some(status.clone()));
        status.step = Step::Holding;
        status.until = Some(time(1_800_000_030.5));
        status.deadline = Some(time(1_800_003_600.0));
        status.load = Some(Load { idle: true, text: "idle  DRAM 812 < 2000 MB/s".to_string() });
        status.fastest = Speed::VeryFast;
        status.flip_addresses = vec![0x1234_5678, 0xf_0000_0008];
        status.records = Some(PathBuf::from("/var/lib/dimmscrub/passes"));
        assert_eq!(Status::parse(&status.to_text()), Some(status.clone()));
        for damaged in ["", "pass 1\n", &status.to_text().replace("Holding", "Dozing"), &status.to_text().replace("0x1234", "1234"), &status.to_text().replace("veryfast", "warp")] {
            assert_eq!(Status::parse(damaged), None, "{damaged:?}");
        }
    }
}
