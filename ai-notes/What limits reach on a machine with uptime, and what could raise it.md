Asked by the user on 2026-12-08, after `dimmscrub watch` on xclank showed 44.4 of 124.4 GiB tested. Nothing below is implemented; the user hadn't chosen among the remedies when this was written.

What xclank's journal showed (kernel 6.18.67, booted 2026-12-06 18:46, one zone Normal from 4 GiB up, `vm.defrag_mode` 0, btrfs, Slab 19 GiB of which 16 reclaimable, page tables 1.1 GiB, 72 GiB of page cache, MemFree 2 to 7 GiB):

- Reach falls with uptime: 47% in the pass that started at boot, 45% in the next two (uptime 16 h and 27 h), 33 to 35% in six sped-up passes at 33 h.
- The refusals are stable, not transient: two passes 2 minutes apart differed by 48 MiB in total over 324 windows. Speed doesn't matter (`fast` and `speedrun` passes agree).
- The kernel's data sits low: of the 46 GiB from 4 to 50 GiB, the first pass after boot tested 13 GiB, and the passes at 33 h tested 2 GiB. Above 50 GiB, the passes at 33 h tested 42 of 78 GiB. Kernel memory is about 23 GiB in all, so most frames of the refused pageblocks hold free or movable pages.
- Not known, because it needs root: which kind of page refuses the pageblocks above 50 GiB (slab, page tables, btrfs metadata that is held), and how much a claim of parts of a pageblock would add. `sudo python3 tools/pageblocks.py` says both.

Remedies, best first:

1. `kernelcore=SIZE` on the kernel command line: the rest of zone Normal becomes ZONE_MOVABLE, where the kernel never puts its own data, and where `has_unmovable_pages()` refuses only reserved frames. Tried in the test VM (3 GiB, `kernelcore=1G`, 150000 tmpfs inodes scattered first): dimmscrub tested 964 of the Movable zone's 1024 MiB, and the rest was the reserved memory map at the top of RAM. The Movable zone is carved only from the highest zone, so memory below 4 GiB always counts as kernelcore. The cost is a cap on kernel memory (slab, page tables, btrfs metadata, pinned pages): Documentation/admin-guide/mm/memory-hotplug.rst calls Movable:kernel ratios up to 3:1 or 4:1 usually fine. dimmscrub then never tests the kernel's zone; `memtest=N` (CONFIG_MEMTEST, which xclank's kernel has) tests it at each boot.
2. `vm.defrag_mode=1` (6.15 and later), set right after boot: the allocator reclaims and compacts before it lets a kernel allocation take a piece of a pageblock of movable pages. It doesn't cap anything, and doesn't promise anything either; its effect on reach hasn't been measured.
3. Claims of parts of a pageblock (the idea in "Kernel behavior that dimmscrub depends on.md"): the fork's kernel would have to check only the claimed run for unmovable pages, and dimmscrub would have to map and record partial pageblocks.

Dropping caches (`echo 2` or `3` to `/proc/sys/vm/drop_caches`) wasn't tried: a slab page is freed only when all its objects are, inodes that have cached pages aren't freed by `2`, and reach was 47% already in the first hours after boot.

About the test VM: it can't imitate this. With memory full of tmpfs pages and free memory only in 16 KiB pieces, 190 MiB of new slab still ended up in 15% of the pageblocks, and dimmscrub tested 89%. `tools/pageblocks.py` showed many pageblocks with frames of kind "other" then; these are probably free frames in the per-CPU lists, which don't have the buddy flag (not verified).
