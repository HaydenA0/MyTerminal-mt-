# mt

A small, smooth terminal emulator for Linux, written in Rust.

It runs your `$SHELL` and is built to work well with tmux and nvim, with a focus on
looking good and feeling snappy.

## Features

- **Emacs-style text rendering**: FreeType with slight hinting, glyphs drawn on exact pixels
- **Ligatures** (`->` `=>` `!=` ...) through HarfBuzz-style shaping (rustybuzz)
- **Smooth scrolling** in nvim, tmux and less, with statuslines kept in place
- **Cursor trail** like kitty's, plus a soft glow and block, bar and underline shapes
- **Ctrl+click** to open URLs in the browser, or `file:line:col` in nvim in a new tmux window
- Mouse support (tmux scrolling, clicks, selection), scrollback, bracketed paste
- Full colour (16, 256, truecolor), bold, italic, underline, dim
- Box-drawing and block characters drawn to fill their cell exactly
- Native Wayland

## Build and install

Needs Rust, FreeType, and the fonts below.

```sh
make                # build (as your user)
sudo make install   # installs /usr/local/bin/mt and a desktop entry
sudo make uninstall
```

To make it your terminal in sway, set `set $term mt` in `~/.config/sway/config`.

## Fonts

Font paths are set at the top of `src/main.rs`:

- Text: **Iosevka Term** (Medium, ExtraBold, and their italics)
- Fallbacks, for icons and symbols: Iosevka Nerd Font Mono, Noto Sans Symbols (2), Noto Sans Mono, DejaVu Sans

## Keys

| Key | Action |
|---|---|
| Ctrl+= / Ctrl+- / Ctrl+0 | Bigger / smaller / reset font size |
| Ctrl+Shift+V | Paste |
| Shift+PageUp / PageDown | Scroll history (also the mouse wheel outside tmux) |
| Ctrl+click | Open the link or path under the mouse |

## Tweaking

Everything is a constant near the top of its file:

- `src/main.rs`: colours, font size, line and letter spacing, cursor trail and glow
- `src/glyphs.rs`: text weight (`TEXT_GAMMA`)
- `src/scroll.rs`: scroll animation length
