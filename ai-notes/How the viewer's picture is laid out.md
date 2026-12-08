Decided by the user on 2026-12-08. The viewer had lines of prose under the map ("Now  window 0x1a40000000: writing pattern 1 of 2 to its claimed frames; 18 s left"), which the user called slop, and asked for tables and keys listed as htop lists them. GPT-6 Pro (`gpt-6-pro` through `noapi chatgpt ask`) proposed a grid of facts above the map; Astra (`gpt-6.2-astra`) and Fable (Claude Fable 5.2) each reworked the proposal under the user's decisions, and the user chose Fable's version.

- The picture doesn't have a title line (the user's decision), so it names neither dimmscrub nor the host. What the title said of the pass and the scanner is now the value of "Pass" ("ended", "record, ended", "record, not finished") and of "Scanner" ("Not running", "Stopped Tue 00:43").
- Five lines of facts are above the map (`facts` in src/watch.rs). From 80 columns (`WIDE`), a line has a second fact at column 42 (`SECOND`), drawn only if all of it fits; on a narrower picture, the second facts follow as lines of their own. The second facts of the last three lines are the pass's times (Started; Ends or Ended; Deadline), each a clock time and then how far off it is.
- The pass's number is only the label of the "Pass" line. "Scanner" names the scanner's pass only while a record of another pass is drawn.
- The bar and the percentage are of the RAM tested, and not of the windows visited: `pass()` in src/main.rs counts `windows` and `visited` anew after a restart, so a bar of windows would fall back to 0, and at a pass's end it would always be full. The share tested at the end is the pass's result. The window that the pass is at is number `visited + 1`.
- "Machine" is there only during a pass, because `load` is what the last hold or wait measured, and is hours old during a rest. The scanner writes all of its text (`Load::measured`), verdict included, so that the viewer doesn't classify: `idle: false` also means "measured for under a second".
- Other passes with flips are told as `2 in pass 1`, because `#1` reads as "one pass" or as "pass 1".
- The map keeps cells and columns that are powers of two (the user's decision). Astra and Fable both proposed cells of any size, which use every row; but then the rows' addresses aren't round, and memory blocks don't begin in the same columns from row to row. So rows can stay unused: on xclank (65 blocks of 2 GiB) at 80x24, the map uses 9 of its 16 rows.
- On a short picture, the legend goes before the map has under 4 rows, and then the facts go, from the last one; the map keeps a row.

Not done:

- A row of column headings over a row of values (Astra's layout, most like `top`); GPT-6 Pro's ten lines of facts, which left the map 9 of 24 rows and had a bar of the windows visited beside a percentage of the RAM tested.
- The legend beside the facts from 120 columns, where that space is unused (Fable; about 10 lines of code).
- Astra found that the viewer can show a 0 that it hasn't checked: `Seen::read` takes a bitmap that it can't read for an empty one, and leaves a record that it can't read out of the passes with flips.
- A pass that ended before the scanner stopped (SIGTERM during the rest) is drawn as stopped at its last window, and not as ended, because the status then says `Stopped`, and `since` is when it stopped.
