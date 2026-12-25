# dimmscrub

dimmscrub tests the physical RAM of a running Linux machine in the background, up to a few hundred MiB at a time. It takes RAM from the kernel, writes known values to it, waits, and reads them back. A bit that reads back different from what dimmscrub wrote is a *flip*, and dimmscrub logs it.

It matters most on machines without ECC, but it's meant for every Linux machine. Where ECC works, the memory controller corrects a single wrong bit before dimmscrub sees it, so the evidence turns up in the kernel's error counters instead (see [On a machine with ECC](#on-a-machine-with-ecc)).

[`dimmscrub watch`](#watching) on a machine with 124.4 GiB of RAM:

![A map of physical RAM in rows of cells: green where dimmscrub has tested the RAM, and x where it couldn't. Above the map: dimmscrub, told to hurry, tested 44.4 GiB of 124.4 GiB in 70 seconds without finding a flip, and will test RAM again in 11 hours.](docs/watch.png)

Over time on a running machine:

![An animation of the same machine's map at the end of six scans in a row. The first scan began right after a reboot, and the sixth ended two days later. The first map is nearly all green, with 97% of RAM tested. The later maps have more patches of dark green, where only part of the RAM was tested, and more of x; the share of RAM tested falls to 93%, 91%, 88%, 87% and 87%.](docs/watch-over-time.gif)

## Requirements

Mainline Linux doesn't let a program take small pieces of RAM at addresses of its choosing, so dimmscrub needs a kernel with a driver that does (see [How it works](#how-it-works)).

- x86-64 with 4 KiB pages. The driver is for x86-64 only, and so is the way dimmscrub evicts what it wrote from the CPU's caches.
- A kernel with the [ramclaim driver](https://github.com/ludios/linux/blob/prime/Documentation/misc-devices/ramclaim.rst), which is on the `prime` branch of [ludios/linux](https://github.com/ludios/linux): `CONFIG_RAMCLAIM`, which needs `CONFIG_CONTIG_ALLOC` and `CONFIG_MEMORY_FAILURE`. If the driver is a module, it must be loaded before dimmscrub starts. `docs/dimmscrub.service` does that with systemd 245 or later; with an older systemd, or without the unit, run `modprobe ramclaim` first.
- `CONFIG_MEMORY_HOTPLUG`, without which `/sys/devices/system/memory` doesn't tell dimmscrub where RAM is.
- Root in the initial user namespace, because opening `/dev/ramclaim` takes `CAP_SYS_ADMIN` there; root in a rootless container doesn't have it.
- Optionally, `CONFIG_PROC_PAGE_MONITOR`, which most kernels have. With it, dimmscrub can test more of the RAM around data that the kernel fails to move.
- Optionally, [resctrl](https://docs.kernel.org/filesystems/resctrl.html) memory bandwidth monitoring (`CONFIG_X86_CPU_RESCTRL`, on AMD Zen 2 and later, and on Intel Xeon), so that dimmscrub can judge by DRAM traffic whether the machine is idle. Without it, dimmscrub goes by CPU use.

dimmscrub hasn't been run on a machine with several [NUMA nodes](https://docs.kernel.org/mm/physical_memory.html) since it began to take RAM through the driver. When the kernel moves data out of the RAM that dimmscrub takes, it keeps the data on the same node if it can.

## How it works

Linux divides physical RAM into units of several sizes. On x86-64:

- A [page frame](https://docs.kernel.org/mm/memory-model.html), or *frame*, is 4 KiB of physical RAM. Frame *n* starts at physical address *n* × 4096, and *n* is its page frame number (PFN). A frame holds a page of data, such as a piece of a program's memory, and the kernel can move most pages from one frame to another.
- A [pageblock](https://blogs.oracle.com/linux/linux-memory-compaction-part-1) is usually 512 frames (2 MiB) that start at a multiple of 2 MiB; dimmscrub asks the kernel for the size. The kernel tries to keep the pages that it can move to other frames (most programs' memory, and cached files) and the pages that it can't move (mostly its own data) in separate pageblocks.
- A [memory block](https://docs.kernel.org/admin-guide/mm/memory-hotplug.html#memory-hot-un-plug-granularity) is the unit in which RAM can be added to or removed from a running machine: 128 MiB or more. `/sys/devices/system/memory` lists them, and the kernel uses the RAM of the blocks that are *online*.

In mainline Linux, a program can get frames of its choosing only a whole memory block at a time, by taking the block offline, and the kernel refuses if a single page in the block can't be moved. The ramclaim driver works on smaller pieces. Through `/dev/ramclaim`, root can *claim* a run of frames inside one pageblock. The kernel [migrates](https://docs.kernel.org/mm/page_migration.html) whatever the frames hold to other frames, so that programs keep their data, and hands the emptied frames over. If dimmscrub dies, the kernel takes the frames back. The driver can also *retire* a claimed frame that turned out to be bad, which keeps the frame out of use until the next boot.

dimmscrub tests RAM one *window* at a time: a stretch of physical addresses, by default at most 512 MiB long. A *pass* goes through every window that has online RAM in it, from the lowest address to the highest. For each window, dimmscrub:

1. claims the window's frames, a pageblock at a time; where a pageblock has pages that the kernel can't move, dimmscrub claims what it can of the other frames, in runs of 8 or more;
2. writes a *pattern*, which gives each 64-bit word a value made from the word's position and from a seed that changes in every pass;
3. flushes the pattern out of the CPU's caches with [`clflush`](https://www.felixcloutier.com/x86/clflush), so that it sits in the DRAM chips;
4. waits `--hold` seconds (30 by default), which is the *hold*;
5. reads every word back and compares it with what it wrote;
6. repeats steps 2 to 5 with the complement of the pattern, which has every bit reversed;
7. gives back the frames that it hasn't retired.

dimmscrub can't test all of RAM, because the kernel can't move every page. Such a page costs dimmscrub the page's frame, and the frames next to it that are in runs of fewer than 8. Most of these pages are the kernel's own data, such as cached directory entries, and there are usually more of them the longer a machine is up. On a desktop with 124 GiB of RAM and large file system caches, they took a sixth of RAM after a day and a half, in two thirds of the pageblocks.

Programs' pages can be in the way too. A page that something has [pinned](https://docs.kernel.org/core-api/pin_user_pages.html), for direct I/O or a device, can't be moved either, and can also cost dimmscrub up to a few dozen frames after it, and all of a large folio (pages that the kernel handles as one, as it does for much of the file cache) that begins among them. If the pinned page is itself part of a large folio, such as a [transparent huge page](https://docs.kernel.org/admin-guide/mm/transhuge.html), dimmscrub leaves out the whole folio. The kernel also refuses every frame of a pageblock that has a page of a [hugetlb pool](https://docs.kernel.org/admin-guide/mm/hugetlbpage.html), free or in use, or a frame that the kernel reserved at boot. The log says how much of RAM each pass tested.

## Running

Building dimmscrub requires Rust 1.89 or newer.

    cargo build --release
    install -m 755 target/release/dimmscrub /usr/local/bin/
    install -m 644 docs/dimmscrub.service /etc/systemd/system/
    systemctl enable --now dimmscrub

This starts a first pass that takes all the memory bandwidth it can get (see [After a boot](#after-a-boot)). Such a pass took about one minute on a machine with 60 GiB of RAM, and two minutes on one with 124 GiB.

On NixOS, import `docs/dimmscrub.nix` instead. It builds dimmscrub and loads the driver, but it doesn't provide a kernel that has the driver: boot into one first, because without the driver dimmscrub exits with status 1, and the unit doesn't start it again.

The log is in the journal:

    journalctl -u dimmscrub -p crit          # flips, and failed checks at start
    journalctl -u dimmscrub -p info          # plus a coverage line per pass, and waits for memory
    journalctl -u dimmscrub                  # plus a few lines per window

These are the flags; [When it scans](#when-it-scans) explains what counts as idle, and what memory pressure is.

| Flag | Default | Meaning |
|---|---|---|
| `--hold SECONDS` | 30 | time each pattern sits in RAM before comparison |
| `--passes N` | 0 | exit after N passes; 0 runs forever |
| `--every HOURS` | 11 | start passes at least this far apart, with two exceptions (see [When it scans](#when-it-scans)) |
| `--within HOURS` | 72 | aim to finish each pass this long after it started, scanning while the machine is busy if need be; with 0, dimmscrub doesn't wait for the machine to be idle |
| `--idle-traffic MB/S` | 2000 | the machine is idle while its DRAM traffic averages under this |
| `--idle-cpu PERCENT` | 10 | without DRAM traffic counters, the machine is idle while less than this share of its CPU time is busy, or less than half of one CPU's time |
| `--max-pressure PERCENT` | 1.0 | don't start a window while memory pressure (PSI `some avg10`) is above this |
| `--max-window MIB` | 512, or 1% of RAM if less | the most RAM that a window may have; a window always has at least one pageblock |
| `--inject` | | flip one bit in the first window that dimmscrub tests, to test the alert and retirement path |

The unit gives dimmscrub a state directory, `/var/lib/dimmscrub` (with systemd's [`StateDirectory=`](https://www.freedesktop.org/software/systemd/man/latest/systemd.exec.html)). There dimmscrub keeps the progress of the current pass, and a record of each of the last 32 passes, which says what the pass tested and which flips it found. So a restart of dimmscrub continues the pass, or the wait for the next one, while [a boot](#after-a-boot) starts a new pass. Without a state directory, as when you run dimmscrub by hand, each run starts a new pass at once, and numbers its passes from 1.

dimmscrub exits with status 1 when a check at start fails (for example, on a kernel without the driver), with status 2 for bad arguments, and with status 75 after any other failure, such as a window whose scan failed. The log says why. The unit restarts dimmscrub 5 minutes after any exit other than status 0, 1 or 2, including death by the OOM killer or by SIGBUS.

## When it scans

Passes start at least 11 hours apart (`--every`). There are two exceptions: a boot starts two passes (see [After a boot](#after-a-boot)), and `r` in `dimmscrub watch` ends the wait for the next pass. Because 11 doesn't divide 24, the passes of a mostly idle machine start at a different time each day, and RAM gets tested in the warmth of the day as well as in the cool of the night.

Within a pass, dimmscrub scans whenever the machine is idle. On a busy machine, it spreads the remaining windows out, so that the pass still ends near its *deadline*, 72 hours after its start (`--within`).

The machine counts as idle while its DRAM traffic stays under `--idle-traffic`. dimmscrub reads the traffic from the CPU's memory bandwidth counters, through [resctrl](https://docs.kernel.org/filesystems/resctrl.html). Where it can't, it goes by CPU time instead: the machine is idle while less than `--idle-cpu` percent of its CPU time is busy, or less than half of one CPU's time. dimmscrub measures only while it sleeps itself, so that its own work doesn't count.

A window also waits while memory is short, even past the pass's deadline. dimmscrub starts a window only when taking it leaves a tenth of RAM available ([`MemAvailable`](https://docs.kernel.org/filesystems/proc.html#meminfo)), and only while memory pressure is at most `--max-pressure`. Memory pressure here is `some avg10` of the kernel's [pressure stall information](https://docs.kernel.org/accounting/psi.html) (PSI) for memory: the share of time in which some task waited for memory, averaged over about ten seconds. If available memory falls below a tenth while dimmscrub claims a window, or during a hold, dimmscrub gives the window back, and tries it again later.

dimmscrub claims, writes and compares at 512 MiB/s (its *pace*), so that other programs keep nearly all of the memory bandwidth. It runs at nice level 19, and sets its [`oom_score_adj`](https://docs.kernel.org/filesystems/proc.html#proc-pid-oom-adj-proc-pid-oom-score-adj-adjust-the-oom-killer-score) to 1000, so that the kernel prefers to kill dimmscrub when memory runs out.

At start, dimmscrub picks the smallest window size with which a pass would take at most half of `--every` on an idle machine, but no larger than `--max-window`. With the defaults, that is 52 MiB on a machine with 16 GiB of RAM, and 206 MiB with 64 GiB.

### Speeds

Root can make a pass go faster by naming a *speed* in a file, as with `echo veryfast > /run/dimmscrub.speed`, or with the keys `[` and `]` in `dimmscrub watch`. Each speed in this table also skips what the speeds above it skip:

| Speed | What dimmscrub skips |
|---|---|
| `normal` | nothing |
| `fast` | the wait for the machine to be idle |
| `veryfast` | the holds: dimmscrub reads each pattern back as soon as it has written it to the whole window |
| `speedrun` | the pace: dimmscrub claims, writes and compares as fast as it can, which takes memory bandwidth from other programs |

At every speed, a window waits while memory is short. When the pass ends, the speed goes back to `normal`. A speed that is set between passes is that of the next pass, unless dimmscrub is restarted before then. If the file holds anything but one of these names, the speed is `normal`. Without the holds, a pass is less likely to catch a cell that loses its value only now and then.

### After a boot

Soon after a boot, the kernel has put little of its own data into RAM, so a pass can usually test more of RAM than later. So the first pass after a boot goes at `speedrun`, unless you lower its speed, and when it ends, a pass at the normal speed follows without the wait of `--every` (unless dimmscrub was restarted during the first pass). dimmscrub gives up a pass that the boot interrupted.

This needs a state directory, by which dimmscrub tells a boot from a restart. A new state directory counts as a boot, so the first pass after installing dimmscrub goes at `speedrun` too.

## Watching

    sudo dimmscrub watch      # what the running dimmscrub is doing, drawn anew every second; q quits
    sudo dimmscrub status     # the same picture, printed once

Both need root, because the map is made of physical frame numbers, which the kernel shows only to root. In `dimmscrub watch`, `?` explains the picture and the keys. These are the main ones:

- `r` starts the next pass at once, while dimmscrub rests between passes. `touch /run/dimmscrub.rescan` does the same.
- `[` and `]` lower and raise the [speed](#speeds) until the pass ends.
- `<` and `>` show an earlier or a later pass of those that dimmscrub keeps a record of, and `l` goes back to the pass that dimmscrub is at.
- `f` lists the addresses of the pass's latest flips (up to 256) in place of the map.
- `p` draws the map in squares of pixels instead of characters, or goes back to characters. `-` and `+` make the squares smaller or bigger, from 1x1 to 16x16 pixels. Smaller squares can show more detail: the legend tells how much RAM each stands for. The next `dimmscrub watch` draws the map the same way, because these keys are remembered in `/root/.config/dimmscrub/watch.toml`. They work only in a terminal that shows [sixels](https://en.wikipedia.org/wiki/Sixel) and tells the size of its characters, such as foot, Konsole, `xterm -ti vt340`, or VS Code's terminal with its setting `terminal.integrated.enableImages` and GPU acceleration on. In tmux, the terminal around it has to show sixels too.

The map is physical RAM in address order, one memory block after another, without the gaps between blocks. Every cell stands for the same amount of RAM, which the legend under the map tells. A cell shows the first of these that applies to it:

- `B`: this pass found a flip in the cell.
- `W`, `H`, `R`: dimmscrub has claimed some of the cell's frames now, and is writing, holding, or comparing them. The letter is in lower case where those are under half of the cell's frames.
- `█`, `▓`, `▒`: this pass has tested all of the cell's frames, half of them or more, or fewer than half but at least one.
- `:`: the cell has frames in the window that dimmscrub is at.
- `x`: the pass got past the cell and couldn't claim any of its frames.
- `░`: the pass hasn't reached the cell yet.

A square of pixels has a color for each of these, which the legend shows. The colors don't tell whether dimmscrub has claimed under half of a square's frames.

Between passes, the picture is of the pass that ended (even after a restart). After dimmscrub has stopped, the picture keeps what it had tested.

## When it finds a flip

A `FLIP` line in the log gives the physical address, the value written, the value read, and a second read from RAM. A second read that is right points at the path between RAM and the CPU rather than at the frame.

If the second read is wrong too, dimmscrub retires the frame before it goes on to the next pattern or window, while the frame is still its own, so that nothing else can get it first. The kernel marks the frame as [poisoned](https://docs.kernel.org/mm/hwpoison.html), and counts it in `HardwareCorrupted` of `/proc/meminfo`. The frame stays out of use until reboot. The line that reports the retirement also gives a `memmap=4K$0x...` [kernel parameter](https://docs.kernel.org/admin-guide/kernel-parameters.html); add it to the kernel's command line to keep the frame out of use after reboots too (some bootloaders, such as GRUB, need the `$` escaped). A retired frame can't be moved, so later passes go around it.

Once the second read has been wrong in more than 16 frames of one window, dimmscrub doesn't retire any more of them, because that many point at unstable settings rather than at bad cells. Flips that recur at one address point at a bad cell. Single flips scattered over many addresses point at timings, voltage or temperature, which retiring frames doesn't fix.

`--inject` takes this path too, so it retires one healthy frame until reboot.

## On a machine with ECC

ECC here means the memory controller's, which needs ECC modules. The on-die ECC of DDR5 chips is something else, and every DDR5 module has it.

Where ECC works, the controller corrects one wrong bit in a word while dimmscrub reads the word, so dimmscrub doesn't log a `FLIP` line. The kernel records the correction instead, in a place that depends on the platform. Look at the `ce_count` files of [EDAC](https://docs.kernel.org/driver-api/edac.html) under `/sys/devices/system/edac/mc/mc*/`, at the kernel log (`journalctl -k`), and at the records of [rasdaemon](https://github.com/mchehab/rasdaemon) if it runs. On an Intel CPU, a kernel with `CONFIG_RAS_CEC` keeps each page's first corrected error out of the EDAC count, and by default tries to retire the page at the second. That fails while dimmscrub holds the page, as it usually still does when the kernel learns of an error that dimmscrub's own read met: the kernel log then says `unhandlable page`, the page stays in use, and its errors are counted from zero again. With the [kernel parameter](https://docs.kernel.org/admin-guide/kernel-parameters.html) `ras=cec_disable`, the kernel behaves as if it had been built without `CONFIG_RAS_CEC`, so EDAC is told of the first errors too. dimmscrub doesn't read any of these records, but its reads give the controller a chance to meet a cell that is going bad.

A word with more wrong bits than ECC can correct doesn't produce a `FLIP` line either. The kernel should then kill dimmscrub with SIGBUS and retire the frame (this hasn't been tested), or it panics where the CPU can't recover from the error. The kernel log says which.

A flip that dimmscrub itself reports, and that its second read confirms, is a reason to check whether ECC is on at all, unless `--inject` made the flip: some modules that claim ECC don't have it, and some motherboards don't turn it on.

## What it can't find

dimmscrub can find a cell that is stuck, or that loses its value between refreshes, in a frame that it has claimed. Its test is gentle, so it misses much of what a memory stress test finds:

- DDR5 chips correct one wrong bit in each 128-bit word inside the chip (on-die ECC), so a weak cell stays hidden until a second one in the same word fails too.
- Errors that need heavy memory traffic or heat, such as those of XMP/EXPO timings that are too tight, show up rarely, because dimmscrub moves little data and leaves the DIMMs cool.
- dimmscrub never tests the frames of the kernel's own data (slab caches, page tables, the kernel image), nor the frames next to them that are in runs of fewer than 8. It can't test the frame of a pinned page until the page is unpinned, or the frames of a hugetlb pool until the pool gives them up.
- dimmscrub doesn't see a flip in a frame while the frame holds someone else's data.

## Patterns, and how MemTest86 and Memtest86+ differ

dimmscrub's pattern gives each 64-bit word a hash (splitmix64) of the word's position in the window and of the pass's seed; its second pattern is the complement of the first. Because the values differ from word to word, two addresses in a window that the hardware wrongly sends to the same cells get different values, and one of them reads back wrong. Where the two share only some cells, their values can agree in those cells until a pass with another seed.

dimmscrub can't choose which cells a pattern charges. Memory controllers usually XOR the data with a keystream that depends on the address (data scrambling), and many DRAM chips store a 1 as a charged cell in some places and as an empty cell in others. Both preserve complements, so a pattern and its complement together put both values in every cell, and a stuck bit reads wrong in one of the two, unless ECC corrects it. Memory encryption (Intel TME, AMD SME or TSME) doesn't preserve complements. There, one scan finds a given stuck bit only three times in four, and later passes, with new seeds, are likely to find it.

How much the choice of patterns matters depends on the fault. A stuck bit, or a row, column or chip that returns fixed values, reads wrong under any pattern and its complement. Faults that recur at one place cause most of the errors seen in the field, as many as 95% in some of the systems that [Hwang et al. (ASPLOS 2012)](https://www.cs.toronto.edu/~bianca/papers/ASPLOS2012.pdf) studied, but many of them show up only now and then, so testing again and again finds them more surely than any choice of patterns.

A weak cell whose retention depends on the values around it fails under some patterns and passes under others. In 248 DDR3 chips, [Liu et al. (ISCA 2013)](https://users.ece.cmu.edu/~omutlu/pub/dram-retention-time-characterization_isca13.pdf) found that each pattern on its own missed some of these failures, that patterns that changed in every round kept finding new ones, and that a cell's retention can change over time. dimmscrub changes its pattern in every pass too, and passes spread over months are more likely than a longer hold to catch a cell that weakens only now and then. Their experiments let cells go seconds without a refresh, though. A running machine refreshes every cell, nominally every 64 ms on DDR4 and every 32 ms on DDR5, so a cell has to be much weaker before any test sees it fail.

[MemTest86](https://www.memtest86.com/) (from PassMark) and [Memtest86+](https://www.memtest.org/) (open source) boot in place of an operating system and test nearly all of RAM. Memtest86+'s bit fade test holds the same kind of pattern as dimmscrub's, besides all 0s and all 1s.

| | MemTest86 and Memtest86+ | dimmscrub, at its normal speed |
|---|---|---|
| Tests | about a dozen each, from address tests and moving inversions to bit fade and row hammer; Memtest86+ also has a bus stress test aimed at marginal settings, and its row hammer test is off by default | one pattern and its complement |
| Time from a word's write to its read | in the bit fade test, 5 minutes (MemTest86) or 2 minutes (Memtest86+) | `--hold` (30 s by default), plus the time to write the window |
| Speed | as fast as the CPU can write and read, on all cores at once in most tests | 512 MiB/s, while the machine is idle where it can be |
| RAM tested | nearly all of it | the frames that dimmscrub can claim |
| When | in a sitting, while the machine does nothing else | in the background, by default a pass at most once every 11 hours |

MemTest86 and Memtest86+ find faults that dimmscrub misses:

- A march test, such as moving inversions, reads and checks each word just before writing it, going up through memory and then down, so it finds a cell that a write to another cell changes. dimmscrub writes the whole window before it reads any of it, so when the other cell comes earlier in the window, the changed cell's own write covers the change.
- Their own-address tests give every word of RAM a different value at the same time, so they find two addresses far apart that the hardware sends to the same cells. dimmscrub fills one window at a time, so it misses two such addresses in different windows. Such a fault corrupts data whichever program writes to either address, dimmscrub included.
- Their row hammer tests read a row many times to make a cell in a nearby row flip. dimmscrub doesn't, because on a running machine the nearby rows hold the kernel's or other programs' data, which a flip would corrupt.

For new RAM, MemTest86 or Memtest86+ is the better test. After a change to memory settings, run one of them, and a stress test under load and heat. dimmscrub keeps testing afterwards, while the machine is in use.

With `CONFIG_MEMTEST`, the [kernel parameter](https://docs.kernel.org/admin-guide/kernel-parameters.html) `memtest=N` makes the kernel test free memory at boot in N passes, and reserve what fails.

## Side effects

- Each pass moves other programs' pages, and cached pages of files, out of the frames that dimmscrub claims, and out of some that the kernel then refuses. Cached pages stay cached, unless memory is short. A [transparent huge page](https://docs.kernel.org/admin-guide/mm/transhuge.html) may be split, if the kernel doesn't find a free huge page to move it to.
- Claimed frames don't count as dimmscrub's memory anywhere: not in its RSS, nor against a cgroup's limit. While dimmscrub has them, `MemFree` and `MemAvailable` are lower by about what it has claimed, and for some seconds after it gives them back, they can still be lower by a part of that.
- A memory block can't be taken offline while dimmscrub has frames of it.
- If resctrl isn't mounted, dimmscrub mounts it on `/sys/fs/resctrl` wherever the kernel and CPU support it, even without bandwidth counters, and leaves it mounted with the default options. Something that wants other options must then remount it.
- Only one dimmscrub scans at a time: a second one exits, because the first one holds a lock on `/run/dimmscrub.lock`.
- For `dimmscrub watch`, dimmscrub keeps `/run/dimmscrub.status`, `/run/dimmscrub.tested` and `/run/dimmscrub.window`, together about 4 MiB on a machine with 64 GiB. Only root may read them, because they have physical addresses.

## Testing

    cargo test         # unit tests
    tests/vm/test      # runs dimmscrub as root in a NixOS VM; needs x86-64 NixOS with KVM

The VM runs the commit of [ludios/linux](https://github.com/ludios/linux) that `tests/vm/default.nix` names, built from a clone in `../linux`, beside this repository (or where `DIMMSCRUB_LINUX` says). The first build of that kernel takes about half an hour. The top of `tests/vm/vm` says how to use the VM by hand.
