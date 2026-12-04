Observations from a clone whose test VM had two NUMA nodes (kernel 6.18.66), 2026-12-04. flipscan doesn't support several nodes yet; this is what the support needs.

The VM: in tests/vm/default.nix, `qemu.enableSharedMemory = false` (its `-machine memory-backend=` can't be combined with `-numa node,memdev=`), and these `qemu.options`, beside `max-ram-below-4g=2G`:

	-object memory-backend-memfd,id=node0,size=1536M,share=on
	-object memory-backend-memfd,id=node1,size=1536M,share=on
	-numa node,nodeid=0,cpus=0,memdev=node0
	-numa node,nodeid=1,cpus=1,memdev=node1

virtiofs still works. Node 0 gets blocks 0-11 (DMA, DMA32); node 1 gets blocks 12-15 (a DMA32 of its own) and 32-39 (Normal). qemu then has two memfds with the same name, node 0's with the lower fd number; put end to end in that order they map to guest physical addresses as the single memfd does, so `tests/vm/vm flip` only needs to pick the memfd.

What today's flipscan does there, run with `taskset -c 0` (node 0's CPU):

- Each window comes from the node of the CPU that flipscan runs on. A claimed block on node 1 got 0 of 32768 window frames inside; the pass covered 46% of RAM instead of about 73%.
- Block 12, the first block of node 1's DMA32, was claimed and came back in Normal until reboot. `Claim::new` takes block 11 for a neighbour in the same zone, but block 11's DMA32 is node 0's.

A prototype of about 25 lines fixed both:

- A block's node is the `nodeN` symlink in `/sys/devices/system/memory/memoryM/`. A block of boot memory that spans nodes has several, and `valid_zones` says `none` for it (`memory_block_add_nid_early()`), so it's never claimed.
- `mbind(MPOL_PREFERRED)` on the window before `mlock`, to the block's node. The libc crate has the constants but not the function: `libc::syscall(libc::SYS_mbind, start, bytes, libc::MPOL_PREFERRED, mask.as_ptr(), bits, 0)`, where `mask` is `[u64]` and `bits` is one more than its number of bits (the kernel reads one bit fewer than it is told). Claimed blocks on node 1 then got 32250 of 32768 frames inside. Unclaimed windows are steered too, so they test free frames of each node (23580 of 32768 inside for one block).
- In `Claim::new`, a neighbour counts only if it is on the block's node.

What a fix in flipscan can't change: offlining a block moves its pages to another node. `do_migrate_range()` (mm/memory_hotplug.c) clears the block's own node from the allowed targets whenever another node has memory, and nothing configures that.

- Measured: a 300 MiB process started on node 1 had 82% of its pages on node 0 after one pass. Pages of node 0 move to node 1 and back again, so after a pass most movable pages are on the node whose blocks come first.
- With `kernel.numa_balancing` at 1 (the default with several nodes), a process that kept touching its 300 MiB had all of it back on node 1 about 15 s after the pass. That repairs only memory that a running task touches, under the default memory policy: not page cache, not idle processes.
- Not tested: the kernel moves the pages without regard to the owner's `mbind`/cpuset; with a node that has no CPUs (CXL), claiming DRAM blocks moves pages to that slower node; if the other nodes lack room for a block's pages, the offline should loop until flipscan's 60 s alarm, and the block then joins `stubborn`. `memory_to_spare` looks at the whole machine, not at nodes.
