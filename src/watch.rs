//! `dimmscrub watch` and `dimmscrub status`: a map of physical RAM that shows what the scanner has
//! tested in its pass and what it is testing now, drawn from what the scanner publishes in
//! STATUS_FILE, TESTED_FILE and WINDOW_FILE.

use std::fs;
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::io::{self, IsTerminal, Read, Write};
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::{Coverage, PAGE, RESCAN_FILE, STATUS_FILE, STOP, Status, Step, TESTED_FILE, WINDOW_FILE, all_blocks, block_size, meminfo, read_trimmed};

// How text is drawn on a terminal, as the parameters of an SGR escape sequence.
const PLAIN:   &str = "";
const BOLD:    &str = "1";
const DIM:     &str = "2";
const GREEN:   &str = "32";
const YELLOW:  &str = "1;33";
const MAGENTA: &str = "1;35";
const CYAN:    &str = "1;36";
const RED:     &str = "1;31";
/// White on red.
const ALARM:   &str = "1;37;41";

/// How many characters the map leaves at the start of each of its rows for the row's address.
const GUTTER: usize = 14;

/// How many characters each line under the map leaves at its start for its label.
const LABEL: usize = 9;

/// One line of the picture, cut off at the picture's width.
struct Row {
    text: String,
    /// How many more characters fit.
    room: usize,
    /// Whether the line goes to a terminal, which takes escape sequences.
    terminal: bool,
    /// The style that `text` ends in.
    style: &'static str,
}

impl Row {
    /// An empty line with room for `width` characters; `terminal` says whether it goes to a
    /// terminal.
    fn new(width: usize, terminal: bool) -> Row {
        Row { text: String::new(), room: width, terminal, style: PLAIN }
    }

    /// Add as much of `text` as fits, drawn in `style` on a terminal.
    fn put(&mut self, style: &'static str, text: &str) {
        let fitting: String = text.chars().take(self.room).collect();
        if fitting.is_empty() {
            return;
        }
        if self.terminal && style != self.style {
            self.text += &format!("\x1b[0;{style}m");
            self.style = style;
        }
        self.room -= fitting.chars().count();
        self.text += &fitting;
    }

    /// The line. On a terminal, it ends in the plain style and clears what the terminal's line
    /// had to the right of it.
    fn finish(mut self) -> String {
        if self.style != PLAIN {
            self.text += "\x1b[m";
        }
        // A full line doesn't need clearing, and after one, a terminal may clear its last column.
        if self.terminal && self.room > 0 {
            self.text += "\x1b[K";
        }
        self.text
    }
}

/// `text` broken between its words into lines of at most `width` characters; a longer word gets
/// a line of its own.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    for word in text.split(' ') {
        let last = lines.last_mut().expect("starts with a line");
        if last.is_empty() {
            *last += word;
        } else if last.chars().count() + 1 + word.chars().count() <= width {
            *last += " ";
            *last += word;
        } else {
            lines.push(word.to_string());
        }
    }
    lines
}

/// `duration` in the unit that suits its length, such as "42 min".
pub fn span(duration: Duration) -> String {
    let seconds = duration.as_secs_f64();
    if seconds < 100.0 {
        format!("{seconds:.0} s")
    } else if seconds < 6000.0 {
        format!("{:.0} min", seconds / 60.0)
    } else if seconds < 48.0 * 3600.0 {
        format!("{:.1} h", seconds / 3600.0)
    } else {
        format!("{:.1} d", seconds / 86400.0)
    }
}

/// `bytes` in the unit that suits their number, such as "32 MiB".
fn size(bytes: u64) -> String {
    if bytes >= 1 << 30 {
        format!("{:.1} GiB", bytes as f64 / f64::from(1 << 30))
    } else if bytes >= 1 << 20 {
        format!("{} MiB", bytes >> 20)
    } else {
        format!("{} KiB", bytes >> 10)
    }
}

/// `part` as a percentage of `whole` (which isn't 0), rounded down, such as "34%"; with a decimal
/// under 10%, such as "0.5%", and as "<0.1%" under that, so that a little doesn't read as nothing.
fn share(part: u64, whole: u64) -> String {
    let percent = part as f64 * 100.0 / whole as f64;
    if part == 0 || percent >= 10.0 {
        format!("{}%", percent.floor())
    } else if percent >= 0.1 {
        format!("{:.1}%", (percent * 10.0).floor() / 10.0)
    } else {
        "<0.1%".to_string()
    }
}

/// `time` as the day of the week and the time of day here, such as "Thu 04:12".
fn clock(time: SystemTime) -> String {
    let seconds = time.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as libc::time_t;
    let mut parts: libc::tm = unsafe { std::mem::zeroed() };
    let mut text = [0u8; 32];
    unsafe { libc::localtime_r(&seconds, &mut parts) };
    let length = unsafe { libc::strftime(text.as_mut_ptr().cast(), text.len(), c"%a %H:%M".as_ptr(), &parts) };
    String::from_utf8_lossy(&text[..length]).into_owned()
}

/// The text of the status at `path`, and whether the scanner that wrote it still runs. A running
/// scanner holds a lock on the status that it published last (see `Status::publish`). Bytes that
/// aren't UTF-8 are replaced, which makes the status one that can't be parsed.
fn read_status(path: &Path) -> io::Result<(String, bool)> {
    loop {
        let mut file = fs::File::open(path)?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        // Shared, so that one viewer doesn't take another for the scanner. Our lock doesn't keep
        // the scanner from publishing, because the scanner locks only files that it has just made.
        let running = match file.try_lock_shared() {
            Ok(()) => false,
            Err(fs::TryLockError::WouldBlock) => true,
            Err(fs::TryLockError::Error(error)) => return Err(error),
        };
        // A status that we could lock, and that has lost its name, was replaced after we opened
        // it; the newer one is read instead.
        if running || file.metadata()?.nlink() > 0 {
            return Ok((String::from_utf8_lossy(&bytes).into_owned(), running));
        }
    }
}

/// What there is to draw.
struct Seen {
    host: String,
    /// Frames per memory block.
    block_frames: u64,
    /// The index of each memory block, online or not, in address order.
    blocks: Vec<u64>,
    /// The RAM that the kernel has (MemTotal), in bytes.
    total: u64,
    /// What the scanner last published; None if that is nothing, or nothing that this version
    /// of dimmscrub can read.
    status: Option<Status>,
    /// Whether the scanner has published a status that this version of dimmscrub can't read.
    foreign: bool,
    /// Whether the scanner that published `status` is still running.
    running: bool,
    /// The frames tested so far in the pass that `status` tells of.
    tested: Coverage,
    /// The frames of the window that the scanner's last scan began on.
    window: Coverage,
}

impl Seen {
    /// What the scanner has published, and the machine's memory blocks. Fails only where the
    /// status is there but can't be read or locked, or where the kernel doesn't tell of memory
    /// blocks, or of its host name. Whatever the scanner hasn't published is taken as empty.
    fn read() -> io::Result<Seen> {
        // Read before the frames, which the scanner writes first: frames older than the status
        // could show a window in the step of the next one.
        let (text, running) = match read_status(Path::new(STATUS_FILE)) {
            Ok((text, running)) => (Some(text), running),
            Err(error) if error.kind() == io::ErrorKind::NotFound => (None, false),
            Err(error) => return Err(io::Error::new(error.kind(), format!("{STATUS_FILE}: {error}"))),
        };
        let status = text.as_deref().and_then(Status::parse);
        // A scanner holds the lock for a moment after it publishes that it has stopped.
        let running = running && status.as_ref().is_some_and(|status| status.step != Step::Stopped);
        let frames = |file: &str| Coverage::from_bytes(&fs::read(file).unwrap_or_default());
        Ok(Seen {
            host: read_trimmed("/proc/sys/kernel/hostname")?,
            // Before the blocks, because its error names what a kernel without memory blocks lacks.
            block_frames: block_size()? / PAGE as u64,
            blocks: all_blocks()?.iter().map(|block| block.index).collect(),
            total: meminfo("MemTotal"),
            foreign: text.is_some() && status.is_none(),
            status,
            running,
            tested: frames(TESTED_FILE),
            window: frames(WINDOW_FILE),
        })
    }
}

/// What each character of the map means, and its style, in two groups: what the pass has done
/// with a cell, and what the scanner is doing there now. `restarted` adds the character that
/// only a pass continued by a restart has.
fn legend(restarted: bool) -> [Vec<(&'static str, &'static str, &'static str)>; 2] {
    let mut pass = vec![
        ("█ ▓ ▒", GREEN, "tested: all of the cell, half or more, less"),
        ("x", DIM, "not tested"),
        ("░", DIM, "not reached yet"),
        ("B", ALARM, "flip since the scanner started"),
    ];
    if restarted {
        pass.push(("?", DIM, "visited before the restart"));
    }
    let now = vec![
        ("W", YELLOW, "being written"),
        ("H", CYAN, "held"),
        ("R", MAGENTA, "being compared"),
        ("w h r", PLAIN, "the same, in under half of the cell"),
        (":", BOLD, "also in window"),
    ];
    [pass, now]
}

/// How to draw the map's cell for `cell`: its character (see `legend`) and its style. `cell` is
/// a range of frames as counted along the memory blocks laid end to end, without the gaps
/// between them.
fn look(seen: &Seen, cell: Range<u64>) -> (char, &'static str) {
    let Some(status) = &seen.status else {
        return ('░', DIM);
    };
    // A scanner that has gone has left what it tested, and nothing in RAM.
    let scanning = match status.step {
        _ if !seen.running => None,
        Step::Writing => Some(('W', 'w', YELLOW)),
        Step::Holding => Some(('H', 'h', CYAN)),
        Step::Comparing => Some(('R', 'r', MAGENTA)),
        _ => None,
    };
    let mut frames = 0;
    let mut tested = 0;
    let mut in_window = 0;
    let mut flipped = false;
    let mut in_turn = false;
    // The frames of the window that the "Now" line names.
    let turn = status.next / PAGE as u64..status.next.saturating_add(status.window_bytes) / PAGE as u64;
    // The number of the cell's last frame.
    let mut last = 0;
    for position in cell.start / seen.block_frames..=(cell.end - 1) / seen.block_frames {
        let block = seen.blocks[position as usize];
        // The cell's part of this block, as frame numbers.
        let laid = position * seen.block_frames;
        let first = block * seen.block_frames + cell.start.max(laid) - laid;
        let end = block * seen.block_frames + cell.end.min(laid + seen.block_frames) - laid;
        frames += end - first;
        last = end - 1;
        tested += seen.tested.count(first..end);
        // Between scans, WINDOW_FILE still has the last scan's window.
        if scanning.is_some() {
            in_window += seen.window.count(first..end);
        }
        flipped |= status.flip_addresses.iter().any(|address| (first..end).contains(&(address / PAGE as u64)));
        in_turn |= first < turn.end && turn.start < end;
    }
    in_turn &= status.step != Step::Resting && seen.running;
    if flipped {
        return ('B', ALARM);
    }
    match scanning {
        Some((most, some, style)) if in_window > 0 => return (if in_window * 2 >= frames { most } else { some }, style),
        _ => {}
    }
    if tested == frames {
        ('█', GREEN)
    } else if tested * 2 >= frames {
        ('▓', GREEN)
    } else if tested > 0 {
        ('▒', GREEN)
    } else if in_turn {
        (':', BOLD)
    } else if last < status.first / PAGE as u64 {
        ('?', DIM)
    } else if last < status.next / PAGE as u64 {
        ('x', DIM)
    } else {
        ('░', DIM)
    }
}

/// What the lines under the map say at time `now`: for each, its label, its style, and its text.
fn facts(seen: &Seen, now: SystemTime) -> Vec<(&'static str, &'static str, String)> {
    let Some(status) = &seen.status else {
        return Vec::new();
    };
    let ahead = |time: SystemTime| time.duration_since(now).ok().filter(|left| !left.is_zero());
    let ago = |time: SystemTime| span(now.duration_since(time).unwrap_or_default());
    let resting = status.step == Step::Resting;
    // The scanner isn't at the pass any more, or not for now; then `status.since` says since when.
    let halted = resting || status.step == Step::Stopped;
    let mut facts = Vec::new();

    let window = format!("window {:#x}", status.next);
    let mut doing = match status.step {
        Step::Resting => "resting between passes".to_string(),
        Step::AwaitingIdle => format!("{window} has waited {} for the machine to be idle", ago(status.since)),
        Step::AwaitingMemory => format!("{window} has waited {} for the machine to have memory to spare", ago(status.since)),
        Step::Preparing => format!("{window}: claiming the frames that the kernel can empty"),
        Step::Writing => format!("{window}: writing pattern {} of 2 to its claimed frames", status.pattern),
        Step::Holding => format!("{window}: holding pattern {} of 2 in its claimed frames", status.pattern),
        Step::Comparing => format!("{window}: comparing its claimed frames with pattern {} of 2", status.pattern),
        Step::Releasing => format!("{window}: giving its claimed frames back"),
        Step::Stopped => "stopped".to_string(),
    };
    if !seen.running {
        // Whatever step a scanner was at when it was killed, it isn't at it now.
        doing = "the scanner isn't running".to_string();
    } else if let Some((until, left)) = status.until.and_then(|until| Some((until, ahead(until)?))) {
        doing += &match status.step {
            Step::Resting => format!("; pass {} starts {} (in {})", status.pass.saturating_add(1), clock(until), span(left)),
            Step::AwaitingIdle => format!("; it stops waiting for that {} (in {})", clock(until), span(left)),
            _ => format!("; {} left", span(left)),
        };
    }
    facts.push(("Now", PLAIN, doing));

    let mut pass = "none yet since the scanner started".to_string();
    if status.pass > 0 {
        let mut when = format!("started {} ({} ago)", clock(status.started), ago(status.started));
        if resting {
            when = format!("finished {}, after {}", clock(status.since), span(status.since.duration_since(status.started).unwrap_or_default()));
        }
        pass = format!("{}, {when}; {} of {} windows of {} visited", status.pass, status.visited, status.windows, size(status.window_bytes));
        if status.first > 0 {
            pass += &format!("; a restart continued it at {:#x}", status.first);
        }
    }
    facts.push(("Pass", PLAIN, pass));

    let bytes = seen.tested.frames() * PAGE as u64;
    let mut tested = format!("{} of {} ({})", size(bytes), size(seen.total.max(1)), share(bytes, seen.total.max(1)));
    if status.pass > 0 {
        // Whether the picture is of a pass that goes on is otherwise for the reader to work out.
        tested += &format!(" {} pass {}", if seen.running && !halted { "so far in" } else { "in" }, status.pass);
        if status.first > 0 {
            tested += ", since the restart";
        }
    }
    // How long this scanner has been at the pass, which a scanner that was killed leaves unknown.
    let counted = if halted { status.since } else { now }.duration_since(status.counted_since).unwrap_or_default();
    if bytes > 0 && counted >= Duration::from_secs(1) && (halted || seen.running) {
        tested += &format!(", at {}/h", size((bytes as f64 * 3600.0 / counted.as_secs_f64()) as u64));
    }
    facts.push(("Tested", PLAIN, tested));

    if status.pass > 0 && !halted && seen.running {
        let mut done = "not known before the first window is visited".to_string();
        if status.visited > 0 {
            let left = counted.mul_f64(status.windows.saturating_sub(status.visited) as f64 / status.visited as f64);
            done = format!("about {} (in {}) at this pass's pace so far", clock(now + left), span(left));
        }
        // With --within 0, a pass doesn't have a deadline.
        if status.deadline > status.started {
            done += &match ahead(status.deadline) {
                Some(left) => format!("; deadline {} (in {})", clock(status.deadline), span(left)),
                None => format!("; deadline {} ({} ago)", clock(status.deadline), ago(status.deadline)),
            };
        }
        facts.push(("Ends", PLAIN, done));
    }

    let mut machine = "not watched yet".to_string();
    if let Some(load) = &status.load {
        machine = format!("{} when last watched: {}", if load.idle { "idle" } else { "busy" }, load.text);
    }
    facts.push(("Machine", PLAIN, machine));

    if status.flips == 0 {
        facts.push(("Flips", PLAIN, "none since the scanner started".to_string()));
    } else {
        let latest: Vec<String> = status.flip_addresses.iter().rev().take(4).map(|address| format!("{address:#x}")).collect();
        facts.push(("Flips", RED, format!("{} since the scanner started, the latest at {}; see journalctl -u dimmscrub -p crit", status.flips, latest.join(", "))));
    }
    facts
}

/// The picture of `seen` at time `now`, as lines of at most `width` characters: `height` lines at
/// most, or more if `height` doesn't leave the map a row. `terminal` says whether the lines go
/// to a terminal.
fn draw(seen: &Seen, width: usize, height: usize, terminal: bool, now: SystemTime) -> Vec<String> {
    let row = || Row::new(width, terminal);
    let mut title = row();
    title.put(BOLD, "dimmscrub");
    title.put(PLAIN, &format!(" on {}", seen.host));
    if seen.foreign {
        title.put(RED, "  can't read what the scanner published: is it another version?");
    } else if seen.status.is_none() {
        title.put(RED, "  hasn't published anything: is the scanner running?");
    } else if !seen.running {
        title.put(RED, "  isn't running: this is what the scanner last published");
    }

    // The legend comes last: on a terminal too short for everything, it is what gets cut off.
    let mut below = Vec::new();
    for (label, style, text) in facts(seen, now) {
        for (number, line) in wrap(&text, width.saturating_sub(LABEL)).iter().enumerate() {
            let mut fact = row();
            fact.put(BOLD, &format!("{:<LABEL$}", if number == 0 { label } else { "" }));
            fact.put(style, line);
            below.push(fact);
        }
    }
    for group in legend(seen.status.as_ref().is_some_and(|status| status.first > 0)) {
        // Each group begins a row.
        below.push(row());
        for (characters, style, meaning) in group {
            let length = characters.chars().count() + 1 + meaning.chars().count();
            // An entry that doesn't fit after the row's other entries begins a row too.
            if below.last().is_some_and(|last| last.room < width && last.room < 3 + length) {
                below.push(row());
            }
            let last = below.last_mut().expect("the group's first row is there");
            if last.room < width {
                last.put(PLAIN, "   ");
            }
            last.put(style, characters);
            last.put(PLAIN, &format!(" {meaning}"));
        }
    }

    // The map gets the rows that the title, its own caption and the lines below it leave. Each
    // cell stands for as few frames (a power of two) as lets all of RAM fit in those rows. With
    // a power of two for the columns too, blocks (of the usual sizes) begin and end in the same
    // columns from row to row.
    let columns = 1 << width.saturating_sub(GUTTER).max(1).ilog2();
    let rows = height.saturating_sub(2 + below.len()).max(1);
    let frames = seen.blocks.len() as u64 * seen.block_frames;
    let mut cell_frames = 1;
    while frames.div_ceil(cell_frames) > (columns * rows) as u64 {
        cell_frames *= 2;
    }
    let mut caption = row();
    let block_bytes = seen.block_frames * PAGE as u64;
    caption.put(DIM, &format!("{} memory blocks of {}; each cell is {} of physical RAM", seen.blocks.len(), size(block_bytes), size(cell_frames * PAGE as u64)));

    let mut lines = vec![title.finish(), caption.finish()];
    let row_frames = columns as u64 * cell_frames;
    for start in (0..frames).step_by(row_frames as usize) {
        let mut line = row();
        let block = seen.blocks[(start / seen.block_frames) as usize];
        let address = (block * seen.block_frames + start % seen.block_frames) * PAGE as u64;
        line.put(DIM, &format!("{address:>#13x} "));
        for cell in (start..frames.min(start + row_frames)).step_by(cell_frames as usize) {
            let (character, style) = look(seen, cell..frames.min(cell + cell_frames));
            line.put(style, character.encode_utf8(&mut [0; 4]));
        }
        lines.push(line.finish());
    }
    lines.extend(below.into_iter().map(Row::finish));
    lines
}

/// The terminal's width and height in characters, if standard output is a terminal that knows
/// its size (one behind a serial line may not).
fn terminal_size() -> Option<(usize, usize)> {
    let mut size = libc::winsize { ws_row: 0, ws_col: 0, ws_xpixel: 0, ws_ypixel: 0 };
    if unsafe { libc::ioctl(1, libc::TIOCGWINSZ, &mut size) } != 0 || size.ws_col == 0 || size.ws_row == 0 {
        return None;
    }
    Some((usize::from(size.ws_col), usize::from(size.ws_row)))
}

/// Fails unless we are root, who alone may read what the scanner publishes.
fn require_root() -> io::Result<()> {
    if unsafe { libc::geteuid() } != 0 {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "only root may see what the scanner is doing: it tells physical frame numbers"));
    }
    Ok(())
}

/// Print the picture once. Fails unless we are root.
pub fn status() -> io::Result<()> {
    require_root()?;
    let size = terminal_size();
    let (width, height) = size.unwrap_or((80, 24));
    // On a terminal, the last line is left to the shell's prompt.
    let lines = draw(&Seen::read()?, width, height - 1, size.is_some(), SystemTime::now());
    let mut stdout = io::stdout().lock();
    for line in lines {
        match writeln!(stdout, "{line}") {
            // The reader, such as `head`, has all that it wanted.
            Err(error) if error.kind() == io::ErrorKind::BrokenPipe => break,
            result => result?,
        }
    }
    Ok(())
}

/// The terminal while the picture has it: without echo or line editing, showing its alternate
/// screen, the cursor hidden. Dropping this gives the terminal back as it was.
struct Terminal {
    settings: libc::termios,
}

impl Terminal {
    /// Fails unless standard input and standard output are terminals.
    fn take() -> io::Result<Terminal> {
        let mut settings: libc::termios = unsafe { std::mem::zeroed() };
        if !io::stdout().is_terminal() || unsafe { libc::tcgetattr(0, &mut settings) } != 0 {
            return Err(io::Error::other("watch needs a terminal; `dimmscrub status` prints the same picture once"));
        }
        let mut quiet = settings;
        quiet.c_lflag &= !(libc::ICANON | libc::ECHO);
        // A read gives each key as soon as it is pressed.
        quiet.c_cc[libc::VMIN] = 1;
        quiet.c_cc[libc::VTIME] = 0;
        if unsafe { libc::tcsetattr(0, libc::TCSANOW, &quiet) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let terminal = Terminal { settings };
        io::stdout().write_all(b"\x1b[?1049h\x1b[?25l")?;
        Ok(terminal)
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        unsafe { libc::tcsetattr(0, libc::TCSANOW, &self.settings) };
        let _ = io::stdout().write_all(b"\x1b[?25h\x1b[?1049l");
        let _ = io::stdout().flush();
    }
}

/// Handles SIGWINCH by doing nothing: a signal with a handler interrupts `poll`, so that `watch`
/// draws the picture in the terminal's new size at once.
extern "C" fn on_resize(_signal: libc::c_int) {}

/// What the line of keys under the picture of `seen` at time `now` says, and whether r is one of
/// the keys: it is while the scanner rests until a time that is still to come, and hasn't been
/// asked already. `asked` says whether RESCAN_FILE is there, which it is from a request until the
/// scanner takes it.
fn keys(seen: &Seen, asked: bool, now: SystemTime) -> (String, bool) {
    let resting = seen.running && seen.status.as_ref().is_some_and(|status| status.step == Step::Resting && status.until.is_some_and(|until| until > now));
    if resting && asked {
        ("q quits   the scanner has been asked to start the next pass now".to_string(), false)
    } else if resting {
        ("q quits   r starts the next pass now".to_string(), true)
    } else {
        ("q quits".to_string(), false)
    }
}

/// Show the picture on the terminal, drawn anew every second, until q is pressed or a signal
/// asks us to stop; r asks a resting scanner for its next pass at once. Fails unless we are root
/// and have a terminal.
pub fn watch() -> io::Result<()> {
    require_root()?;
    let _terminal = Terminal::take()?;
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = on_resize as extern "C" fn(libc::c_int) as usize;
    let status = unsafe { libc::sigaction(libc::SIGWINCH, &action, std::ptr::null_mut()) };
    assert_eq!(status, 0, "sigaction(SIGWINCH) failed");
    // Unlike io::stdin(), which reads ahead into a buffer that `poll` can't see, this reads only
    // what it is asked for.
    let mut input = fs::File::from(io::stdin().as_fd().try_clone_to_owned()?);
    while !STOP.load(Ordering::Relaxed) {
        let (width, height) = terminal_size().unwrap_or((80, 24));
        let seen = Seen::read()?;
        let now = SystemTime::now();
        let mut lines = draw(&seen, width, height - 1, true, now);
        lines.truncate(height - 1);
        let (text, may_ask) = keys(&seen, Path::new(RESCAN_FILE).exists(), now);
        let mut line = Row::new(width, true);
        line.put(DIM, &text);
        lines.push(line.finish());
        // Between the two ?2026 sequences, a terminal that knows them doesn't show a picture
        // that is half drawn.
        let picture = format!("\x1b[?2026h\x1b[H{}\x1b[J\x1b[?2026l", lines.join("\r\n"));
        let mut stdout = io::stdout().lock();
        stdout.write_all(picture.as_bytes())?;
        stdout.flush()?;
        let mut ready = libc::pollfd { fd: input.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        if unsafe { libc::poll(&mut ready, 1, 1000) } <= 0 {
            continue;
        }
        let mut pressed = [0u8; 64];
        let count = match input.read(&mut pressed) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            // A read that gives nothing, or fails for good, means that the terminal has hung up.
            Ok(0) | Err(_) => break,
            Ok(count) => count,
        };
        let pressed = &pressed[..count];
        // Before q, which may come in the same read.
        if may_ask && pressed.contains(&b'r') {
            // Several viewers may ask at once, and whichever file is there asks.
            let asked = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(RESCAN_FILE);
            if let Err(error) = asked {
                return Err(io::Error::new(error.kind(), format!("{RESCAN_FILE}: {error}")));
            }
        }
        if pressed.contains(&b'q') {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Four blocks of 8 frames, the last one after a gap, with a pass that is writing a window
    /// as long as a block, in block 2, and has found a flip in block 4.
    fn seen() -> Seen {
        let mut status = Status::new();
        status.pass = 1;
        status.window_bytes = 8 * PAGE as u64;
        status.next = 16 * PAGE as u64;
        status.windows = 4;
        status.visited = 2;
        status.step = Step::Writing;
        status.flips = 1;
        status.flip_addresses = vec![33 * PAGE as u64 + 8];
        let tested = (0..10).chain([32]).collect();
        let window = [9, 16, 17, 18].into_iter().collect();
        Seen { host: "host".to_string(), block_frames: 8, blocks: vec![0, 1, 2, 4], total: 32 * PAGE as u64, status: Some(status), foreign: false, running: true, tested, window }
    }

    /// The map that `draw` makes of `seen` where `columns` by `rows` cells fit, its rows joined
    /// by "|".
    fn map(seen: &Seen, columns: usize, rows: usize) -> String {
        let now = SystemTime::now();
        // A height of 0 still gets a map of one row; the other lines are the same at any height.
        let others = draw(seen, GUTTER + columns, 0, false, now).len() - 1;
        let lines = draw(seen, GUTTER + columns, others + rows, false, now);
        assert!(lines.len() <= others + rows, "{lines:?}");
        assert!(lines.iter().all(|line| line.chars().count() <= GUTTER + columns), "{lines:?}");
        // The map comes after the title and the caption.
        let cells = lines[2..lines.len() + 2 - others].iter().map(|line| line.chars().skip(GUTTER).collect());
        cells.collect::<Vec<String>>().join("|")
    }

    #[test]
    fn each_cell_shows_what_became_of_its_frames() {
        let mut seen = seen();
        assert_eq!(map(&seen, 8, 4), "████████|█Wxxxxxx|WWW:::::|█B░░░░░░");
        // The map takes a power of two of the columns.
        assert_eq!(map(&seen, 15, 4), map(&seen, 8, 4));
        // 4 frames to a cell.
        assert_eq!(map(&seen, 4, 2), "██wx|W:B░");
        // 16 frames to a cell, so each cell has two blocks; the second cell's are either side of
        // the gap.
        assert_eq!(map(&seen, 2, 1), "wB");
        let status = seen.status.as_mut().unwrap();
        status.flip_addresses.clear();
        status.step = Step::Holding;
        assert_eq!(map(&seen, 4, 2), "██hx|H:▒░");
        assert_eq!(map(&seen, 2, 1), "hh");
        // A scanner that has gone doesn't have claimed frames, nor a window that the "Now" line names.
        seen.running = false;
        assert_eq!(map(&seen, 4, 2), "██▓x|░░▒░");
        seen.running = true;
        // Between scans, the last window doesn't show.
        let status = seen.status.as_mut().unwrap();
        status.step = Step::AwaitingIdle;
        status.first = 16 * PAGE as u64;
        assert_eq!(map(&seen, 8, 4), "████████|██??????|::::::::|█░░░░░░░");
        // A window of half a block.
        let status = seen.status.as_mut().unwrap();
        status.first = 0;
        status.window_bytes = 4 * PAGE as u64;
        status.next = 20 * PAGE as u64;
        assert_eq!(map(&seen, 8, 4), "████████|██xxxxxx|xxxx::::|█░░░░░░░");
        let status = seen.status.as_mut().unwrap();
        status.step = Step::Resting;
        status.next = 40 * PAGE as u64;
        assert_eq!(map(&seen, 4, 2), "██▓x|xx▒x");
        seen.status = None;
        assert_eq!(map(&seen, 8, 4), "░░░░░░░░|░░░░░░░░|░░░░░░░░|░░░░░░░░");
    }

    #[test]
    fn the_facts_tell_the_step_and_the_pace() {
        let mut seen = seen();
        let now = SystemTime::now();
        let status = seen.status.as_mut().unwrap();
        status.counted_since = now - Duration::from_secs(3600);
        status.until = Some(now + Duration::from_secs(3));
        let facts = facts(&seen, now);
        let text = |label: &str| facts.iter().find(|fact| fact.0 == label).unwrap().2.clone();
        assert_eq!(text("Now"), "window 0x10000: writing pattern 1 of 2 to its claimed frames; 3 s left");
        assert_eq!(text("Tested"), "44 KiB of 128 KiB (34%) so far in pass 1, at 44 KiB/h");
        assert!(text("Ends").starts_with("about ") && text("Ends").ends_with(" (in 60 min) at this pass's pace so far"), "{}", text("Ends"));
        assert_eq!(text("Machine"), "not watched yet");
        assert_eq!(text("Flips"), "1 since the scanner started, the latest at 0x21008; see journalctl -u dimmscrub -p crit");
        // A scanner that was killed in the middle of a pass.
        seen.running = false;
        let facts = super::facts(&seen, now);
        assert_eq!(facts[0], ("Now", PLAIN, "the scanner isn't running".to_string()));
        assert_eq!(facts[2].2, "44 KiB of 128 KiB (34%) in pass 1");
        assert!(facts.iter().all(|fact| fact.0 != "Ends"));
        seen.running = true;
        // The pass ended 10 min ago, after 50 min, and the next one starts in 2 h.
        let status = seen.status.as_mut().unwrap();
        status.step = Step::Resting;
        status.visited = 4;
        status.started = now - Duration::from_secs(3600);
        status.since = now - Duration::from_secs(600);
        status.until = Some(now + Duration::from_secs(7200));
        let facts = super::facts(&seen, now);
        let text = |label: &str| facts.iter().find(|fact| fact.0 == label).unwrap().2.clone();
        assert!(text("Now").starts_with("resting between passes; pass 2 starts ") && text("Now").ends_with(" (in 2.0 h)"), "{}", text("Now"));
        assert!(text("Pass").starts_with("1, finished ") && text("Pass").ends_with(", after 50 min; 4 of 4 windows of 32 KiB visited"), "{}", text("Pass"));
        assert_eq!(text("Tested"), "44 KiB of 128 KiB (34%) in pass 1, at 52 KiB/h");
        assert!(facts.iter().all(|fact| fact.0 != "Ends"));
        // A restart continued the pass, and forgot what it had tested before.
        seen.status.as_mut().unwrap().first = 16 * PAGE as u64;
        let facts = super::facts(&seen, now);
        assert_eq!(facts[2].2, "44 KiB of 128 KiB (34%) in pass 1, since the restart, at 52 KiB/h");
    }

    #[test]
    fn r_is_offered_only_to_a_scanner_that_rests_until_a_set_time() {
        let mut seen = seen();
        let now = SystemTime::now();
        assert_eq!(keys(&seen, false, now), ("q quits".to_string(), false), "a pass is in progress");
        let status = seen.status.as_mut().unwrap();
        status.step = Step::Resting;
        assert!(!keys(&seen, false, now).1, "the rest's end isn't published yet");
        seen.status.as_mut().unwrap().until = Some(now);
        assert!(!keys(&seen, false, now).1, "the rest is over");
        seen.status.as_mut().unwrap().until = Some(now + Duration::from_secs(1));
        assert_eq!(keys(&seen, false, now), ("q quits   r starts the next pass now".to_string(), true));
        assert_eq!(keys(&seen, true, now), ("q quits   the scanner has been asked to start the next pass now".to_string(), false));
        seen.running = false;
        assert!(!keys(&seen, false, now).1);
        seen.status = None;
        assert!(!keys(&seen, false, now).1);
    }

    #[test]
    fn long_facts_go_on_in_the_next_line() {
        assert_eq!(wrap("a bc def", 4), ["a bc", "def"]);
        assert_eq!(wrap("abcdef g", 4), ["abcdef", "g"]);
        assert_eq!(wrap("", 4), [""]);
    }

    #[test]
    fn spans_and_sizes_take_the_unit_that_suits_them() {
        let spans = [(5, "5 s"), (600, "10 min"), (9000, "2.5 h"), (259200, "3.0 d")];
        for (seconds, text) in spans {
            assert_eq!(span(Duration::from_secs(seconds)), text);
        }
        assert_eq!([size(4096), size(32 << 20), size(3 << 29)], ["4 KiB", "32 MiB", "1.5 GiB"]);
        assert_eq!([share(0, 100), share(339, 61945), share(1, 100_000), share(1, 1000), share(99, 1000), share(1, 10), share(999, 1000)], ["0%", "0.5%", "<0.1%", "0.1%", "9.9%", "10%", "99%"]);
    }

    #[test]
    fn each_group_of_the_legend_begins_a_row() {
        let seen = seen();
        let starts = |width: usize| -> Vec<String> {
            let lines = draw(&seen, width, 40, false, SystemTime::now());
            lines.iter().filter(|line| line.starts_with('█') || line.starts_with('W')).map(|line| line.chars().take(1).collect()).collect()
        };
        assert_eq!(starts(200), ["█", "W"]);
        let lines = draw(&seen, 200, 40, false, SystemTime::now());
        assert!(lines.iter().any(|line| line.starts_with("█ ▓ ▒ tested") && line.ends_with("B flip since the scanner started")), "{lines:?}");
        assert!(lines.iter().any(|line| line.starts_with("W being written") && line.ends_with(": also in window")), "{lines:?}");
        // A narrow picture breaks the groups further, at entries.
        assert!(draw(&seen, 60, 40, false, SystemTime::now()).iter().all(|line| line.chars().count() <= 60));
        assert_eq!(starts(60), ["█", "W"]);
    }

    #[test]
    fn a_status_tells_of_a_running_scanner_until_its_writer_lets_go() {
        let file = std::env::temp_dir().join(format!("dimmscrub-status-{}", std::process::id()));
        let first = crate::replace(&file, b"first", true).unwrap();
        assert_eq!(read_status(&file).unwrap(), ("first".to_string(), true));
        // The scanner lets go of a status after a newer one has replaced it.
        let second = crate::replace(&file, b"second", true).unwrap();
        drop(first);
        assert_eq!(read_status(&file).unwrap(), ("second".to_string(), true));
        drop(second);
        assert_eq!(read_status(&file).unwrap(), ("second".to_string(), false));
        // Another viewer's lock doesn't make the scanner look alive.
        let viewer = fs::File::open(&file).unwrap();
        viewer.try_lock_shared().unwrap();
        assert_eq!(read_status(&file).unwrap(), ("second".to_string(), false));
        fs::remove_file(&file).unwrap();
    }
}
