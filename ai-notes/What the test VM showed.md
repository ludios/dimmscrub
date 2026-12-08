Observations from running dimmscrub in tests/vm (3 GiB, 128 MiB blocks, kernel 6.18.66 with ramclaim), 2026-12-05.

- 24 blocks. A pass tests about 95% of MemTotal in the freshly booted VM: block 0 got 124 of its 128 MiB (one pageblock with something unmovable, one that isn't all RAM), and most other blocks all of theirs. (Before ramclaim, when dimmscrub offlined whole blocks, 17 of the 24 could be claimed, and a pass covered about 75%.)
- A page pinned with vmsplice (tests/vm/pin.py) cost its block one pageblock: the claim fails with EBUSY after the kernel's five tries to migrate the page. Since 2026-12-08 (claims of runs, see "Kernel behavior that dimmscrub depends on.md") it mostly costs only its frame, and a pass in the freshly booted VM tests about 96% of MemTotal.
- `tools/pageblocks.py` predicts the VM's claimable share within a few percent (it said 85% of pageblocks surely claimable, 5% unknown).
- The VM can't show whether clflush works: the host's write to guest RAM is coherent with the guest's caches, so the guest sees it either way.
- Reviewers that review-commits starts run the VM in their clones. A VM stops by itself within a minute of its target/vm being deleted, but a reviewer's clone can still be alive: tell another session's VMs from yours by `readlink /proc/PID/cwd` of the launcher (run-virtiofsd-qemu), and stop only yours.
- In `tests/vm/vm ssh '...'`, `pkill -f PATTERN` matches the remote shell, whose command line has PATTERN in it; write e.g. `pkill -f "[p]in.py"`, quoted so that the shell doesn't glob it.
