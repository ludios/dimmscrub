Decided by the user on 2026-12-08. The user first asked for "a key toggle to go fast mode, i.e. to scan without delays", and then chose four speeds over a toggle: `normal`; `fast`, which skips the wait for the machine to be idle; `veryfast`, which also skips the holds; `speedrun`, which also skips the pacing (PACE). `[` and `]` in `dimmscrub watch` step through them. The user chose that a speed lasts until the pass ends (over "until the key is pressed again"), so that a speed that someone forgot doesn't make every later pass a weaker test.

- `Speed` in src/main.rs. `/run/dimmscrub.speed` (SPEED_FILE) holds the speed's name; a missing file, or a name that isn't a speed's, means `normal`. The viewer writes it with `replace()`, so the scanner never reads half a name (two viewers that write at the same moment can make one of them exit with an error). `[` down to `normal` writes "normal" and doesn't delete the file.
- The viewer reads the file itself to show the speed (`Seen::speed`). The status doesn't carry the speed, because the keys need the file's value anyway: two presses within a second must step twice.
- The scanner keeps the speed in a global (`SPEED`, like `STOP`). `Speed::look()` sets it from the file and logs a change ("speed is now veryfast (skips ...), until the pass ends"). `look()` is called before each window (`wait_for_turn`), each second of a wait for idle, and each second of a hold. `Pacer::wait` reads `Speed::current()` without looking, so a claim, a fill or a comparison in progress (about a second at most) finishes at the old speed.
- Unit tests never call `look()`, so they don't depend on `/run`. Only `filling_and_comparing_keep_to_the_pace_except_at_speedrun` stores to `SPEED`, after its own timing.
- The wait for memory (`calm`, `memory_to_spare`) stays at every speed.
- `pass()` deletes the file and looks again when the pass ends. A stop or a failure leaves the file, so a restart continues the pass at its speed. The scanner doesn't look during the rest, so a speed that is set then is the next pass's.

What the VM showed (2026-12-08; debug build, 2 CPUs, windows of 10 MiB, `--hold 30`): a window that waited for idle went on 1.0 s after `fast` was written; a hold ended 0.05 s after `veryfast`; windows then took 99 ms each (10 MiB × 5 ÷ 512 MiB/s is 98 ms), and 42 ms each at `speedrun`. `speedrun` hasn't been measured with a release build or on real hardware.

Not done:

- A pass's record doesn't say at which speed the pass ran, so a pass at `veryfast` reads like any other, and the next pass still starts `--every` later. Only the journal's "speed is now" lines, and how short the pass was, tell.
- At `veryfast` and `speedrun`, "Machine" reads "unknown  watched under 1 s" (as with `--hold 0`). At `speedrun`, a step's time left is still the estimate at PACE.

Rejected:

- Reading the file wherever the speed matters, without a global: `Pacer::new` would then read `/run` in unit tests, unless the speed were an argument of `Window::claim`, `fill` and `compare`.
- A thread that watches the file: the pass's end would then set the global from two threads.
