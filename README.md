# dimmscrub

dimmscrub tests the physical RAM of a running Linux machine in the background, a few dozen to a few hundred MiB at a time. It takes RAM from the kernel, writes known values to it, waits, and reads them back. A bit that reads back different from what dimmscrub wrote is a *flip*, and dimmscrub logs it.

It matters most on machines without ECC, but it's meant for every Linux machine. Where ECC works, the memory controller corrects a single wrong bit before dimmscrub sees it, so the evidence turns up in the kernel's error counters instead (see [On a machine with ECC](#on-a-machine-with-ecc)).

[`dimmscrub watch`](#watching) on a machine with 60.5 GiB of RAM, 4.9 hours into a pass:

![A map of physical RAM in rows of cells: green where this pass has tested the RAM, x where it couldn't, dark where it hasn't reached the RAM yet, and cyan H where it holds a pattern in the RAM now. Below the map: 45.1 GiB of 60.5 GiB tested so far, and no flips.](docs/watch.png)

## How it works

Linux divides physical RAM into units of several sizes. On x86-64, the only architecture that dimmscrub supports:

- A [page frame](https://docs.kernel.org/mm/memory-model.html), or *frame*, is 4 KiB of physical RAM. Frame number *n* starts at physical address *n* × 4096; *n* is its page frame number (PFN). A frame holds a page of data, such as a piece of a program's memory, and the kernel can move most pages from one frame to another.
- A [pageblock](https://blogs.oracle.com/linux/linux-memory-compaction-part-1) is 512 frames (2 MiB) that start at a multiple of 2 MiB. The kernel tries to keep the pages that it can move to other frames (most programs' memory, and cached files) and the pages that it can't move (mostly its own data, such as slab caches and page tables) in separate pageblocks.
- A [memory block](https://docs.kernel.org/admin-guide/mm/memory-hotplug.html#memory-hot-un-plug-granularity) is the unit in which RAM can be added to or removed from a running machine: 128 MiB or more. `/sys/devices/system/memory` lists them, and the kernel uses the RAM of the blocks that are *online*.

In mainline Linux, a program can get frames of its choosing only a whole memory block at a time, by taking the block offline, and the kernel refuses to take a block offline if a single page in it can't be moved. So dimmscrub needs a kernel with the [ramclaim driver](https://github.com/ludios/linux/blob/prime/Documentation/misc-devices/ramclaim.rst). Through `/dev/ramclaim`, root can *claim* frames by number, inside one pageblock at a time. The kernel [migrates](https://docs.kernel.org/mm/page_migration.html) whatever those frames hold to other frames, so that the programs that owned the data carry on, and hands the emptied frames over. It refuses the claim if something in the pageblock can't be moved. The claimer can map the frames and use them until it gives them back, and if it dies, the kernel takes them back. The driver can also *retire* a claimed frame that turned out to be bad, which keeps the frame out of use until the next boot. The driver, and the small changes to memory management that it needs, are on the `prime` branch of [ludios/linux](https://github.com/ludios/linux).

dimmscrub tests RAM one *window* at a time: a stretch of physical addresses, by default at most 512 MiB long. A *pass* goes through every window that has online RAM in it, from the lowest address to the highest. For each window, dimmscrub:

1. claims the window's frames, a pageblock at a time, and leaves out the pageblocks that the kernel refuses;
2. writes a *pattern*, which gives each 64-bit word a value made from the word's position and from a seed that changes in every pass;
3. flushes the pattern out of the CPU's caches with [`clflush`](https://www.felixcloutier.com/x86/clflush), so that it sits in the DRAM chips;
4. waits `--hold` seconds (30 by default), which is the *hold*;
5. reads every word back and compares it with what it wrote;
6. repeats steps 2 to 5 with the complement of the pattern, which has every bit reversed;
7. gives the frames back.

One page that can't be moved costs dimmscrub its whole pageblock. Such pages are mostly the kernel's own, but also pages that something has [pinned](https://docs.kernel.org/core-api/pin_user_pages.html) for the moment, for direct I/O or a device. The kernel also refuses a pageblock that has a page of a [hugetlb pool](https://docs.kernel.org/admin-guide/mm/hugetlbpage.html), free or in use. The contents of cached files can be moved, but the kernel's own data about files, such as cached directory entries, can't, so on a machine with large file system caches, a fifth of RAM or more can be out of reach. Each pass logs how much of RAM it tested, and each window's line in the log says how many of its pageblocks were left out.

dimmscrub picks the window size at start, and logs it: the smallest window with which a pass would take half of `--every` on an idle machine, so that a machine that is idle only half the time still gets a pass every `--every` hours. With the defaults, that is 52 MiB on a machine with 16 GiB of RAM, 206 MiB with 64 GiB, and 426 MiB with 128 GiB. `--max-window` caps it, by default at the lesser of 512 MiB and 1% of RAM. dimmscrub's memory use peaks at one window.

## Requirements

- x86-64 with 4 KiB pages. The driver is for x86-64 only, and so is the way dimmscrub evicts a window from the CPU's caches.
- A kernel with the ramclaim driver: `CONFIG_RAMCLAIM`, which needs `CONFIG_CONTIG_ALLOC` and `CONFIG_MEMORY_FAILURE`. If the driver is a module, it must be loaded before dimmscrub starts. `docs/dimmscrub.service` loads it through systemd's `modprobe@.service` (systemd 245 or later); without that unit, run `modprobe ramclaim` first.
- `CONFIG_MEMORY_HOTPLUG`, without which `/sys/devices/system/memory` doesn't list the memory blocks that tell dimmscrub where RAM is.
- Root on the host, not in a container, because opening `/dev/ramclaim` takes `CAP_SYS_ADMIN` in the initial user namespace.
- Optionally, [resctrl](https://docs.kernel.org/filesystems/resctrl.html) memory bandwidth monitoring (`CONFIG_X86_CPU_RESCTRL`, on AMD Zen 2 and later, and on Intel Xeon), so that dimmscrub can judge idleness by DRAM traffic. Without it, dimmscrub goes by CPU use.

dimmscrub hasn't been run on a machine with several [NUMA nodes](https://docs.kernel.org/mm/physical_memory.html) since it began to claim frames through the driver. The kernel moves a claimed frame's page to another frame of the same node if it can.

## Running

    cargo build --release
    install -m 755 target/release/dimmscrub /usr/local/bin/
    install -m 644 docs/dimmscrub.service /etc/systemd/system/
    systemctl enable --now dimmscrub

On NixOS, import `docs/dimmscrub.nix` instead. It builds dimmscrub and loads the driver, but it doesn't provide a kernel that has the driver: boot into one first, because without the driver dimmscrub exits with status 1, and the unit doesn't start it again. On our nixpkgs fork, set `services.dimmscrub.enable = true;` and don't import the file. The fork's module has an option for each flag below except `--passes` and `--inject`, named after the flag (`idleTraffic` for `--idle-traffic`).

    journalctl -u dimmscrub -p crit          # flips
    journalctl -u dimmscrub -p info          # plus a coverage line per pass, and waits for memory
    journalctl -u dimmscrub                  # plus a few lines per window

| Flag | Default | Meaning |
|---|---|---|
| `--hold SECONDS` | 30 | time each pattern sits in RAM before comparison |
| `--passes N` | 0 | exit after N passes; 0 runs forever |
| `--every HOURS` | 11 | start a pass at most this often, except that a boot, or `r` in `dimmscrub watch`, ends the wait for the next one |
| `--within HOURS` | 72 | aim to finish each pass this long after it started, scanning while the machine is busy if need be; `--every 0 --within 0` scans without pause |
| `--idle-traffic MB/S` | 2000 | the machine is idle while its DRAM traffic averages under this |
| `--idle-cpu PERCENT` | 5 | without DRAM traffic counters, the machine is idle while less than this share of its CPU time is busy |
| `--max-pressure PERCENT` | 1.0 | don't start a window while PSI memory `some avg10` is above this |
| `--max-window MIB` | 512, or 1% of RAM if less | the most RAM that a window may have, though a window always has at least one pageblock |
| `--inject` | | flip one bit in the first window that dimmscrub tests, to test the alert and retirement path |

`docs/dimmscrub.service` gives dimmscrub the directory `/var/lib/dimmscrub` (with systemd's [`StateDirectory=`](https://www.freedesktop.org/software/systemd/man/latest/systemd.exec.html)), where dimmscrub keeps the current pass's progress, so that a restart continues the pass instead of starting a new one.

dimmscrub exits with status 1 when a check at start fails (for example, on a kernel without the driver), with status 2 for bad arguments, and with status 75 after any other failure, such as a window whose scan failed. The log says why. The unit restarts dimmscrub 5 minutes after status 75, and the restart continues the pass at the window that failed.

## When it scans

A pass starts at most every 11 hours (`--every`), and a boot ends the wait for the next one. Within a pass, dimmscrub scans whenever the machine is idle. On a busy machine, it spreads the remaining windows out, so that the pass still ends within 72 hours of its start (`--within`). Because 11 doesn't divide 24, the passes of a mostly idle machine start at a different time each day, and RAM gets tested in the warmth of the day as well as in the cool of the night.

dimmscrub counts the machine as idle while its DRAM traffic stays under `--idle-traffic`. It reads the traffic from the CPU's memory bandwidth counters, through resctrl. Where those counters are missing, it goes by CPU time instead: the machine is idle while less than `--idle-cpu` percent of its CPU time is busy. dimmscrub measures only while it sleeps itself, during holds and while a window waits, so that its own work doesn't count.

A window also waits while memory is short, even past the pass's deadline. dimmscrub starts a window only when taking it leaves a tenth of RAM available ([`MemAvailable`](https://docs.kernel.org/filesystems/proc.html#meminfo)), and only while memory pressure is at most `--max-pressure`: the kernel's [pressure stall information](https://docs.kernel.org/accounting/psi.html) (PSI) for memory, `some avg10`, is the share of the last ten seconds in which some task waited for memory. If available memory falls below a tenth during a hold, dimmscrub cuts the scan short, and tries the window again later.

dimmscrub claims, writes and compares a window at 512 MiB/s, so that other programs keep nearly all of the memory bandwidth; a 512 MiB window takes about 5 s of this on top of its holds. It runs at nice level 19, and sets its [`oom_score_adj`](https://docs.kernel.org/filesystems/proc.html#proc-pid-oom-adj-proc-pid-oom-score-adj-adjust-the-oom-killer-score) to 1000, so that the kernel prefers to kill dimmscrub when memory runs out.

## Watching

    sudo dimmscrub watch      # what the running dimmscrub is doing, drawn anew every second; q quits
    sudo dimmscrub status     # the same picture, printed once

Both need root, because the map is made of physical frame numbers, which the kernel shows only to root. On a terminal, the picture is in color, as in the [screenshot](#dimmscrub) at the top. While dimmscrub rests between passes, `r` in `dimmscrub watch` makes it start the next pass at once, as `touch /run/dimmscrub.rescan` does.

The map is physical RAM in address order, one memory block after another, without the gaps between blocks. Each row starts with its address, and every cell stands for the same amount of RAM. A cell shows the first of these that applies to it:

- `B`: a flip was found in the cell since the scanner started.
- `W`, `H`, `R`: dimmscrub has claimed some of the cell's frames now, and is writing, holding, or comparing them. The letter is in lower case where those are under half of the cell's frames.
- `█`, `▓`, `▒`: this pass has tested all of the cell's frames, half of them or more, or fewer.
- `:`: the cell has frames in the window that "Now" names.
- `?`: the pass got past the cell before dimmscrub was restarted. A restart continues the pass, but forgets which frames the pass had tested.
- `x`: the pass got past the cell and couldn't claim any of its frames.
- `░`: the pass hasn't reached the cell yet.

Below the map, "Ends" guesses when the pass will end from its pace so far, and gives the pass's deadline. "Machine" is what dimmscrub measured during its last hold or wait. Between passes, the picture is of the pass that ended, and "Now" says when the next one starts. Once the scanner has stopped, the picture keeps what it had tested, and says that it isn't running.

## When it finds a flip

A `FLIP` line in the log gives the physical address, the value written, the value read, and a second read from RAM. A second read that is right points at the path between RAM and the CPU rather than at the frame.

If the second read is wrong too, dimmscrub retires the frame while the frame is still its own, so that nothing else can get it first. The kernel marks the frame as [poisoned](https://docs.kernel.org/mm/hwpoison.html), as it does when it soft-offlines a page, and counts it in `HardwareCorrupted` of `/proc/meminfo`. The line that reports the retirement also gives a `memmap=4K$0x...` [kernel parameter](https://docs.kernel.org/admin-guide/kernel-parameters.html) that keeps the frame out of use after a reboot (some bootloaders, such as GRUB, need the `$` escaped). A retired frame can't be moved, so later passes leave its pageblock out.

When more than 16 frames of one window hold wrong values, dimmscrub retires none of them, because that many point at unstable settings rather than at bad cells. Likewise, flips that recur at one address point at a bad cell, while single flips scattered over many addresses point at timings, voltage or temperature, which retiring frames doesn't fix.

`--inject` takes this path too, so it retires one healthy frame until reboot.

## What it can't find

dimmscrub finds a cell that is stuck, or that loses its value between refreshes, once dimmscrub has claimed the cell's frame. Its test is gentle, so it misses much of what a memory stress test finds:

- DDR5 chips correct one wrong bit in each 128-bit word inside the chip (on-die ECC), so a weak cell stays hidden until a second one in the same word fails too.
- Errors that need heavy memory traffic or heat, such as those of XMP/EXPO timings that are too tight, show up rarely, because dimmscrub moves little data and leaves the DIMMs cool.
- dimmscrub never tests the frames of the kernel's own data (slab caches, page tables, the kernel image), nor the other frames of their pageblocks.
- dimmscrub doesn't see a flip in a frame while the frame holds someone else's data.

## Patterns, and how MemTest86 and Memtest86+ differ

dimmscrub can't choose the charge that a cell holds. Memory controllers usually XOR the data with a keystream that depends on the address (data scrambling), and many DRAM chips store a 1 as a charged cell in some places and as an empty cell in others (true cells and anti cells), so 0xAA in every byte doesn't put a checkerboard of charge in the chips. But both of those preserve complements: where a pattern leaves a cell charged, its complement leaves the cell empty. So a pattern followed by its complement puts both values in every cell, and a stuck bit reads wrong in one of the two, unless ECC corrects it. A memory controller that encrypts memory (Intel TME, AMD SME or TSME) breaks this. There, one scan finds a given stuck bit only three times in four, and later passes, with new seeds, are likely to find it.

dimmscrub's pattern is a hash (splitmix64) of each word's position and of the pass's seed. Two addresses in a window that the hardware wrongly sends to the same cells therefore get different values, and one of them reads back wrong. The new seed of each pass also changes which values sit next to each other. Memtest86+'s bit fade test uses the same kind of pattern, besides all 0s and all 1s.

[MemTest86](https://www.memtest86.com/) (from PassMark) and [Memtest86+](https://www.memtest.org/) (open source) boot in place of an operating system and test nearly all of RAM:

| | MemTest86 and Memtest86+ | dimmscrub |
|---|---|---|
| Tests | about a dozen each: address tests (walking ones, each word's own address), moving inversions (ones and zeros, 8-bit, 32- or 64-bit, random), modulo 20, block moves, and bit fade. MemTest86 also has random number sequences, a row hammer test and a DMA test; Memtest86+ also has a bus stress test (read/write turnaround) aimed at marginal settings, and a row hammer test that is off by default | one hash of each word's position, and its complement |
| Order of reads and writes | moving inversions read, check and write each word, going up through memory and then going down, as a march test does | the whole window is written, then read |
| Time between a word's write and its read | depends on the test; in the bit fade test, 5 minutes (MemTest86) or 2 minutes (Memtest86+) | `--hold` (30 s), plus the time to write the window |
| Load | as fast as the CPU can write and read, on all cores at once in most tests | the window is written and read at 512 MiB/s, while the machine is idle where it can be |
| RAM tested | nearly all of it | the pageblocks that dimmscrub can claim |
| When | in a sitting of one or more passes, while the machine does nothing else | in the background, by default a pass at most once every 11 hours |

How much the choice of patterns matters depends on the fault. A stuck bit, or a row, column or chip that returns fixed values, reads wrong with any pattern followed by its complement. Faults that recur at one place cause most of the errors seen in the field: as many as 95% in some of the large fleets studied by [Hwang et al. (ASPLOS 2012)](https://www.cs.toronto.edu/~bianca/papers/ASPLOS2012.pdf). Many of them show up only now and then, so testing again and again finds them more surely than any choice of patterns.

A weak cell whose retention depends on the values around it fails under some patterns and passes under others, depending on how the chip lays out cells and data, which dimmscrub doesn't know. In a study of 248 DDR3 chips ([Liu et al., ISCA 2013](https://users.ece.cmu.edu/~omutlu/pub/dram-retention-time-characterization_isca13.pdf)), each pattern on its own missed some of the failures that the patterns found together, and patterns that changed in every round kept finding new failures, as dimmscrub's passes do. That study let cells go seconds without a refresh, though. In a running machine, the memory controller refreshes every cell, nominally every 64 ms on DDR4 and every 32 ms on DDR5, so a cell has to be much weaker before any test sees it fail. A cell that weakens only now and then (variable retention time, which the study found to be common) is more likely to be caught by passes spread over months than by a longer hold.

MemTest86 and Memtest86+ find three kinds of fault that dimmscrub misses:

- A march test, such as moving inversions, reads and checks each word just before writing it, going up through memory and then down, so it finds a cell that a write to another cell changes. dimmscrub writes the whole window before it reads any of it, so it misses such a change when the other cell comes earlier in the window: the changed cell's own write covers it.
- Their own-address tests give every word of RAM a different value at the same time, so they find two addresses far apart that the hardware sends to the same cells. dimmscrub fills one window at a time, so it misses two such addresses in different windows.
- They can hammer rows, to find a cell that flips when a nearby row is read many times. dimmscrub doesn't, because on a running machine the nearby rows hold the kernel's or other programs' data, which a flip would corrupt.

For new RAM, MemTest86 or Memtest86+ is the better test. After a change to memory settings, run one of them, and a stress test under load and heat. dimmscrub keeps testing afterwards, while the machine is in use.

Linux has a test of its own at boot: with `CONFIG_MEMTEST`, the [kernel parameter](https://docs.kernel.org/admin-guide/kernel-parameters.html) `memtest=N` makes the kernel test free memory in N passes, which go through 17 fixed patterns (and start over after the 17th), and reserve what fails.

## On a machine with ECC

ECC here means the memory controller's, which needs ECC modules. The on-die ECC of DDR5 chips is something else, and every DDR5 module has it.

Where ECC works, the controller corrects one wrong bit in a word while dimmscrub reads the word, so dimmscrub gets the right value and doesn't log a `FLIP` line. The kernel records the correction instead, in a place that depends on the platform: look at the `ce_count` files of [EDAC](https://docs.kernel.org/driver-api/edac.html) under `/sys/devices/system/edac/mc/mc*/`, at the kernel log (`journalctl -k`), and at the records of [rasdaemon](https://github.com/mchehab/rasdaemon) if it runs. On an Intel CPU, a kernel with `CONFIG_RAS_CEC` keeps each page's first corrected error out of the EDAC count, and retires the page at the second; the kernel parameter `ras=cec_disable` turns that off. dimmscrub doesn't read any of these records. Its part is to write patterns to the frames that it reaches and to read them back, which gives the controller a chance to meet a cell that is going bad.

A word with more wrong bits than ECC can correct doesn't produce a `FLIP` line either. The kernel should then kill dimmscrub with SIGBUS and retire the frame (this hasn't been tested), or it panics where the CPU can't recover from the error. The kernel log says which.

A flip that dimmscrub itself reports, and that its second read confirms, is a reason to check whether ECC is on at all: some modules that claim ECC don't have it, and some motherboards don't turn it on. (`--inject` makes such a flip on any machine.)

## Side effects

- Each pass moves other programs' pages, and cached pages of files, out of the pageblocks that dimmscrub claims, and out of some that the kernel then refuses. A window that is tried again after memory ran short moves them again. Cached pages stay cached, unless memory is short. A [transparent huge page](https://docs.kernel.org/admin-guide/mm/transhuge.html) may be split, if the kernel doesn't find a free huge page to move it to.
- Claimed frames don't count as dimmscrub's memory anywhere: not in its RSS, nor against a cgroup's limit. While dimmscrub has them, `MemFree` and `MemAvailable` are lower by about what it has claimed, and for some seconds after it gives them back, they can still be lower by a part of that.
- A memory block can't be taken offline while dimmscrub has frames of it.
- If resctrl isn't mounted, dimmscrub mounts it on `/sys/fs/resctrl` wherever the kernel and CPU support it, even without bandwidth counters, and leaves it mounted with the default options. Something that wants other options must then remount it.
- Only one dimmscrub scans at a time: a second one exits, because the first one holds a lock on `/run/dimmscrub.lock`.
- For `dimmscrub watch`, dimmscrub keeps `/run/dimmscrub.status`, `/run/dimmscrub.tested` and `/run/dimmscrub.window`, which only root may read, because they have physical addresses. The last two have a bit for each frame, about 2 MiB each on a machine with 64 GiB.

## Testing

    cargo test         # unit tests
    tests/vm/test      # runs dimmscrub as root in a NixOS VM; needs x86-64 NixOS with KVM

`tests/vm/vm up` starts that VM in the background, and `tests/vm/vm ssh` gives a root shell in it. The VM runs the commit of the `prime` branch of [ludios/linux](https://github.com/ludios/linux) that `tests/vm/default.nix` names, built from a clone in `../linux`, beside this repository (or where `DIMMSCRUB_LINUX` says). The first build of that kernel takes about half an hour.
