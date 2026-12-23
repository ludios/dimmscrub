"""
window.py [PATTERN]

Wait until the running dimmscrub holds pattern PATTERN (1, which is the default, or 2) in a window,
then print the guest physical address of a word in the window's middle frame (800 bytes into it).

dimmscrub publishes its step in /run/dimmscrub.status, and its window's frames in
/run/dimmscrub.window, as a bitmap: frame 8 * n + b is bit b of byte n.
"""

import sys
import time

PAGE = 4096
PATTERN = sys.argv[1] if len(sys.argv) > 1 else "1"


def status():
    """The fields that dimmscrub last published, by name; empty if it hasn't published any."""
    try:
        lines = open("/run/dimmscrub.status").read().splitlines()
    except OSError:
        return {}
    return dict(line.split(" ", 1) for line in lines if " " in line)


def pick():
    """The physical address to print, or None while a window isn't holding PATTERN."""
    before = status()
    if before.get("step") != "Holding" or before.get("pattern") != PATTERN:
        return None
    try:
        bitmap = open("/run/dimmscrub.window", "rb").read()
    except OSError:
        return None
    frames = [8 * index + bit for index, byte in enumerate(bitmap) if byte for bit in range(8) if byte >> bit & 1]
    # The bitmap is the window of this hold only if dimmscrub hasn't moved on meanwhile.
    if not frames or status() != before:
        return None
    return frames[len(frames) // 2] * PAGE + 800


deadline = time.monotonic() + 120
while (address := pick()) is None:
    if time.monotonic() > deadline:
        sys.exit(f"dimmscrub didn't hold pattern {PATTERN} in a window in time")
    time.sleep(0.05)
print(hex(address))
