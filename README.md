# dimmscrub

Background scanner that tests physical RAM on Linux and reports bits that unexpectedly flipped. More important for machines without ECC, but intended to be run everywhere.

(Where ECC works, the memory controller corrects a wrong bit on its way to dimmscrub, so dimmscrub's own log rarely shows a flip; "On a machine with ECC" says where to look instead.)

`dimmscrub watch` on a real machine, 4.9 hours into a pass (see [Watching](#watching)):

![A map of physical RAM in rows of cells: green where this pass has tested the RAM, x where it couldn't, dark where it hasn't reached the RAM yet, and cyan H where it holds a pattern in the RAM now. Below the map: 45.1 GiB of 60.5 GiB tested so far, and no flips.](docs/watch.png)

## How it reaches RAM it does not own

dimmscrub needs a kernel with the `ramclaim` driver, which mainline Linux doesn't have. The driver, and the small changes to the kernel's memory management that it needs, are the commits that the `prime` branch of https://github.com/ludios/linux has on top of the stable release it is based on (`git log --oneline v6.18.66..prime` lists them); `Documentation/misc-devices/ramclaim.rst` there describes it. Through `/dev/ramclaim`, root can claim RAM by frame number: the kernel moves whatever a run of frames holds to other frames and hands the run over, or refuses if something in it can't be moved. Without the driver, dimmscrub exits at start.

dimmscrub goes through RAM one window at a time: a stretch of physical addresses, as long as the window size (see below) and starting at a multiple of it, that has a part of a memory block that `/sys/devices/system/memory` lists as online. For each window:

1. Claim the window's frames, a pageblock (2 MiB) at a time. The kernel moves other programs' pages, and cached pages of files, out of the pageblock. It refuses a pageblock in which something can't be moved, and dimmscrub leaves that one out.
2. Map the claimed frames.
3. For a pattern (a hash of each word's position, seeded anew in each pass) and then for its complement: write, `clflush`, wait `--hold` seconds, compare (see "Its patterns, and those of MemTest86 and Memtest86+").
4. Give the frames back.

The claimed frames are dimmscrub's alone, and stay where they are, until it gives them back; if dimmscrub is killed, the kernel takes them back.

The kernel keeps the pages that it can't move (mostly its own data: slab caches, page tables) apart from the others by pageblock, and at present it refuses a claim of any part of a pageblock that has one such page. So dimmscrub doesn't reach those pageblocks, which can be a fifth of RAM or more on a machine with large file system caches. It doesn't reach a pageblock in which a page is pinned at the moment (for direct I/O, or by a device) either, nor one that has a huge page of a hugetlb pool. Each pass logs how much of RAM was actually tested, and each window's line in the log says how many of its pageblocks were left out.

Peak memory use is one window. dimmscrub picks the window size at start, and logs it: the smallest number of pageblocks with which a pass takes at most half of `--every` on a machine that stays idle, so that a machine that is idle only half the time still gets a pass every `--every` hours. On a machine that stays idle, each window costs two holds of `--hold` seconds (plus a watch of a minute for a hold under a second: see "When it scans"), and claiming, writing twice and comparing twice its frames at 512 MiB/s (see Running), so a pass over R bytes of RAM in windows of W bytes takes about R / W × 2 × hold + 5 × R / (512 MiB/s). A window has at most `--max-window` MiB, by default the lesser of 512 MiB and 1% of RAM. With the other defaults, the window is 52 MiB on a machine with 16 GiB of RAM, 206 MiB with 64 GiB, and 426 MiB with 128 GiB; from about 150 GiB on, it is 512 MiB, and a pass on an idle machine takes longer than half of `--every`. The files for `dimmscrub watch` take a few MiB more (see Side effects).

## When it scans

A pass over all windows starts at most once every `--every` hours (11), except that a boot ends the wait for the next pass. In a pass, the next window is scanned as soon as the machine is idle. While the machine is busy, a window waits until it is due: the windows left in the pass are spread evenly over the time left until `--within` hours (72) after the pass started. So a machine that is mostly idle gets a pass every 11 hours, if a pass takes less than that. As 11 doesn't divide 24, those passes start at times of day that keep changing, so that RAM gets tested at the temperatures of both day and night. A machine that is idle only at night does most of its scanning at night: until then, a pass that starts by day scans a window only when one falls due. A machine that is never idle still gets a pass every three days. Whatever its deadline, a window also waits while memory is short (see below).

The machine counts as idle while its DRAM traffic averages under `--idle-traffic` MB/s.
dimmscrub reads that traffic, for the tasks of every resctrl group, from the CPU's memory
bandwidth counters (resctrl), and mounts `/sys/fs/resctrl` for them if nothing has. Where those
counters are missing or unavailable for any L3 cache or for any group with tasks or CPUs (as for
one of the two L3 caches of a Ryzen 9955HX in our testing), and over a time in which a resctrl
group was removed, it goes by CPU time instead: the machine counts as idle while less than
`--idle-cpu` percent of it is busy (neither idle nor waiting for IO). dimmscrub measures only
while it sleeps itself, so that its own work doesn't count: over each window's holds, and over
each minute (or less, until the window is due) that a window waits. A hold shorter than a second
is too short to tell whether the machine is idle, so with `--hold` under 1, the window after each
scanned window waits for at least one watch of a minute (or less, until it is due), even on an
idle machine.

Under systemd, `StateDirectory=dimmscrub` (as in `docs/dimmscrub.service`) gives dimmscrub `/var/lib/dimmscrub`, where it keeps the current pass's progress. A restart then continues the pass where it stopped, or keeps waiting for the next pass (unless the machine has booted since the wait began), instead of starting a pass at once. A pass whose deadline went by while dimmscrub wasn't running gets a whole `--within` hours again.

dimmscrub exits with status 1 when a check at start fails: for a kernel without the ramclaim driver, for pages that aren't 4 KiB, or for a `--max-window` so large that a window would never leave a tenth of RAM available, for example. It exits with status 75 after any other failure, such as another dimmscrub holding the lock, or a window whose scan failed. The log says why. `docs/dimmscrub.service` restarts dimmscrub 5 minutes after status 75, but not after status 1. With the progress file, the restart continues the pass at the window that failed.

## Requirements

- x86-64 with 4 KiB pages: the driver is for x86-64 only, and so is dimmscrub's eviction of a
  window from the CPU's caches
- a kernel with the `ramclaim` driver (`CONFIG_RAMCLAIM`, which needs `CONFIG_CONTIG_ALLOC`
  and `CONFIG_MEMORY_FAILURE`): see above. If it is built as a module, it must be loaded
  before dimmscrub starts: `docs/dimmscrub.service` loads it, through systemd's
  `modprobe@.service` (systemd 245 or later); to run dimmscrub without that unit,
  `modprobe ramclaim` first
- `CONFIG_MEMORY_HOTPLUG`, for the memory blocks in `/sys/devices/system/memory`, which tell
  dimmscrub where RAM is
- root (`/dev/ramclaim` needs `CAP_SYS_ADMIN`)

dimmscrub hasn't been run on a machine with several NUMA nodes since it claims frames this way. The kernel moves a claimed frame's page to another frame of the same node if it can.

Optional:

- resctrl memory bandwidth monitoring (`CONFIG_X86_CPU_RESCTRL`; AMD Zen 2 and later, Intel
  Xeon) to judge idleness by DRAM traffic; without it, dimmscrub goes by CPU use

## Running

    cargo build --release
    install -m 755 target/release/dimmscrub /usr/local/bin/
    install -m 644 docs/dimmscrub.service /etc/systemd/system/
    systemctl enable --now dimmscrub

On NixOS, import `docs/dimmscrub.nix` instead (it loads the driver, but doesn't provide the
kernel that has it). Reboot into that kernel before dimmscrub starts: without the driver,
dimmscrub exits with status 1, and the unit doesn't start it again. Or, on our nixpkgs fork, set `services.dimmscrub.enable = true;` without
that import (both define the dimmscrub unit). The fork's module has an option for each flag
below except `--passes` and `--inject`, named after the flag (`idleTraffic` for
`--idle-traffic`).

    journalctl -u dimmscrub -p crit          # flips
    journalctl -u dimmscrub -p info          # plus a coverage line per pass, and waits for memory
    journalctl -u dimmscrub                  # plus a few lines per window

| Flag | Default | Meaning |
|---|---|---|
| `--hold SECONDS` | 30 | time each pattern sits in RAM before comparison |
| `--passes N` | 0 | exit after N passes; 0 runs forever |
| `--every HOURS` | 11 | start a pass at most this often, except that a boot, or `r` in `dimmscrub watch`, ends the wait for the next one |
| `--within HOURS` | 72 | finish each pass this long after it started, scanning while the machine is busy if need be; `--every 0 --within 0` scans without pause |
| `--idle-traffic MB/S` | 2000 | the machine is idle while its DRAM traffic averages under this |
| `--idle-cpu PERCENT` | 5 | without DRAM traffic counters, the machine is idle while less than this share of its CPU time is busy |
| `--max-pressure PERCENT` | 1.0 | don't start a window while PSI memory `some avg10` is above this |
| `--max-window MIB` | 512, or 1% of RAM if less | the most RAM that a window may have (see "How it reaches RAM it does not own" for the window size) |
| `--inject` | | flip one bit in the first window, to test the alert and retirement path |

It sets its own `oom_score_adj` to 1000 and nice level to 19. It claims, writes and compares a
window at 512 MiB/s, so that other programs keep nearly all of the memory bandwidth (a claim makes
the kernel move other programs' pages out of the claimed frames, and fill the frames with zeroes);
a 512 MiB window thus takes about 5 s of this on top of its holds. It starts a window only when
that leaves a tenth of RAM available, and drops the window if availability falls below a
tenth during the wait.

## Watching

    sudo dimmscrub watch      # what the running dimmscrub is doing, drawn anew every second; q quits
    sudo dimmscrub status     # the same picture, printed once

While dimmscrub rests between passes, `r` in `dimmscrub watch` makes it start the next pass at once (as `touch /run/dimmscrub.rescan` does).

Both need root, because the picture is made of physical frame numbers, which the kernel keeps from other users. This is the test VM, 20 s into a pass with `--hold 1 --every 0 --within 0` (with `--every 0`, the windows are as large as `--max-window` allows):

    dimmscrub on dimmscrub-vm
    24 memory blocks of 128 MiB; each cell is 8 MiB of physical RAM
              0x0 ▓█▓█████████████████████████HHHH░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░
       0x20000000 ░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░
       0x40000000 ░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░
       0x60000000 ░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░
      0x100000000 ░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░
      0x120000000 ░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░
    Now      window 0xe000000: holding pattern 2 of 2 in its claimed frames; 0 s left
    Pass     1, started Sun 00:17 (20 s ago); 8 of 111 windows of 28 MiB visited
    Tested   220 MiB of 2.8 GiB (7.5%) so far in pass 1, at 38.7 GiB/h
    Done     about Sun 00:22 (in 4 min) at this pass's pace so far
    Machine  idle when last watched: 0.0% of CPU time busy (idle below 5%)
    Flips    none since the scanner started
    █ ▓ ▒ tested: all of the cell, half or more, less   x not tested   ░ not reached yet   B flip since the scanner started
    W being written   H held   R being compared   w h r the same, in under half of the cell   : the window in turn

On a terminal, the picture is in color, as in the [screenshot](#dimmscrub) at the top.

Between passes, the picture is of the pass that ended: "Now" says when the next one starts, "Pass" when the last one finished and how long it took, and "Tested" how much of RAM it tested.

The map is physical RAM in address order, one memory block after another, without the gaps between blocks. Each row starts with its address, and every cell stands for the same amount of RAM. A cell shows the first of these that applies to it:

- `B`: a flip was found in the cell.
- `W`, `H`, `R`: the frames that dimmscrub has claimed now include some of the cell's, and are being written, held, or compared. The letter is in lower case where they are under half of the cell's frames.
- `█`, `▓`, `▒`: this pass has tested all of the cell's frames, half of them or more, or fewer.
- `:`: the cell has frames in the window whose turn it is.
- `?`: the pass got past the cell before dimmscrub was restarted. A restart continues the pass, but forgets which frames the pass had tested.
- `x`: the pass got past the cell and couldn't claim any of its frames.
- `░`: the pass hasn't reached the cell yet.

"Done" extrapolates from the windows that the pass has visited so far. A pass speeds up while the machine is idle and slows down while it is busy, so this is a guess; it comes with the pass's deadline, which is `--within` after the pass's start (the test VM's pass above doesn't have one). Once the scanner has stopped, the picture keeps what the scanner had tested, and says that it isn't running. "Machine" is what dimmscrub measured during its last hold or wait, with the limit (`--idle-traffic` or `--idle-cpu`) that it compared this with.

## When it finds something

A `FLIP` line gives the physical address, the expected and found values, and a second read
from RAM. A second read that is right points at the path between RAM and the CPU rather than
at the frame.

If the second read is wrong too, dimmscrub has the kernel retire the frame until reboot, while
the frame is still dimmscrub's own, so that nothing else can get it first. The kernel marks the
frame as poisoned, as it does when it soft-offlines a page, and never hands it out again; it
counts in `HardwareCorrupted` of `/proc/meminfo`. The line that says so also gives a
`memmap=4K$0x...` kernel parameter that excludes the frame at boot (some bootloaders, such as
GRUB, need the `$` escaped). When more than 16 frames of one window hold wrong values, dimmscrub
retires none of them: that many point at unstable settings rather than at bad cells.

A retired frame can't be moved, so later passes leave its pageblock (2 MiB) out.

`--inject` takes this path too, so it retires one healthy frame until reboot.

## What it can't find

dimmscrub finds a cell that is stuck, or that loses its value between refreshes, once the
cell's frame is in a window. Its test is gentle, so it misses much of what a memory stress
test finds:

- DDR5 chips correct one wrong bit in each 128-bit word inside the chip (on-die ECC), so a
  weak cell stays hidden until a second one in the same word fails too.
- Errors that need heavy memory traffic or heat, such as those of XMP/EXPO timings that are
  too tight, show up rarely: dimmscrub moves little data and leaves the DIMMs cool. Check such
  settings with a stress test.
- Frames that the kernel itself uses (slab, page tables, the kernel image) are never tested,
  nor are the other frames of their pageblocks (see "How it reaches RAM it does not own").
- A frame that flips while it holds someone else's data goes unseen.

Flips that recur at one address point at a bad cell. Single flips scattered over many
addresses point at unstable settings (timings, voltage, temperature), which retiring frames
doesn't fix.

## Its patterns, and those of MemTest86 and Memtest86+

A scan of a window writes two patterns, one after the other. The first gives each 64-bit word a hash (splitmix64) of the word's position in the window and of a seed that changes in every pass; the second is the complement of the first. dimmscrub writes a pattern with non-temporal stores, flushes it from the CPU's caches with `clflush`, waits `--hold` seconds, and then reads every word once.

The patterns are made this way because dimmscrub can't choose the charge that a cell holds. Memory controllers usually XOR the data with a keystream that depends on the address (data scrambling), and many DRAM chips store a 1 as a charged cell in some places and as an empty cell in others (true cells and anti cells), so 0xAA in every byte doesn't put a checkerboard of charge in the chips. Both preserve complements, though: where a pattern leaves a cell charged, its complement leaves the cell empty. So the two patterns together put both values in every cell, and a stuck bit reads wrong in one of them, unless ECC (the chip's own or the memory controller's) corrects it. A memory controller that encrypts memory (Intel TME, AMD SME or TSME) breaks this, because it stores unrelated values for a pattern and for its complement: one scan then finds a given stuck bit only three times in four, and later passes, with new seeds, are likely to find it.

Because each word's value depends on its position, two addresses in a window that the hardware wrongly sends to the same cells get different values, and one of them reads back wrong. Where the two share only a few cells, their values can agree in those cells, until a pass with another seed. A new seed in each pass also changes which values sit next to each other.

MemTest86 (from PassMark) and Memtest86+ (open source) both descend from the original memtest86. They boot in place of an operating system and test nearly all of RAM. Memtest86+'s bit fade test holds a pattern made as dimmscrub's is (a seeded splitmix64 hash of each address, and its complement), besides all 0s and all 1s.

| | MemTest86 and Memtest86+ | dimmscrub |
|---|---|---|
| Tests | about a dozen each: address tests (walking ones, each word's own address), moving inversions (ones and zeros, 8-bit, 32- or 64-bit, random), modulo 20, block moves, and bit fade. MemTest86 also has random number sequences, a row hammer test and a DMA test; Memtest86+ also has a bus stress test (read/write turnaround) aimed at marginal settings, and a row hammer test that is off by default | one hash of each word's position, and its complement |
| Order of reads and writes | moving inversions read, check and write each word, going up through memory and then going down, as a march test does | the whole window is written, then read |
| Time between a word's write and its read | depends on the test; in the bit fade test, 5 minutes (MemTest86) or 2 minutes (Memtest86+) | `--hold` (30 s), plus the time to write the window |
| Load | as fast as the CPU can write and read, on all cores at once in most tests | the window is written and read at 512 MiB/s, while the machine is idle where it can be (see "When it scans") |
| RAM tested | nearly all of it | the pageblocks that dimmscrub can claim (see "How it reaches RAM it does not own") |
| When | in a sitting of one or more passes, while the machine does nothing else | in the background, by default a pass at most once every 11 hours (see "When it scans") |

How much the choice of patterns matters depends on the fault:

- A stuck bit, or a row, column or chip that returns fixed values, reads wrong with any pattern followed by its complement. Faults that recur at one place dominate the errors seen in the field: in a study of DRAM errors in several large fleets of computers ([Hwang et al., ASPLOS 2012](https://www.cs.toronto.edu/~bianca/papers/ASPLOS2012.pdf)), as many as 95% of the errors in some systems came from them. Many of those faults show up only now and then, though, so testing again and again finds them more surely than any choice of patterns.
- A weak cell whose retention depends on the values around it can fail under some patterns and pass under others. Which ones depends on how the chip lays out cells and data, which dimmscrub doesn't know. In a study of 248 DDR3 chips ([Liu et al., ISCA 2013](https://users.ece.cmu.edu/~omutlu/pub/dram-retention-time-characterization_isca13.pdf)), each pattern on its own missed some of the failures that the patterns found together, in every family of chips tested; all 0s and all 1s together missed about 90% of them in one family. Repeating a fixed pattern found few new failures, while patterns that changed in every round kept finding more, and the authors point out that random patterns, unlike fixed ones, don't depend on how a chip maps data. Each of dimmscrub's passes is a round with new random-looking values, and dimmscrub can run hundreds of passes a year. That study let cells go seconds without a refresh, though. In a running machine, the memory controller refreshes every cell, nominally every 64 ms on DDR4 and every 32 ms on DDR5, and more often when hot, so a cell has to be much weaker before any test sees it fail. The hold doesn't stop refresh; it gives a weak cell time to fail between refreshes. A cell that weakens only now and then (variable retention time, which the study found to be common, and which can keep a cell strong or weak for hours) is more likely to be caught by passes spread over months than by a longer hold.
- Errors caused by settings that are too tight (XMP/EXPO timings, voltage) need load and heat, which dimmscrub avoids (see "What it can't find"). Patterns matter for them too, and Memtest86+'s bus stress test is aimed at them.

What MemTest86 and Memtest86+ test and dimmscrub doesn't:

- A march test, such as moving inversions, reads and checks each word just before writing it, going up through memory and then going down. So it finds a cell that a write to another cell changes, whichever of the two comes first in memory. dimmscrub writes the whole window before it reads any of it, so it misses such a change where the other cell comes earlier in the window: the changed cell's own write then covers the change. A march test also checks that each cell can change both ways. In each of dimmscrub's scans, every cell changes once, in the second write, and about half of the cells change both ways; later passes, with new seeds, give the other cells more chances.
- The own-address tests of MemTest86 and Memtest86+ give every word of RAM a different value at the same time, so they find two addresses far apart that the hardware sends to the same cells. dimmscrub fills only one window at a time, so its patterns don't reveal two such addresses in different windows. Such a fault corrupts data whichever program writes to either address, dimmscrub included.
- dimmscrub doesn't hammer rows, which is how a test finds a cell that flips when a nearby row is read many times. On a running machine, the rows next to a hammered row can hold the kernel's or other programs' data, which a flip would corrupt.

A weak cell that the on-die ECC of DDR5 corrects stays hidden from all three (see "What it can't find").

For new RAM, MemTest86 or Memtest86+ is the better test. After a change to memory settings, run one of them and a stress test under load and heat. dimmscrub keeps testing afterwards, while the machine is in use.

The kernel parameter `memtest=N` (with `CONFIG_MEMTEST`) makes the kernel test free memory at boot in N passes, which go through 17 fixed patterns (and start over after the 17th), and reserve what fails.

## On a machine with ECC

ECC here means the memory controller's, which needs ECC modules. The on-die ECC of DDR5 chips (see above) is something else, and every DDR5 module has it.

Where ECC works, the controller corrects one wrong bit in a word while dimmscrub reads the word, so dimmscrub gets the right value and doesn't log a `FLIP` line. The kernel records the correction instead. Where it does so depends on the platform: look at the `ce_count` files under `/sys/devices/system/edac/mc/mc*/`, at the kernel log (`journalctl -k`), and at rasdaemon's records if it runs. On an Intel CPU, a kernel with `CONFIG_RAS_CEC` keeps each page's first corrected error out of the EDAC count, and retires the page at the second; the kernel parameter `ras=cec_disable` turns that off. dimmscrub doesn't read any of these records. Its part is to write patterns to the frames that it reaches and to read them back, which gives the controller a chance to meet a cell that is going bad.

A word with more wrong bits than ECC can correct doesn't produce a `FLIP` line either: the kernel kills dimmscrub with SIGBUS and retires the frame, or panics where the CPU can't recover from the error. The kernel log says which.

A flip that dimmscrub itself reports, and that its second read confirms, is a reason to check whether ECC is on at all: some modules that claim ECC don't have it, and some motherboards don't turn it on. (`--inject` makes such a flip on any machine.)

## Side effects

- Other programs' pages, and cached pages of files, are moved out of each pageblock that
  dimmscrub claims, once per pass (again for each retry of a scan that a shortage of memory cut
  short), and out of some that the kernel then refuses. Cached pages stay cached, unless memory
  is short. A transparent huge page may be split, if the kernel doesn't find a free huge page
  to move it to.
- A memory block can't be taken offline while dimmscrub has frames of it.
- Huge pages of a hugetlb pool, free or in use, are left alone: the kernel refuses a pageblock
  that has one, so the RAM of the pools isn't tested.
- Claimed frames don't count as dimmscrub's memory anywhere (not in its RSS, nor against a
  cgroup's limit): while dimmscrub has them, `MemFree` and `MemAvailable` are lower by about the
  window's size, and for some seconds after it gives them back, they can still be lower by a
  part of it.
- If resctrl isn't mounted, dimmscrub mounts it on `/sys/fs/resctrl` wherever the kernel and
  CPU support it, even without bandwidth counters, and leaves it mounted with the default
  options. Something that wants other options must then remount it.
- Only one dimmscrub scans at a time: a second one exits, because the first one holds a lock on
  `/run/dimmscrub.lock`.
- A viewer asks for a pass by making `/run/dimmscrub.rescan`, which dimmscrub removes when it takes the request.
- For `dimmscrub watch`, dimmscrub keeps three files that only root may read: `/run/dimmscrub.status` (text, a line for each field; it has the physical addresses of flips), and `/run/dimmscrub.tested` and `/run/dimmscrub.window` (one bit for each 4 KiB frame of the physical address space, up to the highest frame marked: about 2 MiB each on a machine with 64 GiB).

## Testing

    cargo test         # unit tests
    tests/vm/test      # runs dimmscrub as root in a NixOS VM; needs x86-64 NixOS with KVM

`tests/vm/vm up` starts that VM in the background, and `tests/vm/vm ssh` gives a root shell
in it. The VM runs a kernel with the ramclaim driver: the commit of the `prime` branch of
https://github.com/ludios/linux that `tests/vm/default.nix` names, from a clone that it expects in
`../linux`, beside this repository (or where `DIMMSCRUB_LINUX` says). It builds that kernel first,
which takes about half an hour.
