"""
Look at the frames that the kernel has retired (marked as hardware poisoned),
or put them all back into use:

    poison.py ADDRESS    exit 0 if the frame at guest physical ADDRESS is retired, else 1
    poison.py --clear    unpoison every retired frame, so that its memory block can be
                         offlined and onlined again (needs the hwpoison_inject module)
"""

import array
import subprocess
import sys

PAGE = 4096
KPF_HWPOISON = 1 << 19


def retired_frames():
    """The frame numbers of every retired frame, from /proc/kpageflags."""
    flags = array.array("Q")
    # Unbuffered, because the kernel refuses a read of a size that isn't a multiple of 8.
    with open("/proc/kpageflags", "rb", buffering=0) as kpageflags:
        while chunk := kpageflags.read(1 << 20):
            flags.frombytes(chunk)
    return [frame for frame, bits in enumerate(flags) if bits & KPF_HWPOISON]


if sys.argv[1:] == ["--clear"]:
    frames = retired_frames()
    if frames:
        subprocess.run(["modprobe", "hwpoison_inject"], check=True)
        for frame in frames:
            with open("/sys/kernel/debug/hwpoison/unpoison-pfn", "w") as unpoison:
                unpoison.write(str(frame))
    left = retired_frames()
    if left:
        sys.exit(f"frames still retired: {[hex(frame) for frame in left]}")
else:
    frame = int(sys.argv[1], 0) // PAGE
    sys.exit(0 if frame in retired_frames() else 1)
