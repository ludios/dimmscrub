# dimmscrub

Background scanner that tests physical RAM on Linux and reports bits that unexpectedly flipped. More important for machines without ECC, but intended to be run everywhere.

(Where ECC works, the memory controller corrects a wrong bit on its way to dimmscrub, so dimmscrub's own log rarely shows a flip; "On a machine with ECC" says where to look instead.)

## How it reaches RAM it does not own

For each memory block in `/sys/devices/system/memory`:

1. `offline` the block: the kernel migrates every movable page out of it.
2. `online_movable` it: the block becomes ZONE_MOVABLE, which anonymous allocations prefer.
3. Allocate and lock one block's worth of memory (the window); read its frame numbers from
   `/proc/self/pagemap`.
4. For a pattern (a hash of each word's position, seeded anew in each pass) and then for its
   complement: write, `clflush`, wait `--hold` seconds, compare.
5. Free the window, `offline` the block again, `online_kernel` it back into its old zone.

Blocks holding kernel data cannot be offlined. Neither the first nor the last block of zone
DMA32 (or DMA) is claimed, because `online_kernel` would return it to zone Normal instead.
Blocks that hold hugetlb pages aren't claimed either, because an offline would dissolve the
free ones and shrink their pool. For those blocks, the window is allocated without a claim
and tests whichever free frames the kernel hands out. These are mostly the same frames every
time, so a window is freed without a test when fewer than half of its frames are new in this
pass. Each pass logs how much of RAM was actually tested.

Peak memory use is one memory block: `cat /sys/devices/system/memory/block_size_bytes`
(128 MiB on most x86-64 machines, up to 2 GiB on bare metal with 64 GiB or more). The files
for `dimmscrub watch` take a few MiB more (see Side effects).

## When it scans

A pass over all blocks starts at most once every `--every` hours (11), except that a boot ends the wait for the next pass. In a pass, the next block is scanned as soon as the machine is idle. While the machine is busy, a block waits until it is due: the blocks left in the pass are spread evenly over the time left until `--within` hours (72) after the pass started. So a machine that is mostly idle gets a pass every 11 hours, if a pass takes less than that. As 11 doesn't divide 24, those passes start at times of day that keep changing, so that RAM gets tested at the temperatures of both day and night. A machine that is idle only at night does most of its scanning at night: until then, a pass that starts by day scans a block only when one falls due. A machine that is never idle still gets a pass every three days. Whatever its deadline, a block also waits while memory is short (see below).

The machine counts as idle while its DRAM traffic averages under `--idle-traffic` MB/s.
dimmscrub reads that traffic, for the tasks of every resctrl group, from the CPU's memory
bandwidth counters (resctrl), and mounts `/sys/fs/resctrl` for them if nothing has. Where those
counters are missing or unavailable for any L3 cache or for any group with tasks or CPUs (as for
one of the two L3 caches of a Ryzen 9955HX in our testing), and over a time in which a resctrl
group was removed, it goes by CPU time instead: the machine counts as idle while less than
`--idle-cpu` percent of it is busy (neither idle nor waiting for IO). dimmscrub measures only
while it sleeps itself, so that its own work doesn't count: over each window's holds, and over
each minute (or less, until the block is due) that a block waits. A hold shorter than a second
is too short to tell whether the machine is idle, so with `--hold` under 1, the block after each
scanned window waits for at least one watch of a minute (or less, until the block is due), even
on an idle machine.

Under systemd, `StateDirectory=dimmscrub` (as in `docs/dimmscrub.service`) gives dimmscrub `/var/lib/dimmscrub`, where it keeps the current pass's progress. A restart then continues the pass where it stopped, or keeps waiting for the next pass (unless the machine has booted since the wait began), instead of starting a pass at once. A pass whose deadline went by while dimmscrub wasn't running gets a whole `--within` hours again.

dimmscrub exits with status 1 when a check at start fails: for pages that aren't 4 KiB, for frame numbers that pagemap hides, or for a limit on locked memory that is below a block, for example. It exits with status 75 after any other failure, such as another dimmscrub holding the lock, a claim that a killed dimmscrub left and that can't be undone yet, or a block whose scan failed. The log says why. `docs/dimmscrub.service` restarts dimmscrub 5 minutes after status 75, but not after status 1. With the progress file, the restart continues the pass at the block that failed.

## Requirements

- root (frame numbers in pagemap, `mlock` of a whole block, memory block state changes)
- `CONFIG_MEMORY_HOTPLUG`, for `/sys/devices/system/memory`, which even `--no-claim` reads
- `CONFIG_MEMORY_HOTREMOVE` to claim blocks; without it, only the unclaimed fallback works
- `CONFIG_MEMORY_FAILURE`, and `vm.enable_soft_offline` left at 1, to retire a failing frame;
  without them, dimmscrub only reports it
- 4 KiB pages; with another page size (as on some arm64 and ppc64 kernels), dimmscrub stops at start
- x86-64 for the cache eviction; elsewhere a window may be partly verified from CPU cache
- one NUMA node with memory, to claim blocks; while several have memory, dimmscrub tests free
  frames only, as with `--no-claim`, because a claimed block's window often comes from another
  node (so the block isn't tested), a claim moves the block's pages to another node, and a DMA32
  block beside another node's DMA32 can end up in zone Normal until reboot

Optional:

- resctrl memory bandwidth monitoring (`CONFIG_X86_CPU_RESCTRL`; AMD Zen 2 and later, Intel
  Xeon) to judge idleness by DRAM traffic; without it, dimmscrub goes by CPU use

## Running

    cargo build --release
    install -m 755 target/release/dimmscrub /usr/local/bin/
    install -m 644 docs/dimmscrub.service /etc/systemd/system/
    systemctl enable --now dimmscrub

On NixOS, import `docs/dimmscrub.nix` instead. Or, on our nixpkgs fork, set
`services.dimmscrub.enable = true;` without that import (both define the dimmscrub unit). The
fork's module has an option for each flag below except `--passes` and `--inject`, named after
the flag (`idleTraffic` for `--idle-traffic`, `claim = false` for `--no-claim`).

    journalctl -u dimmscrub -p crit          # flips
    journalctl -u dimmscrub -p info          # plus a coverage line per pass, and waits for memory
    journalctl -u dimmscrub                  # plus a few lines per block

| Flag | Default | Meaning |
|---|---|---|
| `--hold SECONDS` | 30 | time each pattern sits in RAM before comparison |
| `--passes N` | 0 | exit after N passes; 0 runs forever |
| `--every HOURS` | 11 | start a pass at most this often, except that a boot ends the wait for the next one |
| `--within HOURS` | 72 | finish each pass this long after it started, scanning while the machine is busy if need be; `--every 0 --within 0` scans without pause |
| `--idle-traffic MB/S` | 2000 | the machine is idle while its DRAM traffic averages under this |
| `--idle-cpu PERCENT` | 5 | without DRAM traffic counters, the machine is idle while less than this share of its CPU time is busy |
| `--max-pressure PERCENT` | 1.0 | don't start a window while PSI memory `some avg10` is above this |
| `--no-claim` | | don't claim blocks; test free frames only (at start, a claim that a killed dimmscrub left is still undone) |
| `--inject` | | flip one bit in the first claimed window (the first window where dimmscrub doesn't claim blocks), to test the alert and retirement path |

It sets its own `oom_score_adj` to 1000 and nice level to 19. It writes and compares a window
at 512 MiB/s, so that other programs keep nearly all of the memory bandwidth; a 2 GiB block
thus takes about 16 s of this on top of its holds. Two steps of each block still run at full
speed in the kernel: claiming the block moves other programs' pages out of it, and locking the
window zeroes its pages. It starts a window only when
that leaves a tenth of RAM available, and drops the window if availability falls below a
tenth during the wait.

## Watching

    sudo dimmscrub watch      # what the running dimmscrub is doing, drawn anew every second; q quits
    sudo dimmscrub status     # the same picture, printed once

Both need root, because the picture is made of physical frame numbers, which the kernel keeps from other users. This is the test VM, 54 s into a pass with `--hold 3 --within 0`:

    dimmscrub on dimmscrub-vm
    24 memory blocks of 128 MiB; each cell is 8 MiB of physical RAM
              0x0 xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx▓████████████▓▓▓▓██████████████▓
       0x20000000 ▓██████████████▓▓▓█████████████▓▓▓█████████████▓xxxxxxxxxxxxxxxx
       0x40000000 ▓██████████████▓HHHHHHHHHHHHHHHH░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░
       0x60000000 ░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░
      0x100000000 ░░░░░░░░░░░░░░░░hhh░▒░▒hhhhhh░▒░░░░▒▒hhh█████████████h░░░░░░░░░░
      0x120000000 ░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░░▒░░░░░▒
    Now      block 9 at 0x48000000: holding pattern 1 of 2 in its frames; 1 s left
    Pass     1, started Fri 13:58 (54 s ago); 9 of 24 blocks visited, 6 claimed
    Tested   884 MiB of 2.8 GiB (30%), at 58.0 GiB/h
    Done     about Fri 14:00 (in 89 s) at this pass's pace so far
    Machine  idle when last watched: 0.0% of CPU time busy (idle below 5%)
    Flips    none since the scanner started
    █ ▓ ▒ tested: all of the cell, half or more, less   W being written   H held
    R being compared   w h r the same, in under half of the cell
    : the block in turn   ░ not reached yet   x not tested   B flip

The map is physical RAM in address order, one memory block after another. Each row starts with its address, and every cell stands for the same amount of RAM. A cell shows the first of these that applies to it:

- `B`: a flip was found in the cell.
- `W`, `H`, `R`: the window that is in RAM now has frames in the cell, and is being written, held, or compared. The letter is in lower case where the window has under half of the cell's frames. A claimed block's window is the block itself, apart from a few frames that the kernel took from elsewhere (the `h` cells above). The window of a block that couldn't be claimed is scattered over whatever RAM was free.
- `█`, `▓`, `▒`: this pass has tested all of the cell's frames, half of them or more, or fewer.
- `:`: it is the turn of the cell's block.
- `?`: the pass visited the cell's block before dimmscrub was restarted. A restart continues the pass, but forgets which frames the pass had tested.
- `x`: the pass visited the cell's block and didn't test these frames. Mostly, these are blocks that couldn't be claimed.
- `░`: the pass hasn't reached the cell's block yet.

"Done" extrapolates from the blocks that the pass has visited so far. A pass speeds up while the machine is idle and slows down while it is busy, so this is a guess; it comes with the pass's deadline, which is `--within` after the pass's start (the pass above doesn't have one). Once the scanner has stopped, the picture keeps what the scanner had tested, and says that it isn't running. "Machine" is what dimmscrub measured during its last hold or wait, with the limit (`--idle-traffic` or `--idle-cpu`) that it compared this with.

## When it finds something

A `FLIP` line gives the physical address, the expected and found values, and a second read
from RAM. A second read that is right points at the path between RAM and the CPU rather than
at the frame.

If the second read is wrong too, and a lookup after the scan finds the page in the frame it was
in before the scan, dimmscrub asks the kernel to retire the frame until reboot (soft-offlining,
through `/sys/devices/system/memory/soft_offline_page`), once the window is freed and its block
is back in its zone. The line that says so also gives a `memmap=4K$0x...` kernel parameter that
excludes the frame at boot (some bootloaders, such as GRUB, need the `$` escaped). When more
than 16 frames of one window hold wrong values, dimmscrub retires none of them: that many
point at unstable settings rather than at bad cells.

After an offline, the kernel refuses to online a block with a retired frame, so dimmscrub
doesn't claim such a block again.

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
- Frames that the kernel itself uses (slab, page tables, the kernel image) are never tested.
- A frame that flips while it holds someone else's data goes unseen.

Flips that recur at one address point at a bad cell. Single flips scattered over many
addresses point at unstable settings (timings, voltage, temperature), which retiring frames
doesn't fix.

The kernel parameter `memtest=N` (with `CONFIG_MEMTEST`) makes the kernel test free memory at
boot in N passes, each with another pattern, and reserve what fails.

## On a machine with ECC

ECC here means the memory controller's, which needs ECC modules. The on-die ECC of DDR5 chips (see above) is something else, and every DDR5 module has it.

Where ECC works, the controller corrects one wrong bit in a word while dimmscrub reads the word, so dimmscrub gets the right value and doesn't log a `FLIP` line. The kernel records the correction instead. Where it does so depends on the platform: look at the `ce_count` files under `/sys/devices/system/edac/mc/mc*/`, at the kernel log (`journalctl -k`), and at rasdaemon's records if it runs. On an Intel CPU, a kernel with `CONFIG_RAS_CEC` keeps each page's first corrected error out of the EDAC count, and retires the page at the second; the kernel parameter `ras=cec_disable` turns that off. dimmscrub doesn't read any of these records. Its part is to write patterns to the frames that it reaches and to read them back, which gives the controller a chance to meet a cell that is going bad.

A word with more wrong bits than ECC can correct doesn't produce a `FLIP` line either: the kernel kills dimmscrub with SIGBUS and retires the frame, or panics where the CPU can't recover from the error. The kernel log says which.

A flip that dimmscrub itself reports, and that its second read confirms, is a reason to check whether ECC is on at all: some modules that claim ECC don't have it, and some motherboards don't turn it on. (`--inject` makes such a flip on any machine.)

## Side effects

- About 6 kernel log lines per claimed block ("Built 1 zonelists ..."), plus udev events.
  Each block that cannot be offlined because of a page the kernel cannot move adds a dump of
  that page ("page dumped because: unmovable page"), about 6 more lines, once per pass.
- Other processes' pages in a claimed block are migrated out of it once per pass (again for
  each retry of a scan that a shortage of memory cut short), and some of them may land in a
  block that is claimed later in the pass.
- If killed while holding a claim, the block stays in ZONE_MOVABLE (or offline) until the
  next start, which reads `/run/dimmscrub.claim` and puts it back.
- A block in which the kernel retires a frame while dimmscrub holds the claim (as the kernel does after an error that ECC couldn't correct) stays in ZONE_MOVABLE until reboot: after an offline, the kernel would refuse to online it.
- If resctrl isn't mounted, dimmscrub mounts it on `/sys/fs/resctrl` wherever the kernel and
  CPU support it, even without bandwidth counters, and leaves it mounted with the default
  options. Something that wants other options must then remount it.
- Only one dimmscrub scans at a time: a second one exits, because the first one holds a lock on
  `/run/dimmscrub.lock`.
- For `dimmscrub watch`, dimmscrub keeps three files that only root may read: `/run/dimmscrub.status` (text, a line for each field; it has the physical addresses of flips), and `/run/dimmscrub.tested` and `/run/dimmscrub.window` (one bit for each 4 KiB frame of the physical address space, up to the highest frame marked: about 2 MiB each on a machine with 64 GiB).

## Testing

    cargo test         # unit tests
    tests/vm/test      # runs dimmscrub as root in a NixOS VM; needs x86-64 NixOS with KVM

`tests/vm/vm up` starts that VM in the background, and `tests/vm/vm ssh` gives a root shell
in it.
