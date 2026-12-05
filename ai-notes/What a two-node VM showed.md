dimmscrub hasn't been run on a machine or VM with several NUMA nodes since it claims frames through ramclaim (2026-12-05). Claims are by frame number, so the window is the block's own frames on any node; what isn't known is where the kernel moves the claimed frames' pages (`alloc_migration_target()` prefers the zone's node and falls back to the others), and how much that disturbs programs bound to a node.

How to make a two-node test VM (from a clone whose VM had two nodes, 2026-12-04, kernel 6.18.66): in tests/vm/default.nix, `qemu.enableSharedMemory = false` (its `-machine memory-backend=` can't be combined with `-numa node,memdev=`), and these `qemu.options`, beside `max-ram-below-4g=2G`:

	-object memory-backend-memfd,id=node0,size=1536M,share=on
	-object memory-backend-memfd,id=node1,size=1536M,share=on
	-numa node,nodeid=0,cpus=0,memdev=node0
	-numa node,nodeid=1,cpus=1,memdev=node1

virtiofs still works. Node 0 gets blocks 0-11 (DMA, DMA32); node 1 gets blocks 12-15 (a DMA32 of its own) and 32-39 (Normal).

`tests/vm/vm flip` doesn't work in this VM as it is. qemu has two memfds with the same name, and `flip` takes the last one that its glob gives (in text order, so fd 10 comes before fd 9) for all of guest RAM. Node 0's memfd is the first 1536 MiB of guest RAM and node 1's is the rest, so `flip` must work out the offset from the sum of their sizes, and then write to the memfd that holds the offset, at the offset less the sizes of the memfds before it. In the one boot looked at, node 0's memfd had the lower fd number (qemu makes the objects in the order of its options); nothing promises that, so two different sizes would tell the memfds apart more surely.

Measured then, and still true of any migration: with `kernel.numa_balancing` at 1, a process that keeps touching its memory gets it back on its node within seconds; balancing doesn't bring back unmapped page cache, or the memory of processes that don't run.
