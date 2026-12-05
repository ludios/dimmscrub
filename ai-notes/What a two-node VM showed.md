Observations from a clone whose test VM had two NUMA nodes (kernel 6.18.66), 2026-12-04. dimmscrub doesn't support several nodes yet; this is what the support needs. Since then, dimmscrub doesn't claim a block while several nodes have memory (the call of `require_one_memory_node` in `Scanner::claim`); to repeat the experiments below, take that call out. In this VM, a pass without claims tested 128 of 2912 MiB (4%): each unclaimed window after the first got nearly the same frames, so the other blocks were skipped.

The VM: in tests/vm/default.nix, `qemu.enableSharedMemory = false` (its `-machine memory-backend=` can't be combined with `-numa node,memdev=`), and these `qemu.options`, beside `max-ram-below-4g=2G`:

	-object memory-backend-memfd,id=node0,size=1536M,share=on
	-object memory-backend-memfd,id=node1,size=1536M,share=on
	-numa node,nodeid=0,cpus=0,memdev=node0
	-numa node,nodeid=1,cpus=1,memdev=node1

virtiofs still works. Node 0 gets blocks 0-11 (DMA, DMA32); node 1 gets blocks 12-15 (a DMA32 of its own) and 32-39 (Normal).

`tests/vm/vm flip` doesn't work in this VM as it is. qemu has two memfds with the same name, and `flip` takes the last one that its glob gives (in text order, so fd 10 comes before fd 9) for all of guest RAM. Node 0's memfd is the first 1536 MiB of guest RAM and node 1's is the rest, so `flip` must work out the offset from the sum of their sizes, and then write to the memfd that holds the offset, at the offset less the sizes of the memfds before it. In the one boot looked at, node 0's memfd had the lower fd number (qemu makes the objects in the order of its options); nothing promises that, so two different sizes would tell the memfds apart more surely.

What dimmscrub at 47006f2a1e5e (then named flipscan) does there, in one pass (`--passes 1 --hold 0 --every 0 --within 0`) run with `taskset -c 0` (node 0's CPU), each run after a fresh boot:

- A window comes from the node of the CPU that dimmscrub runs on, while that node has room. Each claimed block on node 1 got 0 of 32768 window frames inside. The pass tested 46% of MemTotal; with the prototype below it tested 73%, and the one-node VM gets about 75%.
- Block 12, the first block of node 1's DMA32, was claimed and came back in Normal until reboot. `default_kernel_zone_for_pfn()` looks only at the zones of the block's own node, but `Claim::new` takes block 11 for a neighbour in the same zone, although block 11's DMA32 is node 0's. Block 11, the last block of node 0's DMA32, passes the check the same way (its offline failed with EBUSY in that run).

A prototype of about 25 lines fixed both:

- `Block::node`: the `nodeN` symlink in `/sys/devices/system/memory/memoryM/`, or None unless there is exactly one. A block of boot memory that spans nodes has several, and `valid_zones` says `none` for it (`memory_block_add_nid_early()`), so it's never claimed. A kernel without CONFIG_NUMA doesn't make the symlinks.
- `Window::new` takes the block's node, and if there is one, calls `mbind(MPOL_PREFERRED)` between `mmap` and `mlock`. A window whose block's node is None isn't steered. The libc crate has the constants but doesn't have the function: `libc::syscall(libc::SYS_mbind, start, bytes, libc::MPOL_PREFERRED, mask.as_ptr(), bits, 0)`, where `mask` is an array of `libc::c_ulong` with the node's bit set, and `bits` is one more than the array's number of bits (the kernel reads one bit fewer than it is told). Each claimed block on node 1 then got 32250 or more of 32768 frames inside. Unclaimed windows are steered too: the windows of two unclaimed blocks got 14615 and 23580 frames inside their blocks, where the one-node VM's unclaimed windows mostly got the same frames again.
- In `Claim::new`, a neighbour counts only if `Block::node` gives the same for it as for the block. Blocks 11 and 12 were then both refused.

Not decided or tried in the prototype: what to do when `mbind` fails. It fails with EINVAL when dimmscrub's cpuset doesn't allow the node, and that should be found out before the claim moves anyone's pages. Also, `MPOL_PREFERRED` steers to the node, and the node's ZONE_MOVABLE must still be the claimed block alone ("Kernel behavior that dimmscrub depends on.md").

What a fix in dimmscrub can't change: where another node has memory, offlining a block moves the block's pages to another node. `do_migrate_range()` (mm/memory_hotplug.c) clears the block's own node from the allowed targets unless that leaves none, and nothing configures that.

- Measured, with `kernel.numa_balancing` set to 0: a 300 MiB process that slept on node 1 had 82% of its pages on node 0 after one pass; one that slept on node 0 had 90% of its pages there after the pass (presumably they went to node 1, and came back when node 1's blocks were claimed).
- Measured, with `kernel.numa_balancing` at 1 (as the VM booted; the default depends on `CONFIG_NUMA_BALANCING_DEFAULT_ENABLED` and the `numa_balancing=` kernel parameter): a process on node 1's CPU that kept writing to its 300 MiB had all of it back on node 1 about 15 s after the pass ended. Balancing moves a page only when a task touches it through an eligible mapping, so it doesn't bring back unmapped page cache, or the memory of processes that don't run.
- Measured: a cpuset doesn't keep the pages on the node while another node has room. Blocks 2-10 were offlined by a shell in a cgroup with `cpuset.mems` 0; the pages of a node 0 process in them still went to node 1. (A reviewer saw them stay on node 0 with such a cpuset once node 1 was under pressure.)
- Not tested: the kernel moves the pages without regard to their owner's `mbind` or cpuset. Where the only other node with memory doesn't have CPUs (CXL), claiming DRAM blocks should move pages to that slower node, or fail if that node is all ZONE_MOVABLE, which can't take pages from zone Normal (the allocation is `GFP_KERNEL | __GFP_MOVABLE`). If the other nodes lack room for a block's pages, the offline should loop until dimmscrub's 60 s alarm; `memory_to_spare` looks at the whole machine, and doesn't look at nodes.
