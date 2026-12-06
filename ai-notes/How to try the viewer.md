`dimmscrub watch` and `dimmscrub status` (src/watch.rs) only read `/run/dimmscrub.status`, `.tested` and `.window`, `/sys/devices/system/memory`, `/proc/meminfo` and `/proc/sys/kernel/hostname`, and ask with `kill(PID, 0)` whether the scanner's process exists. So `status` runs safely on this machine too (unlike the scanner), and `watch` does until someone presses `r` while a scanner rests: that makes `/run/dimmscrub.rescan`, which starts the scanner's next pass. They need root (they check the effective user ID first): the scanner gives the three files mode 0600 whatever its umask, because they tell physical frame numbers (the user chose this on 2026-12-04, after reviewers objected to files that everyone could read).

- With a real scanner: in the VM, `tests/vm/vm ssh` then `dimmscrub status` (docs/dimmscrub.nix puts the module's package on the PATH), or `/dimmscrub/target/debug/dimmscrub status` for what cargo built. Hold `target/vm/test.lock` (`flock -n target/vm/test.lock sh -c '...'`) while a scanner that you started by hand runs.
- Without a scanner, on this machine's own memory layout: fabricate the three files, then run the viewer in a user and mount namespace with a tmpfs on /run (there you are root, and own the files). On NixOS that hides /run/current-system, so resolve the tools first:

		cu=$(realpath $(command -v cp))
		unshare -r -m sh -c "mount -t tmpfs none /run && $cu --coreutils-prog=cp /tmp/fake/* /run/ && target/debug/dimmscrub status"

  The status file is `Status::to_text`'s lines; a bitmap is one bit per frame number (frame `8 * n + b` is bit `b` of byte `n`). A bitmap's length is a multiple of 8 bytes. A `pid` that isn't running gives the "isn't running" title.
- `watch` needs a terminal. `script -qec 'stty cols 100 rows 40; dimmscrub watch' /dev/null` (without the `stty`, the terminal doesn't know its size, and watch takes it for 80 by 24), with `(sleep 2; printf q) |` in front, gives it one and ends it; tests/vm/test does this in `test_status`.

What a real pass in the VM showed (2026-12-05): the window's cells are a solid run of `H` (or `W`, `R`) where its claimed frames are; a cell with a pageblock that couldn't be claimed is `▓` once tested.

README shows the viewer only as `docs/watch.png` at the top (`dimmscrub watch` on aclank, which the user captured on 2026-12-06 and which went through `pngquant --speed 1 --strip`), and explains its legend under "Watching". A change to the viewer's wording or colors makes the screenshot stale, and it already is: it was captured before ea74536424d5 ("Ends", not "Done") and 1eff556b2394 (": also in window"), and before the CPU fallback's load was given in busy CPUs ("0.83 CPUs busy (idle below 3.20)", not "idle below 5%"), so it needs capturing again.
