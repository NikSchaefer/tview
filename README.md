# tview

Proof-of-concept terminal PDF viewer. Continuous scrolling, transparent pages, Kitty graphics protocol only.

```sh
cargo build --release
./target/release/tview file.pdf
```

Pair it with `typst watch notes.typ` and the viewer reloads in place whenever the PDF changes.

## Keys

| Key | Action |
| --- | --- |
| `j` / `k`, arrows, mouse wheel | scroll 3 rows |
| `d` / `u` | half screen down / up |
| `space` / `b` | full screen down / up |
| `J` / `K` | next / previous page |
| `gg` / `G` / `12G` or `12gg` | first / last / page 12 |
| `+` / `-` / `w` | zoom in / out / fit width |
| `z` | toggle fit page (default, a whole page fits on screen) / fit width |
| `i` | cycle mode: glass, glass-inverted, paper |
| `r` | reload |
| `tab` | show / hide the status bar (hidden at start) |
| `?` | key help |
| `q` | quit |

## Modes

The starting mode follows your terminal background: `glass` on light themes, `glass-inverted` on dark ones.

- `glass-inverted` removes the white paper and flips lightness while keeping hue, so text is light on your terminal background.
- `glass` removes the paper but keeps original ink colors. Use on light terminals.
- `paper` is the normal white page.

## Environment

- `TVIEW_SCALE` multiplies the render resolution. The default is `1` when the terminal reports real pixel sizes and `2` when tview has to guess.
