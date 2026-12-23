On 2026-12-23, Gemini 4 Neon (`gemini-4-neon-xhigh` through `agy`) audited five areas of dimmscrub b2cb15947a9a and of the kernel fork at 3e13e32fe020: who owns a claimed page in the driver, claims of a part of a pageblock in `mm/`, claiming and mapping in src/main.rs, whether the verdict about the RAM is true, and the state of a pass. It didn't find a way for dimmscrub to write to a frame that it doesn't own, or to log a wrong address. The reviews, with a "What I checked" section each, are in ~/.ai-code-reviews/dimmscrub-areas-neon-2026-12-23/; the script and the briefs are in ~/.cache/neon-areas/.

Of its 66 findings, Claude checked the ones that looked worst or cheapest to fix, and fixed those that held up (the commits of that day after b2cb15947a9a). Checked, and left as they are:

- A pass that the machine is suspended in still loses that time: its windows can all be due at once afterwards. Fixing it means moving the deadline by the time that the machine was suspended, which is how much CLOCK_BOOTTIME minus CLOCK_MONOTONIC has grown since the pass began. A pass that begins after a suspend was fixed.
- A clock that is set back during a rest makes the rest that much longer, until a restart (`Scanner::run` caps the rest at `--every`, `Scanner::rest` doesn't).
- A window that is given up after its first pattern and tried again can have up to 16 frames retired each time.
- `parts_after_failure` gives up a large folio that begins less than BATCH frames after a pinned page (up to 271 frames in the case that was tried), though a claim from the folio's first page could get it. README says so.
- `page_is_unmovable()` reads a folio's size without holding the folio, so during a split of the folio it can skip pages or look at some twice. Linux 6.18 does the same. `alloc_contig_range()` checks the pages again before it takes them, so a wrong answer costs a claim.
- `ramclaim_claim()` and `ramclaim_free_pages()` have moments in which a claimed page has one reference, and `unpoison_memory()` could free it then. That takes a simulated memory failure and `unpoison-pfn` of hwpoison_inject on that page at that moment.
- `ramclaim_pageblock_valid()` accepts the pages that hold the struct pages of hotplugged memory (`memory_hotplug.memmap_on_memory`, off by default), and the memory notifier isn't told of those when the memory goes offline. Refusing PageVmemmapSelfHosted() there would close it.
- `ramclaim_claim()` drains every CPU's LRU batches before it looks whether the pageblock is online, and dimmscrub doesn't pace claims that fail with ENXIO, so a window over a gap makes some 200 drains in a row. Draining after the look would be better.

Not tested: the 10 s until a window that was given up is tried again. While memory is still short, `wait_for_turn` waits as long anyway, so a test would have to give the memory back within milliseconds.

The other findings weren't checked. Most are about rare races in upstream's code (page reporting, highatomic reserves, compaction, `find_large_buddy()`), damaged files in the state directory, and unusual settings.
