#!/usr/bin/env python3
"""Says how much of this machine's RAM dimmscrub's claims could reach.

Reads /proc/kpageflags, /proc/iomem and /proc/pagetypeinfo (so it needs root), and sorts each
pageblock (2 MiB on most machines) of RAM by what its frames hold now. For the pageblocks that
have a frame that is neither free nor movable, it also says how much RAM lies in runs of free
or movable frames, and in how many runs: with a ramclaim driver that has
RAMCLAIM_IOC_UNMOVABLE, dimmscrub claims such runs of 8 frames or more, except in a pageblock
with a reserved frame or a hugetlb page. It changes nothing.
Usage: sudo python3 tools/pageblocks.py

The result is a snapshot, and an estimate: the flags don't show a page that is pinned (for
direct I/O or by a device), which a claim can't move either. Checked against Linux 6.18; the
flag for reserved frames (bit 32) isn't part of the kernel's stable interface.
"""
import os
import re
import sys
from array import array
from collections import Counter

PAGE = 4096

# Bits of a /proc/kpageflags entry (include/uapi/linux/kernel-page-flags.h, and
# include/linux/kernel-page-flags.h for RESERVED and MLOCKED).
DIRTY, LRU, SLAB, WRITEBACK, BUDDY, SWAPBACKED = 4, 5, 7, 8, 10, 14
HUGE, UNEVICTABLE, HWPOISON, OFFLINE, PGTABLE, RESERVED, MLOCKED = 17, 18, 19, 23, 26, 32, 33

# What a frame holds. A frame of one of OBSTACLES keeps its pageblock from being claimed whole: the
# kernel can't move it, or (hugetlb) a claim would leave it alone.
OBSTACLES = ["not RAM", "reserved", "slab", "page table", "hugetlb", "poisoned", "ballooned"]
# A frame of one of these is free, or holds a page that the kernel can usually move.
MOVABLE = ["free", "clean file", "dirty file", "anonymous or shmem"]
KINDS = OBSTACLES + ["other"] + MOVABLE[::-1]
# A run is neighbouring frames of one pageblock, each of them free or movable, that a frame of
# another kind or the pageblock's edge ends on either side. A claim of part of a pageblock would
# take a run, and each run would cost a claim, so the survey says how many runs have at least
# 1, 2, 4, ... frames (each power of two below the pageblock's size), and how much RAM they hold.


def kind(flags):
    """The kind (one of KINDS, but not "not RAM") of a frame of RAM whose kpageflags entry is `flags`."""
    def has(bit):
        return flags >> bit & 1

    if has(RESERVED):
        return "reserved"
    if has(SLAB):
        return "slab"
    if has(PGTABLE):
        return "page table"
    if has(HUGE):
        return "hugetlb"
    if has(HWPOISON):
        return "poisoned"
    if has(OFFLINE):
        return "ballooned"
    if has(BUDDY):
        return "free"
    # An unevictable page that isn't mlocked is one that can't be written out, such as a
    # ramfs page, which can't be moved either.
    if has(LRU) and not (has(UNEVICTABLE) and not has(MLOCKED) and not has(SWAPBACKED)):
        if has(SWAPBACKED):
            return "anonymous or shmem"
        return "dirty file" if has(DIRTY) or has(WRITEBACK) else "clean file"
    # A kernel allocation that isn't slab (vmalloc, stacks, a driver's pages), a frame on a
    # per-CPU free list, a zsmalloc page, or a page on its way to or from the LRU. The kernel
    # can move only some of these.
    return "other"


def ram_ranges():
    """The machine's RAM as (first frame, frame after the last) pairs, in address order."""
    ranges = []
    with open("/proc/iomem") as file:
        for line in file:
            found = re.fullmatch(r"([0-9a-f]+)-([0-9a-f]+) : System RAM\n", line)
            if found:
                first = -(-int(found[1], 16) // PAGE)
                end = (int(found[2], 16) + 1) // PAGE
                if end > first:
                    ranges.append((first, end))
    if not ranges or ranges[-1][1] <= 256:
        sys.exit("/proc/iomem doesn't show where RAM is")
    return ranges


def pageblock_frames():
    """How many frames the kernel's pageblocks have."""
    with open("/proc/pagetypeinfo") as file:
        found = re.search(r"^Pages per block:\s+(\d+)$", file.read(4096), re.MULTILINE)
    if not found:
        sys.exit("/proc/pagetypeinfo doesn't give the pages per block")
    return int(found[1])


def size(frames):
    """`frames` as a size, in a column 11 characters wide."""
    if frames * PAGE < 2**30:
        return f"{frames * PAGE / 2**20:7.0f} MiB"
    return f"{frames * PAGE / 2**30:7.1f} GiB"


def main():
    if os.geteuid() != 0:
        sys.exit("this reads /proc/kpageflags, which only root may read")
    if os.sysconf("SC_PAGE_SIZE") != PAGE:
        sys.exit("this supports only 4 KiB pages")
    pageblock = pageblock_frames()
    ranges = ram_ranges()
    kind_of = {}  # kpageflags entry -> kind
    frames_by_kind = Counter()
    # A pageblock's verdict -> how many pageblocks got it.
    pageblocks = Counter()
    # A kind of obstacle -> how many pageblocks have a frame of it.
    pageblocks_with = Counter()
    # Frames by kind, in the pageblocks whose every frame is free or movable as far as the flags show.
    frames_in_movable = Counter()
    # Frames by kind, in the other pageblocks.
    frames_in_rest = Counter()
    # A length in frames -> how many runs of that length the other pageblocks have.
    runs = Counter()
    movable_kinds = set(MOVABLE)
    with open("/proc/kpageflags", "rb", buffering=0) as file:
        # Each pageblock that has RAM, once, with the ranges of RAM that it has.
        first_block = ranges[0][0] // pageblock
        end_block = -(-ranges[-1][1] // pageblock)
        next_range = 0
        for block in range(first_block, end_block):
            start = block * pageblock
            while next_range < len(ranges) and ranges[next_range][1] <= start:
                next_range += 1
            ram = []
            for first, end in ranges[next_range:]:
                if first >= start + pageblock:
                    break
                ram.append((max(first, start) - start, min(end, start + pageblock) - start))
            if not ram:
                continue
            entries = array("Q")
            # The file ends at the last frame of RAM, rounded up to 128 MiB.
            raw = os.pread(file.fileno(), pageblock * 8, start * 8)
            entries.frombytes(raw[:len(raw) // 8 * 8])
            kinds = Counter()
            for first, end in ram:
                for flags, count in Counter(entries[first:end]).items():
                    if flags not in kind_of:
                        kind_of[flags] = kind(flags)
                    kinds[kind_of[flags]] += count
            kinds["not RAM"] = pageblock - sum(kinds.values())
            frames_by_kind.update(kinds)
            obstacles = [name for name in OBSTACLES if kinds[name]]
            for name in obstacles:
                pageblocks_with[name] += 1
            if obstacles:
                pageblocks["obstacle"] += 1
            elif kinds["other"]:
                pageblocks["other"] += 1
            else:
                pageblocks["movable"] += 1
                frames_in_movable.update(kinds)
                continue
            frames_in_rest.update(kinds)
            # A byte for each frame of the pageblock: 1 if free or movable, 0 otherwise (which
            # includes the frames that aren't RAM).
            marks = bytearray(pageblock)
            for first, end in ram:
                # The read can be short (see above), and then the count above was short too.
                for frame in range(first, min(end, len(entries))):
                    if kind_of[entries[frame]] in movable_kinds:
                        marks[frame] = 1
            for run in marks.split(b"\0"):
                if run:
                    runs[len(run)] += 1

    ram = sum(frames_by_kind.values()) - frames_by_kind["not RAM"]
    counted = sum(pageblocks.values())
    print(f"{size(ram).strip()} of RAM, in {counted} pageblocks of {size(pageblock).strip()}\n")
    print("Frames of RAM by what they hold:")
    for name in KINDS[1:]:
        if frames_by_kind[name]:
            print(f"  {size(frames_by_kind[name])} {frames_by_kind[name] * 100 / ram:5.1f}%  {name}")
    print("\nPageblocks, with their share of all pageblocks that have RAM:")
    verdicts = [
        ("movable", "every frame was free, or a file's or a program's page: a claim gets these, unless a page is pinned"),
        ("other", "some frames were of the kind \"other\", and the rest as above: a claim gets some of these"),
        ("obstacle", "a frame was an obstacle: a claim doesn't get these whole"),
    ]
    for verdict, meaning in verdicts:
        print(f"  {size(pageblocks[verdict] * pageblock)} {pageblocks[verdict] * 100 / counted:5.1f}%  {meaning}")
    print("\nPageblocks that had a frame of each kind of obstacle (a pageblock can have several kinds):")
    for name in OBSTACLES:
        if pageblocks_with[name]:
            print(f"  {pageblocks_with[name]:7}  {name}")
    print("\nIn the pageblocks of the first group, the frames held:")
    for name in MOVABLE:
        print(f"  {size(frames_in_movable[name])}  {name}")
    print("\nIn the pageblocks of the other two groups, the frames held:")
    for name in KINDS[1:]:
        if frames_in_rest[name]:
            print(f"  {size(frames_in_rest[name])} {frames_in_rest[name] * 100 / ram:5.1f}% of RAM  {name}")
    assert sum(length * number for length, number in runs.items()) == sum(frames_in_rest[name] for name in MOVABLE)
    print("\nIn those pageblocks, the runs of frames that are free or hold a page that the kernel can usually")
    print("move (a frame of any other kind ends a run, also one of the kind \"other\" that a claim could get),")
    print("by the least length of a run; each line includes the runs of the lines below it:")
    for floor in [2**power for power in range(pageblock.bit_length() - 1)]:
        count  = sum(number for length, number in runs.items() if length >= floor)
        frames = sum(length * number for length, number in runs.items() if length >= floor)
        print(f"  {size(frames)} {frames * 100 / ram:5.1f}% of RAM  in {count:8} run{'s' if count != 1 else ''} of {floor} frame{'s' if floor > 1 else ''} ({floor * PAGE >> 10} KiB) or more")


main()
