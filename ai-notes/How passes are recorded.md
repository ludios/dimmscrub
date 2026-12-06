Decided by the user on 2026-12-06: the state directory keeps a record of each of the last 32 passes (`PASSES_KEPT`), with the flips that each pass found, and `dimmscrub watch` goes to an earlier or later pass with `<` and `>`.

- A record (`Record` in src/main.rs) is `<state>/passes/<number>`: the pass's last `Status::to_text`, then a `tested` line of frame runs ("0-511 1024-1535", `Coverage::to_ranges`). It is saved after each window (before `progress`, so a crash between them only scans the window again) and when the pass ends (step `Resting` means "ended").
- `Scanner::run` reads the newest record: if it hasn't ended, the pass goes on with its number, start, flips and tested frames; if it has, the status is restored from it, so a viewer sees the ended pass during the rest, even after a restart. A pass in progress without a record (from a version that kept none) gives way to a new one. `progress` keeps its format; pass numbers come from the records' names.
- The status's `records` line tells viewers the directory. The viewer reads only the `flips` line of every record (for "other passes with flips"), and the whole record of the pass shown.

Rejected:

- Keeping flips apart from passes, in a file kept until deleted, with a "since" date: the user first chose it, then chose flips per pass once `<` and `>` were planned.
- Saving `/run/dimmscrub.tested`'s bitmap in the state directory: one bit per 4 KiB frame is 4 MiB on a 128 GiB machine, rewritten after each window (about 1 GiB of disk writes per pass); runs take a few KiB, because claims are of whole pageblocks.
- Keeping the record in /run only: a reboot loses it, and a pass goes on after a reboot.

Left unsolved: a crash between a pass's last record and its `progress` (microseconds) makes the next start begin a new pass at once, instead of resting.
