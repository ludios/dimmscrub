"""
Claim one frame through /dev/ramclaim and keep it, in the middle of a pageblock
that the kernel gives whole otherwise. The kernel can't move a claimed frame,
so it then refuses the pageblock as a whole, and gives only the runs of frames
before and after the claimed one.

Prints the frame's physical address, then waits to be killed.
"""

import fcntl
import mmap
import os
import signal
import struct

PAGE = 4096
RAMCLAIM_IOC_PAGEBLOCK_PAGES = 0x8008C100
RAMCLAIM_IOC_CLAIM = 0x4010C101


def claim(device, frame, frames):
    """Claim `frames` frames from `frame` on for the open /dev/ramclaim `device`; False if the kernel refuses."""
    try:
        fcntl.ioctl(device, RAMCLAIM_IOC_CLAIM, struct.pack("<QQ", frame, frames))
    except OSError:
        return False
    return True


def frames_of(buffer, pages):
    """The numbers of the frames that hold the first `pages` pages of `buffer`."""
    import ctypes
    address = ctypes.addressof(ctypes.c_char.from_buffer(buffer))
    with open("/proc/self/pagemap", "rb") as pagemap:
        pagemap.seek(address // PAGE * 8)
        entries = struct.unpack(f"<{pages}Q", pagemap.read(8 * pages))
    return [entry & ((1 << 55) - 1) for entry in entries if entry >> 63]


def main():
    holder = os.open("/dev/ramclaim", os.O_RDWR)
    pageblock = struct.unpack("<Q", fcntl.ioctl(holder, RAMCLAIM_IOC_PAGEBLOCK_PAGES, bytes(8)))[0]
    # Fresh anonymous pages tell where the kernel has pageblocks of movable pages.
    pages = 4096
    buffer = mmap.mmap(-1, pages * PAGE)
    for page in range(pages):
        buffer[page * PAGE] = 1
    tried = set()
    for frame in frames_of(buffer, pages):
        first = frame - frame % pageblock
        if first in tried:
            continue
        tried.add(first)
        # A pageblock that the kernel gives whole has nothing else that can't be moved.
        probe = os.open("/dev/ramclaim", os.O_RDWR)
        whole = claim(probe, first, pageblock)
        os.close(probe)
        held = first + pageblock // 2 + 3
        if whole and claim(holder, held, 1):
            print(hex(held * PAGE), flush=True)
            signal.pause()
    raise SystemExit("the kernel didn't give any of the pageblocks tried")


main()
