"""
Hold a reference to a page of anonymous memory in a pipe that nobody reads
(vmsplice). The page passes the check that offlining makes before it starts,
because the page looks movable, but each attempt to migrate it fails: so
offlining its memory block retries inside the kernel until a signal arrives.

Prints the page's physical address, then waits to be killed.
"""

import ctypes
import mmap
import os
import signal
import struct

PAGE = 4096


class Iovec(ctypes.Structure):
    _fields_ = [("base", ctypes.c_void_p), ("len", ctypes.c_size_t)]


libc = ctypes.CDLL(None, use_errno=True)
buffer = mmap.mmap(-1, PAGE)
buffer.write(b"\xa5" * PAGE)
address = ctypes.addressof(ctypes.c_char.from_buffer(buffer))

# The pipe holds a reference to the page for as long as nobody reads it.
_, write_end = os.pipe()
iov = Iovec(address, PAGE)
if libc.vmsplice(write_end, ctypes.byref(iov), 1, 0) != PAGE:
    raise OSError(ctypes.get_errno(), "vmsplice")

with open("/proc/self/pagemap", "rb") as pagemap:
    pagemap.seek(address // PAGE * 8)
    (entry,) = struct.unpack("<Q", pagemap.read(8))
print(hex((entry & ((1 << 55) - 1)) * PAGE), flush=True)
signal.pause()
