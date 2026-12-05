#!/usr/bin/env python3
"""Says how much of this machine's RAM a claim of one 2 MiB pageblock at a time could reach.

Reads /proc/kpageflags (so it needs root) for every online memory block, and sorts each pageblock
(512 frames of 4 KiB) by what its frames hold now. It changes nothing. Usage: sudo python3 tools/pageblocks.py
"""
import os
import sys
from array import array
from collections import Counter

PAGE = 4096
PAGEBLOCK = 512  # frames; pageblock_order is 9 on x86-64

# Bits of a /proc/kpageflags entry (include/uapi/linux/kernel-page-flags.h).
DIRTY, LRU, SLAB, BUDDY, SWAPBACKED = 4, 5, 7, 10, 14
HUGE, HWPOISON, NOPAGE, OFFLINE, PGTABLE, RESERVED = 17, 19, 20, 23, 26, 32

# What a frame holds, from the most to the least certain obstacle to moving it away.
KINDS = ["hole", "reserved", "slab", "page table", "hugetlb", "poisoned or ballooned", "other", "clean file", "dirty file", "anonymous or shmem", "free"]
OBSTACLES = KINDS[:6]


def kind(flags):
    """The kind (one of KINDS) of a frame whose kpageflags entry is `flags`."""
    def has(bit):
        return flags >> bit & 1

    if has(NOPAGE):
        return "hole"
    if has(RESERVED):
        return "reserved"
    if has(SLAB):
        return "slab"
    if has(PGTABLE):
        return "page table"
    if has(HUGE):
        return "hugetlb"
    if has(HWPOISON) or has(OFFLINE):
        return "poisoned or ballooned"
    if has(BUDDY):
        return "free"
    if has(LRU):
        if has(SWAPBACKED):
            return "anonymous or shmem"
        return "dirty file" if has(DIRTY) else "clean file"
    # Without any of these flags: a kernel allocation that isn't slab (vmalloc, stacks, a driver's
    # pages), a frame on a per-CPU free list, a zsmalloc or balloon page, or a page on its way
    # to or from the LRU. The kernel can move only some of these.
    return "other"


def online_blocks():
    """(block size in bytes, the indexes of the online memory blocks in address order)."""
    sysfs = "/sys/devices/system/memory"
    with open(f"{sysfs}/block_size_bytes") as file:
        size = int(file.read(), 16)
    blocks = []
    for name in os.listdir(sysfs):
        if name.startswith("memory") and name[6:].isdigit():
            with open(f"{sysfs}/{name}/state") as file:
                if file.read().strip() == "online":
                    blocks.append(int(name[6:]))
    return size, sorted(blocks)


def gib(frames):
    """`frames` as a size, in a column 11 characters wide."""
    if frames * PAGE < 2**30:
        return f"{frames * PAGE / 2**20:7.0f} MiB"
    return f"{frames * PAGE / 2**30:7.1f} GiB"


def main():
    if os.geteuid() != 0:
        sys.exit("this reads /proc/kpageflags, which only root may read")
    block_bytes, blocks = online_blocks()
    block_frames = block_bytes // PAGE
    kind_of = {}  # kpageflags entry -> kind
    frames_by_kind = Counter()
    # A pageblock's verdict -> how many pageblocks got it.
    pageblocks = Counter()
    # A kind of obstacle -> how many pageblocks have a frame of it.
    pageblocks_with = Counter()
    # Frames by kind, in the pageblocks whose every frame is free or on the LRU.
    frames_in_movable = Counter()
    blocks_without_obstacle = 0
    with open("/proc/kpageflags", "rb", buffering=0) as file:
        for block in blocks:
            entries = array("Q")
            entries.frombytes(os.pread(file.fileno(), block_frames * 8, block * block_frames * 8))
            if len(entries) != block_frames:
                sys.exit(f"/proc/kpageflags gave {len(entries)} of block {block}'s {block_frames} entries")
            block_has_obstacle = False
            for start in range(0, block_frames, PAGEBLOCK):
                kinds = Counter()
                for flags, count in Counter(entries[start:start + PAGEBLOCK]).items():
                    if flags not in kind_of:
                        kind_of[flags] = kind(flags)
                    kinds[kind_of[flags]] += count
                frames_by_kind.update(kinds)
                obstacles = [name for name in OBSTACLES if kinds[name]]
                for name in obstacles:
                    pageblocks_with[name] += 1
                if kinds["hole"] == PAGEBLOCK:
                    continue
                if obstacles:
                    pageblocks["obstacle"] += 1
                    block_has_obstacle = True
                elif kinds["other"]:
                    pageblocks["other"] += 1
                else:
                    pageblocks["movable"] += 1
                    frames_in_movable.update(kinds)
            blocks_without_obstacle += not block_has_obstacle

    ram = sum(frames_by_kind.values()) - frames_by_kind["hole"]
    counted = sum(pageblocks.values())
    print(f"{len(blocks)} online memory blocks of {block_bytes >> 20} MiB; {gib(ram).strip()} of RAM in {counted} pageblocks of 2 MiB\n")
    print("Frames by what they hold:")
    for name in KINDS:
        if name != "hole" and frames_by_kind[name]:
            print(f"  {gib(frames_by_kind[name])} {frames_by_kind[name] * 100 / ram:5.1f}%  {name}")
    print("\nPageblocks:")
    verdicts = [
        ("movable", "every frame is free or on the LRU: a claim should get these"),
        ("other", "no certain obstacle, but frames of the kind \"other\": a claim gets some of these"),
        ("obstacle", "a frame that can't be moved (or hugetlb, which a claim would leave alone)"),
    ]
    for verdict, meaning in verdicts:
        print(f"  {gib(pageblocks[verdict] * PAGEBLOCK)} {pageblocks[verdict] * 100 / counted:5.1f}%  {meaning}")
    print("\nPageblocks that have a frame of each kind of obstacle (a pageblock can have several):")
    for name in OBSTACLES:
        if pageblocks_with[name]:
            print(f"  {pageblocks_with[name]:7}  {name}")
    print("\nIn the pageblocks whose every frame is free or on the LRU:")
    for name in ["free", "clean file", "dirty file", "anonymous or shmem"]:
        print(f"  {gib(frames_in_movable[name])}  {name}")
    print(f"\nMemory blocks without a certain obstacle (those that offlining could claim at best): {blocks_without_obstacle} of {len(blocks)}")


main()
