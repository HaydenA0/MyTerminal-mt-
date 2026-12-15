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

Needs Rust, FreeType, fontconfig, and the default fonts (see Settings).

```sh
make                # build (as your user)
sudo make install   # installs /usr/local/bin/mt and a desktop entry
sudo make uninstall
```

To make it your terminal in sway, set `set $term mt` in `~/.config/sway/config`.

## Settings

Everything is set in `~/.config/mt/mt.conf`: fonts, size, spacing, colors, scrolling and
the cursor. mt creates it with every setting and its default on first run (the same as
[`mt.conf`](mt.conf) here). Saving it applies the changes right away, no restart or
recompile; mistakes show up in a red bar at the bottom.

Fonts are given by name, as `fc-list : family` shows them, for example:

```
font = Terminess Nerd Font Mono
font_weight = regular
bold_weight = bold
```

The defaults are **Iosevka Term** (Medium, ExtraBold), with Iosevka Nerd Font Mono, Noto
Sans Symbols, Noto Sans Mono and DejaVu Sans for icons and symbols, Noto Sans CJK for
Chinese and Japanese, and Noto Color Emoji for emoji (in color, joined ones like 👨‍💻 and
🏳️‍🌈 included). Bitmap fonts like
Terminess are drawn from their hand-made pixels at the sizes they come in.

A picture can go behind the text, faded into the background color and optionally blurred:

```
background_image = ~/Pictures/wall.jpg
background_image_opacity = 0.3
background_image_blur = 8
```

## Keys

| Key | Action |
|---|---|
| Ctrl+= / Ctrl+- / Ctrl+0 | Bigger / smaller / reset font size |
| Ctrl+Shift+V | Paste |
| Shift+PageUp / PageDown | Scroll history (also the mouse wheel outside tmux) |
| Ctrl+click | Open the link or path under the mouse |

