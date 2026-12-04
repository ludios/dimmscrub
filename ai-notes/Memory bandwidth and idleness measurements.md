Measured on 2026-12-04 for pacing and idle detection (src/main.rs: PACE, store, Activity).

DRAM traffic per GiB on xclank (Ryzen 9950X3D), from resctrl `mbm_total_bytes` (summed over both L3s):

- normal stores 2.1 GiB (read for ownership, then the writeback); non-temporal stores 1.1 GiB; loads 1.05 GiB.
- `clflush` costs a line of traffic for every line, even one that isn't in any cache: 1.03 GiB. So fill (non-temporal + clflush) costs 2.0 GiB, against 3.0 GiB with normal stores.
- On aclank (Ryzen 9955HX; timed, without MBM), one thread doing `clflush` of uncached lines at full speed slowed 4 threads reading DRAM about as much as one thread doing loads did (55 GB/s down to 33-45 GB/s, noisy). So it's real bandwidth, not just a count.
- At 512 MiB/s in 256 KiB chunks, loads didn't slow a thread that kept 48 MiB in the same 96 MiB L3 (158-160 GB/s either way); flushing each compared chunk only doubled the traffic. `prefetchnta` changed nothing.

resctrl:

- Mounted by hand on xclank and aclank on 2026-12-04; not across reboots unless the NixOS config mounts it.
- Both CPUs boot in `mbm_assign_mode` "default" with 32 hardware counters per L3. On aclank, L3 1 reads "Unavailable" (and its `mbm_local_bytes` grows by about 1 PB/s), so flipscan falls back to CPU use there. In "mbm_event" mode every counter reads "Unassigned" until written to `mbm_L3_assignments` (e.g. `mbm_total_bytes:*=e`); whether that fixes aclank is untested.
- In the test VM (QEMU), there is no resctrl, so the VM tests exercise the CPU fallback.

Idle levels:

- xclank, by minute: 0.5-1 GB/s of DRAM traffic with about one CPU busy; 1-3 GB/s with 1-3 busy; 7-16 GB/s with 5-30 busy and swapping. aclank idles at about 0.05 CPUs.
- A per-minute sampler (`systemctl --user status flipscan-load-sampler`, stops itself after 4 days) writes `~/.cache/flipscan-load/HOST.tsv` on xclank and aclank: time, CPUs busy in user, nice, system, iowait; load1; memory PSI some avg60; DRAM MB/s.
