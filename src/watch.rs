//! `dimmscrub watch` and `dimmscrub status`: a map of physical RAM that shows what the scanner has
//! tested in its pass and what it is testing now, drawn from what the scanner publishes in
//! STATUS_FILE, TESTED_FILE and WINDOW_FILE; or what an earlier pass did, from its `Record`.

use std::fs;
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::ops::{Range, RangeInclusive};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use super::{Coverage, MAX_FLIPS_LOGGED, MAX_FLIPS_PUBLISHED, PAGE, RESCAN_FILE, Record, SPEED_FILE, STATUS_FILE, STOP, Speed, Status, Step, TESTED_FILE, WINDOW_FILE, all_blocks, block_size, meminfo, recorded_passes, sixel};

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
const REVERSE: &str = "7";

/// The colors of the map's squares of pixels: each character of the map (see `look`) that has one,
/// and its color as red, green and blue in an SGR escape sequence. Every two colors are at least 9
/// apart, as the distance in OKLab times 100, also in simulations of three kinds of color
/// blindness; and so is ░ from the backgrounds of dark terminals.
const COLORS: [(char, &str); 10] = [
    ('█', "38;2;84;214;125"),
    ('▓', "38;2;3;152;43"),
    ('▒', "38;2;0;100;15"),
    ('x', "38;2;154;154;154"),
    ('░', "38;2;62;62;62"),
    ('B', "38;2;254;78;88"),
    ('W', "38;2;233;225;57"),
    ('H', "38;2;55;235;254"),
    ('R', "38;2;224;30;231"),
    (':', "38;2;255;255;255"),
];

/// How many pixels wide and high the map's squares can be.
const SIDES: RangeInclusive<usize> = 1..=16;

/// How many characters the map leaves at the start of each of its rows for the row's address,
/// unless an address needs more.
const GUTTER: usize = 14;

/// How many characters each fact above the map leaves at its start for its label.
const LABEL: usize = 9;

/// The column at which a line's second fact begins.
const SECOND: usize = 41;

/// How wide the picture is, in characters, before a line has room for a second fact.
const WIDE: usize = 80;

/// How many characters a fact that tells a time leaves for the time, before how far off it is.
const CLOCK: usize = 18;

/// How many characters the bar of the RAM tested has.
const BAR: usize = 20;

/// A part of a line: its style and its text.
type Piece = (&'static str, String);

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

    /// Add as much of each of `pieces` as fits.
    fn put_all(&mut self, pieces: &[Piece]) {
        for (style, text) in pieces {
            self.put(style, text);
        }
    }

    /// Add all of `pieces`, or if they don't fit, as much of them as fits before a "…".
    fn put_cut(&mut self, pieces: &[Piece]) {
        if length(pieces) <= self.room {
            self.put_all(pieces);
        } else if self.room > 0 {
            self.room -= 1;
            self.put_all(pieces);
            self.room += 1;
            self.put(PLAIN, "…");
        }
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

/// How many characters `pieces` have.
fn length(pieces: &[Piece]) -> usize {
    pieces.iter().map(|(_, text)| text.chars().count()).sum()
}

/// The fact that `label` is `value`, which is drawn in `style`.
fn fact(label: &str, style: &'static str, value: String) -> Vec<Piece> {
    vec![(BOLD, format!("{label:<0$} ", LABEL - 1)), (style, value)]
}

/// The "Pass" fact of the pass drawn, whose status is `status`, with `value` after its label: in
/// yellow while `seen` draws a pass from its record.
fn pass_fact(seen: &Seen, status: &Status, value: String) -> Vec<Piece> {
    let label = if status.pass > 0 { format!("Pass {}", status.pass) } else { "Pass".to_string() };
    let mut pass = fact(&label, PLAIN, value);
    if seen.record.is_some() {
        pass[0].0 = YELLOW;
        pass[1].0 = YELLOW;
    }
    pass
}

/// The fact that `label` is at the time that `clock` tells, with how far off that is, or what
/// came of it (`off`, drawn in `style`; may be empty).
fn timed(label: &str, clock: String, style: &'static str, off: String) -> Vec<Piece> {
    if off.is_empty() {
        return fact(label, PLAIN, clock);
    }
    let mut pieces = fact(label, PLAIN, format!("{clock:<CLOCK$}"));
    pieces.push((style, off));
    pieces
}

/// `fact` for a place of `room` characters: if all of it doesn't fit, its label and value
/// without what follows them (such as how far off a time is), and without spaces at the end.
fn fitting(fact: &[Piece], room: usize) -> Vec<Piece> {
    let mut pieces = fact.to_vec();
    if length(&pieces) > room && pieces.len() > 2 {
        pieces.truncate(2);
        let value = &mut pieces[1].1;
        value.truncate(value.trim_end().len());
    }
    pieces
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

/// `part` of `whole`, both in bytes, such as "98.0/124.4 GiB"; where another unit suits `part`,
/// such as "50 MiB/124.4 GiB", so that a little doesn't read as nothing.
fn pair(part: u64, whole: u64) -> String {
    let part = size(part);
    let whole = size(whole);
    match part.split_once(' ') {
        Some((number, unit)) if whole.ends_with(unit) => format!("{number}/{whole}"),
        _ => format!("{part}/{whole}"),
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

/// `time` as the time of day here, after the day of the week, such as "Thu 04:12", if `time` is
/// within 6 days of `now`, or else after the date, such as "2026-11-20 04:12".
fn clock(time: SystemTime, now: SystemTime) -> String {
    let distance = time.duration_since(now).or_else(|_| now.duration_since(time)).unwrap_or_default();
    let format = if distance < Duration::from_secs(6 * 86400) { c"%a %H:%M" } else { c"%Y-%m-%d %H:%M" };
    let seconds = time.duration_since(UNIX_EPOCH).unwrap_or_default().as_secs() as libc::time_t;
    let mut parts: libc::tm = unsafe { std::mem::zeroed() };
    let mut text = [0u8; 32];
    unsafe { libc::localtime_r(&seconds, &mut parts) };
    let length = unsafe { libc::strftime(text.as_mut_ptr().cast(), text.len(), format.as_ptr(), &parts) };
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
    /// Whether the scanner has been asked to start its next pass: RESCAN_FILE is there, which it
    /// is from a request until the scanner takes it.
    asked: bool,
    /// The speed that SPEED_FILE names: what a running scanner has been set to for its pass, or
    /// for the next one while it rests.
    speed: Speed,
    /// The frames tested so far in the pass that `status` tells of.
    tested: Coverage,
    /// The frames of the window that the scanner's last scan began on.
    window: Coverage,
    /// The numbers of the passes that the scanner keeps records of (see `Status::records`), in
    /// order, without those whose records can't be read.
    passes: Vec<u32>,
    /// Each pass that found flips, and how many, in the passes' order, as the records tell; for
    /// the scanner's current pass, the larger of the record's number and `status`'s, because
    /// either can be the first to tell of a flip.
    flipped: Vec<(u32, usize)>,
    /// The record of the pass to draw instead of the one that `status` tells of.
    record: Option<Record>,
}

/// More bytes than the status at the start of a pass's record takes; the frames that the pass
/// tested come after it, and can take megabytes.
const RECORD_STATUS_BYTES: u64 = 64 * 1024;

/// The status in the record of pass `number` in `directory`; None if there isn't one that this
/// version of dimmscrub can read, or it tells of another pass. Only the record's first
/// RECORD_STATUS_BYTES are read, so that a viewer can afford to read every record every second.
fn recorded_status(directory: &Path, number: u32) -> Option<Status> {
    let file = fs::File::open(directory.join(number.to_string())).ok()?;
    let mut text = String::new();
    // The `tested` line can take megabytes, and only its start is needed to know it.
    for line in io::BufReader::new(file.take(RECORD_STATUS_BYTES)).lines() {
        let line = line.ok()?;
        if line.starts_with("tested ") {
            break;
        }
        text += &line;
        text.push('\n');
    }
    let status = Status::parse(&text)?;
    (status.pass == number).then_some(status)
}

impl Seen {
    /// What the scanner has published, which passes have records, and the machine's memory
    /// blocks, with the record of pass `shown`, if that is given and there is one that can be
    /// read. Fails only where the status is there but can't be read or locked, or where the kernel
    /// doesn't tell of memory blocks. Whatever the scanner hasn't published is taken as empty.
    fn read(shown: Option<u32>) -> io::Result<Seen> {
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
        let tested = frames(TESTED_FILE);
        let window = frames(WINDOW_FILE);
        // Before the blocks, because its error names what a kernel without memory blocks lacks.
        let block_frames = block_size()? / PAGE as u64;
        let blocks: Vec<u64> = all_blocks()?.iter().map(|block| block.index).collect();
        let mut passes = Vec::new();
        let mut flipped = Vec::new();
        let mut record = None;
        if let Some(directory) = status.as_ref().and_then(|status| status.records.as_deref()) {
            for number in recorded_passes(directory) {
                // Left out, so that < and > go past it.
                let Some(recorded) = recorded_status(directory, number) else {
                    continue;
                };
                passes.push(number);
                if recorded.flips > 0 {
                    flipped.push((number, recorded.flips));
                }
            }
            let end = blocks.last().map_or(0, |index| (index + 1) * block_frames);
            record = shown.and_then(|number| Record::load(directory, number, end));
        }
        if let Some(status) = &status {
            match flipped.iter_mut().find(|(number, _)| *number == status.pass) {
                Some((_, count)) => *count = status.flips.max(*count),
                // No record is of a later pass than the scanner's current one, so this keeps the order.
                None if status.flips > 0 => flipped.push((status.pass, status.flips)),
                None => {}
            }
        }
        Ok(Seen {
            block_frames,
            blocks,
            total: meminfo("MemTotal"),
            foreign: text.is_some() && status.is_none(),
            status,
            running,
            asked: Path::new(RESCAN_FILE).exists(),
            speed: Speed::read(),
            tested,
            window,
            passes,
            flipped,
            record,
        })
    }

    /// The status of the pass to draw, and the frames that it tested: `record`'s, or else the
    /// scanner's.
    fn pass(&self) -> Option<(&Status, &Coverage)> {
        match &self.record {
            Some(record) => Some((&record.status, &record.tested)),
            None => Some((self.status.as_ref()?, &self.tested)),
        }
    }

    /// How many frames the memory blocks have.
    fn frames(&self) -> u64 {
        self.blocks.len() as u64 * self.block_frames
    }

    /// Whether the pass drawn is the one that the scanner is at now.
    fn live(&self) -> bool {
        self.running && self.record.is_none()
    }

    /// When the rest of a running scanner ends, and how long that is after `now`; None unless the
    /// scanner rests until a time that is still to come.
    fn rest(&self, now: SystemTime) -> Option<(SystemTime, Duration)> {
        let status = self.status.as_ref().filter(|status| self.running && status.step == Step::Resting)?;
        let until = status.until?;
        let left = until.duration_since(now).ok().filter(|left| !left.is_zero())?;
        Some((until, left))
    }

    /// The latest pass that has a record before pass `shown` (None for the scanner's current
    /// pass); None if there isn't one.
    fn earlier(&self, shown: Option<u32>) -> Option<u32> {
        let drawn = shown.or(self.status.as_ref().map(|status| status.pass))?;
        self.passes.iter().rev().copied().find(|&number| number < drawn)
    }

    /// The speed that a running scanner has been set to, if that is above Normal.
    fn raised(&self) -> Option<Speed> {
        (self.running && self.speed > Speed::Normal).then_some(self.speed)
    }

    /// The pass to draw after pass `shown`: the next that has a record, if that is before the
    /// scanner's current pass; None for the current pass.
    fn later(&self, shown: u32) -> Option<u32> {
        let current = self.status.as_ref()?.pass;
        self.passes.iter().copied().find(|&number| shown < number && number < current)
    }
}

/// The index in COLORS of the color of a square of pixels that stands for `character` of the map.
fn color(character: char) -> usize {
    // w, h and r tell how much of the cell is claimed, which the squares don't.
    let character = match character {
        'w' => 'W',
        'h' => 'H',
        'r' => 'R',
        other => other,
    };
    COLORS.iter().position(|(known, _)| *known == character).expect("each character of the map has a color")
}

/// The red, green and blue of each of COLORS.
fn palette() -> [[u8; 3]; COLORS.len()] {
    COLORS.map(|(_, style)| {
        let mut values = style.split(';').skip(2).map(|value| value.parse().expect("a color has numbers"));
        std::array::from_fn(|_| values.next().expect("a color has red, green and blue"))
    })
}

/// The legend under the map, on a picture `width` characters wide: what each character of the
/// map means, in two groups, each under its heading: what the pass has done with a cell, and what
/// the scanner is doing there now. `cell` is how much RAM a cell stands for, such as "128 MiB".
/// `side` is how many pixels wide and high the map's squares are, if its cells are squares of
/// pixels: the legend then has each square's color in place of the character. `terminal` says
/// whether the lines go to a terminal.
fn legend(width: usize, terminal: bool, cell: &str, side: Option<usize>) -> Vec<String> {
    let scale = match side {
        Some(side) => format!("{cell}/{side}x{side} px"),
        None => format!("{cell}/cell"),
    };
    let mut tested = vec![
        ("█", GREEN, "all"),
        ("▓", GREEN, "most"),
        ("▒", GREEN, "some"),
        ("x", DIM, "none"),
        ("░", DIM, "not reached"),
        ("B", ALARM, "flip"),
        (scale.as_str(), PLAIN, ""),
    ];
    let mut window = vec![
        ("W", YELLOW, "write"),
        ("H", CYAN, "hold"),
        ("R", MAGENTA, "compare"),
        ("w h r", PLAIN, "under half the cell"),
        (":", BOLD, "the rest"),
    ];
    if side.is_some() {
        // These squares have the colors of W, H and R.
        window.retain(|(characters, _, _)| *characters != "w h r");
        for (characters, style, meaning) in tested.iter_mut().chain(&mut window) {
            if !meaning.is_empty() {
                *style = COLORS[color(characters.chars().next().expect("an entry has a character"))].1;
                *characters = "█";
            }
        }
    }
    let mut lines = Vec::new();
    for (heading, entries) in [("Tested", tested), ("Window", window)] {
        let mut line = Row::new(width, terminal);
        line.put(BOLD, heading);
        // Whether the line has an entry.
        let mut begun = false;
        for (characters, style, meaning) in entries {
            let length = format!("{characters} {meaning}").trim_end().chars().count();
            // An entry that doesn't fit after the line's other entries begins a line.
            if begun && line.room < 2 + length {
                lines.push(line.finish());
                line = Row::new(width, terminal);
                line.put(PLAIN, &" ".repeat(heading.len()));
                begun = false;
            }
            line.put(PLAIN, if begun { "  " } else { " " });
            line.put(style, characters);
            if !meaning.is_empty() {
                line.put(PLAIN, &format!(" {meaning}"));
            }
            begun = true;
        }
        lines.push(line.finish());
    }
    lines
}

/// How to draw the map's cell for `cell`: its character (see `legend`) and its style. `cell` is
/// a range of frames as counted along the memory blocks laid end to end, without the gaps
/// between them.
fn look(seen: &Seen, cell: Range<u64>) -> (char, &'static str) {
    let (status, coverage) = seen.pass().expect("a map is of a pass");
    // A scanner that has gone has left what it tested, and nothing in RAM; so has an earlier pass.
    let scanning = match status.step {
        _ if !seen.live() => None,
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
    // The frames of the window that the scanner is at.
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
        tested += coverage.count(first..end);
        // Between scans, WINDOW_FILE still has the last scan's window.
        if scanning.is_some() {
            in_window += seen.window.count(first..end);
        }
        flipped |= status.flip_addresses.iter().any(|address| (first..end).contains(&(address / PAGE as u64)));
        in_turn |= first < turn.end && turn.start < end;
    }
    in_turn &= status.step != Step::Resting && seen.live();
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
    } else if last < status.next / PAGE as u64 {
        ('x', DIM)
    } else {
        ('░', DIM)
    }
}

/// How many hex digits, with the "0x", the address of RAM's last frame takes. No row of the map
/// starts above that frame, so every row's address fits in as many characters.
fn address_length(seen: &Seen) -> usize {
    let last = seen.blocks.last().map_or(0, |block| ((block + 1) * seen.block_frames - 1) * PAGE as u64);
    format!("{last:#x}").len()
}

/// How many characters the map leaves at the start of each of its rows, for the row's `address`.
fn gutter(seen: &Seen) -> usize {
    GUTTER.max(address_length(seen) + 1)
}

/// The address of the frame at `position`, as counted along the memory blocks laid end to end, as
/// wide as the map's gutter: right-aligned, and then a space. Every address has as many hex digits
/// as that of RAM's last frame, whatever the size of the map.
fn address(seen: &Seen, position: u64) -> String {
    let block = seen.blocks[(position / seen.block_frames) as usize];
    let address = (block * seen.block_frames + position % seen.block_frames) * PAGE as u64;
    let digits = format!("{address:#0length$x}", length = address_length(seen));
    format!("{digits:>width$} ", width = gutter(seen) - 1)
}

/// How to lay out RAM as a map in at most `rows` rows of at most `columns` cells: how many columns
/// it has, and how many frames each cell stands for, as few as lets all of RAM fit. Both are powers
/// of two, so that blocks (of the usual sizes) begin and end in the same columns from row to row.
fn layout(seen: &Seen, columns: usize, rows: usize) -> (usize, u64) {
    assert!(columns > 0 && rows > 0, "a map has a cell");
    let columns = 1 << columns.ilog2();
    let mut cell_frames = 1;
    while seen.frames().div_ceil(cell_frames) > (columns * rows) as u64 {
        cell_frames *= 2;
    }
    (columns, cell_frames)
}

/// The map of `seen`: `rows` rows at most, each of at most `width` characters and starting with
/// the address of its first cell; and how many frames each cell stands for (see `layout`).
/// `terminal` says whether the rows go to a terminal.
fn map(seen: &Seen, width: usize, rows: usize, terminal: bool) -> (Vec<String>, u64) {
    let (columns, cell_frames) = layout(seen, width.saturating_sub(gutter(seen)).max(1), rows);
    let frames = seen.frames();
    let mut lines = Vec::new();
    let row_frames = columns as u64 * cell_frames;
    for start in (0..frames).step_by(row_frames as usize) {
        let mut line = Row::new(width, terminal);
        line.put(DIM, &address(seen, start));
        for cell in (start..frames.min(start + row_frames)).step_by(cell_frames as usize) {
            let (character, style) = look(seen, cell..frames.min(cell + cell_frames));
            line.put(style, character.encode_utf8(&mut [0; 4]));
        }
        lines.push(line.finish());
    }
    (lines, cell_frames)
}

/// How to draw the map in squares of pixels.
#[derive(Clone, Copy)]
struct Squares {
    /// How many pixels wide and high a square is, unless there is less room.
    side: usize,
    /// How many pixels wide and high a character of the terminal is.
    character: (usize, usize),
    /// How many pixels wide and high an image can be, if the terminal has told.
    limit: Option<(usize, usize)>,
}

/// The map as an image, and the characters beside it.
#[derive(PartialEq)]
struct Image {
    place: Place,
    /// The escape sequence that draws the image at the cursor.
    sixels: String,
}

/// What is the same for two images only if the second one leaves nothing of the first to be seen,
/// and the characters beside them are the same too.
#[derive(PartialEq)]
struct Place {
    /// The line, counted from 0, that the image's top is at.
    line: usize,
    /// The characters to the left of the image, on each line that it is in the place of, at least
    /// in part.
    beside: Vec<String>,
    /// The column, counted from 0, that its left edge is at.
    column: usize,
    /// How many pixels wide and high it is.
    size: (usize, usize),
    /// How many pixels wide and high its squares are.
    side: usize,
    /// How many squares it has. Its last row can have fewer than the others.
    count: usize,
}

impl Place {
    /// The lines, counted from 0, that the image is in the place of, at least in part.
    fn lines(&self) -> Range<usize> {
        self.line..self.line + self.beside.len()
    }
}

/// The map of `seen` in `squares` instead of characters, in the place of at most `rows` rows of
/// `width` characters, which is more than the gutter takes: the image, as if its first line were
/// the terminal's first; and how many frames each square stands for (see `layout`). A line beside
/// it has the address of the first square in the row of squares that the line's top is at, unless
/// the line above has that address already. `terminal` says whether the lines go to a terminal.
fn square_map(seen: &Seen, width: usize, rows: usize, terminal: bool, squares: Squares) -> (Image, u64) {
    let column = gutter(seen);
    assert!(width > column && rows > 0, "the map has room");
    let (character_width, character_height) = squares.character;
    let limit = squares.limit.unwrap_or((usize::MAX, usize::MAX));
    let room_width = ((width - column) * character_width).min(limit.0);
    // Some terminals fill up the image's last band, which mustn't reach the line under the map.
    let room_height = (rows * character_height).min(limit.1) / sixel::BAND * sixel::BAND;
    let side = squares.side.min(room_width).min(room_height);
    let (columns, cell_frames) = layout(seen, room_width / side, room_height / side);
    let frames = seen.frames();
    let cells: Vec<u8> = (0..frames).step_by(cell_frames as usize).map(|start| color(look(seen, start..frames.min(start + cell_frames)).0) as u8).collect();
    let square_rows = cells.len().div_ceil(columns);
    let size = (columns * side, square_rows * side);
    let mut beside = Vec::new();
    // The row of squares whose address comes next.
    let mut next = 0;
    for line in 0..size.1.next_multiple_of(sixel::BAND).div_ceil(character_height) {
        let row = line * character_height / side;
        // No wider than the gutter, because clearing the rest of the line would clear the image.
        let mut text = Row::new(column, terminal);
        if (next..square_rows).contains(&row) {
            text.put(DIM, &address(seen, (row * columns) as u64 * cell_frames));
            next = row + 1;
        } else {
            text.put(PLAIN, &" ".repeat(column));
        }
        beside.push(text.finish());
    }
    let sixels = sixel::encode(&cells, columns, side, &palette());
    (Image { place: Place { line: 0, beside, column, size, side, count: cells.len() }, sixels }, cell_frames)
}

/// The fact of the flips that pass `status` of `seen` found, as wide as the picture (`width`
/// characters): their number, then the addresses of the latest of them, the latest first, as many
/// as fit; and at the right, each other pass that found flips, with their number, the earliest
/// passes left out if not all fit. The label is an alarm if any pass found a flip.
fn flips(seen: &Seen, status: &Status, width: usize) -> Vec<Piece> {
    let mut others: Vec<String> = seen.flipped.iter().filter(|(number, _)| *number != status.pass).map(|(number, count)| format!("{count} in pass {number}")).collect();
    // For the scanner's pass, `seen.flipped` may know of a flip before the status does.
    let known = seen.flipped.iter().find(|(number, _)| *number == status.pass).map_or(0, |&(_, count)| count);
    let count = status.flips.max(known);
    let alarming = count > 0 || !others.is_empty();
    let mut pieces = vec![
        (if alarming { ALARM } else { BOLD }, "Flips".to_string()),
        (PLAIN, " ".repeat(LABEL - 5)),
        (if count > 0 { RED } else { PLAIN }, count.to_string()),
    ];
    let latest: Vec<String> = status.flip_addresses.iter().rev().map(|address| format!("{address:#x}")).collect();
    let room = width.saturating_sub(length(&pieces) + 2);
    // The other passes leave room for the pass's latest address.
    let kept = latest.first().map_or(0, |address| "  at ".len() + address.len());
    let mut right = (RED, others.join("   "));
    while !others.is_empty() && right.1.chars().count() > room.saturating_sub(kept) {
        others.remove(0);
        right.1 = format!("… {}", others.join("   ")).trim_end().to_string();
    }
    // So that a 0 is known to be of every pass that has a record.
    let recorded = seen.passes.iter().filter(|&&number| number != status.pass).count();
    if !alarming && recorded > 0 {
        right = (DIM, format!("0 in {recorded} other recorded pass{}", if recorded == 1 { "" } else { "es" }));
    }
    let mut room = room.saturating_sub(right.1.chars().count());
    if right.1.is_empty() {
        room += 2;
    }
    let mut addresses = String::new();
    for address in latest {
        let next = format!("{}{address}", if addresses.is_empty() { "  at " } else { " " });
        if next.len() > room {
            break;
        }
        room -= next.len();
        addresses += &next;
    }
    pieces.push((RED, addresses));
    if !right.1.is_empty() {
        pieces.push((PLAIN, " ".repeat(room + 2)));
        pieces.push(right);
    }
    pieces
}

/// The facts above the map at time `now`, on a picture `width` characters wide: for each line,
/// its first fact and, if the line has a place for one, its second, which may be empty.
/// "Scanner", "Machine", "Next" and "Speed" tell of the scanner; the others, of the pass drawn
/// (see `Seen::pass`).
fn facts(seen: &Seen, width: usize, now: SystemTime) -> Vec<(Vec<Piece>, Option<Vec<Piece>>)> {
    let Some(scanner) = &seen.status else {
        let mut said = format!("nothing published: {STATUS_FILE} doesn't exist");
        let mut check = "systemctl status dimmscrub";
        if seen.foreign {
            said = format!("can't read {STATUS_FILE}");
            check = "whether the scanner and this viewer are the same version of dimmscrub";
        }
        return vec![(fact("Scanner", RED, said), None), (fact("Check", DIM, check.to_string()), None)];
    };
    let (status, coverage) = seen.pass().expect("a status gives a pass to draw");
    let ahead = |time: SystemTime| time.duration_since(now).ok().filter(|left| !left.is_zero());
    let ago = |time: SystemTime| span(now.duration_since(time).unwrap_or_default());
    let clock = |time: SystemTime| clock(time, now);
    let recorded = seen.record.is_some();
    let resting = status.step == Step::Resting;
    // The scanner isn't at the pass any more, or not for now; then `status.since` says since when.
    let halted = resting || status.step == Step::Stopped;

    let (style, mut doing) = match scanner.step {
        Step::Stopped => (RED, format!("stopped {}", clock(scanner.since))),
        // Whatever step a scanner was at when it was killed, it isn't at it now.
        _ if !seen.running => (RED, "not running".to_string()),
        Step::Resting => (PLAIN, "resting".to_string()),
        Step::AwaitingIdle => (YELLOW, "waiting for idle".to_string()),
        Step::AwaitingMemory => (YELLOW, "waiting for memory".to_string()),
        Step::Preparing => (PLAIN, "claiming".to_string()),
        Step::Writing => (YELLOW, format!("writing pattern {}", scanner.pattern)),
        Step::Holding => (CYAN, format!("holding pattern {}", scanner.pattern)),
        Step::Comparing => (MAGENTA, format!("comparing pattern {}", scanner.pattern)),
        Step::Releasing => (PLAIN, "releasing".to_string()),
    };
    let waiting = matches!(scanner.step, Step::AwaitingIdle | Step::AwaitingMemory);
    if seen.running && scanner.step != Step::Resting {
        if let Some(left) = scanner.until.and_then(ahead) {
            // A window that waits for the machine to be idle is scanned as soon as it is.
            doing += &format!("  {} {}", span(left), if scanner.step == Step::AwaitingIdle { "at most" } else { "left" });
        } else if waiting {
            doing += &format!("  {} so far", ago(scanner.since));
        }
    }
    // Which pass the scanner is at is otherwise the "Pass" line's to say.
    let mut does = fact("Scanner", PLAIN, if recorded { format!("pass {}: ", scanner.pass) } else { String::new() });
    does.push((style, doing));
    let mut beside = Vec::new();
    if let Some((until, left)) = seen.rest(now) {
        beside = timed("Next", clock(until), PLAIN, format!("in {}", span(left)));
        if seen.asked {
            beside = fact("Next", PLAIN, "asked to start now".to_string());
        }
    } else if seen.running && scanner.step != Step::Resting && let Some(load) = &scanner.load {
        // Measured during the pass: after it, the measurement is old.
        let keeps_waiting = scanner.step == Step::AwaitingIdle && !load.idle;
        beside = fact("Machine", if keeps_waiting { YELLOW } else { PLAIN }, load.text.clone());
    }

    let mut progress = "none yet".to_string();
    if status.pass > 0 {
        // The window that the pass is at, as counted since a restart, if one continued the pass.
        let window = format!("window {}/{}", status.visited.saturating_add(1), status.windows);
        // The highest speed that the pass went at. While the scanner is at work on the pass, the
        // line doesn't have room for it, and "Speed" tells the speed of the moment.
        let mut speed = String::new();
        if status.fastest > Speed::Normal && (halted || !seen.live()) {
            speed = format!(", sped up to {}", status.fastest.name());
        }
        progress = match (recorded, resting) {
            (_, true)      => format!("ended{speed}"),
            (true, false)  => format!("never finished{speed}"),
            // A scanner that stops during the rest after a pass says that it stopped, not that it rests.
            (false, false) if status.visited >= status.windows => format!("visited all {} windows{speed}", status.windows),
            (false, false) if status.first > 0 => format!("{window} since restart{speed}"),
            (false, false) => format!("{window}  {:#x}{speed}", status.next),
        };
    }
    let pass = pass_fact(seen, status, progress);

    // How long this scanner has been at the pass, which a scanner that was killed leaves unknown.
    let counted = if halted { status.since } else { now }.duration_since(status.counted_since).unwrap_or_default();
    // "Started", "Ends" or "Ended", and "Deadline", in places of their own: those that the pass
    // has.
    let mut times: [Vec<Piece>; 3] = Default::default();
    if status.pass > 0 {
        let mut since = String::new();
        if !halted && !recorded {
            since = format!("{} ago", ago(status.started));
        }
        times[0] = timed("Started", clock(status.started), PLAIN, since);
        if resting {
            let took = status.since.duration_since(status.started).unwrap_or_default();
            times[1] = timed("Ended", clock(status.since), PLAIN, format!("took {}", span(took)));
        } else if seen.live() && !halted && status.visited > 0 {
            // A guess from the pass's pace so far.
            let left = counted.mul_f64(status.windows.saturating_sub(status.visited) as f64 / status.visited as f64);
            let mut ends = timed("Ends", clock(now + left), PLAIN, format!("in {}", span(left)));
            // The "~" that marks a guess takes the space after the label, so that the clock lines
            // up with the others.
            ends[0].1.pop();
            ends.insert(1, (PLAIN, "~".to_string()));
            times[1] = ends;
        }
        if let Some(deadline) = status.deadline {
            let late = |by: Duration| (YELLOW, format!("{} late", span(by)));
            // What came of the deadline of a pass that has stopped, the scanner's next start tells.
            let mut kept = (PLAIN, String::new());
            if resting {
                kept = (PLAIN, "met".to_string());
                if let Ok(by) = status.since.duration_since(deadline) && !by.is_zero() {
                    kept = late(by);
                }
            } else if seen.live() {
                kept = match ahead(deadline) {
                    Some(left) => (PLAIN, format!("in {}", span(left))),
                    None => late(now.duration_since(deadline).unwrap_or_default()),
                };
            }
            times[2] = timed("Deadline", clock(deadline), kept.0, kept.1);
        }
    }
    let [started, end, deadline] = times;

    let bytes = coverage.frames() * PAGE as u64;
    let total = seen.total.max(1);
    let filled = ((bytes as u128 * BAR as u128 / total as u128) as usize).min(BAR);
    let mut tested = fact("Tested", GREEN, "█".repeat(filled));
    tested.push((DIM, "░".repeat(BAR - filled)));
    tested.push((BOLD, format!("  {}", share(bytes, total))));
    let mut amounts = format!("{:LABEL$}{}", "", pair(bytes, total));
    let counted_bytes = status.counted_frames * PAGE as u64;
    if counted_bytes > 0 && counted >= Duration::from_secs(1) && (halted || seen.live()) {
        amounts += &format!("  {}/h", size((counted_bytes as f64 * 3600.0 / counted.as_secs_f64()) as u64));
    }

    // A scanner that isn't running doesn't have a speed.
    let mut speed = fact("Speed", PLAIN, String::new());
    if let Some(raised) = seen.raised() {
        speed = fact("Speed", YELLOW, format!("{}: {}", raised.name(), raised.skips()));
    } else if seen.running {
        speed = fact("Speed", PLAIN, Speed::Normal.name());
    }

    vec![
        (flips(seen, status, width), None),
        (does, Some(beside)),
        (speed, None),
        (pass, Some(started)),
        (tested, Some(end)),
        (vec![(PLAIN, amounts)], Some(deadline)),
    ]
}

/// The facts about `seen` at time `now` (see `facts`), as lines of at most `width` characters;
/// at a given width, as many lines whatever a scanner that published a status does, so that the
/// map below them doesn't move. From WIDE characters, a line's second fact is beside its first
/// one; under WIDE, each place for a second fact is a line of its own after the first facts,
/// blank while the place is empty. A second fact that doesn't fit loses what follows its value
/// (see `fitting`), and then is cut short with "…". `terminal` is as `draw`'s.
fn fact_lines(seen: &Seen, width: usize, terminal: bool, now: SystemTime) -> Vec<String> {
    let facts = facts(seen, width, now);
    let mut lines = Vec::new();
    // The second facts that aren't beside their first ones.
    let mut after = Vec::new();
    for run in facts.chunk_by(|above, below| above.1.is_some() && below.1.is_some()) {
        // The lengths of the first and second facts of the lines that have both.
        let both: Vec<(usize, usize)> = run.iter().filter_map(|(first, second)| second.as_ref().filter(|second| !second.is_empty()).map(|second| (length(first), length(second)))).collect();
        // The second facts of adjacent lines start in one column: after the longest first fact
        // that has one beside it, or further left, where a second fact that fits whole beside its
        // first one would be cut there; a first fact that is longer leaves its second fact
        // further right.
        let mut column = both.iter().map(|(first, _)| first + 2).fold(SECOND, usize::max);
        for &(first, second) in &both {
            if first + 2 + second <= width {
                column = column.min(width - second);
            }
        }
        column = column.max(SECOND);
        for (first, second) in run {
            let mut line = Row::new(width, terminal);
            line.put_all(first);
            if let Some(second) = second {
                if width < WIDE {
                    let mut own = Row::new(width, terminal);
                    own.put_cut(&fitting(second, width));
                    after.push(own.finish());
                } else if !second.is_empty() {
                    let start = column.max(length(first) + 2);
                    line.put(PLAIN, &" ".repeat(start - length(first)));
                    line.put_cut(&fitting(second, width.saturating_sub(start)));
                }
            }
            lines.push(line.finish());
        }
    }
    lines.extend(after);
    lines
}

/// The picture of `seen` at time `now`, as lines of at most `width` characters: `height` lines at
/// most, or one more if `height` is 0; and the image that goes over them, if there are `squares` to
/// draw the map in, and room for them. `terminal` says whether the lines go to a terminal.
fn draw(seen: &Seen, width: usize, height: usize, terminal: bool, now: SystemTime, squares: Option<Squares>) -> (Vec<String>, Option<Image>) {
    let mut lines = fact_lines(seen, width, terminal, now);
    if seen.pass().is_none() {
        lines.truncate(height.max(1));
        return (lines, None);
    }
    let squares = squares.filter(|_| height > 0 && width > gutter(seen));
    // On a short picture, the map keeps a row: the legend is left out where it would leave the map
    // room for under 4 rows, and then the facts, from the last one.
    lines.truncate(height.saturating_sub(1));
    // As many lines as the legend can take: with a size as long as a cell's can be.
    let mut below = legend(width, terminal, "1023.0 GiB", squares.map(|squares| squares.side)).len();
    if height < lines.len() + below + 4 {
        below = 0;
    }
    let room = height.saturating_sub(lines.len() + below).max(1);
    let mut image = None;
    let (rows, cell_frames) = if let Some(squares) = squares {
        let (drawn, cell_frames) = square_map(seen, width, room, terminal, squares);
        let rows = drawn.place.beside.clone();
        image = Some(drawn);
        (rows, cell_frames)
    } else {
        map(seen, width, room, terminal)
    };
    let mut under = Vec::new();
    if below > 0 {
        under = legend(width, terminal, &size(cell_frames * PAGE as u64), image.as_ref().map(|image| image.place.side));
    }
    // A blank line above the map and another between the map and the legend, only in rows that
    // the map and the legend leave unused, so that the blank lines never make the cells larger.
    let mut blank = None;
    if !under.is_empty() && lines.len() + 1 + rows.len() + 1 + under.len() <= height {
        blank = Some(Row::new(width, terminal).finish());
    }
    lines.extend(blank.clone());
    if let Some(image) = &mut image {
        image.place.line = lines.len();
    }
    lines.extend(rows);
    lines.extend(blank);
    lines.extend(under);
    (lines, image)
}

/// `rows` of `lines` (all of them, if they are fewer) from line `offset`, or from the last line
/// that leaves `rows` of them, if `offset` is after it; and the number of that last line.
fn scrolled(lines: Vec<String>, offset: usize, rows: usize) -> (Vec<String>, usize) {
    let last = lines.len().saturating_sub(rows);
    (lines.into_iter().skip(offset.min(last)).take(rows).collect(), last)
}

/// In place of the map and the facts about the pass: the addresses at which the pass drawn found
/// flips (those that the scanner keeps), the latest first, in rows, from row `offset` or the last
/// row that fills the picture; and the number of that last row. The other arguments are `draw`'s;
/// on a short picture, the lines above and below the addresses give way to them.
fn flip_list(seen: &Seen, offset: usize, width: usize, height: usize, terminal: bool, now: SystemTime) -> (Vec<String>, usize) {
    // "Flips", "Scanner" and "Speed".
    let mut lines = fact_lines(seen, width, terminal, now);
    lines.truncate(3.min(height.saturating_sub(2)));
    let Some((status, _)) = seen.pass() else {
        return (lines, 0);
    };
    let line = |pieces: &[Piece]| {
        let mut line = Row::new(width, terminal);
        line.put_all(pieces);
        line.finish()
    };
    let count = status.flip_addresses.len();
    lines.push(line(&pass_fact(seen, status, format!("{count} address{} listed, the latest first", if count == 1 { "" } else { "es" }))));
    let mut below = vec![
        fact("Kept", PLAIN, format!("the latest {MAX_FLIPS_PUBLISHED} addresses; each scan of a window lists its first {MAX_FLIPS_LOGGED}")),
        fact("Journal", PLAIN, "journalctl -u dimmscrub -p crit".to_string()),
    ];
    // A short picture keeps a row of addresses rather than these.
    if height < lines.len() + below.len() + 1 {
        below.clear();
    }
    let addresses: Vec<String> = status.flip_addresses.iter().rev().map(|address| format!("{address:#x}")).collect();
    let rows = addresses.chunks((width / 16).max(1)).map(|row| line(&[(RED, row.iter().map(|address| format!("{address:<16}")).collect::<String>().trim_end().to_string())])).collect();
    let (rows, last) = scrolled(rows, offset, height.saturating_sub(lines.len() + below.len()).max(1));
    lines.extend(rows);
    lines.extend(below.iter().map(|pieces| line(pieces)));
    (lines, last)
}

/// What `help` tells: each label, its style, and what it means.
const HELP: [(&str, &str, &str); 29] = [
    ("Flips",   BOLD,  "wrong values that the pass read back; at the right, other passes' flips"),
    ("Scanner", BOLD,  "what dimmscrub does now: it claims a window of RAM, writes pattern 1,"),
    ("",        PLAIN, "holds it, compares it, does the same with pattern 2, and releases"),
    ("Machine", BOLD,  "the machine's load, as last measured in a hold or a wait, and its limit"),
    ("Next",    BOLD,  "when the next pass starts"),
    ("Speed",   BOLD,  "the scanner's speed, and what it skips until the pass ends; [ ] set it"),
    ("Pass",    BOLD,  "the pass drawn, and its window, as counted since a restart, if any"),
    ("Tested",  BOLD,  "RAM that the pass has tested, of the RAM that the machine has now"),
    ("Ends",    BOLD,  "a guess from the pass's pace so far"),
    ("",        PLAIN, ""),
    ("█ ▓ ▒",   GREEN, "the pass has tested all of the cell's RAM; half or more; some of it"),
    ("x",       DIM,   "the pass got past the cell, and couldn't claim any of it"),
    ("░",       DIM,   "the pass hasn't reached the cell yet"),
    ("B",       ALARM, "the pass found a flip at an address that f lists"),
    ("W H R",   BOLD,  "RAM that dimmscrub has claimed, and writes, holds or compares"),
    ("w h r",   BOLD,  "the same, in under half of the cell"),
    (":",       BOLD,  "the rest of the window that dimmscrub is at"),
    ("",        PLAIN, ""),
    ("f",       BOLD,  "the addresses of the pass's latest flips, in place of the map; or back"),
    ("< >",     BOLD,  "an earlier or a later pass, from its record; its Pass line is yellow"),
    ("l",       BOLD,  "the pass that dimmscrub is at"),
    ("r",       BOLD,  "start the next pass now, while dimmscrub rests"),
    ("[ ]",     BOLD,  "a lower or a higher speed until the pass ends: fast skips the wait"),
    ("",        PLAIN, "for idle; veryfast, the holds as well; speedrun, the pacing as well"),
    ("p",       BOLD,  "the map in squares of pixels, if the terminal shows sixels; or back"),
    ("- +",     BOLD,  "smaller or bigger squares, from 1x1 to 16x16 pixels"),
    ("j k",     BOLD,  "scroll down or up"),
    ("Ctrl-L",  BOLD,  "draw the picture again, if something else has written over it"),
    ("q",       BOLD,  "quit"),
];

/// In place of the picture: what its facts, the map's characters and the keys mean (HELP), as
/// `height` lines at most of at most `width` characters, from line `offset` or the last line that
/// fills the picture; and the number of that last line. `terminal` says whether the lines go to
/// a terminal.
fn help(offset: usize, width: usize, height: usize, terminal: bool) -> (Vec<String>, usize) {
    let line = |&(label, style, meaning): &(&str, &'static str, &str)| {
        let mut line = Row::new(width, terminal);
        line.put(style, label);
        if !meaning.is_empty() {
            line.put(PLAIN, &format!("{:1$}{meaning}", "", LABEL.saturating_sub(label.chars().count())));
        }
        line.finish()
    };
    scrolled(HELP.iter().map(line).collect(), offset, height.max(1))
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

/// Print the picture once, and where the flips are logged, if any pass found one. Fails unless we
/// are root.
pub fn status() -> io::Result<()> {
    require_root()?;
    let size = terminal_size();
    let (width, height) = size.unwrap_or((80, 24));
    let seen = Seen::read(None)?;
    let journal = !seen.flipped.is_empty();
    // On a terminal, the last line is left to the shell's prompt.
    let (mut lines, _) = draw(&seen, width, height.saturating_sub(1 + usize::from(journal)), size.is_some(), SystemTime::now(), None);
    if journal {
        let mut line = Row::new(width, size.is_some());
        line.put_all(&fact("Journal", PLAIN, "journalctl -u dimmscrub -p crit".to_string()));
        lines.push(line.finish());
    }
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
        // With FLUSH, what the terminal has answered and we haven't read isn't left to the shell.
        unsafe { libc::tcsetattr(0, libc::TCSAFLUSH, &self.settings) };
        let _ = io::stdout().write_all(b"\x1b[?25h\x1b[?1049l");
        let _ = io::stdout().flush();
    }
}

/// Whether `watch` has to draw all of its picture, because the terminal may have changed its size,
/// or lost the picture.
static REDRAW: AtomicBool = AtomicBool::new(true);

/// Handles SIGWINCH, and SIGCONT, before which the shell may have written on the terminal. A signal
/// with a handler also interrupts `poll`, so that `watch` draws at once.
extern "C" fn on_redraw(_signal: libc::c_int) {
    REDRAW.store(true, Ordering::Relaxed);
}

/// What the terminal sent.
#[derive(Debug, PartialEq)]
enum Input {
    /// A key by itself, as its byte.
    Key(u8),
    /// An escape sequence that began with ESC [, without these two: an arrow key, for one, or an
    /// answer to QUESTIONS.
    Csi(Vec<u8>),
}

/// Where the bytes that the terminal sends are in an escape sequence. An arrow key, for one,
/// sends ESC [ A, whose [ and A aren't keys that anyone pressed.
#[derive(Default, PartialEq)]
enum Escape {
    #[default]
    Outside,
    /// After ESC.
    Begun,
    /// After ESC [ and these bytes, until the sequence's last byte, which is one from @ to ~.
    Csi(Vec<u8>),
    /// After ESC O, which one more byte follows.
    Ss3,
}

impl Escape {
    /// Take the next byte that the terminal sent. Returns what it completes: a key, which is a
    /// byte outside any escape sequence, or a sequence that began with ESC [. The other sequences
    /// are dropped.
    fn take(&mut self, byte: u8) -> Option<Input> {
        match (std::mem::take(self), byte) {
            // Wherever it comes: some terminals send Alt with an arrow key as ESC ESC [ A.
            (_, 0x1b) => *self = Escape::Begun,
            (Escape::Begun, b'[') => *self = Escape::Csi(Vec::new()),
            (Escape::Begun, b'O') => *self = Escape::Ss3,
            (Escape::Csi(mut text), byte) => {
                // No sequence that we know is longer.
                if text.len() < 64 {
                    text.push(byte);
                }
                if (0x40..=0x7e).contains(&byte) {
                    return Some(Input::Csi(text));
                }
                *self = Escape::Csi(text);
            }
            (Escape::Outside, byte) => return Some(Input::Key(byte)),
            (Escape::Begun | Escape::Ss3, _) => {}
        }
        None
    }
}

/// Asks the terminal for its attributes (DA1), for how many pixels its characters have, and for how
/// large an image can be. A terminal answers in what it sends as input, if it knows the question.
const QUESTIONS: &str = "\x1b[c\x1b[16t\x1b[?2;1;0S";

/// What the terminal has answered to QUESTIONS.
#[derive(Default)]
struct Answers {
    /// Whether it shows sixels.
    sixels: bool,
    /// How many pixels wide and high its characters are.
    character: Option<(usize, usize)>,
    /// How many pixels wide and high an image can be.
    limit: Option<(usize, usize)>,
}

impl Answers {
    /// Take in `sequence` (see `Input::Csi`), if it is an answer.
    fn take(&mut self, sequence: &[u8]) {
        let text = String::from_utf8_lossy(sequence);
        // Two numbers with a semicolon between them.
        let pair = |text: &str| -> Option<(usize, usize)> {
            let (first, second) = text.split_once(';')?;
            Some((first.parse().ok()?, second.parse().ok()?))
        };
        if let Some(attributes) = text.strip_prefix('?').and_then(|rest| rest.strip_suffix('c')) {
            // The first is the kind of terminal, and 4 among the others is for sixels.
            self.sixels = attributes.split(';').skip(1).any(|attribute| attribute == "4");
        } else if let Some(size) = text.strip_prefix("6;").and_then(|rest| rest.strip_suffix('t')) {
            // A line has room for a band of sixels, and no font is larger than this.
            self.character = pair(size).filter(|(height, width)| (sixel::BAND..=1000).contains(height) && (1..=1000).contains(width)).map(|(height, width)| (width, height));
        } else if let Some(size) = text.strip_prefix("?2;0;").and_then(|rest| rest.strip_suffix('S')) {
            // Some terminals may answer 0 for no limit.
            self.limit = pair(size).filter(|(width, height)| width.min(height) >= SIDES.end());
        }
    }

    /// How to draw squares `side` pixels wide and high on the terminal, if it can show them.
    fn squares(&self, side: usize) -> Option<Squares> {
        let character = self.character.filter(|_| self.sixels)?;
        Some(Squares { side, character, limit: self.limit })
    }
}

/// Where `watch` remembers its `Pixels`, as TOML. It is in root's home directory whatever HOME says,
/// because sudo can leave HOME the user's, and files of root's would be in the user's way there.
const PIXELS_FILE: &str = "/root/.config/dimmscrub/watch.toml";

/// How `watch` draws the map if the terminal shows sixels.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Pixels {
    /// Whether the map is in squares of pixels, and not in characters.
    on: bool,
    /// How many pixels wide and high the squares are: one of SIDES.
    side: usize,
}

impl Default for Pixels {
    fn default() -> Pixels {
        Pixels { on: false, side: 4 }
    }
}

impl Pixels {
    /// What `text` says, which is `to_toml`'s or was edited by hand; the default for what it
    /// doesn't say, or says wrongly.
    fn from_toml(text: &str) -> Pixels {
        let mut pixels = Pixels::default();
        for line in text.lines() {
            let line = line.split('#').next().unwrap_or_default();
            match line.split_once('=').map(|(key, value)| (key.trim(), value.trim())) {
                Some(("pixels", value)) => pixels.on = value == "true",
                Some(("pixel_size", value)) => {
                    if let Some(side) = value.parse().ok().filter(|side| SIDES.contains(side)) {
                        pixels.side = side;
                    }
                }
                _ => {}
            }
        }
        pixels
    }

    /// The contents of PIXELS_FILE that say this.
    fn to_toml(self) -> String {
        let Pixels { on, side } = self;
        format!("# `dimmscrub watch` writes this file whenever p, - or + changes how it draws the map.\npixels = {on}\npixel_size = {side}\n")
    }

    /// What PIXELS_FILE says; the default if it can't be read.
    fn read() -> Pixels {
        Pixels::from_toml(&fs::read_to_string(PIXELS_FILE).unwrap_or_default())
    }

    /// Write this to PIXELS_FILE all at once, so that a reader doesn't find half of it.
    fn write(self) -> io::Result<()> {
        // Named after this process, because another viewer may write at the same moment.
        let temporary = format!("{PIXELS_FILE}.{}", std::process::id());
        let directory = Path::new(PIXELS_FILE).parent().expect("the file is in a directory");
        let written = fs::create_dir_all(directory).and_then(|()| fs::write(&temporary, self.to_toml())).and_then(|()| fs::rename(&temporary, PIXELS_FILE));
        written.map_err(|error| io::Error::new(error.kind(), format!("{PIXELS_FILE}: not written, so the next watch won't draw the map as this one did: {error}")))
    }
}

/// What `watch` shows, as the keys have left it.
#[derive(Default)]
struct Shown {
    /// The earlier pass to draw instead of the scanner's current one.
    pass: Option<u32>,
    /// Whether the addresses of the pass's flips take the map's place.
    flips: bool,
    /// Whether the help takes the picture's place.
    help: bool,
    /// The line from which the addresses, or the help, are shown.
    offset: usize,
    pixels: Pixels,
}

impl Shown {
    /// Whether nothing is in the place of the map.
    fn map(&self) -> bool {
        !self.help && !self.flips
    }
}

/// What the terminal sends for Ctrl-L.
const CTRL_L: u8 = 0x0c;

/// An entry of the bar of keys: a key, or keys that go together, each with whether it does something
/// now; and the word for what they do.
type Entry = (Vec<(u8, bool)>, &'static str);

/// The bar of keys of `watch` under what it shows of `seen` at time `now` (`shown`). r does
/// something while the scanner rests until a time that is still to come, and hasn't been asked
/// already (`Seen::asked`); [ and ], while the scanner runs and there is a lower or a higher
/// speed; < and >, while there is a pass to go to (see `Seen::earlier` and `Seen::later`); j,
/// before line `last` of what scrolls; - and +, while the map is in squares of pixels that can be
/// smaller or bigger. `drawable` says whether there is a map, and the terminal can show it so.
fn keys(seen: &Seen, shown: &Shown, drawable: bool, last: usize, now: SystemTime) -> Vec<Entry> {
    // One place for the keys of the map and those of what scrolls in its place, so that all the
    // keys that can do something fit in 80 characters.
    let own = if drawable && shown.map() {
        (vec![(b'p', true), (b'-', shown.pixels.on && shown.pixels.side > *SIDES.start()), (b'+', shown.pixels.on && shown.pixels.side < *SIDES.end())], "Pixels")
    } else {
        (vec![(b'j', shown.offset < last), (b'k', shown.offset > 0)], "Scroll")
    };
    vec![
        (vec![(b'q', true)], "Quit"),
        // Before the others, so that a narrow terminal cuts them off rather than this.
        (vec![(b'r', seen.rest(now).is_some() && !seen.asked)], "Rescan"),
        (vec![(b'[', seen.raised().is_some()), (b']', seen.running && seen.speed < Speed::Speedrun)], "Speed"),
        (vec![(b'?', true)], if shown.help { "Back" } else { "Help" }),
        // As long as "Flips", so that the keys after it keep their places.
        (vec![(b'f', true)], if shown.flips { "Map  " } else { "Flips" }),
        (vec![(b'<', seen.earlier(shown.pass).is_some()), (b'>', shown.pass.is_some())], "Pass"),
        (vec![(b'l', shown.pass.is_some())], "Live"),
        own,
    ]
}

/// Show the picture on the terminal, drawn anew every second, until q is pressed or a signal
/// asks us to stop; r asks a resting scanner for its next pass at once; [ and ] set a running
/// scanner's speed a step lower or higher; < and > go to an earlier or later pass, and l to the
/// scanner's; f shows the addresses of the pass's flips in place of the map, and ? the help in
/// place of the picture, both of which j and k scroll; p draws the map in squares of pixels, and -
/// and + make these smaller or bigger, if the terminal shows sixels; Ctrl-L draws all of the
/// picture again. How p, - and + left the map is remembered in PIXELS_FILE. Fails unless we are
/// root and have a terminal, and at the end if that file couldn't be written.
pub fn watch() -> io::Result<()> {
    require_root()?;
    let _terminal = Terminal::take()?;
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    action.sa_sigaction = on_redraw as extern "C" fn(libc::c_int) as usize;
    for signal in [libc::SIGWINCH, libc::SIGCONT] {
        let status = unsafe { libc::sigaction(signal, &action, std::ptr::null_mut()) };
        assert_eq!(status, 0, "sigaction({signal}) failed");
    }
    // Unlike io::stdin(), which reads ahead into a buffer that `poll` can't see, this reads only
    // what it is asked for.
    let mut input = fs::File::from(io::stdin().as_fd().try_clone_to_owned()?);
    let mut shown = Shown { pixels: Pixels::read(), ..Shown::default() };
    // Whether PIXELS_FILE could be written when `shown.pixels` last changed.
    let mut remembered = Ok(());
    let mut escape = Escape::default();
    let mut answers = Answers::default();
    // The image that the terminal has.
    let mut image: Option<Image> = None;
    while !STOP.load(Ordering::Relaxed) {
        let redraw = REDRAW.swap(false, Ordering::Relaxed);
        let (width, height) = terminal_size().unwrap_or((80, 24));
        let seen = Seen::read(shown.pass)?;
        // A record that has been deleted, or can't be read, gives way to the current pass.
        if seen.record.is_none() {
            shown.pass = None;
        }
        let now = SystemTime::now();
        let squares = answers.squares(shown.pixels.side).filter(|_| seen.pass().is_some());
        let old = image.take();
        // What is shown, and the last line that it can be scrolled to.
        let (mut lines, last) = if shown.help {
            help(shown.offset, width, height - 1, true)
        } else if shown.flips {
            flip_list(&seen, shown.offset, width, height - 1, true, now)
        } else {
            let lines;
            (lines, image) = draw(&seen, width, height - 1, true, now, squares.filter(|_| shown.pixels.on));
            (lines, 0)
        };
        shown.offset = shown.offset.min(last);
        // The keys are on the terminal's last line.
        lines.resize_with(height - 1, || Row::new(width, true).finish());
        let bar = keys(&seen, &shown, squares.is_some(), last, now);
        let mut line = Row::new(width, true);
        for (keys, word) in &bar {
            // An entry that doesn't fit is left out, with those after it.
            if line.room < 2 * keys.len() + word.len() {
                break;
            }
            for &(key, works) in keys {
                // A key that does nothing now keeps its place.
                line.put(if works { REVERSE } else { DIM }, char::from(key).encode_utf8(&mut [0; 4]));
                line.put(PLAIN, " ");
            }
            let works = keys.iter().any(|&(_, works)| works);
            line.put(if works { PLAIN } else { DIM }, &format!("{word}  "));
        }
        lines.push(line.finish());
        let may_ask = bar.iter().any(|(keys, _)| keys.contains(&(b'r', true)));
        // Between the two ?2026 sequences, a terminal that knows them doesn't show a picture
        // whose text is half drawn. The lines fill the terminal, and each clears the rest of its
        // own, except those beside an image, which would clear a part of it.
        let mut picture = "\x1b[?2026h".to_string();
        let clear = redraw || old.as_ref().map(|image| &image.place) != image.as_ref().map(|image| &image.place);
        if clear {
            picture += "\x1b[2J";
        }
        // An image can take 100 KB, so one that is there isn't sent again; nor are the lines beside
        // it, because tmux drops an image when one of its lines is written.
        let kept = image.as_ref().filter(|image| !clear && old.as_ref() == Some(image));
        for (number, line) in lines.iter().enumerate() {
            if !kept.is_some_and(|image| image.place.lines().contains(&number)) {
                picture += &format!("\x1b[{}H{line}", number + 1);
            }
        }
        picture += "\x1b[?2026l";
        // At the second ?2026, tmux draws the lines written since the first one, over any image.
        if let Some(Image { place, sixels }) = image.as_ref().filter(|_| kept.is_none()) {
            picture += &format!("\x1b[{};{}H{sixels}", place.line + 1, place.column + 1);
        }
        if redraw {
            // The size of a character may have changed too.
            picture += QUESTIONS;
        }
        let mut stdout = io::stdout().lock();
        stdout.write_all(picture.as_bytes())?;
        stdout.flush()?;
        let mut ready = libc::pollfd { fd: input.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // A terminal sends an escape sequence all at once, so an ESC that nothing follows within
        // a moment was the Esc key, and the key after it is a key. (The same goes for ESC [, which
        // is Alt with [.) Of a longer sequence, the rest comes, if late on a slow connection.
        let patience = match &escape {
            Escape::Csi(text) if !text.is_empty() => 1000,
            Escape::Outside => 1000,
            _ => 100,
        };
        let status = unsafe { libc::poll(&mut ready, 1, patience) };
        if status == 0 {
            escape = Escape::Outside;
        }
        if status <= 0 {
            continue;
        }
        let mut pressed = [0u8; 64];
        let count = match input.read(&mut pressed) {
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            // A read that gives nothing, or fails for good, means that the terminal has hung up.
            Ok(0) | Err(_) => break,
            Ok(count) => count,
        };
        let mut keys = Vec::new();
        for &byte in &pressed[..count] {
            match escape.take(byte) {
                Some(Input::Key(key)) => keys.push(key),
                Some(Input::Csi(sequence)) => answers.take(&sequence),
                None => {}
            }
        }
        // Stepped from the speed as it is now, and not as the picture has it: since that was
        // drawn, the pass may have ended, or another viewer may have set a speed.
        let before = Speed::read();
        let mut speed = before;
        // Known since the picture was drawn, perhaps.
        let drawable = answers.squares(shown.pixels.side).is_some() && seen.pass().is_some();
        let pixels = shown.pixels;
        // Each in turn, so that keys pressed quickly all count.
        for &key in &keys {
            // Another pass's addresses are shown from the latest.
            if key == b'<' && let Some(earlier) = seen.earlier(shown.pass) {
                shown = Shown { pass: Some(earlier), offset: 0, ..shown };
            } else if key == b'>' && let Some(number) = shown.pass {
                shown = Shown { pass: seen.later(number), offset: 0, ..shown };
            } else if key == b'l' {
                shown = Shown { pass: None, offset: 0, ..shown };
            } else if key == b'f' {
                shown = Shown { flips: !shown.flips, help: false, offset: 0, ..shown };
            } else if key == b'?' {
                shown = Shown { help: !shown.help, offset: 0, ..shown };
            } else if key == b'j' {
                shown.offset = (shown.offset + 1).min(last);
            } else if key == b'k' {
                shown.offset = shown.offset.saturating_sub(1);
            } else if key == b'p' && drawable && shown.map() {
                shown.pixels.on = !shown.pixels.on;
            } else if key == b'-' && drawable && shown.map() && shown.pixels.on {
                shown.pixels.side = (shown.pixels.side - 1).max(*SIDES.start());
            // = is + without Shift on many keyboards.
            } else if (key == b'+' || key == b'=') && drawable && shown.map() && shown.pixels.on {
                shown.pixels.side = (shown.pixels.side + 1).min(*SIDES.end());
            } else if key == CTRL_L {
                REDRAW.store(true, Ordering::Relaxed);
            } else if (key == b'[' || key == b']') && seen.running {
                speed = speed.stepped(key == b']');
            }
        }
        if shown.pixels != pixels {
            remembered = shown.pixels.write();
        }
        if speed != before && let Err(error) = speed.write() {
            return Err(io::Error::new(error.kind(), format!("{SPEED_FILE}: {error}")));
        }
        // Before q, which may come in the same read.
        if may_ask && keys.contains(&b'r') {
            // Several viewers may ask at once, and whichever file is there asks.
            let asked = fs::OpenOptions::new().write(true).create(true).truncate(true).mode(0o600).open(RESCAN_FILE);
            if let Err(error) = asked {
                return Err(io::Error::new(error.kind(), format!("{RESCAN_FILE}: {error}")));
            }
        }
        if keys.contains(&b'q') {
            break;
        }
    }
    // Told only now, when the terminal shows it: nothing else depends on it.
    remembered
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
        status.counted_frames = 11;
        let tested = (0..10).chain([32]).collect();
        let window = [9, 16, 17, 18].into_iter().collect();
        Seen { block_frames: 8, blocks: vec![0, 1, 2, 4], total: 32 * PAGE as u64, status: Some(status), foreign: false, running: true, asked: false, speed: Speed::Normal, tested, window, passes: Vec::new(), flipped: Vec::new(), record: None }
    }

    /// The map of `seen` where `columns` by `rows` cells fit, its rows joined by "|".
    fn map(seen: &Seen, columns: usize, rows: usize) -> String {
        let (lines, _) = super::map(seen, GUTTER + columns, rows, false);
        assert!(lines.len() <= rows, "{lines:?}");
        assert!(lines.iter().all(|line| line.chars().count() <= GUTTER + columns), "{lines:?}");
        lines.iter().map(|line| line.chars().skip(GUTTER).collect()).collect::<Vec<String>>().join("|")
    }

    /// The lines of the picture of `seen` whose map is in characters; the arguments are
    /// `super::draw`'s.
    fn draw(seen: &Seen, width: usize, height: usize, terminal: bool, now: SystemTime) -> Vec<String> {
        super::draw(seen, width, height, terminal, now, None).0
    }

    /// The facts about `seen` at time `now`, on a picture 80 characters wide: the text of each
    /// line's first fact, and after " | ", of its second, if it has one.
    fn told(seen: &Seen, now: SystemTime) -> Vec<String> {
        let text = |pieces: &Vec<Piece>| pieces.iter().map(|(_, text)| text.as_str()).collect::<String>();
        let line = |(first, second): &(Vec<Piece>, Option<Vec<Piece>>)| match second {
            Some(second) if !second.is_empty() => format!("{} | {}", text(first), text(second)),
            _ => text(first),
        };
        facts(seen, 80, now).iter().map(line).collect()
    }

    /// The keys that do something under the picture of `seen` at time `now`.
    fn offered(seen: &Seen, now: SystemTime) -> String {
        let shown = Shown { pass: seen.record.as_ref().map(|record| record.status.pass), ..Shown::default() };
        keys(seen, &shown, false, 0, now).iter().flat_map(|(keys, _)| keys).filter(|key| key.1).map(|key| char::from(key.0)).collect()
    }

    #[test]
    fn each_row_starts_with_its_address_in_as_many_digits_as_the_last_frame_has() {
        let mut seen = seen();
        let map = |seen: &Seen, width: usize, rows: usize| super::map(seen, width, rows, false).0;
        // The last frame is at 0x27000.
        assert_eq!(map(&seen, GUTTER + 8, 4), ["      0x00000 ████████", "      0x08000 █Wxxxxxx", "      0x10000 WWW:::::", "      0x20000 █B░░░░░░"]);
        assert_eq!(map(&seen, GUTTER + 32, 1), ["      0x00000 █████████WxxxxxxWWW:::::█B░░░░░░"]);
        // Past 16 TiB, the addresses widen the gutter, which then leaves room for 4 cells, not 8.
        seen.blocks[3] = 1 << 29;
        assert_eq!(map(&seen, GUTTER + 8, 4), ["0x000000000000 ████", "0x000000008000 Wxxx", "0x000000010000 WW::", "0x100000000000 ░░░░"]);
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
        // A scanner that has gone doesn't have claimed frames, nor a window that it is at.
        seen.running = false;
        assert_eq!(map(&seen, 4, 2), "██▓x|░░▒░");
        seen.running = true;
        // Between scans, the last window doesn't show.
        let status = seen.status.as_mut().unwrap();
        status.step = Step::AwaitingIdle;
        assert_eq!(map(&seen, 8, 4), "████████|██xxxxxx|::::::::|█░░░░░░░");
        // A window of half a block.
        let status = seen.status.as_mut().unwrap();
        status.window_bytes = 4 * PAGE as u64;
        status.next = 20 * PAGE as u64;
        assert_eq!(map(&seen, 8, 4), "████████|██xxxxxx|xxxx::::|█░░░░░░░");
        let status = seen.status.as_mut().unwrap();
        status.step = Step::Resting;
        status.next = 40 * PAGE as u64;
        assert_eq!(map(&seen, 4, 2), "██▓x|xx▒x");
    }

    #[test]
    fn the_facts_tell_the_step_and_the_pace() {
        let mut seen = seen();
        let now = SystemTime::now();
        let status = seen.status.as_mut().unwrap();
        status.started = now - Duration::from_secs(3600);
        status.counted_since = now - Duration::from_secs(3600);
        status.until = Some(now + Duration::from_secs(3));
        let lines = told(&seen, now);
        assert_eq!(lines[0], "Flips    1  at 0x21008");
        assert_eq!(lines[1], "Scanner  writing pattern 1  3 s left");
        // The clocks line up: the "~" of the guess is in the space after its label.
        let started = clock(now - Duration::from_secs(3600), now);
        let ends = clock(now + Duration::from_secs(3600), now);
        assert!(lines[3].starts_with(&format!("Pass 1   window 3/4  0x10000 | Started  {started} ")) && lines[3].ends_with("  60 min ago"), "{lines:?}");
        assert!(lines[4].starts_with(&format!("Tested   ██████░░░░░░░░░░░░░░  34% | Ends    ~{ends} ")) && lines[4].ends_with("  in 60 min"), "{lines:?}");
        assert_eq!(lines[5], "         44/128 KiB  44 KiB/h");
        // The machine was too busy for the window that waits, which is due in 3 s.
        let status = seen.status.as_mut().unwrap();
        status.step = Step::AwaitingIdle;
        status.load = Some(crate::Load { idle: false, text: "busy  4.00 ≥ 3.20 CPUs busy".to_string() });
        assert_eq!(told(&seen, now)[1], "Scanner  waiting for idle  3 s at most | Machine  busy  4.00 ≥ 3.20 CPUs busy");
        assert_eq!(facts(&seen, 80, now)[1].1.as_ref().unwrap()[1].0, YELLOW);
        // A wait for memory doesn't have an end.
        let status = seen.status.as_mut().unwrap();
        status.step = Step::AwaitingMemory;
        status.since = now - Duration::from_secs(480);
        status.until = None;
        status.load = None;
        assert_eq!(told(&seen, now)[1], "Scanner  waiting for memory  8 min so far");
        // A restart continued the pass, and the windows are counted since.
        seen.status.as_mut().unwrap().first = 4096;
        assert!(told(&seen, now)[3].starts_with("Pass 1   window 3/4 since restart | "));
        seen.status.as_mut().unwrap().first = 0;
        // A scanner that was killed in the middle of a pass, which isn't held against its deadline.
        seen.running = false;
        seen.status.as_mut().unwrap().deadline = Some(now - Duration::from_secs(60));
        let lines = told(&seen, now);
        assert_eq!(lines[1], "Scanner  not running");
        assert_eq!(lines[4], "Tested   ██████░░░░░░░░░░░░░░  34%", "it doesn't guess when the pass ends");
        assert!(lines[5].strip_prefix("         44/128 KiB | Deadline ").is_some_and(|clock| clock.chars().count() == 9), "it tells only the deadline's time, and not how fast the pass went: {lines:?}");
        seen.running = true;
        assert!(told(&seen, now)[5].ends_with("  60 s late"));
        // The pass ended 10 min ago, after 50 min, a minute before its deadline, and the next one
        // starts in 2 h.
        let status = seen.status.as_mut().unwrap();
        status.step = Step::Resting;
        status.visited = 4;
        status.since = now - Duration::from_secs(600);
        status.until = Some(now + Duration::from_secs(7200));
        status.deadline = Some(now - Duration::from_secs(540));
        let lines = told(&seen, now);
        assert!(lines[1].starts_with("Scanner  resting | Next     ") && lines[1].ends_with("  in 2.0 h"), "{lines:?}");
        assert!(lines[3].starts_with("Pass 1   ended | Started  ") && !lines[3].ends_with(" ago"), "{lines:?}");
        assert!(lines[4].contains(" | Ended    ") && lines[4].ends_with("  took 50 min"), "{lines:?}");
        assert!(lines[5].starts_with("         44/128 KiB  52 KiB/h | Deadline ") && lines[5].ends_with("  met"), "{lines:?}");
        seen.asked = true;
        assert_eq!(told(&seen, now)[1], "Scanner  resting | Next     asked to start now");
        seen.asked = false;
        // It ended 2 h after its deadline.
        seen.status.as_mut().unwrap().deadline = Some(now - Duration::from_secs(7800));
        assert!(told(&seen, now)[5].ends_with("  2.0 h late"));
        // A restart continued the pass, and this scanner has tested only one frame since.
        seen.status.as_mut().unwrap().counted_frames = 1;
        assert!(told(&seen, now)[5].starts_with("         44/128 KiB  4 KiB/h | "));
        // The scanner said that it stopped, which it did during the rest.
        seen.running = false;
        seen.status.as_mut().unwrap().step = Step::Stopped;
        let lines = told(&seen, now);
        assert!(lines[1].starts_with("Scanner  stopped ") && lines[3].starts_with("Pass 1   visited all 4 windows | "), "{lines:?}");
        // Nothing published, and something that this version can't read.
        seen.status = None;
        assert_eq!(told(&seen, now), ["Scanner  nothing published: /run/dimmscrub.status doesn't exist", "Check    systemctl status dimmscrub"]);
        seen.foreign = true;
        assert_eq!(told(&seen, now)[0], "Scanner  can't read /run/dimmscrub.status");
    }

    #[test]
    fn an_earlier_pass_is_drawn_from_its_record() {
        let mut seen = seen();
        let now = SystemTime::now();
        seen.status.as_mut().unwrap().pass = 3;
        seen.passes = vec![1, 2, 3];
        seen.flipped = vec![(1, 2), (2, 1), (3, 1)];
        // Pass 2 went over all four blocks a day ago, in 2 h, and found a flip in frame 2.
        let mut status = Status::new();
        status.pass = 2;
        status.step = Step::Resting;
        status.window_bytes = 8 * PAGE as u64;
        status.next = 40 * PAGE as u64;
        status.windows = 4;
        status.visited = 4;
        status.started = now - Duration::from_secs(26 * 3600);
        status.since = now - Duration::from_secs(24 * 3600);
        status.flips = 1;
        status.flip_addresses = vec![2 * PAGE as u64];
        seen.record = Some(Record { status, tested: (0..8).chain(16..20).collect() });
        // Neither the window that is being written nor the current pass's flip shows.
        assert_eq!(map(&seen, 8, 4), "██B█████|xxxxxxxx|████xxxx|xxxxxxxx");
        let lines = told(&seen, now);
        assert!(lines[0].starts_with("Flips    1  at 0x2000  ") && lines[0].ends_with("  2 in pass 1   1 in pass 3") && lines[0].chars().count() == 80, "{lines:?}");
        assert_eq!(lines[1], "Scanner  pass 3: writing pattern 1");
        // The other passes leave room for the latest address.
        let narrow: String = facts(&seen, 34, now)[0].0.iter().map(|piece| piece.1.as_str()).collect();
        assert_eq!(narrow, "Flips    1  at 0x2000            …");
        assert!(lines[3].starts_with("Pass 2   ended | Started  "), "{lines:?}");
        // Its "Pass" line is yellow, also over the list of flips.
        let yellow = "\x1b[0;1;33mPass 2   ";
        assert!(draw(&seen, 80, 24, true, now)[3].starts_with(&format!("{yellow}ended")));
        assert!(flip_list(&seen, 0, 80, 24, true, now).0[3].starts_with(&format!("{yellow}1 address listed")));
        assert!(lines[4].starts_with("Tested   ███████░░░░░░░░░░░░░  37% | Ended    ") && lines[4].ends_with("  took 2.0 h"), "{lines:?}");
        assert_eq!(lines[5], "         48/128 KiB");
        assert_eq!(offered(&seen, now), "q]?f<>l");
        // A record that was left when the scanner was killed.
        seen.record.as_mut().unwrap().status.step = Step::Writing;
        assert!(told(&seen, now)[3].starts_with("Pass 2   never finished | Started  "));
        // A record tells its highest speed even while the scanner is at work on another pass.
        seen.record.as_mut().unwrap().status.fastest = Speed::VeryFast;
        assert!(told(&seen, now)[3].starts_with("Pass 2   never finished, sped up to veryfast | Started  "));
        seen.record.as_mut().unwrap().status.pass = 1;
        assert_eq!(offered(&seen, now), "q]?f>l");
        assert_eq!([seen.earlier(None), seen.earlier(Some(2)), seen.earlier(Some(1))], [Some(2), Some(1), None]);
        assert_eq!([seen.later(1), seen.later(2)], [Some(2), None]);
        // The current pass, without flips of its own.
        seen.record = None;
        seen.flipped = vec![(1, 2), (2, 1)];
        let status = seen.status.as_mut().unwrap();
        status.flips = 0;
        status.flip_addresses.clear();
        assert_eq!(offered(&seen, now), "q]?f<");
        let lines = told(&seen, now);
        assert!(lines[0].starts_with("Flips    0  ") && lines[0].ends_with("  2 in pass 1   1 in pass 2"), "{lines:?}");
        assert_eq!(facts(&seen, 80, now)[0].0[0], (ALARM, "Flips".to_string()));
        // The record of the scanner's pass can tell of a flip before the status does.
        seen.flipped.push((3, 1));
        assert!(told(&seen, now)[0].starts_with("Flips    1  "));
        seen.flipped.pop();
        // Where not every pass with flips fits, the earliest are left out.
        assert_eq!(facts(&seen, 30, now)[0].0.last().unwrap().1, "… 1 in pass 2");
        // The passes with records didn't find a flip.
        seen.flipped.clear();
        assert!(told(&seen, now)[0].ends_with("  0 in 2 other recorded passes"));
        assert_eq!(facts(&seen, 80, now)[0].0[0], (BOLD, "Flips".to_string()));
    }

    #[test]
    fn a_record_gives_its_status_without_its_frames() {
        let directory = std::env::temp_dir().join(format!("dimmscrub-recorded-{}", std::process::id()));
        fs::create_dir_all(&directory).unwrap();
        let mut status = Status::new();
        status.pass = 4;
        status.flips = 2;
        // Lines after the frames' aren't read.
        fs::write(directory.join("4"), format!("{}tested 0-511\npass 9\n", status.to_text())).unwrap();
        assert_eq!(recorded_status(&directory, 4).map(|recorded| recorded.to_text()), Some(status.to_text()));
        fs::rename(directory.join("4"), directory.join("5")).unwrap();
        assert_eq!(recorded_status(&directory, 5), None, "pass 5's file tells of pass 4");
        fs::remove_dir_all(&directory).unwrap();
    }

    #[test]
    fn a_time_far_from_now_gets_its_date() {
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let near = clock(now - Duration::from_secs(5 * 86400), now);
        assert!(near.chars().count() == 9 && near.as_bytes()[6] == b':', "{near}");
        let far = clock(now + Duration::from_secs(7 * 86400), now);
        assert!(far.chars().count() == 16 && far.starts_with("2027-01-") && far.as_bytes()[13] == b':', "{far}");
    }

    #[test]
    fn r_is_offered_only_to_a_scanner_that_rests_until_a_set_time() {
        let mut seen = seen();
        let now = SystemTime::now();
        assert_eq!(offered(&seen, now), "q]?f", "a pass is in progress");
        let status = seen.status.as_mut().unwrap();
        status.step = Step::Resting;
        assert_eq!(offered(&seen, now), "q]?f", "the rest's end isn't published yet");
        seen.status.as_mut().unwrap().until = Some(now);
        assert_eq!(offered(&seen, now), "q]?f", "the rest is over");
        seen.status.as_mut().unwrap().until = Some(now + Duration::from_secs(1));
        assert_eq!(offered(&seen, now), "qr]?f");
        seen.asked = true;
        assert_eq!(offered(&seen, now), "q]?f", "the scanner has been asked already");
        seen.asked = false;
        seen.running = false;
        assert_eq!(offered(&seen, now), "q?f");
        seen.status = None;
        assert_eq!(offered(&seen, now), "q?f");
    }

    #[test]
    fn a_raised_speed_is_told_and_its_keys_offered_while_the_scanner_runs() {
        let mut seen = seen();
        let now = SystemTime::now();
        assert_eq!(told(&seen, now)[2], "Speed    normal");
        seen.speed = Speed::Fast;
        let lines = told(&seen, now);
        assert_eq!(lines[1..3], ["Scanner  writing pattern 1", "Speed    fast: no wait for idle"]);
        assert!(lines[3].starts_with("Pass 1   "), "{lines:?}");
        assert_eq!(offered(&seen, now), "q[]?f");
        seen.speed = Speed::Speedrun;
        assert_eq!(told(&seen, now)[2], "Speed    speedrun: no wait for idle, holds, or pacing");
        assert_eq!(offered(&seen, now), "q[?f");
        // The highest speed that the pass has gone at is told unless the scanner is at work on
        // the pass: of a scanner that was killed, of a pass that has ended, and of a record.
        seen.status.as_mut().unwrap().fastest = Speed::VeryFast;
        assert!(told(&seen, now)[3].starts_with("Pass 1   window 3/4  0x10000 | Started  "));
        seen.running = false;
        assert!(told(&seen, now)[3].starts_with("Pass 1   window 3/4  0x10000, sped up to veryfast | Started  "));
        seen.running = true;
        // The flips' addresses leave the speed in its place, under "Scanner".
        assert!(flip_list(&seen, 0, 80, 24, false, now).0[2].starts_with("Speed    speedrun: "));
        // The speed of the next pass, set during the rest after a pass that went at veryfast.
        seen.status.as_mut().unwrap().step = Step::Resting;
        let lines = told(&seen, now);
        assert!(lines[2].starts_with("Speed    speedrun: ") && lines[3].starts_with("Pass 1   ended, sped up to veryfast | Started  "), "{lines:?}");
        // A speed that a scanner left behind when it was killed: a scanner that isn't running
        // doesn't have a speed.
        seen.running = false;
        assert_eq!(told(&seen, now)[2], "Speed    ");
        assert_eq!(offered(&seen, now), "q?f");
    }

    #[test]
    fn the_bytes_of_an_escape_sequence_are_not_keys() {
        let keys = |input: &[u8]| -> Vec<u8> {
            let mut escape = Escape::default();
            let inputs = input.iter().filter_map(|&byte| escape.take(byte));
            inputs.filter_map(|input| if let Input::Key(key) = input { Some(key) } else { None }).collect()
        };
        assert_eq!(keys(b"q[]"), b"q[]");
        // Up, Page Up, F1 (ESC O P), Ctrl-Down and Alt-x leave only the keys between them.
        assert_eq!(keys(b"\x1b[Aj\x1b[5~k\x1bOP]\x1b[1;5Bq\x1bx["), b"jk]q[");
        // Alt-Up as some terminals send it, or Esc and then Up; and an ESC inside a sequence.
        assert_eq!(keys(b"j\x1b\x1b[Ak\x1b[1\x1b[Bq"), b"jkq");
        // A sequence that two reads share.
        let mut escape = Escape::default();
        assert_eq!([0x1b, b'[', b'B', b'['].map(|byte| escape.take(byte)), [None, None, Some(Input::Csi(b"B".to_vec())), Some(Input::Key(b'['))]);
    }

    #[test]
    fn the_terminal_tells_whether_it_shows_sixels_and_how_large_its_characters_are() {
        let squares = |input: &[u8]| {
            let mut escape = Escape::default();
            let mut answers = Answers::default();
            for &byte in input {
                if let Some(Input::Csi(sequence)) = escape.take(byte) {
                    answers.take(&sequence);
                }
            }
            answers.squares(4).map(|squares| (squares.character, squares.limit))
        };
        // The height of a character comes first, and the width of an image. A key and an arrow key
        // may come between the answers.
        assert_eq!(squares(b"\x1b[?62;4;22cq\x1b[A\x1b[6;20;10t"), Some(((10, 20), None)));
        assert_eq!(squares(b"\x1b[?62;4c\x1b[6;20;10t\x1b[?2;0;1000;800S"), Some(((10, 20), Some((1000, 800)))));
        // An answer that the terminal can't tell its limit, and one of no limit.
        assert_eq!(squares(b"\x1b[?62;4c\x1b[6;20;10t\x1b[?2;3;0S\x1b[?2;0;0;0S"), Some(((10, 20), None)));
        // A VT132, a terminal without sixels, one that doesn't tell the size, and ones that don't
        // know it, or tell nonsense.
        for input in [&b"\x1b[?4;6c\x1b[6;20;10t"[..], b"\x1b[?62;22;44c\x1b[6;20;10t", b"\x1b[?62;4c", b"\x1b[?62;4c\x1b[6;20;10t\x1b[6;0;0t", b"\x1b[?62;4c\x1b[6;20;4000000000t", b"\x1b[?62;4c\x1b[6;20;;10t"] {
            assert_eq!(squares(input), None, "{}", String::from_utf8_lossy(input).escape_debug());
        }
    }

    #[test]
    fn the_pixels_are_remembered_as_toml() {
        for pixels in [Pixels::default(), Pixels { on: true, side: 1 }, Pixels { on: true, side: 16 }] {
            assert_eq!(Pixels::from_toml(&pixels.to_toml()), pixels);
        }
        assert!(Pixels { on: true, side: 3 }.to_toml().ends_with("\npixels = true\npixel_size = 3\n"));
        // Edited by hand: without spaces, with a comment, and with a key that we don't know.
        assert_eq!(Pixels::from_toml("pixel_size=7 # pixels\nother = 1\n  pixels =true"), Pixels { on: true, side: 7 });
        // What is missing or wrong leaves the default, and the rest counts.
        for size in ["0", "17", "-1", "big", ""] {
            assert_eq!(Pixels::from_toml(&format!("pixel_size = {size}\npixels = true\n")), Pixels { on: true, side: 4 }, "{size}");
        }
        assert_eq!(Pixels::from_toml(""), Pixels::default());
    }

    #[test]
    fn the_map_in_squares_fits_beside_its_addresses_and_over_the_legend() {
        let mut seen = seen();
        let now = SystemTime::now();
        // Characters of 10 by 20 pixels, 16 of them beside the addresses: with squares of 5 pixels, all
        // of RAM's 32 frames fit in a row; with squares of 16, only 8 do.
        let limit = None;
        let (Image { place, .. }, cell_frames) = square_map(&seen, GUTTER + 16, 4, false, Squares { side: 5, character: (10, 20), limit });
        assert_eq!((place.beside, place.size, cell_frames), (vec!["      0x00000 ".to_string()], (160, 5), 1));
        let (Image { place, sixels }, cell_frames) = square_map(&seen, GUTTER + 16, 4, false, Squares { side: 16, character: (10, 20), limit });
        // The rows of squares start at 0, 16, 32 and 48 pixels, and the lines at 0, 20 and 40 (and 60).
        assert_eq!(place.beside, ["      0x00000 ", "      0x08000 ", "      0x10000 ", "      0x20000 "]);
        assert_eq!((place.size, cell_frames), ((128, 64), 1));
        assert_eq!(palette()[color('B')], [254, 78, 88]);
        let cells: Vec<u8> = "█████████WxxxxxxWWW:::::█B░░░░░░".chars().map(|character| color(character) as u8).collect();
        assert!(sixels == sixel::encode(&cells, 8, 16, &palette()));
        // Lines closer together than the rows of squares: an address that the line above has isn't
        // told again. The image of 64 pixels may be filled up to 66, so it takes a ninth line.
        let (image, _) = square_map(&seen, GUTTER + 16, 9, false, Squares { side: 16, character: (8, 8), limit });
        assert_eq!(image.place.beside, ["      0x00000 ", "              ", "      0x08000 ", "              ", "      0x10000 ", "              ", "      0x20000 ", "              ", "              "]);
        // Without room beside the addresses, or above the keys, the map is in characters.
        for (width, height) in [(GUTTER, 20), (80, 0)] {
            assert!(super::draw(&seen, width, height, false, now, Some(Squares { side: 4, character: (10, 20), limit })).1.is_none());
        }
        // At every size, the image stays in the map's place, and the picture in the terminal.
        seen.blocks = (0..5000).collect();
        for side in SIDES {
            for (width, height) in [(80, 23), (140, 50), (20, 9), (15, 1)] {
                for character in [(10, 20), (7, 13), (4, 6)] {
                    for limit in [None, Some((300, 200)), Some((16, 16))] {
                        let (lines, image) = super::draw(&seen, width, height, false, now, Some(Squares { side, character, limit }));
                        let place = image.expect("there is an image").place;
                        let case = format!("squares of {side} on {width}x{height} characters of {character:?}, limited to {limit:?}: {:?} at column {} of lines {:?} in {lines:?}", place.size, place.column, place.lines());
                        assert!(lines.len() <= height && lines.iter().all(|line| line.chars().count() <= width), "{case}");
                        assert!(lines[place.lines()] == place.beside && place.beside[0].trim_start().starts_with("0x"), "{case}");
                        assert!(place.beside.iter().all(|line| line.chars().count() == place.column), "{case}");
                        assert!(place.size.1.next_multiple_of(sixel::BAND) <= place.beside.len() * character.1, "{case}");
                        assert!(place.column * character.0 + place.size.0 <= width * character.0, "{case}");
                        assert!(limit.is_none_or(|limit| place.size.0 <= limit.0 && place.size.1 <= limit.1), "{case}");
                        assert!(height < 23 || lines.iter().any(|line| line.ends_with(&format!("/{0}x{0} px", place.side))), "{case}");
                    }
                }
            }
        }
    }

    #[test]
    fn spans_and_sizes_take_the_unit_that_suits_them() {
        let spans = [(5, "5 s"), (600, "10 min"), (9000, "2.5 h"), (259200, "3.0 d")];
        for (seconds, text) in spans {
            assert_eq!(span(Duration::from_secs(seconds)), text);
        }
        assert_eq!([size(4096), size(32 << 20), size(3 << 29)], ["4 KiB", "32 MiB", "1.5 GiB"]);
        assert_eq!([pair(4096, 8192), pair(4096, 32 << 20), pair(3 << 29, 5 << 30)], ["4/8 KiB", "4 KiB/32 MiB", "1.5/5.0 GiB"]);
        assert_eq!([share(0, 100), share(339, 61945), share(1, 100_000), share(1, 1000), share(99, 1000), share(1, 10), share(999, 1000)], ["0%", "0.5%", "<0.1%", "0.1%", "9.9%", "10%", "99%"]);
    }

    #[test]
    fn the_legend_breaks_between_its_entries() {
        assert_eq!(legend(80, false, "128 MiB", None), [
            "Tested █ all  ▓ most  ▒ some  x none  ░ not reached  B flip  128 MiB/cell",
            "Window W write  H hold  R compare  w h r under half the cell  : the rest",
        ]);
        assert_eq!(legend(40, false, "128 MiB", None), [
            "Tested █ all  ▓ most  ▒ some  x none",
            "       ░ not reached  B flip",
            "       128 MiB/cell",
            "Window W write  H hold  R compare",
            "       w h r under half the cell",
            "       : the rest",
        ]);
        assert_eq!(legend(80, false, "128 KiB", Some(4)), [
            "Tested █ all  █ most  █ some  █ none  █ not reached  █ flip  128 KiB/4x4 px",
            "Window █ write  █ hold  █ compare  █ the rest",
        ]);
        assert!(legend(80, true, "128 KiB", Some(4))[1].contains(&format!("\x1b[0;{}m█\x1b[0;m write", COLORS[color('W')].1)));
    }

    #[test]
    fn a_small_picture_keeps_the_map_and_the_first_facts() {
        let mut seen = seen();
        let now = SystemTime::now();
        seen.status.as_mut().unwrap().started = now - Duration::from_secs(60);
        let starts = |seen: &Seen, width: usize, height: usize| -> Vec<String> {
            let lines = draw(seen, width, height, false, now);
            assert!(lines.len() <= height.max(1) && lines.iter().all(|line| line.chars().count() <= width), "{lines:?}");
            lines.iter().map(|line| line.trim_start().chars().take_while(|character| *character != ' ').collect()).collect()
        };
        assert_eq!(starts(&seen, 80, 24), ["Flips", "Scanner", "Speed", "Pass", "Tested", "44/128", "", "0x00000", "", "Tested", "Window"]);
        let lines = draw(&seen, 80, 24, true, now);
        assert_eq!([lines[6].as_str(), lines[8].as_str()], ["\x1b[K"; 2], "on a terminal, a blank line clears what was there");
        // Under 80 characters, the second facts follow the first ones, each on a line of its own,
        // which is blank where its place is empty: here, those of "Machine" and "Deadline".
        assert_eq!(starts(&seen, 79, 24), ["Flips", "Scanner", "Speed", "Pass", "Tested", "44/128", "", "Started", "Ends", "", "", "0x00000", "", "Tested", "Window"]);
        // A second fact that doesn't fit beside its first one is cut short.
        seen.status.as_mut().unwrap().load = Some(crate::Load { idle: true, text: "idle  DRAM 123456 < 2000000 MB/s".to_string() });
        let lines = fact_lines(&seen, 80, false, now);
        assert!(lines[1].starts_with("Scanner  writing pattern 1  ") && lines[1].ends_with(" 2000000 M…") && lines[1].chars().count() == 80, "{lines:?}");
        assert_eq!(starts(&seen, 80, 24), ["Flips", "Scanner", "Speed", "Pass", "Tested", "44/128", "", "0x00000", "", "Tested", "Window"]);
        seen.status.as_mut().unwrap().load = None;
        // The second facts of adjacent lines share a column, after the longest first fact beside
        // them: Started and Deadline, after the highest speed of a killed scanner's pass. Started
        // doesn't fit whole there, and leaves out how long ago that was.
        let status = seen.status.as_mut().unwrap();
        status.fastest = Speed::VeryFast;
        status.deadline = Some(now + Duration::from_secs(3600));
        seen.running = false;
        let lines = fact_lines(&seen, 80, false, now);
        let column = "Pass 1   window 3/4  0x10000, sped up to veryfast  ".len();
        let at = |line: &str| line.get(column..).unwrap_or_default().to_string();
        assert!(at(&lines[3]).starts_with("Started  ") && at(&lines[3]).chars().count() == 18 && at(&lines[5]).starts_with("Deadline "), "{lines:?}");
        seen.running = true;
        // A second fact that fits whole beside its first one stays whole: a late Deadline keeps
        // the column left of the Started that a long "Pass" fact pushes right.
        let status = seen.status.as_mut().unwrap();
        status.windows = 100000;
        status.visited = 1023;
        status.next = 0x1a40000000;
        status.deadline = Some(now - Duration::from_secs(99 * 60));
        let lines = fact_lines(&seen, 80, false, now);
        assert!(lines[3].contains("0x1a40000000  Started  ") && lines[3].ends_with(" ago") && lines[5].ends_with("  99 min late"), "{lines:?}");
        let status = seen.status.as_mut().unwrap();
        status.windows = 4;
        status.visited = 2;
        status.next = 16 * PAGE as u64;
        status.fastest = Speed::Normal;
        status.deadline = None;
        // The facts take 6 lines whatever the scanner does, and at whatever speed; under 80
        // characters, 4 more, for the places of the second facts.
        for (running, step, speed) in [(true, Step::Writing, Speed::Normal), (true, Step::Resting, Speed::Speedrun), (false, Step::Stopped, Speed::Normal)] {
            seen.running = running;
            seen.status.as_mut().unwrap().step = step;
            seen.speed = speed;
            assert_eq!([79, 80].map(|width| fact_lines(&seen, width, false, now).len()), [10, 6], "{step:?}");
        }
        seen.status.as_mut().unwrap().step = Step::Writing;
        seen.speed = Speed::Normal;
        seen.running = true;
        // The legend is left out where it would leave the map room for under 4 rows, and the blank
        // lines with it; then the facts, from the last one.
        assert_eq!(starts(&seen, 80, 12), ["Flips", "Scanner", "Speed", "Pass", "Tested", "44/128", "", "0x00000", "", "Tested", "Window"]);
        assert_eq!(starts(&seen, 80, 11), ["Flips", "Scanner", "Speed", "Pass", "Tested", "44/128", "0x00000"]);
        assert_eq!(starts(&seen, 80, 3), ["Flips", "Scanner", "0x00000"]);
        assert_eq!(starts(&seen, 80, 0), ["0x00000"]);
        // The blank lines take only rows that the map and the legend leave unused: 64 blocks of 8
        // frames fill 8 rows of 64 cells of a frame each, between 6 lines of facts and 2 of legend.
        seen.blocks = (0..64).collect();
        for (height, blanks) in [(17, false), (18, true)] {
            let lines = draw(&seen, 80, height, false, now);
            assert_eq!(lines.iter().filter(|line| line.trim_start().starts_with("0x")).count(), 8, "{lines:?}");
            assert_eq!(lines[6].is_empty(), blanks, "{lines:?}");
            assert!(lines[lines.len() - 2].ends_with("  4 KiB/cell"), "{lines:?}");
        }
        // Without a pass, there isn't a map.
        seen.status = None;
        assert_eq!(draw(&seen, 80, 24, false, now).len(), 2);
    }

    #[test]
    fn the_flips_and_the_help_scroll_to_their_last_lines() {
        let mut seen = seen();
        let now = SystemTime::now();
        let status = seen.status.as_mut().unwrap();
        status.flips = 12;
        status.flip_addresses = (1..=12).map(|number| number * 0x1000).collect();
        // Rows of 5 addresses, the latest first; 2 of the 3 rows fit under the 4 lines above them
        // and over the 2 below.
        let (lines, last) = flip_list(&seen, 0, 80, 8, false, now);
        assert_eq!(last, 1);
        assert!(lines[0].starts_with("Flips    12  at 0xc000 0xb000 ") && lines[1].starts_with("Scanner  writing pattern 1"), "{lines:?}");
        assert_eq!(lines[3..6], ["Pass 1   12 addresses listed, the latest first", "0xc000          0xb000          0xa000          0x9000          0x8000", "0x7000          0x6000          0x5000          0x4000          0x3000"]);
        assert!(lines[6].starts_with("Kept     the latest 256 addresses; ") && lines[7] == "Journal  journalctl -u dimmscrub -p crit", "{lines:?}");
        assert!(lines.iter().all(|line| line.chars().count() <= 80), "{lines:?}");
        // A short picture keeps a row of addresses.
        assert_eq!(flip_list(&seen, 0, 80, 3, false, now).0[1..], ["Pass 1   12 addresses listed, the latest first", "0xc000          0xb000          0xa000          0x9000          0x8000"]);
        // An offset past the last row shows the last rows.
        let (lines, _) = flip_list(&seen, 9, 80, 8, false, now);
        assert_eq!(lines[4..6], ["0x7000          0x6000          0x5000          0x4000          0x3000", "0x2000          0x1000"]);
        let shown = Shown { flips: true, offset: 1, ..Shown::default() };
        assert_eq!(keys(&seen, &shown, true, 1, now)[4], (vec![(b'f', true)], "Map  "));
        assert_eq!(keys(&seen, &shown, true, 1, now)[7], (vec![(b'j', false), (b'k', true)], "Scroll"));
        // The map has the keys of its squares in the same place, where the terminal can show these.
        let mut shown = Shown::default();
        assert_eq!(keys(&seen, &shown, false, 0, now)[7].1, "Scroll");
        assert_eq!(keys(&seen, &shown, true, 0, now)[7], (vec![(b'p', true), (b'-', false), (b'+', false)], "Pixels"));
        shown.pixels.on = true;
        for (side, smaller, bigger) in [(1, false, true), (4, true, true), (16, true, false)] {
            shown.pixels.side = side;
            assert_eq!(keys(&seen, &shown, true, 0, now)[7].0, [(b'p', true), (b'-', smaller), (b'+', bigger)]);
        }
        // The help fits a picture of 80 characters, and scrolls on a shorter one.
        assert!(HELP.iter().all(|entry| LABEL + entry.2.chars().count() <= 80 && entry.0.chars().count() < LABEL));
        let (lines, last) = help(0, 80, 40, false);
        assert_eq!((lines.len(), last, lines[0].as_str()), (HELP.len(), 0, "Flips    wrong values that the pass read back; at the right, other passes' flips"));
        let (lines, last) = help(100, 80, 10, false);
        assert_eq!((lines.len(), last, lines[9].as_str()), (10, HELP.len() - 10, "q        quit"));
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
