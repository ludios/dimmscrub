Compared on 2026-12-05: github.com/xorxand/memwatcher 1.1.1 (commit 0bb90cc3dd5d, all of its source) and Rahman, Childers and Cho, "COMeT: Continuous Online Memory Test" (PRDC 2011), against dimmscrub 728de009b2e2 and the ramclaim driver at 4e1fd21058a7 of the linux fork. memwatcher claims whole pageblocks with `alloc_contig_range()` from an out-of-tree module; ramclaim does the same in the tree.

Decided by the user on 2026-12-05: dimmscrub doesn't keep a list of retired frames to retire again after a reboot. memwatcher does (`bad-pages.tsv`, which a unit replays before its scanner starts). A bad frame must not be given to anything, early boot included, which takes something that acts before the kernel hands out memory, such as the `memmap=` parameter that dimmscrub prints. The admin has to add it promptly in any case, and a list that is replayed after dimmscrub has started comes too late.

In memwatcher and not taken, with the reason:

- When its tester dies or closes the device early, memwatcher keeps the whole claim until reboot. dimmscrub asks to be the OOM killer's first pick, so a kill during a scan is to be expected, and each would leak a window; ramclaim frees the frames, except the poisoned ones.
- It refuses suspend and hibernation while it has a claim or any quarantined page. A laptop must still suspend after a frame was retired, and a claimed frame is an allocated page like any other. (Hibernation copies a retired frame into its image, as it copies a page that mainline soft-offlined: `saveable_page()` doesn't look at PageHWPoison. Nothing was done about that.)
- Fixed patterns and March C-. memwatcher runs them through the CPU cache, which decides the order in which the writes reach the DIMM, and the memory controller scrambles the data; so as memwatcher runs them, they shouldn't find much that a hashed pattern and its complement miss. (This wasn't measured, but Liu et al., cited in README's patterns section, support random patterns that change every round; and Memtest86+ 9.10's bit fade test uses the same seeded splitmix64 pair.) memwatcher doesn't hold a pattern, and doesn't read a wrong word a second time.
- A forked test child that gives up root once the claim is mapped (the parent stays root). It guards the machine against bugs in the code that writes and compares, which in dimmscrub is small; it didn't seem worth a second process.

What memwatcher's module gets wrong, and ramclaim doesn't: `alloc_contig_range()` drops the clean file pages that it finds in each pageblock it claims, instead of moving them; the tester sees the frames' old contents unless the kernel runs with `init_on_alloc`; hugetlb pages are checked for before the claim, not in the kernel's isolation ("Kernel behavior that dimmscrub depends on.md" has more on the first and the last).

Small things that dimmscrub lacks, undecided:

- A line of dimmscrub's own for an uncorrectable ECC error. dimmscrub should then die of SIGBUS (untested, see "Kernel behavior that dimmscrub depends on.md"), so its log doesn't have a line with the address; the kernel log should. (memwatcher's parent logs that its child died, and the pageblock.)
- A flag that limits a pass to a range of addresses (memwatcher: `--start-pfn`, `--end-pfn`), to test again around a flip whose frame wasn't retired. A retired frame's pageblock can't be claimed again.

From COMeT:

- It takes free blocks of every order from the allocator's free lists, tests them before they are handed out, and moves long-held application pages to tested frames. So it reaches the free frames beside unmovable pages. For dimmscrub that is "claiming less than a pageblock" in "Kernel behavior that dimmscrub depends on.md".
- It bounds the time since the last test of each page that an application uses. dimmscrub's `--within` bounds only the length of a pass, and only the frames that a pass can claim get tested.
- It marks the pages under test uncacheable, so that every access goes to the DIMM. dimmscrub uses `clflush` instead: changing the caching of RAM can split the kernel's direct map, and the two weren't compared for speed.
- It puts its slowdown of other programs (4% on average, on SPEC CPU2006, on a two-core machine) mostly down to pressure on memory, "despite the availability of a free core". That agrees with dimmscrub pacing its work and judging idleness by DRAM traffic, which were decided before this comparison.
