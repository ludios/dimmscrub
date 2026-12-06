On 2026-12-06 the user found that README read like "neologism slop": it used frame, pageblock, memory block, claim, window, pass and hold as if the reader knew them. It was rewritten (Astra and GPT-6 Pro each rewrote it, then the drafts were merged and both reviewed the merge). Keep it that way:

- "How it works" defines the kernel's terms first (frame and PFN, pageblock, memory block, online), each linked to docs.kernel.org (the kernel's docs don't explain pageblocks, so that link goes to Oracle's blog post on compaction), then the driver's (claim, retire), then dimmscrub's own (window, pass, pattern, hold). A new term gets a definition before its first use, also in the caption and alt text of the screenshot.
- The user called detail that restates the code "boring" (the old paragraphs on when passes start and how idleness is measured; they wanted "uses memory bandwidth via resctrl when available, otherwise CPU time"). README gives the gist in two plain sentences; the code and ai-notes keep the rest.
- The section on patterns and MemTest86 was asked for by the user on 2026-12-06; it was shortened but kept, with its table.
- Prose isn't hard-wrapped.
- Both models' reviews caught real mistakes in the merge (e.g. "passes start at most every 11 hours" read both ways; ▒ seemed to include zero frames), so a rewrite of README is worth a review by both.
