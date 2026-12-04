Checked against Linux 6.18 source on 2026-12-04 (with reviews by GPT-6 Pro, Astra 6.2 and Fable 5.2).

- mlock doesn't pin a page to its frame: compaction moves mlocked pages while `vm.compact_unevictable_allowed` is 1, the default except on PREEMPT_RT (`isolate_migratepages()`, mm/compaction.c). While a page moves, pagemap shows it without the present bit (`pte_to_pagemap_entry()`).
- A block with a poisoned (retired) frame can be offlined, but `memory_block_online()` (drivers/base/memory.c) then refuses to online it with EHWPOISON, since 6.2. So flipscan never claims such a block, and leaves a claimed one where it is.
- Soft-offlining moves whatever a frame holds elsewhere (or takes a free frame off the free lists) and poisons the frame until reboot. flipscan uses `/sys/devices/system/memory/soft_offline_page`, which takes a physical byte address, after it has freed the window and undone the claim; `madvise(MADV_SOFT_OFFLINE)` would look the page up again itself, and may find a new frame if compaction moved the page. Either needs CAP_SYS_ADMIN and `CONFIG_MEMORY_FAILURE` (without it, the sysfs file is missing), and fails with EOPNOTSUPP when `vm.enable_soft_offline` is 0 (6.11+).
- `unpoison_memory()` (debugfs `hwpoison/unpoison-pfn`, module hwpoison_inject) undoes soft-offlining, unless a real hardware memory failure has happened since boot. tests/vm/poison.py uses it.
- `offline_pages()` checks `signal_pending()`, returns EINTR, and puts the block back online (the pages it moved stay moved). `lock_device_hotplug_sysfs()` calls `restart_syscall()`, which restarts the write regardless of SA_RESTART, so one SIGALRM can be swallowed; hence the repeating timer.
- `online_kernel` puts a block in the lowest zone of the block's own node whose span intersects it, or else in Normal (`default_kernel_zone_for_pfn()`); offlining the first or last block of DMA32 shrinks DMA32's span (`shrink_zone_span()`).
- A claim steers the window only while the claimed block is ZONE_MOVABLE's only free memory: online_movable frees the block's pages to the tail of the free lists (`__free_pages_core()` with FPI_TO_TAIL), so other free Movable frames are handed out first. So flipscan must not leave blocks in Movable, and `movablecore=` doesn't help it.
- Offlining dissolves free hugetlb pages in the block and lowers the pool size (`dissolve_free_hugetlb_folio()`: `max_huge_pages--`).
- A failed offline makes `set_migratetype_isolate()` dump the unmovable page (about 6 kernel log lines).
- Memory controllers XOR data with an address-dependent keystream, so 0xAA/0x55 don't make a checkerboard of charge; a pattern and its complement still put both values in every cell.
- DDR5 on-die ECC corrects one bit per 128-bit word inside the chip, so one weak cell stays invisible to software.
- With working ECC between DIMM and memory controller, the controller corrects a single wrong bit during flipscan's read, so flipscan reads the right value and doesn't report a flip; that read is what makes the kernel record the error. EDAC counts it (`/sys/devices/system/edac/mc/mc*/ce_count`), with one exception: on Intel with CONFIG_RAS_CEC, `cec_notifier()` takes each page's first corrected error (it sets `MCE_HANDLED_CEC`, and `skx_mce_check_error()` then returns early), and soft-offlines the page at the second (`action_threshold = 2` in `cec_init()`). AMD Zen is spared: `amd_mce_usable_address()` is false for a corrected error, so the collector skips it. flipscan doesn't read any of these records.
- Untested: an uncorrectable error under flipscan's read should arrive as SIGBUS, which flipscan doesn't handle, so flipscan dies (or the machine panics, where the CPU can't recover). If the kernel poisoned the frame and the frame is in the claimed block, `unclaim` leaves the block in ZONE_MOVABLE until reboot, which is what the point about steering above says to avoid; the collector's soft-offline during a claim ends the same way. Undecided: whether to leave such a block offline instead, or to stop claiming until reboot.
- On xclank (Ryzen 9950X3D, 2 × DDR5, 64 GiB in 33 blocks of 2 GiB), PSI memory `some avg10` is often well above 1 (swap-ins), even with 27+ GiB available.

Ideas from those reviews that aren't done:

- a quick first pass (hold of about 1 s) to find stuck bits soon after boot, at the cost of more migration in a short time;
- backing off from blocks that fail to be claimed, instead of retrying (and dumping a page) every pass;
- an exit status that tells systemd's RestartPreventExitStatus a permanent error from a transient one;
- DIMM temperature (spd5118 hwmon) in FLIP and pass lines;
- support for several NUMA nodes: see "What a two-node VM showed.md", which also says what `mbind()` can't fix.
