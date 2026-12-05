"""
Hold huge pages from the pool (hugetlb) with known contents (and say so, in a line) until
SIGUSR1 arrives, then exit with status 0 if the contents are unchanged, else 1. Takes half of the pool's free pages, so
that dimmscrub meets huge pages in use and free ones.
"""

import mmap
import signal
import sys

HUGE = 2 << 20
MAP_HUGETLB = 0x40000

free = int(open("/sys/kernel/mm/hugepages/hugepages-2048kB/free_hugepages").read())
count = free // 2
if count == 0:
    sys.exit("the pool doesn't have two free huge pages")
# Blocked, so that sigwait gets it.
signal.pthread_sigmask(signal.SIG_BLOCK, [signal.SIGUSR1])
pages = mmap.mmap(-1, count * HUGE, flags=mmap.MAP_PRIVATE | mmap.MAP_ANONYMOUS | MAP_HUGETLB)
for page in range(count):
    pages[page * HUGE:(page + 1) * HUGE] = bytes([page + 1]) * HUGE
print("holding", count, "huge pages", flush=True)
signal.sigwait([signal.SIGUSR1])
intact = all(pages[page * HUGE:(page + 1) * HUGE] == bytes([page + 1]) * HUGE for page in range(count))
sys.exit(0 if intact else 1)
