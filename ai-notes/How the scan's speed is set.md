Decided by the user on 2026-12-08. The user first asked for "a key toggle to go fast mode, i.e. to scan without delays", and then chose four speeds over a toggle: `normal`; `fast`, which skips the wait for the machine to be idle; `veryfast`, which also skips the holds; `speedrun`, which also skips the pacing (PACE). `[` and `]` in `dimmscrub watch` step through them. The user chose that a speed lasts until the pass ends (over "until the key is pressed again"), so that a speed that someone forgot doesn't make every later pass a weaker test; and that a pass's record keeps the highest speed that the pass went at.

- `Speed` in src/main.rs. `/run/dimmscrub.speed` (SPEED_FILE) holds the speed's name; a missing file, or contents that aren't a speed's name, mean `normal`. The viewer writes it through a temporary file of its own (named after its PID) and a rename, so the scanner never reads half a name, and two viewers don't share a temporary file. `[` down to `normal` writes "normal" and doesn't delete the file.
- The viewer reads the file itself to show the speed (`Seen::speed`), and reads it again when a key is pressed, to step from the speed as it is then: the picture is up to a second old, and the pass may have ended meanwhile (a `[` from a stale `speedrun` would otherwise give the next pass `veryfast`).
- An arrow key, Page Up or a mouse wheel sends an escape sequence that has `[` in it (ESC [ A), so `Escape` in src/watch.rs keeps the bytes of escape sequences from counting as keys, across reads, and forgets an ESC that nothing followed within a second (the Esc key).
- The scanner keeps the speed in a global (`SPEED`, like `STOP`). `Speed::look()` sets it from the file and logs a change ("speed is now veryfast (skips ...), until the pass ends"). `look()` is called before each window (`wait_for_turn`), each second of a wait for idle, and at least once in each hold, even one that takes no time. `Pacer::wait` reads `Speed::current()` without looking, so a claim, a fill or a comparison in progress (each about a second for a window of 512 MiB) finishes at the old speed.
- A hold that the speed skips still checks for a stop request and for a shortage of memory, as every hold does since 2026-12-08, also one of `--hold 0`.
- Unit tests never call `look()`, so they don't depend on `/run`. Only `filling_and_comparing_keep_to_the_pace_except_at_speedrun` stores to `SPEED`, after its own timing.
- The wait for memory (`calm`, `memory_to_spare`) stays at every speed.
- `Speed::reset()` deletes the file and looks again: when a pass ends, and when a scanner starts without continuing a pass (a speed that a stopped scanner left would otherwise apply to a new pass, as after Ctrl-C on a scanner without a state directory). A stop or a failure during a pass leaves the file, so a restart that continues the pass keeps its speed. The scanner doesn't look during the rest, so a speed that is set then is the next pass's, unless the scanner restarts first.
- `Status::fastest` is the highest speed that the pass has gone at: `pass()` notes it after each wait for a window's turn, and `scan()` after each hold, which are the places where a new speed takes effect. It is in the status and the record only when above `normal` (a `fastest` line), so older records still parse. The pass's line in the log ends with "; speed up to veryfast", and the viewer's "Pass" line says ", speed up to veryfast" of a pass that isn't in progress (the line of a pass in progress doesn't have room at 80 columns).
- While the speed skips the holds, the viewer leaves out "Machine" (a skipped hold measures "unknown  watched under 1 s"), and the scanner doesn't publish an end time for a skipped hold, or for a fill or comparison at `speedrun`.

What the VM showed (2026-12-08; debug build, 2 CPUs, windows of 10 MiB, `--hold 30`): a window that waited for idle went on 1.0 s after `fast` was written; a hold ended 0.05 s after `veryfast`; windows then took 99 ms each (10 MiB × 5 ÷ 512 MiB/s is 98 ms), and 42 ms each at `speedrun`. `speedrun` hasn't been measured with a release build or on real hardware.

Not done (reviewers raised these on 2026-12-08):

- The status doesn't say which speed the scanner goes at now. The viewer shows what the file names, which a scanner from before 2026-12-08 ignores, and which a long claim, fill or comparison takes up late.
- `echo fast > /run/dimmscrub.speed` empties the file before it writes, so a scanner that reads in between takes `normal` for up to a second, and logs both changes. A name that isn't a speed's is `normal` without a warning.
- A speed that is set while a window waits for memory is taken up (and logged) only at the wait's next round, up to a minute later; the wait for memory goes on either way.
- A file that can't be deleted (a bind mount, a read-only `/run`) keeps its speed for later passes; `reset()` logs a warning then.
- The VM test doesn't check that `speedrun` takes the pacing off a real scan (only the unit test of `Pacer` does), nor the wait for memory at a raised speed.

Rejected:

- Reading the file wherever the speed matters, without a global: `Pacer::new` would then read `/run` in unit tests, unless the speed were an argument of `Window::claim`, `fill` and `compare`.
- A thread that watches the file: the pass's end would then set the global from two threads.
- Tying the file to a pass number, so that the scanner ignores a speed for another pass (reviewers proposed it): `reset()` at a pass's end and at start, and the viewer's fresh read, cover the cases found, with less of a protocol.
