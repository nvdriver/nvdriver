#!/usr/bin/env python3
"""Fill a text console with a ruler, so a photograph shows its dimensions.

Usage: kepler_text_ruler.py /dev/tty1          draw on that console
       kepler_text_ruler.py --size COLSxROWS   print what it would draw

Every line is exactly as wide as the console and the last has no newline, so
nothing scrolls. Each line starts with its row number; columns are marked
'....+....1....+....2' (a digit at each multiple of ten, '+' at fives) and the
last column of every line is '#'.
"""
import fcntl
import os
import struct
import sys
import termios


def ruler(cols: int, rows: int) -> str:
    def row(number: int) -> str:
        cells = []
        for col in range(1, cols + 1):
            if col == cols:
                cells.append("#")
            elif col % 10 == 0:
                cells.append(str((col // 10) % 10))
            elif col % 5 == 0:
                cells.append("+")
            else:
                cells.append(".")
        # The label keeps to the row's width and never covers the '#' at the end.
        label = f"{number:02d}"[: max(cols - 1, 0)]
        cells[: len(label)] = label
        return "".join(cells)

    lines = [row(n) for n in range(1, rows + 1)]
    # Prefer the full header, fall back to a compact "COLxROW" header so
    # dimensions are not truncated mid-number on narrow consoles, and always
    # keep clear of the '#' at the end of the first row.
    avail = max(cols - 4, 0)
    full = f" {cols} columns x {rows} rows "
    compact = f" {cols}x{rows} "
    if len(full) <= avail:
        head = full
    elif len(compact) <= avail:
        head = compact
    else:
        head = f"{cols}x{rows}"[:avail]
    if lines:
        top = lines[0]
        lines[0] = top[:3] + head + top[3 + len(head):]
    return "\n".join(lines)


def main() -> int:
    if len(sys.argv) == 3 and sys.argv[1] == "--size":
        cols, rows = (int(v) for v in sys.argv[2].split("x"))
        if cols < 1 or rows < 1:
            print(f"invalid size {cols}x{rows}: dimensions must be positive", file=sys.stderr)
            return 2
        print(ruler(cols, rows), end="")
        return 0
    if len(sys.argv) != 2:
        print(__doc__, file=sys.stderr)
        return 2
    fd = os.open(sys.argv[1], os.O_RDWR | os.O_NOCTTY)
    rows, cols = struct.unpack("HHHH", fcntl.ioctl(fd, termios.TIOCGWINSZ, b"\0" * 8))[:2]
    if cols < 1 or rows < 1:
        print(f"invalid terminal size {cols}x{rows} on {sys.argv[1]}", file=sys.stderr)
        return 1
    os.write(fd, b"\033[2J\033[H" + ruler(cols, rows).encode())
    # Print the status line only when stderr is not a terminal; on a tty it
    # could point at the drawn console (including via /dev/tty) and scroll
    # away the top row.
    if not os.isatty(2):
        print(f"drew a {cols}x{rows} ruler on {sys.argv[1]}", file=sys.stderr)
    return 0


if __name__ == "__main__":
    sys.exit(main())
