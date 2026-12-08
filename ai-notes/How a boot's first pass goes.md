Decided by the user on 2026-12-08: "when dimmscrub is first run on boot, it should run 'speedrun' because that's the only chance we have to scan almost all the RAM, and then start a normal speed pass when it's done." Asked what should happen to a pass that the boot interrupted, the user chose to give it up (over continuing it after the speedrun pass); asked about a way to turn this off, the user chose to have none (over a `--boot-speed SPEED` flag).

- `Scanner::run` in src/main.rs: `first_of_boot` is true if there is a progress file's place (a state directory) and the progress doesn't name this boot (`/proc/sys/kernel/random/boot_id`). A state directory that is new counts as a boot, so the first pass after installing dimmscrub goes at `speedrun` too, however long the machine has been up.
- Then a pass in progress isn't continued (its record stays one that hasn't ended, which the viewer shows as "never finished"), the new pass starts at once, and `run` writes `speedrun` to `/run/dimmscrub.speed` as a viewer would. Everything else is the speed's own machinery (see `How the scan's speed is set.md`): the log's "speed is now speedrun" line, the viewer's "Speed" line, `[` to lower it, `fastest` in the record, and the deletion of the file when the pass ends.
- When that pass ends, the next pass's start is now, instead of `--every` after the first one's start.
- The progress is saved with this boot's ID only once the first window of the boot's first pass is done (`run` leaves out the save at start). So a restart before that begins the pass again at `speedrun`, and a restart after that continues the pass, at `speedrun` because a stop during a pass leaves the speed file.
- A scanner without a state directory behaves as before; most VM tests run that way. `test_progress` in tests/vm/test checks the rest, with "another-boot" in the progress file standing for a boot. `test_service` starts the unit with an empty state directory, so its scanner makes a boot's first pass.

Not done:

- A restart that continues a boot's first pass forgets that it is one, so the pass after it starts `--every` after the first one's start, and not at once. Remembering it needs another field in the progress file.
- If `[` lowers the speed of a boot's first pass, the pass goes on at that speed (hours, at `normal`), and the next pass still follows at once.
- The speedrun pass uses the window size that was picked for normal passes. It hasn't been timed on a machine that has just booted, and nobody has measured how much more of RAM it tests than a later pass does.
- The unit starts with `multi-user.target`, among the other services. Nothing starts it earlier in the boot.

Rejected:

- Saving the boot's ID only when the boot's first pass ends, so that every restart during that pass begins it again: a window that fails at every start (exit status 75, and a restart every 5 minutes) would then make a new pass and a new record every 5 minutes, which pushes the older passes' records out of the 32 that are kept.
- Continuing the interrupted pass after the speedrun pass: the scanner keeps the progress of one unfinished pass, and the newest record is taken for the pass in progress, so two unfinished passes would need their numbers out of order or a renumbering. The cost of giving it up: a machine that is rebooted more often than a normal pass takes (about 5.5 h when idle with the defaults, up to 72 h when busy) never finishes a normal pass, and its highest addresses only get the speedrun test.
- Telling a boot by a file in `/run` instead of the state directory: it would work without a state directory, but then the first dimmscrub that a VM test runs by hand would go at `speedrun`, and tests would need a flag against it.
- Making every pass that went at `speedrun` be followed at once by the next (which a restart couldn't forget, because the record keeps the highest speed): it would change what `]` does to the schedule, which the user didn't ask for.
