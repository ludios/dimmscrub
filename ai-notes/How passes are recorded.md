Decided by the user on 2026-12-06: the state directory keeps a record of each of the last 32 passes (`PASSES_KEPT`), with the flips that each pass found, and `dimmscrub watch` goes to an earlier or later pass with `<` and `>`.

- A record (`Record` in src/main.rs) is `<state>/passes/<number>`: the pass's `Status::to_text` when it was saved, then, unless nothing was tested, a `tested` line of frame runs ("0-511 1024-1535", `Coverage::to_ranges`). It is saved after each window (before `progress`), as soon as a scan finds flips, and when the pass ends (step `Resting` means "ended"). A frame number past the machine's last memory block makes a record unreadable, so that a damaged one can't make the bitmap take all of RAM.
- `Scanner::run` reads the newest record and `progress`. A pass goes on only if its record hasn't ended and `progress` says that a pass is in progress; it goes on from the lower of the two cursors, so a window whose record failed to save is scanned again (a crash after a record and before its `progress` scans a window again too, which counts its flips twice). A record that has ended restores the status, so viewers see the ended pass during the rest, even after a restart; if `progress` still has the pass in progress (a stop between the two saves), it is finished as the pass's end would have finished it. A pass in progress without a record (from a version that didn't keep records) gives way to a new pass that starts now. Pass numbers come from the records' names, and a record must name its own pass.
- Since 2026-12-08, a record also keeps the highest speed that its pass went at, as the status's `fastest` line, which is there only when that is above `normal` (see `How the scan's speed is set.md`).
- The status's `records` line tells viewers the directory. Each second, the viewer reads every record up to its `tested` line (`recorded_status`), to list the passes and those that found flips, and leaves out a record that can't be read; it loads the whole record only of the pass that `<` and `>` chose.

Rejected:

- Keeping flips apart from passes, in a file kept until deleted, with a "since" date: the user first chose it, then chose flips per pass once `<` and `>` were planned.
- Saving `/run/dimmscrub.tested`'s bitmap in the state directory: one bit per frame up to the highest tested one (up to 4 MiB on a 128 GiB machine), rewritten after each window; runs take a few KiB, or some hundreds where many pageblocks can't be claimed, because claims are of whole pageblocks.
- Keeping the record in /run only: a reboot loses it, and a pass goes on after a reboot.
- One file for the record and the progress, which would make them agree by construction: more of a rewrite than reconciling them at start.

Left unsolved: an earlier pass is drawn on today's memory blocks, as a share of today's RAM; a record whose `tested` line is damaged is listed, but can't be drawn.
