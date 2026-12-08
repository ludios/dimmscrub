The kernel side of dimmscrub lives in ~/code/system/linux (github.com/ludios/linux): developed on branch `dimmscrub` (a git worktree of it is at ~/code/system/linux-dimmscrub), merged into `prime`, which is based on a stable tag (v6.18.66 on 2026-12-05). The commits: `ACR_FLAGS_MIGRATE_CLEAN` and `ACR_FLAGS_NO_HUGETLB` for `alloc_contig_range()`, `try_get_online_mems()`, the export of `lru_add_drain_all()`, `hwpoison_retire_page()` in mm/memory-failure.c, the driver (drivers/misc/ramclaim.c, include/uapi/linux/ramclaim.h, Documentation/misc-devices/ramclaim.rst), and its selftests. dimmscrub has the three ioctl numbers and `struct ramclaim_range` copied in src/main.rs.

The commits don't have a Signed-off-by: that is the user's to add. Three rounds of review-commits went over them on 2026-12-05; what the reviewers found and what was done about it is in the commit messages and the driver's comments (the hugetlb SIGBUS, unpoisoning under an open file, offlining under an open file, the CPU hotplug lock, which the driver must not hold across `alloc_contig_range()`).

On 2026-12-08, seven more commits went onto `prime` directly (0c0c58d05ae9 to eba027bcdc72; the `dimmscrub` branch and its worktree are stale at v6.18.66): `ACR_FLAGS_CLAIM` in place of `ACR_FLAGS_NO_HUGETLB`, `pageblock_unmovable_pages()`, `RAMCLAIM_IOC_UNMOVABLE`, and their selftests. They were developed in ~/.cache/ramclaim-runs, which has a `git clone --shared` of the fork, copies of the scripts below that build from it (with `PAGE_TABLE_CHECK_ENFORCED` and UBSAN added, and with checks after the selftest that no pageblock is left isolated and that each zone's `nr_free_pages` equals the sum of its free lists), `per-commit-compile` (each commit with the nixpkgs kernel's configuration), and an `extra/stress.c` whose sweepers also claim the runs of every pageblock that they don't get whole. `./run-test kernelcore=1G` runs everything with a ZONE_MOVABLE.

Fast loop for kernel changes (minutes, not the half hour of the Nix kernel): ~/.cache/ramclaim-dev (not in any repository; made on 2026-12-05) has `build-kernel` (x86_64_defconfig + kvm_guest.config with KASAN, lockdep, DEBUG_VM, DEBUG_PAGEALLOC, kmemleak and CONFIG_RAMCLAIM=y, built in ./build), `build-module` (checks that the driver builds as a module with every symbol exported) and `run-test` (boots the kernel in QEMU with a busybox initramfs and an ext4 disk, runs `extra/init-extra` if it is there, then the selftest, then prints kmemleak's and the kernel log's complaints). `extra/stress.c` runs three claimers against anonymous, file, mlocked and hugetlb workloads. Run them as:

	cd ~/.cache/ramclaim-dev
	nix-shell '<nixpkgs>' -A linux_6_18 --run ./build-kernel
	nix-shell -p glibc.static qemu_kvm e2fsprogs cpio pkgsStatic.busybox --run ./run-test

If that directory is gone, the scripts are short to write again; what they found is worth more than they are:

- With CONFIG_DEBUG_VM, a claim of a pageblock whose first frame its zone doesn't span (frame 0 on x86) hits a VM_BUG_ON in `__get_pfnblock_flags_mask()`; the driver checks `zone_spans_pfn()` for every page.
- In a small VM with KASAN, a quarter of the pageblocks have pages reserved at boot, and a test's fresh pages keep coming from one such pageblock: tests must try several pageblocks.
- A memory offline that is left to run (`echo offline` without a timeout) can spin forever on an ext4 metadata page, holding the hotplug lock; give each offline a `timeout`.
- A read of a hole in a file with O_DIRECT only writes zeroes to the buffer and doesn't pin it; a test of "direct I/O can't pin the mapping" needs data on the disk.

dimmscrub's own VM builds the commit of `prime` that tests/vm/default.nix names (`linuxRev`) with Nix, from `../linux` (or `$DIMMSCRUB_LINUX`), which takes about half an hour for each new `linuxRev`. Move `linuxRev` whenever the driver changes, and after `prime` is rebased onto a newer release (the old commit is then no longer on the branch).
