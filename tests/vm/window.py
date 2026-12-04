"""
Wait until the running dimmscrub has filled a window, then print the guest
physical address of a word in it (800 bytes into one of its pages):

    window.py             in the window's middle page
    window.py --claimed   in a frame of the block that dimmscrub claimed for the window
    window.py --outside   in a frame that the window took from another block than the claimed one

With --claimed or --outside, it waits for a window that dimmscrub took for a claimed block.
"""

import os
import struct
import subprocess
import sys
import time

PAGE = 4096
PRESENT = 1 << 63
FRAME_MASK = (1 << 55) - 1
MEMORY = "/sys/devices/system/memory"

mode = sys.argv[1] if len(sys.argv) > 1 else None
if mode not in (None, "--claimed", "--outside"):
    sys.exit(f"usage: {sys.argv[0]} [--claimed | --outside]")
size = int(open(f"{MEMORY}/block_size_bytes").read(), 16)
pages = size // PAGE
pid = int(subprocess.check_output(["pgrep", "-x", "dimmscrub"]))
# Read with pread, without a buffer that would give back what an earlier read saw.
memory = os.open(f"/proc/{pid}/mem", os.O_RDONLY)
pagemap = os.open(f"/proc/{pid}/pagemap", os.O_RDONLY)


def claimed_block():
    """The index of the block that dimmscrub has claimed and put in ZONE_MOVABLE, or None."""
    try:
        index = int(open("/run/dimmscrub.claim").read().split()[0])
        zones = open(f"{MEMORY}/memory{index}/valid_zones").read().split()
    except (OSError, ValueError, IndexError):
        return None
    return index if zones == ["Movable"] else None


def window_start():
    """The virtual address of dimmscrub's window, or None."""
    for line in open(f"/proc/{pid}/maps"):
        start, end = (int(address, 16) for address in line.split()[0].split("-"))
        if end - start == size:
            return start
    return None


def pick():
    """The physical address to print, or None while there isn't a filled window to take it from,
    or while the kernel moves one of its pages (as compaction may, even for locked pages)."""
    block = claimed_block()
    start = window_start()
    if start is None or mode and block is None:
        return None
    # The first pattern is in place once Window::fill wrote the last word, which is 0 until then
    # (a random pattern's word is 0 once in 2**64 times).
    try:
        last = os.pread(memory, 8, start + size - 8)
        entries = os.pread(pagemap, pages * 8, start // PAGE * 8)
    except OSError:
        # The window went away.
        return None
    if last == bytes(8) or len(entries) != pages * 8:
        return None
    if window_start() != start or claimed_block() != block:
        return None
    entries = struct.unpack(f"<{pages}Q", entries)
    if not all(entry & PRESENT for entry in entries):
        return None
    frames = [entry & FRAME_MASK for entry in entries]
    if mode:
        first = block * pages
        inside = mode == "--claimed"
        frames = [frame for frame in frames if (first <= frame < first + pages) == inside]
        if not frames:
            sys.exit(f"the window for block {block} doesn't have any frames {'inside' if inside else 'outside'} the block")
    return frames[len(frames) // 2] * PAGE + 800


deadline = time.monotonic() + 120
while (address := pick()) is None:
    if time.monotonic() > deadline:
        sys.exit("dimmscrub didn't fill a window in time")
    time.sleep(0.05)
print(hex(address))
