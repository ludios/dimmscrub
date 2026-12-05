The first runs of dimmscrub outside the test VM, 2026-12-05 (commit 4f59691, kernel 6.18.66, one NUMA node, zones DMA, DMA32 and Normal only), claimed nothing:

| | aclank | xclank |
|---|---|---|
| RAM, blocks | 62 GiB, 495 of 128 MiB | 127 GiB, 65 of 2 GiB |
| uptime | 3.6 days | 14 hours |
| blocks claimed | 0 | 0 |
| blocks that failed to offline with EBUSY | 489 | 62 |
| tested in the pass | 339 MiB (0.5%) | 1833 MiB (1%) |
| the pass took | 5 min | about 5 min |
| Slab (of it SReclaimable) | 12.6 GiB (10.8) | 20.6 GiB (17.4) |
| Cached, AnonPages, MemFree | 44, 2.7, 3 GiB | 86, 19, 1.6 GiB |

- Each EBUSY came at once, with "page dumped because: unmovable page" in the kernel log: on aclank 426 slab pages, 17 page-table pages, 46 others. Offlining is all or nothing, and one unmovable page in a block is enough. So in zone Normal of a machine with some uptime, claiming by offlining a block doesn't work at all; the VM claims 17 of 24 blocks only because it is freshly booted and nearly empty.
- With nothing claimed, the first 3 unclaimed windows tested free frames, and every later window got mostly the same frames and was skipped. Those 3 windows' frames were scattered over nearly every 16 MiB cell of the map, so `dimmscrub watch` drew nearly all of RAM as `▒` ("tested: less than half of the cell") while 0.5% was tested.
- Slab is 16-20% of RAM on both machines (dentries and inodes, mostly), so about a fifth of RAM is out of reach of anything that works by moving pages away.

What the 6.18 source says about ways to empty less than a block (read 2026-12-05):

- `alloc_contig_range()` (mm/page_alloc.c; `alloc_contig_range_noprof` and `free_contig_range` are exported to modules, and virtio-mem calls them from a module) takes any PFN range within a zone. Userspace can't call it: its only callers are CMA, runtime allocation of gigantic hugetlb pages, and virtio-mem.
- Its unit is the 2 MiB pageblock, even though the range needn't be aligned to one: `isolate_single_pageblock()` (mm/page_isolation.c) has the whole pageblock at each end of the range checked for unmovable pages, so one slab page anywhere in a pageblock fails a claim of any part of it. Outside a memory offline, a failure doesn't dump the page to the kernel log.
- It discards clean file pages in the range, mapped or not, instead of moving them: `__alloc_contig_migrate_range()` calls `reclaim_clean_pages_from_list()` before `migrate_pages()`. A sweep of RAM with it empties most of the page cache once per pass. Offlining a block moves those pages instead. The functions that a module would need to do the same without that step (`start_isolate_page_range`, `migrate_pages`) aren't exported.
- Gigantic hugetlb pages never come from ZONE_MOVABLE (`hugepage_movable_supported()`), so booting with `kernelcore=` and walking the Movable zone with 1 GiB pages doesn't work; also, `alloc_contig_pages()` starts its search at the zone's first PFN on every call.
- With `kernelcore=`, offlining a Movable block would work, but the window can't be steered to it: `online_movable` frees the block's pages to the tail of the free lists, behind the rest of the Movable zone's free memory. `online_kernel` plus an allocation that can't come from Movable (ramfs uses `GFP_HIGHUSER`; a `FOLL_LONGTERM` pin moves a page out of Movable) only picks zones, and zone Normal has other free memory too.
- Neither machine's kernel has `CONFIG_NUMA_EMU`, so `numa=fake=` (steering a window to a fake node with `mbind`) isn't available.
- DAMON's `pageout` and `migrate` by physical address, soft-offline with unpoison, compaction and THP all free or move frames without handing the freed frames to the caller. Page reporting (`page_reporting_register()`, one subscriber) hands a module the frames that are free already, and nothing else.

Other online RAM testers that reach most of RAM claim frames through a kernel module of their own: RAMpage (TU Dortmund, 2013), neuhalje/kernel-memtest, xorxand/memwatcher (`alloc_contig_range()`, a pageblock at a time; 7 commits). None is maintained enough to build on.

`tools/pageblocks.py` (run it as root; it changes nothing) reads `/proc/kpageflags` and says what share of the 2 MiB pageblocks holds only free and LRU pages. In the test VM it said 86%, and 17 of 24 memory blocks without an obstacle, which is how many dimmscrub claims there.
