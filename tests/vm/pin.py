"""
Hold references to neighbouring pages of anonymous memory in pipes that nobody
reads (vmsplice), in the middle of a pageblock whose other pages can be moved.
The pages look movable to the kernel, but each attempt to migrate them fails,
so the kernel can't empty a run of frames that has one of them for dimmscrub.

Usage: pin.py private|shared PAGES

The kernel sees that a pinned page of private memory can't be moved before it
tries, and empties the rest of the run. For a page of shared memory, it finds
out by trying, and gives up on the rest of the run.

Prints the physical address of the first of the PAGES pages, which are next to
one another, then waits to be killed.
"""

import ctypes
import mmap
import os
import signal
import struct
import sys

PAGE = 4096
# Bytes of a huge page, which fills a pageblock.
HUGE = 2 << 20
# The first pinned page's position in its pageblock.
FIRST = 101
# How many pages a new pipe can hold.
PIPE_PAGES = 16
MADV_HUGEPAGE = 14
SHMEM_ENABLED = "/sys/kernel/mm/transparent_hugepage/shmem_enabled"
# KPF_COMPOUND_HEAD and KPF_COMPOUND_TAIL, from <linux/kernel-page-flags.h>: the
# frame holds part of a large folio.
COMPOUND = 1 << 15 | 1 << 16


class Iovec(ctypes.Structure):
    _fields_ = [("base", ctypes.c_void_p), ("len", ctypes.c_size_t)]


def frames_at(address, pages):
    """The numbers of the frames that hold the `pages` pages from `address` on; 0 for a page that isn't in RAM."""
    with open("/proc/self/pagemap", "rb") as pagemap:
        pagemap.seek(address // PAGE * 8)
        entries = struct.unpack(f"<{pages}Q", pagemap.read(8 * pages))
    return [entry & ((1 << 55) - 1) if entry >> 63 else 0 for entry in entries]


def flags_of(frame, frames):
    """The kernel's flags (KPF_*) of each of the `frames` frames from number `frame` on."""
    with open("/proc/kpageflags", "rb") as flags:
        flags.seek(frame * 8)
        return struct.unpack(f"<{frames}Q", flags.read(8 * frames))


def main():
    sharing = {"private": mmap.MAP_PRIVATE, "shared": mmap.MAP_SHARED}[sys.argv[1]]
    pages = int(sys.argv[2])
    libc = ctypes.CDLL(None, use_errno=True)
    with open(SHMEM_ENABLED) as setting:
        # Such as: always within_size advise [never] deny force
        shmem_enabled = setting.read().split("[")[1].split("]")[0]
    with open(SHMEM_ENABLED, "w") as setting:
        setting.write("advise")

    # A huge page takes a pageblock that has nothing else in it. Then split it into small pages.
    buffer = mmap.mmap(-1, 2 * HUGE, flags=sharing | mmap.MAP_ANONYMOUS)
    start = ctypes.addressof(ctypes.c_char.from_buffer(buffer))
    address = (start + HUGE - 1) // HUGE * HUGE
    if libc.madvise(ctypes.c_void_p(address), ctypes.c_size_t(HUGE), MADV_HUGEPAGE):
        raise OSError(ctypes.get_errno(), "madvise")
    ctypes.memset(address, 0xA5, HUGE)
    with open(SHMEM_ENABLED, "w") as setting:
        setting.write(shmem_enabled)
    with open("/sys/kernel/debug/split_huge_pages", "w") as split:
        split.write(f"{os.getpid()},{address:#x},{address + HUGE:#x}")
    # The split unmaps shared memory: map it again.
    ctypes.memset(address, 0xA5, HUGE)
    for done in range(0, pages, PIPE_PAGES):
        # The pipe holds a reference to the pages for as long as nobody reads it.
        _, write_end = os.pipe()
        some = Iovec(address + (FIRST + done) * PAGE, min(PIPE_PAGES, pages - done) * PAGE)
        if libc.vmsplice(write_end, ctypes.byref(some), 1, 0) != some.len:
            raise OSError(ctypes.get_errno(), "vmsplice")
    # Looked up only now, because the pins keep the pages in their frames.
    frames = frames_at(address, HUGE // PAGE)
    if not frames[0] or frames[0] % len(frames) or frames != list(range(frames[0], frames[0] + len(frames))):
        raise SystemExit("the kernel didn't give a huge page")
    if any(flags & COMPOUND for flags in flags_of(frames[0], len(frames))):
        raise SystemExit("the kernel didn't split the huge page")
    print(hex(frames[FIRST] * PAGE), flush=True)
    signal.pause()


main()
