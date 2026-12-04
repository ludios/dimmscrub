Measured on 2026-12-04 for pacing and idle detection (src/main.rs: PACE, store, Activity). The C programs were throwaway; each filled, read or flushed a 1 GiB buffer in a loop.

DRAM traffic per GiB of buffer on xclank (Ryzen 9950X3D), as resctrl `mbm_total_bytes` counted it (summed over both L3s), each operation measured on its own:

- normal stores 2.1 GiB (read for ownership, and the writeback of the evicted lines); non-temporal stores 1.1 GiB; loads 1.05 GiB.
- `clflush` of a buffer that wasn't in any cache: 1.03 GiB, as much as of clean or dirty lines. MBM counts a flush of every line, whatever the line's state.
- A whole fill, measured in one go: non-temporal stores and `clflush` 2.0 GiB; normal stores and `clflush` 3.0 GiB.
- On aclank (Ryzen 9955HX; timed, without MBM), one thread doing `clflush` of uncached lines at full speed slowed 4 threads reading DRAM about as much as one thread doing loads did (55 GB/s down to 33-45 GB/s in both cases, noisy). So the flushes take bandwidth from others, not just a count.
- At 512 MiB/s in 256 KiB chunks, on CCD0 of xclank (both threads pinned to it), loads didn't slow a thread that kept 48 MiB in the same 96 MiB L3 (158-160 GB/s either way); flushing each compared chunk raised the traffic from +0.5 to +1.1 GB/s over the idle level. Loads preceded by `prefetchnta` 512 bytes ahead gave the same numbers as plain loads.

resctrl:

- Mounted by hand on xclank and aclank on 2026-12-04. After a reboot, dimmscrub mounts it itself when it starts.
- Both machines were in `mbm_assign_mode` "default" after boot, with 32 hardware counters per L3. On aclank, the `mbm_total_bytes` of L3 1 read "Unavailable" in every read for a few minutes (and its `mbm_local_bytes` grew by about 1 PB/s), so dimmscrub goes by CPU use there; it treats "Unassigned" the same. Switching to "mbm_event" unassigned every existing counter, so both L3s read "Unassigned" until something writes e.g. `mbm_total_bytes:*=e` to `mbm_L3_assignments`. As of this note, aclank was left in "mbm_event" without assignments, and whether assigning fixes L3 1 is untested.
- A control group's `mon_data` (the root's too) adds up its own RMID and those of its monitoring groups, and discards the errors as long as any of those reads succeeds (`mon_event_count` in fs/resctrl/monitor.c, v6.18). So a monitoring group that reads "Unavailable" or "Unassigned" silently goes missing from its parent's count, and the other top-level control groups are never in the root's count. `dram_traffic` sums every control group and reads every monitoring group just to find out whether it can be counted. A removed group takes its lifetime count out of the sum (a removed monitoring group, out of its parent's count), so `load_since` goes by CPU use when a group of the first reading is missing from the second; a new group starts at 0. The kernel's comment says that a new monitoring group may read "Unavailable" until it has seen traffic, so `dram_traffic` leaves out a group that can't be counted if its `tasks` and `cpus_list` are empty (every group has both files); any other group that can't be counted makes it go by CPU use. Non-root users can read the counters.
- The test VM (QEMU) doesn't have resctrl, so the VM tests exercise only the CPU fallback. A unit test runs `dram_traffic` on a made-up tree; real groups other than the root, and counters that read "Unavailable", haven't been tried on hardware.

Idle levels:

- xclank, as one-minute averages: 0.5-1 GB/s of DRAM traffic with about one CPU busy; 1-3 GB/s with 1-3 busy; 7-16 GB/s with 5-30 busy and swapping. aclank idles at about 0.05 CPUs busy.
- A per-minute sampler (a `systemd-run --user` unit, flipscan-load-sampler, started 2026-12-04 05:10 with RuntimeMaxSec=4d; script `~/.cache/flipscan-load/sampler.py`) writes `~/.cache/flipscan-load/HOST.tsv` on xclank and aclank: time; CPUs in user, nice, system+irq+softirq, iowait (dimmscrub counts iowait as idle); load1; memory PSI some avg60 (dimmscrub's --max-pressure uses avg10); DRAM MB/s, or "-" where it can't be read.
