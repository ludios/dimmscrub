`watch` asks the terminal three things whenever it draws all of its picture, which is at the start, after SIGWINCH and SIGCONT, and at Ctrl-L (`QUESTIONS` in src/watch.rs): its attributes (`ESC [ c`; a 4 after the first number of the answer means sixels), the size of a character in pixels (`ESC [ 16 t`), and how large an image can be (`ESC [ ? 2 ; 1 ; 0 S`). The answers come in with the keys. Without the first two, `p` isn't offered.

Tried on 2026-12-25 with a fabricated status that moved on every second: xterm 414, Konsole 26.08.3, foot 1.28, xterm.js 6.0 with addon-image 0.9 in headless Chrome (VS Code's terminal uses both, but wasn't tried itself), and tmux 3.8 inside xterm. All answer the first two questions, all but tmux the third, and all draw the map right now. What each needed:

- konsole fills an image's undrawn pixels (the last band's, and those of a short last row) with color 0, so no square has color 0, and it is black. When "all tested" was color 0, the missing squares looked tested.
- tmux passes on an undefined color 0 as an invalid definition, after which xterm drops the definition of color 1. So color 0 is defined.
- tmux drops an image when a line beside it is written, so the lines of addresses are sent only together with the image.
- When a synchronized update (`?2026`) ends, tmux draws the lines written during it over any image, so the image is sent after the update's end.
- Some terminals fill up the last band of 6 rows of pixels, so the image's height, rounded up to a multiple of 6, stays within the map's lines.
- xterm shows sixels with `-ti vt340`, but not by default. It cuts images off at 1000x1000 pixels unless `-xrm 'XTerm*maxGraphicSize: 4000x4000'`; `watch` keeps to the limit that it tells. In tmux, which doesn't tell a limit, xterm cuts off a larger map.

On xclank's 124 GiB, in 160x60 characters of 10x20 pixels, a picture that changes takes about 75 KB at 1x1 and 70 KB at 4x4 (an image that is the same as the last isn't sent again), and 13 ms of CPU at 1x1 against 5 ms in characters; with 256 flip addresses (`MAX_FLIPS_PUBLISHED`), 80 ms at 1x1, because `look` compares each cell with each address.

To try it by hand: in the namespace that `How to try the viewer.md` tells of, in `xterm -ti vt340` under `Xvfb`, with keys from `xdotool type`, and a screenshot by ImageMagick's `import -window root`; foot needs a headless sway (`WLR_BACKENDS=headless WLR_RENDERER=pixman`), `wtype` and `grim`. Under `script`, which doesn't answer, send the answers as input: `printf '\033[?62;4c\033[6;20;10tp'`.
