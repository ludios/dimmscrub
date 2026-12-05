Compared on 2026-12-05: github.com/xorxand/memwatcher 1.1.1 (commit 0bb90cc, all of its source) and Rahman, Childers and Cho, "COMeT: Continuous Online Memory Test" (PRDC 2011), against dimmscrub 07aa0340943c and the ramclaim driver on `prime` of the linux fork. memwatcher claims a pageblock at a time with `alloc_contig_range()` from an out-of-tree module, as ramclaim does in the tree.

Decided by the user on 2026-12-05: dimmscrub doesn't keep a list of retired frames to retire again after a reboot. memwatcher does (`bad-pages.tsv`, which a unit replays before its scanner starts). A bad frame must not be given to anything, early boot included, and only the `memmap=` kernel parameter does that; the admin has to add it promptly in any case, and a list that is replayed once dimmscrub starts comes too late.

In memwatcher and not taken, with the reason:

- It keeps the whole claim until reboot when its tester dies or closes the device early. dimmscrub is the first process that the OOM killer picks, so each kill would leak a window; ramclaim frees the frames, except the poisoned ones.
- It refuses suspend and hibernation while it has a claim or any quarantined page.
- Fixed patterns and March C-: the CPU cache decides the order in which the writes reach the DIMM, and the memory controller scrambles the data, so they add little to a hashed pattern and its complement. memwatcher doesn't hold a pattern, and doesn't read a wrong word again.
- A forked test child that gives up root after mapping: dimmscrub needs root throughout (resctrl, the files in /run).
- COMeT marks the pages under test uncacheable. That is much slower than `clflush`, and changing the caching of RAM splits the kernel's direct map.

What memwatcher's module gets wrong, and ramclaim doesn't: `alloc_contig_range()` drops the clean file pages of every pageblock it claims, so a sweep empties the page cache; the tester sees the frames' old contents (they aren't zeroed); hugetlb pages are checked for before the claim, not in the kernel's isolation.

Small things that dimmscrub lacks, undecided:

- A line of dimmscrub's own for an uncorrectable ECC error: dimmscrub dies of SIGBUS, and only the kernel log has the address, so `journalctl -u dimmscrub -p crit` shows nothing. (memwatcher's parent logs that its child died, and the pageblock.)
- A flag that limits a pass to a range of addresses (memwatcher: `--start-pfn`, `--end-pfn`), to test again where a flip was seen.

From COMeT: it takes frames singly from the allocator's free lists, tests them before they are handed out, and moves long-held pages to tested frames. So it reaches the free frames beside unmovable pages, and the kernel's own allocations get tested frames; for dimmscrub that is "claiming less than a pageblock" in "Kernel behavior that dimmscrub depends on.md". Its bound on the time between two tests of a page is what `--within` gives for the frames that dimmscrub reaches. It measured that its slowdown of other programs (4% on average) came from memory bandwidth and not from CPU time, with a core to itself, which is why dimmscrub paces its work and judges idleness by DRAM traffic.
