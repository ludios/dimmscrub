The first runs of dimmscrub outside the test VM, 2026-12-05 (commit 4f59691a7034, kernel 6.18.66, one NUMA node, zones DMA, DMA32 and Normal only), claimed nothing. Sizes are from /proc/meminfo, in GiB (kB / 2^20):

| | aclank | xclank |
|---|---|---|
| MemTotal; blocks | 60.5 GiB; 495 of 128 MiB | 124.4 GiB; 65 of 2 GiB |
| uptime | 3.6 days | 14 hours |
| blocks claimed | 0 | 0 |
| blocks that failed to offline with EBUSY | 489 | 62 |
| unclaimed windows tested, skipped | 3, 492 | 1, 64 |
| tested in the pass | 339 MiB (0.5%) | 1833 MiB (1.4%) |
| the pass took (of it, the wait for idleness) | 5 min 19 s (2 min) | 3 min 41 s (2 min) |
| Slab (of it SReclaimable) | 12.1 GiB (10.3) | 19.6 GiB (16.6) |
| Cached, AnonPages, MemFree | 42.2, 2.6, 3.1 GiB | 82.6, 18.2, 1.6 GiB |

- Each EBUSY came at once, with "page dumped because: unmovable page" in the kernel log: on aclank 426 slab pages, 17 page-table pages, 46 others. Offlining is all or nothing, and one unmovable page in a block is enough. So in zone Normal of a machine with some uptime, claiming by offlining a block doesn't work at all; the VM claims 17 of 24 blocks only because it is freshly booted and nearly empty.
- With nothing claimed, the first unclaimed windows tested free frames, and every later window got mostly the same frames and was skipped (each skipped window is still allocated and locked first, which on xclank is 2 GiB every 0.4 s). On xclank, 54977 of the one tested window's 524288 pages moved during the scan and weren't counted. On aclank, the three windows' frames were scattered over nearly every 16 MiB cell of the map, so `dimmscrub watch` drew nearly all of RAM as `▒` (tested, less than half of the cell) while 0.5% was tested.
- Slab is about a sixth to a fifth of RAM on both machines. Most of it is reclaimable (dentries and inodes), but a slab page becomes free only when every object in it is freed, so shrinking the caches (`echo 2 > /proc/sys/vm/drop_caches`, not tried) wouldn't clear whole blocks. Whatever works by moving pages away can't reach the frames that slab holds.

What the 6.18 source says about ways to empty less than a block (read 2026-12-05):

- `alloc_contig_range()` (mm/page_alloc.c; `alloc_contig_range_noprof` and `free_contig_range` are exported to modules, and virtio-mem calls them from a module) takes any PFN range within a zone. Userspace can't pass it a range: its callers are CMA (which root can drive through the CMA dma-heap or debugfs, but only inside an area reserved at boot, and both are off in our kernels' config), runtime allocation of gigantic hugetlb pages, virtio-mem, and a few others (KFENCE, TDX) through `alloc_contig_pages()`, which picks the range itself.
- Its unit is the 2 MiB pageblock, even though the range needn't be aligned to one: `isolate_single_pageblock()` (mm/page_isolation.c) has the whole pageblock at each end of the range checked for unmovable pages, so one slab page anywhere in a pageblock fails a claim of any part of it. Outside a memory offline, a failure doesn't dump the page to the kernel log.
- It discards clean file pages in the range, mapped or not, instead of moving them: `__alloc_contig_migrate_range()` calls `reclaim_clean_pages_from_list()` before `migrate_pages()`. A sweep of RAM with it empties most of the page cache once per pass. Offlining a block moves those pages instead. The functions that a module would need to do the same without that step (`start_isolate_page_range`, `migrate_pages`) aren't exported.
- Gigantic hugetlb pages never come from ZONE_MOVABLE (`hugepage_movable_supported()`), so booting with `kernelcore=` and walking the Movable zone with 1 GiB pages doesn't work; also, `alloc_contig_pages()` starts its search at the zone's first PFN on every call.
- With `kernelcore=`, offlining a Movable block would work, but the window can't be steered to it: `online_movable` frees the block's pages to the tail of the free lists, behind the rest of the Movable zone's free memory. `online_kernel` plus an allocation that can't come from Movable (ramfs uses `GFP_HIGHUSER`; a `FOLL_LONGTERM` pin moves a page out of Movable) only picks zones, and zone Normal has other free memory too.
- Neither machine's kernel has `CONFIG_NUMA_EMU`, so `numa=fake=` (steering a window to a fake node with `mbind`) isn't available.
- DAMON's `pageout` and `migrate` by physical address, soft-offline with unpoison, compaction and THP all free or move frames without handing the freed frames to the caller. Page reporting (`page_reporting_register()`, one subscriber) hands a module the frames that are free already, and nothing else.

Other online RAM testers that reach most of RAM claim frames through a kernel module of their own: RAMpage (TU Dortmund, 2013), neuhalje/kernel-memtest, xorxand/memwatcher (`alloc_contig_range()`, a pageblock at a time; 7 commits). None is maintained enough to build on.

`tools/pageblocks.py` (run it as root; it changes nothing) reads `/proc/kpageflags` and says what share of the pageblocks holds only free frames and pages that the kernel can usually move. In the test VM it says 85%. It hasn't been run on aclank or xclank yet (as of 2026-12-05).

Decided by the user on 2026-12-05, and done: dimmscrub claims frames through a driver in the kernel tree (ramclaim), a pageblock at a time, and exits at start on a kernel without it; the code that offlined blocks, and the windows of free frames, are gone. See "Kernel behavior that dimmscrub depends on.md" and "How the ramclaim driver is developed and tested.md". What the note above says about `alloc_contig_range()` is what the driver was built on.
