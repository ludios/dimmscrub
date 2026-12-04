"""
Wait until the running flipscan has its first pattern in a window, then print
the guest physical address of a word in the window: in the middle of the
window, or with --outside, in a frame that isn't in the block flipscan claimed.
With --claimed (which --outside implies), wait for a window that flipscan took
from a claimed block.
"""

import struct
import subprocess
import sys
import time

PAGE = 4096
MEMORY = "/sys/devices/system/memory"

outside = "--outside" in sys.argv
claimed = outside or "--claimed" in sys.argv
size = int(open(f"{MEMORY}/block_size_bytes").read(), 16)
pid = int(subprocess.check_output(["pgrep", "-x", "flipscan"]))


def claimed_block():
    """The index of the block that flipscan has claimed and put in ZONE_MOVABLE, or None."""
    try:
        index = int(open("/run/flipscan.claim").read().split()[0])
        zones = open(f"{MEMORY}/memory{index}/valid_zones").read().split()
    except (OSError, ValueError, IndexError):
        return None
    return index if zones == ["Movable"] else None


def window_start():
    """The virtual address of flipscan's window, or None."""
    for line in open(f"/proc/{pid}/maps"):
        start, end = (int(address, 16) for address in line.split()[0].split("-"))
        if end - start == size:
            return start
    return None


deadline = time.monotonic() + 120
while True:
    block = claimed_block()
    start = window_start()
    if start is not None and (not claimed or block is not None and claimed_block() == block):
        break
    if time.monotonic() > deadline:
        sys.exit("flipscan didn't map a window in time")
    time.sleep(0.05)

# The first pattern is in place once Window::fill wrote the last word, which is 0 until then
# (a random pattern's word is 0 once in 2**64 times).
with open(f"/proc/{pid}/mem", "rb") as memory:
    while True:
        memory.seek(start + size - 8)
        if struct.unpack("<Q", memory.read(8))[0] != 0:
            break
        if time.monotonic() > deadline:
            sys.exit("flipscan didn't fill its window with the first pattern in time")
        time.sleep(0.05)

with open(f"/proc/{pid}/pagemap", "rb") as pagemap:
    pagemap.seek(start // PAGE * 8)
    entries = struct.unpack(f"<{size // PAGE}Q", pagemap.read(size // PAGE * 8))
frames = [entry & ((1 << 55) - 1) for entry in entries]
if outside:
    first = block * size // PAGE
    frames = [frame for frame in frames if not first <= frame < first + size // PAGE]
print(hex(frames[len(frames) // 2] * PAGE + 800))
