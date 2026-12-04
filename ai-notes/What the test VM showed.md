Observations from running flipscan in tests/vm (3 GiB, 128 MiB blocks, kernel 6.18), 2026-12-04.

- 24 blocks. Block 0 straddles DMA and DMA32. Block 15 has a hole at the top of the RAM below 4 GiB, so offlining it fails with EINVAL. About 5 more fail with EBUSY (unmovable kernel pages, and which ones changes over time). About 17 get claimed; one pass covers about 75% of MemTotal.
- A claimed window gets 97-99% of its frames from the block. The others are always the window's last 270-590 pages: the Movable zone stops handing out pages at its low watermark (about 226 pages free), and other processes take some of the block while it's claimed. So `--inject`'s middle word, and window.py's middle word, are always in the block.
- Unclaimed windows mostly retest the same free frames: `--no-claim` covers 4-5% per pass, and in a claiming pass the 7 unclaimed windows add about 2% of coverage for about 30% of the pass's time.
- On guest memory that the host hasn't backed yet, mlock of a 128 MiB window can take more than 0.5 s, so don't read a window's pagemap on a timer: window.py waits for the first pattern at the last word.
- A page pinned with vmsplice (tests/vm/pin.py) makes offlining spin a CPU in the kernel until flipscan's 60 s alarm.
- The VM can't show whether clflush works: the host's write to guest RAM is coherent with the guest's caches, so the guest sees it either way.
- In `tests/vm/vm ssh '...'`, `pkill -f PATTERN` matches the remote shell, whose command line has PATTERN in it; write e.g. `pkill -f "[p]in.py"`, quoted so that the shell doesn't glob it.
