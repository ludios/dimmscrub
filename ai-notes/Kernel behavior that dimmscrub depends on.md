dimmscrub claims frames through the ramclaim driver, which isn't in mainline: it is on branch `prime` of ~/code/system/linux (github.com/ludios/linux), as the commits on top of the stable tag, with `Documentation/misc-devices/ramclaim.rst` and selftests in `tools/testing/selftests/ramclaim/`. See "How the ramclaim driver is developed and tested.md". Checked against Linux 6.18.66 source, 2026-12-05.

What the driver gives, and its limits:

- A claim is `alloc_contig_range()` on a run of pages inside one pageblock (2 MiB). Outside ZONE_MOVABLE, the kernel checks the whole pageblock at each end of a range for unmovable pages (`isolate_single_pageblock()`), so one slab or page-table page anywhere in a pageblock fails a claim of any part of it. dimmscrub therefore claims whole pageblocks, and a retired (poisoned) frame costs later passes its pageblock.
- The claimed frames are mapped `VM_PFNMAP`. `/proc/PID/pagemap` doesn't show such a mapping's frames, and `/proc/PID/mem` and ptrace can't read it, so the tests learn a window's frames from `/run/dimmscrub.window`, and flip bits from outside the VM.
- A claim fails with EBUSY rather than wait while memory is hot-plugged or offlined: an offlining goes on for as long as a page can't be migrated, and a task that waits for the hotplug lock can't be killed.
- A claim fails (EBUSY) for a pageblock with a hugetlb page: the fork's `ACR_FLAGS_NO_HUGETLB` makes the kernel's isolation count hugetlb pages as unmovable. While a pageblock is isolated, a free hugetlb page in it can't be handed out (`dequeue_hugetlb_folio_node_exact()` skips it), and a fault on a mapping that has the page reserved gets SIGBUS if the pool doesn't have another free one and overcommit is 0. A stress test with claims and memory offlining at once hit this. So hugetlb pools aren't tested.
- A dirty ext4 metadata page (block device page cache, `def_blk_aops`) can't be migrated until it is written out, so its pageblock is missed in one pass and reached in a later one. A page that waits in a CPU's LRU batch looks unmovable; the driver drains the batches before each claim.
- `alloc_contig_range()` would drop clean file pages instead of moving them; the fork's `ACR_FLAGS_MIGRATE_CLEAN` makes it move them, and the selftest `a_claim_keeps_clean_file_pages_in_the_page_cache` fails without the flag.
- CMA pageblocks are refused (EBUSY). Kernel memory that isn't slab or page tables (vmalloc, stacks, drivers' pages) doesn't have a flag in `/proc/kpageflags`, so `tools/pageblocks.py` can only call it "other".
- `RAMCLAIM_IOC_RETIRE` leaves a frame as soft-offlining leaves one (PageHWPoison, one reference once the file is released, counted in HardwareCorrupted), so `unpoison-pfn` of the hwpoison_inject module undoes it, unless a real hardware memory failure has happened since boot. tests/vm/poison.py uses that. While the claiming file is open, the kernel refuses to unpoison any of its frames (the driver holds two references to each), also one that a memory failure poisoned.
- Memory in which an open file has claims can't be offlined (the driver's memory notifier refuses).

About RAM itself:

- Memory controllers XOR data with an address-dependent keystream, so 0xAA/0x55 don't make a checkerboard of charge; a pattern and its complement still put both values in every cell.
- DDR5 on-die ECC corrects one bit per 128-bit word inside the chip, so one weak cell stays invisible to software.
- With working ECC between DIMM and memory controller, the controller corrects a single wrong bit during dimmscrub's read, so dimmscrub reads the right value and doesn't report a flip; that read is what makes the kernel record the error. EDAC counts it (`/sys/devices/system/edac/mc/mc*/ce_count`), with one exception: on Intel with CONFIG_RAS_CEC, `cec_notifier()` takes each page's first corrected error (it sets `MCE_HANDLED_CEC`, and `skx_mce_check_error()` then returns early), and soft-offlines the page at the second (`action_threshold = 2` in `cec_init()`). AMD Zen is spared: `amd_mce_usable_address()` is false for a corrected error, so the collector skips it. dimmscrub doesn't read any of these records.
- Untested: an uncorrectable error under dimmscrub's read should arrive as SIGBUS, which dimmscrub doesn't handle, so dimmscrub dies. The kernel marks the frame poisoned, and the driver then doesn't free it with the window's other frames.
- On xclank (Ryzen 9950X3D, DDR5, 124 GiB in 65 blocks of 2 GiB), PSI memory `some avg10` is often well above 1 (swap-ins), even with tens of GiB available.

Ideas that aren't done:

- claiming less than a pageblock, to reach the free and movable frames of pageblocks that have an unmovable page: the driver's interface allows it (a claim is a run of pages), but the kernel's check in `isolate_single_pageblock()` would have to look only at the run. `tools/pageblocks.py` says how much RAM that would add on a machine; it hadn't been run on aclank or xclank by 2026-12-05;
- a quick first pass (hold of about 1 s) to find stuck bits soon after boot, at the cost of more migration in a short time;
- DIMM temperature (spd5118 hwmon) in FLIP and pass lines;
- a window size of dimmscrub's own choosing, instead of the memory block's (2 GiB on machines with 64 GiB or more), now that blocks aren't offlined.
