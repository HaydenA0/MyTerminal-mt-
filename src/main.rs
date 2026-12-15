mod background;
mod config;
mod glyphs;
mod links;
mod scroll;

use config::Config;
use glyphs::Glyphs;
use macroquad::miniquad::{EventHandler, KeyMods, MouseButton};
use macroquad::prelude::*;
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

// Everything else is in the config file (see config.rs and mt.conf)
const MIN_FONT_SIZE: f32 = 8.0;
const MAX_FONT_SIZE: f32 = 72.0;
const SYNC_TIMEOUT: Duration = Duration::from_millis(100);
// Wait until the size stops changing for this long before resizing the grid/shell
// (holding Ctrl+= or dragging the window would otherwise make tmux redraw constantly)
const RESIZE_DELAY: Duration = Duration::from_millis(80);
// How often to check whether the config file was saved
const CONFIG_CHECK: Duration = Duration::from_millis(250);
// How long a config error stays on screen
const ERROR_TIME: Duration = Duration::from_secs(10);

/// Turn a terminal color into a macroquad color (`default` for "no color set").
fn to_color(color: vt100::Color, default: Color, palette: &[Color; 16]) -> Color {
    let (r, g, b) = match color {
        vt100::Color::Default => return default,
        vt100::Color::Rgb(r, g, b) => (r, g, b),
        vt100::Color::Idx(i @ 0..16) => return palette[i as usize],
        // 16-231: a 6x6x6 color cube
        vt100::Color::Idx(i @ 16..232) => {
            let level = |n: u8| if n == 0 { 0 } else { 55 + n * 40 };
            let i = i - 16;
            (level(i / 36), level(i / 6 % 6), level(i % 6))
        }
        // 232-255: a grayscale ramp
        vt100::Color::Idx(i) => {
            let v = 8 + (i - 232) * 10;
            (v, v, v)
        }
    };
    Color::from_rgba(r, g, b, 255)
}

/// Turns raw keyboard and mouse events (including OS key repeat) into bytes for the shell.
struct Input {
    bytes: Vec<u8>,
    font_size: f32, // Ctrl+= / Ctrl+- / Ctrl+0 change this
    // From the config
    default_font_size: f32,
    font_step: f32,
    scroll_lines: i32,
    scroll: i32,    // lines to scroll our own history (+ = up)
    paste: bool,    // Ctrl+Shift+V was pressed
    open_at: Option<(u16, u16)>, // Ctrl+click: open the link in this cell

    // Set every frame from the terminal state
    app_cursor: bool, // apps like zsh/vim ask for "ESC O A" instead of "ESC [ A" arrows
    alt_screen: bool, // a full-screen app (nvim, less, tmux...) is running
    mouse_mode: vt100::MouseProtocolMode,
    mouse_encoding: vt100::MouseProtocolEncoding,
    metrics: Metrics,
    rows: u16,
    cols: u16,

    // Mouse state
    held: Option<u8>,     // button currently held down
    last_cell: (u16, u16), // only report motion when the mouse moves to another cell

    // miniquad (0.4.11) listens to the keyboard and mouse once more every time sway
    // re-announces the input devices (a keyboard plugged in, waking from sleep...), after
    // which every event arrives twice. A real second press always comes after a release,
    // so a press of something that's already down is one of those copies.
    keys_down: Vec<KeyCode>,
    skip_char: bool,       // the character that comes with a copied key press
    held_button: Option<MouseButton>,
    // Wheel events carry nothing to tell copies apart, but motion does: each copy of a
    // movement has the same position, and real movements never repeat one. So the number
    // of identical positions in a row is how many copies each pointer event comes in.
    last_motion: (f32, f32),
    motion_repeats: u32,
    pointer_copies: u32,
    wheel_events: u32,
}

impl Input {
    /// Which cell (row, col) a pixel position is in.
    fn cell_at(&self, x: f32, y: f32) -> (u16, u16) {
        let origin = self.metrics.origin(self.rows, self.cols);
        let col = ((x - origin.x) / self.metrics.cell_width).floor().clamp(0.0, self.cols as f32 - 1.0);
        let row = ((y - origin.y) / self.metrics.line_height).floor().clamp(0.0, self.rows as f32 - 1.0);
        (row as u16, col as u16)
    }

    /// Send a mouse event to the program, in the encoding it asked for.
    /// `code`: 0/1/2 = left/middle/right, +32 = motion, 64/65 = wheel up/down.
    fn report_mouse(&mut self, code: u8, (row, col): (u16, u16), release: bool) {
        let (x, y) = (col as u32 + 1, row as u32 + 1);
        if self.mouse_encoding == vt100::MouseProtocolEncoding::Sgr {
            let end = if release { 'm' } else { 'M' };
            self.bytes.extend(format!("\x1b[<{code};{x};{y}{end}").as_bytes());
            return;
        }
        // Older encodings: each value is 32 + n, as a byte (or a UTF-8 char).
        // They can't say which button was released, so release is always 3.
        let code = if release { 3 } else { code as u32 };
        self.bytes.extend(b"\x1b[M");
        for n in [code, x, y] {
            match self.mouse_encoding {
                vt100::MouseProtocolEncoding::Utf8 => {
                    let c = char::from_u32(32 + n).unwrap_or(' ');
                    self.bytes.extend(c.to_string().as_bytes());
                }
                _ => self.bytes.push((32 + n).min(255) as u8),
            }
        }
    }
}

impl Input {
    /// See last_motion.
    fn count_pointer_copies(&mut self, x: f32, y: f32) {
        if (x, y) == self.last_motion {
            self.motion_repeats += 1;
        } else {
            self.pointer_copies = self.motion_repeats.max(1);
            (self.last_motion, self.motion_repeats) = ((x, y), 1);
        }
    }
}

impl EventHandler for Input {
    fn update(&mut self) {}
    fn draw(&mut self) {}

    fn mouse_button_down_event(&mut self, button: MouseButton, x: f32, y: f32) {
        if self.held_button.replace(button) == Some(button) {
            return; // a copy (see keys_down)
        }
        // Ctrl+click opens links instead of going to the program
        if button == MouseButton::Left && ctrl_down() {
            self.open_at = Some(self.cell_at(x, y));
            return;
        }
        let code = match button {
            MouseButton::Left => 0,
            MouseButton::Middle => 1,
            MouseButton::Right => 2,
            _ => return,
        };
        if self.mouse_mode == vt100::MouseProtocolMode::None {
            return;
        }
        self.held = Some(code);
        self.last_cell = self.cell_at(x, y);
        self.report_mouse(code, self.last_cell, false);
    }

    fn mouse_button_up_event(&mut self, button: MouseButton, x: f32, y: f32) {
        if self.held_button != Some(button) {
            return; // a copy (see keys_down), or a button we never saw go down
        }
        self.held_button = None;
        let Some(code) = self.held.take() else { return };
        // X10 mode ("Press") only reports presses
        if !matches!(self.mouse_mode, vt100::MouseProtocolMode::None | vt100::MouseProtocolMode::Press) {
            self.report_mouse(code, self.cell_at(x, y), true);
        }
    }

    fn mouse_motion_event(&mut self, x: f32, y: f32) {
        self.count_pointer_copies(x, y);
        let cell = self.cell_at(x, y);
        if cell == self.last_cell {
            return;
        }
        self.last_cell = cell;
        use vt100::MouseProtocolMode as Mode;
        match (self.mouse_mode, self.held) {
            (Mode::ButtonMotion | Mode::AnyMotion, Some(code)) => self.report_mouse(code + 32, cell, false), // drag
            (Mode::AnyMotion, None) => self.report_mouse(3 + 32, cell, false), // hover
            _ => {}
        }
    }

    fn mouse_wheel_event(&mut self, _x: f32, y: f32) {
        if y == 0.0 {
            return;
        }
        // Act on the first of each group of copies (see last_motion)
        self.wheel_events += 1;
        if (self.wheel_events - 1) % self.pointer_copies != 0 {
            return;
        }
        let up = y > 0.0;
        if self.mouse_mode != vt100::MouseProtocolMode::None {
            // The program handles the mouse (tmux with `mouse on`, nvim...)
            let (x, y) = mouse_position();
            self.report_mouse(if up { 64 } else { 65 }, self.cell_at(x, y), false);
        } else if self.alt_screen {
            // Full-screen app without mouse support (less, man...): send arrow keys
            let arrow = match (up, self.app_cursor) {
                (true, true) => "\x1bOA",
                (true, false) => "\x1b[A",
                (false, true) => "\x1bOB",
                (false, false) => "\x1b[B",
            };
            self.bytes.extend(arrow.repeat(self.scroll_lines as usize).as_bytes());
        } else {
            // Plain shell: scroll our own history
            self.scroll += if up { self.scroll_lines } else { -self.scroll_lines };
        }
    }

    fn char_event(&mut self, c: char, mods: KeyMods, _repeat: bool) {
        if std::mem::take(&mut self.skip_char) {
            return;
        }
        // Ctrl combos are handled in key_down_event
        if mods.ctrl || c.is_control() {
            return;
        }
        // Alt+x is sent as ESC x
        let seq = if mods.alt { format!("\x1b{c}") } else { c.to_string() };
        self.bytes.extend(seq.as_bytes());
    }

    fn key_up_event(&mut self, key: KeyCode, _mods: KeyMods) {
        self.keys_down.retain(|&k| k != key);
    }

    // Focus moved away: keys released elsewhere never send their release to us
    fn window_minimized_event(&mut self) {
        self.keys_down.clear();
        self.held_button = None;
    }

    fn key_down_event(&mut self, key: KeyCode, mods: KeyMods, repeat: bool) {
        if !repeat {
            if self.keys_down.contains(&key) {
                self.skip_char = true; // a copy (see keys_down)
                return;
            }
            self.keys_down.push(key);
        }
        self.skip_char = false;
        // xterm modifier code for special keys: 1 + shift + 2*alt + 4*ctrl
        let m = 1 + mods.shift as u8 + 2 * mods.alt as u8 + 4 * mods.ctrl as u8;
        let special = |c: char| match (m, self.app_cursor) {
            (1, true) => format!("\x1bO{c}"),
            (1, false) => format!("\x1b[{c}"),
            _ => format!("\x1b[1;{m}{c}"), // e.g. Ctrl+Up = ESC [1;5A
        };
        let alt = if mods.alt { "\x1b" } else { "" };
        let seq = match key {
            KeyCode::V if mods.ctrl && mods.shift => return self.paste = true,
            // Font size
            KeyCode::Equal | KeyCode::KpAdd if mods.ctrl => {
                return self.font_size = (self.font_size + self.font_step).min(MAX_FONT_SIZE);
            }
            KeyCode::Minus | KeyCode::KpSubtract if mods.ctrl => {
                return self.font_size = (self.font_size - self.font_step).max(MIN_FONT_SIZE);
            }
            KeyCode::Key0 if mods.ctrl => return self.font_size = self.default_font_size,
            // Scroll through history
            KeyCode::PageUp if mods.shift => return self.scroll += self.rows as i32,
            KeyCode::PageDown if mods.shift => return self.scroll -= self.rows as i32,
            KeyCode::PageUp => "\x1b[5~".to_string(),
            KeyCode::PageDown => "\x1b[6~".to_string(),
            KeyCode::Up => special('A'),
            KeyCode::Down => special('B'),
            KeyCode::Right => special('C'),
            KeyCode::Left => special('D'),
            KeyCode::Home => special('H'),
            KeyCode::End => special('F'),
            KeyCode::Delete if m > 1 => format!("\x1b[3;{m}~"),
            KeyCode::Delete => "\x1b[3~".to_string(),
            KeyCode::Tab if mods.shift => "\x1b[Z".to_string(),
            KeyCode::Tab => format!("{alt}\t"),
            KeyCode::Enter => format!("{alt}\r"),
            KeyCode::Backspace => format!("{alt}\x7f"),
            KeyCode::Escape => "\x1b".to_string(),
            _ if mods.ctrl => {
                // Ctrl+letter is the letter's position in the alphabet (Ctrl+C = 0x03)
                let code = match key {
                    KeyCode::Space => 0x00,
                    KeyCode::LeftBracket => 0x1b,
                    KeyCode::Backslash => 0x1c,
                    KeyCode::RightBracket => 0x1d,
                    // KeyCode::C debug-prints as "C"
                    _ => match format!("{key:?}").as_bytes() {
                        [b] if b.is_ascii_alphabetic() => b - b'A' + 1,
                        _ => return,
                    },
                };
                format!("{alt}{}", code as char)
            }
            _ => return,
        };
        self.bytes.extend(seq.as_bytes());
    }
}

/// Answers queries programs send to the terminal (fzf/nvim wait for these replies),
/// and tracks "synchronized output" so we don't draw half-finished screens.
/// Unanswered queries are costly: while tmux waits on one, it holds every Escape
/// keypress for 500ms (in case it's the start of the reply).
#[derive(Default)]
struct Replies {
    bytes: Vec<u8>,
    synced_since: Option<Instant>,
    cell_px: (u32, u32), // cell (width, height) in pixels, for size queries
    colors: (Color, Color), // text and background color, for color queries
}

impl vt100::Callbacks for Replies {
    fn unhandled_csi(
        &mut self,
        screen: &mut vt100::Screen,
        i1: Option<u8>,
        i2: Option<u8>,
        params: &[&[u16]],
        c: char,
    ) {
        let p = params.first().and_then(|p| p.first()).copied().unwrap_or(0);
        let sync = params.iter().any(|p| p.first() == Some(&2026));
        let reply = match (i1, i2, c) {
            // "where is the cursor?"
            (None, None, 'n') if p == 6 => {
                let (row, col) = screen.cursor_position();
                format!("\x1b[{};{}R", row + 1, col + 1)
            }
            // "are you ok?"
            (None, None, 'n') if p == 5 => "\x1b[0n".into(),
            // "what kind of terminal are you?"
            (None, None, 'c') => "\x1b[?62;22c".into(),
            // "how big are you?" in characters (18), pixels (14), or one cell's pixels (16)
            (None, None, 't') if matches!(p, 14 | 16 | 18) => {
                let (rows, cols) = screen.size();
                let (rows, cols) = (rows.get() as u32, cols.get() as u32);
                let (cell_w, cell_h) = self.cell_px;
                match p {
                    18 => format!("\x1b[8;{rows};{cols}t"),
                    14 => format!("\x1b[4;{};{}t", rows * cell_h, cols * cell_w),
                    _ => format!("\x1b[6;{cell_h};{cell_w}t"),
                }
            }
            // "do you support mode p?" -> only synchronized output (2026)
            (Some(b'?'), Some(b'$'), 'p') => format!("\x1b[?{p};{}$y", if p == 2026 { 2 } else { 0 }),
            // begin/end synchronized output
            (Some(b'?'), None, 'h') if sync => return self.synced_since = Some(Instant::now()),
            (Some(b'?'), None, 'l') if sync => return self.synced_since = None,
            _ => return,
        };
        self.bytes.extend(reply.as_bytes());
    }

    fn unhandled_osc(&mut self, _: &mut vt100::Screen, params: &[&[u8]]) {
        // "what is your text (10) / background (11) color?" (nvim uses this to pick light/dark)
        let color = match params {
            [b"10", b"?"] => (10, self.colors.0),
            [b"11", b"?"] => (11, self.colors.1),
            _ => return,
        };
        let hex = |c: f32| (c * 255.0).round() as u8;
        let (n, Color { r, g, b, .. }) = color;
        let (r, g, b) = (hex(r), hex(g), hex(b));
        // X11 style: each channel as 4 hex digits
        let reply = format!("\x1b]{n};rgb:{r:02x}{r:02x}/{g:02x}{g:02x}/{b:02x}{b:02x}\x1b\\");
        self.bytes.extend(reply.as_bytes());
    }
}

/// Clip drawing to a screen rect (None = no clipping).
fn set_clip(rect: Option<Rect>) {
    let clip = rect.map(|r| (r.x as i32, r.y as i32, r.w as i32, r.h as i32));
    // Safety: only touches macroquad's draw state, from the main thread
    unsafe { get_internal_gl() }.quad_gl.scissor(clip);
}

fn ctrl_down() -> bool {
    is_key_down(KeyCode::LeftControl) || is_key_down(KeyCode::RightControl)
}

/// A row's characters, one per cell (' ' for empty ones), for finding links.
/// Empty for a row that isn't on screen.
fn row_text(cells: &[Option<vt100::Cell>], row: u16, cols: u16) -> Vec<char> {
    let Some(row) = cells.get(row as usize * cols as usize..(row as usize + 1) * cols as usize) else { return vec![] };
    row.iter()
        .map(|cell| cell.as_ref().and_then(|c| c.contents().chars().next()).unwrap_or(' '))
        .collect()
}

/// Kitty-style cursor trail: a quad whose 4 corners chase the cursor's corners.
/// Corners on the leading side move fast, trailing ones slowly, so the quad
/// stretches out behind the cursor and then shrinks into it.
#[derive(Default)]
struct Trail {
    corners: [Vec2; 4], // top-left, top-right, bottom-right, bottom-left
    target: Rect,
}

impl Trail {
    fn update(&mut self, target: Rect, cell: Vec2, dt: f32, c: &Config) {
        let goal = corners(target);
        // Small jumps (typing) snap instantly, like kitty's start threshold.
        // So does the very first frame (no previous target yet).
        if target != self.target {
            let first_frame = self.target.w == 0.0;
            let jump = (target.point() - self.target.point()) / cell;
            if first_frame || !c.cursor_trail || jump.x.abs() + jump.y.abs() <= c.trail_threshold {
                self.corners = goal;
            }
            self.target = target;
        }

        let center = target.center();
        let dir = (center - self.corners.iter().sum::<Vec2>() / 4.0).normalize_or_zero();
        for (corner, goal) in self.corners.iter_mut().zip(goal) {
            let leading = dir.dot((goal - center).normalize_or_zero()) > 0.0;
            let time = if leading { c.trail_fast } else { c.trail_slow };
            *corner += (goal - *corner) * (1.0 - (-dt / time).exp());
        }
    }

    fn draw(&self, color: Color, radius: f32) {
        draw_rounded_quad(self.corners, radius, color);
    }
}

/// A soft halo around the cursor, made of stacked rounded rects that grow and fade.
/// When the cursor comes to rest it brightens once and settles back.
#[derive(Default)]
struct Glow {
    rect: Rect,
    still_since: f64,
}

impl Glow {
    fn draw(&mut self, rect: Rect, c: &Config) {
        const LAYERS: usize = 8;
        let now = get_time();
        if rect != self.rect {
            (self.rect, self.still_since) = (rect, now);
        }
        // 0 -> 1 -> 0 over glow_pulse_time, starting once the cursor has been still a moment
        // (so typing, which moves it constantly, doesn't make it flicker)
        let t = (((now - self.still_since) as f32 - c.glow_delay) / c.glow_pulse_time).clamp(0.0, 1.0);
        let strength = c.glow_strength + c.glow_pulse * (t * std::f32::consts::PI).sin();
        // Layers overlap, so the halo is brightest near the cursor and fades outwards
        let color = Color { a: strength / LAYERS as f32, ..c.cursor };
        for i in 1..=LAYERS {
            let grow = c.glow_spread * i as f32 / LAYERS as f32;
            let r = Rect::new(rect.x - grow, rect.y - grow, rect.w + 2.0 * grow, rect.h + 2.0 * grow);
            draw_rounded_quad(corners(r), c.cursor_radius + grow, color);
        }
    }
}

/// The 4 corners of a rect: top-left, top-right, bottom-right, bottom-left.
fn corners(r: Rect) -> [Vec2; 4] {
    [vec2(r.x, r.y), vec2(r.right(), r.y), vec2(r.right(), r.bottom()), vec2(r.x, r.bottom())]
}

/// Draws a quad with each corner replaced by a curve, as a triangle fan from the center.
fn draw_rounded_quad(c: [Vec2; 4], radius: f32, color: Color) {
    const STEPS: usize = 6; // points per rounded corner
    let mut outline = Vec::with_capacity(4 * (STEPS + 1));
    for i in 0..4 {
        let (prev, corner, next) = (c[(i + 3) % 4], c[i], c[(i + 1) % 4]);
        // Where the curve starts/ends on the two edges (at most half of each edge)
        let start = corner + (prev - corner).normalize_or_zero() * radius.min(corner.distance(prev) / 2.0);
        let end = corner + (next - corner).normalize_or_zero() * radius.min(corner.distance(next) / 2.0);
        // Quadratic bezier from start to end, pulled toward the sharp corner
        for s in 0..=STEPS {
            let t = s as f32 / STEPS as f32;
            outline.push(start.lerp(corner, t).lerp(corner.lerp(end, t), t));
        }
    }
    let center = c.iter().sum::<Vec2>() / 4.0;
    for i in 0..outline.len() {
        draw_triangle(center, outline[i], outline[(i + 1) % outline.len()], color);
    }
}

/// Block elements (▀▄█▌▛...) and box drawing (─│┌╭...) are drawn as shapes that fill the
/// whole cell, line spacing included, so they join up without gaps (like foot does).
/// Returns false for any other character.
fn draw_cell_graphic(c: char, cell: Rect, thickness: f32, color: Color) -> bool {
    let Rect { x, y, w, h } = cell;
    // A rect covering fractions of the cell, snapped to whole pixels
    let part = |x0: f32, y0: f32, x1: f32, y1: f32| {
        let (left, top) = ((x + w * x0).round(), (y + h * y0).round());
        let (right, bottom) = ((x + w * x1).round(), (y + h * y1).round());
        draw_rectangle(left, top, right - left, bottom - top, color);
    };
    match c as u32 {
        0x2580 => part(0.0, 0.0, 1.0, 0.5),                                         // ▀
        n @ 0x2581..=0x2588 => part(0.0, 1.0 - (n - 0x2580) as f32 / 8.0, 1.0, 1.0), // ▁..█
        n @ 0x2589..=0x258F => part(0.0, 0.0, (0x2590 - n) as f32 / 8.0, 1.0),       // ▉..▏
        0x2590 => part(0.5, 0.0, 1.0, 1.0),                                         // ▐
        n @ 0x2591..=0x2593 => {
            // ░▒▓: the full cell at 25/50/75%
            draw_rectangle(x, y, w, h, Color { a: color.a * (n - 0x2590) as f32 / 4.0, ..color });
        }
        0x2594 => part(0.0, 0.0, 1.0, 1.0 / 8.0), // ▔
        0x2595 => part(7.0 / 8.0, 0.0, 1.0, 1.0), // ▕
        n @ 0x2596..=0x259F => {
            // Quadrants ▖▗▘▙▚▛▜▝▞▟, as bits: upper-left, upper-right, lower-left, lower-right
            const QUADRANTS: [u8; 10] = [0b0010, 0b0001, 0b1000, 0b1011, 0b1001, 0b1110, 0b1101, 0b0100, 0b0110, 0b0111];
            let q = QUADRANTS[(n - 0x2596) as usize];
            if q & 0b1000 != 0 { part(0.0, 0.0, 0.5, 0.5) }
            if q & 0b0100 != 0 { part(0.5, 0.0, 1.0, 0.5) }
            if q & 0b0010 != 0 { part(0.0, 0.5, 0.5, 1.0) }
            if q & 0b0001 != 0 { part(0.5, 0.5, 1.0, 1.0) }
        }
        _ => return draw_box_line(c, cell, thickness, color),
    }
    true
}

/// Box drawing lines: each character is "arms" going from the center to the cell edges.
fn draw_box_line(c: char, cell: Rect, light: f32, color: Color) -> bool {
    let Rect { x, y, w, h } = cell;
    // Weight of the arm going [up, right, down, left]: 1 light, 2 heavy, 3 double
    let arms: [u8; 4] = match c {
        '─' | '┄' | '┈' | '╌' => [0, 1, 0, 1],
        '━' | '┅' | '┉' | '╍' => [0, 2, 0, 2],
        '│' | '┆' | '┊' | '╎' => [1, 0, 1, 0],
        '┃' | '┇' | '┋' | '╏' => [2, 0, 2, 0],
        '┌' => [0, 1, 1, 0], '┐' => [0, 0, 1, 1], '└' => [1, 1, 0, 0], '┘' => [1, 0, 0, 1],
        '┏' => [0, 2, 2, 0], '┓' => [0, 0, 2, 2], '┗' => [2, 2, 0, 0], '┛' => [2, 0, 0, 2],
        '├' => [1, 1, 1, 0], '┤' => [1, 0, 1, 1], '┬' => [0, 1, 1, 1], '┴' => [1, 1, 0, 1], '┼' => [1, 1, 1, 1],
        '┣' => [2, 2, 2, 0], '┫' => [2, 0, 2, 2], '┳' => [0, 2, 2, 2], '┻' => [2, 2, 0, 2], '╋' => [2, 2, 2, 2],
        '═' => [0, 3, 0, 3], '║' => [3, 0, 3, 0],
        '╔' => [0, 3, 3, 0], '╗' => [0, 0, 3, 3], '╚' => [3, 3, 0, 0], '╝' => [3, 0, 0, 3],
        '╠' => [3, 3, 3, 0], '╣' => [3, 0, 3, 3], '╦' => [0, 3, 3, 3], '╩' => [3, 3, 0, 3], '╬' => [3, 3, 3, 3],
        '╴' => [0, 0, 0, 1], '╵' => [1, 0, 0, 0], '╶' => [0, 1, 0, 0], '╷' => [0, 0, 1, 0],
        '╭' | '╮' | '╯' | '╰' => return draw_rounded_corner(c, cell, light, color),
        _ => return false,
    };
    // Start of a stroke of thickness t centered in the cell, on whole pixels
    let center_x = |t: f32| (x + (w - t) / 2.0).round();
    let center_y = |t: f32| (y + (h - t) / 2.0).round();
    for (side, weight) in arms.into_iter().enumerate() {
        // Double lines are two light strokes, one on each side of the center
        let strokes: &[(f32, f32)] = match weight {
            0 => continue,
            1 => &[(0.0, light)],
            2 => &[(0.0, light * 2.0)],
            _ => &[(-light, light), (light, light)],
        };
        for &(offset, t) in strokes {
            let (vx, hy) = (center_x(t) + offset, center_y(t) + offset);
            // Each arm reaches past the center by half a stroke so joints are filled
            let reach = t + light;
            match side {
                0 => draw_rectangle(vx, y, t, center_y(t) + reach - y, color),
                1 => draw_rectangle(center_x(t) - light, hy, x + w - center_x(t) + light, t, color),
                2 => draw_rectangle(vx, center_y(t) - light, t, y + h - center_y(t) + light, color),
                _ => draw_rectangle(x, hy, center_x(t) + reach - x, t, color),
            }
        }
    }
    true
}

/// ╭╮╯╰: a quarter circle joining a vertical arm and a horizontal arm.
fn draw_rounded_corner(c: char, cell: Rect, t: f32, color: Color) -> bool {
    let Rect { x, y, w, h } = cell;
    // Which way the arms go: dx = +1 right / -1 left, dy = +1 down / -1 up
    let (dx, dy) = match c {
        '╭' => (1.0, 1.0),
        '╮' => (-1.0, 1.0),
        '╯' => (-1.0, -1.0),
        _ => (1.0, -1.0), // ╰
    };
    let cx = (x + (w - t) / 2.0).round() + t / 2.0;
    let cy = (y + (h - t) / 2.0).round() + t / 2.0;
    let r = (w / 2.0).min(h / 2.0);
    let arc_center = vec2(cx + dx * r, cy + dy * r);
    let mut points = vec![vec2(cx, if dy > 0.0 { y + h } else { y })];
    for i in 0..=8 {
        let a = i as f32 / 8.0 * std::f32::consts::FRAC_PI_2;
        points.push(arc_center + vec2(-dx * r * a.cos(), -dy * r * a.sin()));
    }
    points.push(vec2(if dx > 0.0 { x + w } else { x }, cy));
    for pair in points.windows(2) {
        draw_line(pair[0].x, pair[0].y, pair[1].x, pair[1].y, t, color);
    }
    // Round joints between segments
    for p in &points[1..points.len() - 1] {
        draw_circle(p.x, p.y, t / 2.0, color);
    }
    true
}

/// Cell sizes for a given font size.
#[derive(Clone, Copy, PartialEq)]
struct Metrics {
    font_size: f32,
    cell_width: f32,
    text_height: f32, // the font's ascent + descent (what the cursor covers)
    ascent: f32,
    line_height: f32, // text_height + line spacing
    line_spacing: f32,
    letter_spacing: f32,
    padding: f32,
}

impl Metrics {
    fn new(glyphs: &mut Glyphs, font_size: f32, c: &Config) -> Self {
        // Whole pixels from the hinted font, so every cell starts on a pixel boundary
        let (advance, ascent, descent) = glyphs.set_size(font_size);
        let (line_spacing, letter_spacing, padding) = (c.line_spacing, c.letter_spacing, c.padding);
        let cell_width = advance + letter_spacing;
        let text_height = ascent + descent;
        let line_height = text_height + line_spacing;
        Metrics { font_size, cell_width, text_height, ascent, line_height, line_spacing, letter_spacing, padding }
    }

    /// How many rows/cols of text fit in the window.
    fn grid_size(&self) -> (u16, u16) {
        let rows = ((screen_height() - 2.0 * self.padding) / self.line_height) as u16;
        let cols = ((screen_width() - 2.0 * self.padding) / self.cell_width) as u16;
        (rows.max(1), cols.max(1))
    }

    /// Top-left corner of the grid: centered in the window, so the space left over
    /// after fitting whole cells is split evenly between the sides.
    fn origin(&self, rows: u16, cols: u16) -> Vec2 {
        let grid = vec2(cols as f32 * self.cell_width, rows as f32 * self.line_height);
        ((vec2(screen_width(), screen_height()) - grid) / 2.0).round()
    }
}

/// Where the grid is on screen this frame.
#[derive(Clone, Copy)]
struct Layout<'a> {
    c: &'a Config,
    m: Metrics,
    origin: Vec2,
    rows: u16,
    cols: u16,
}

impl Layout<'_> {
    /// Left edge of a column, snapped to whole pixels so glyphs stay crisp.
    fn x(&self, col: u16) -> f32 {
        (self.origin.x + col as f32 * self.m.cell_width).round()
    }

    /// Top of a row.
    fn y(&self, row: u16) -> f32 {
        (self.origin.y + row as f32 * self.m.line_height).round()
    }
}

/// Draws one row of cells with its top at `y`: backgrounds in pass 0, text in pass 1.
/// `row` decides which window edges the backgrounds stretch to; `block_cursor` is the
/// column whose character is drawn inverted (under a block cursor).
fn draw_row(glyphs: &mut Glyphs, l: &Layout, row: u16, cells: &[Option<vt100::Cell>], y: f32, pass: u8, block_cursor: Option<u16>) {
    let Metrics { font_size, cell_width, ascent, line_height, line_spacing, letter_spacing, .. } = l.m;
    let (default_fg, default_bg) = (l.c.foreground, l.c.background);
    let baseline = y + (line_spacing / 2.0).round() + ascent;
    // Same-style text is collected into a run and shaped together (for ligatures)
    let mut run = Run::default();
    let mut joined_until = 0; // cells already drawn as part of a joined emoji
    for (col, cell) in cells.iter().enumerate() {
        let col = col as u16;
        let Some(cell) = cell else { continue };
        let mut fg = to_color(cell.fgcolor(), default_fg, &l.c.palette);
        let mut bg = to_color(cell.bgcolor(), default_bg, &l.c.palette);
        if cell.inverse() {
            std::mem::swap(&mut fg, &mut bg);
        }
        if block_cursor == Some(col) {
            fg = default_bg;
        }
        if cell.dim() {
            fg.a = 0.5;
        }
        let x = l.x(col);
        // Characters sit in the middle of their (letter-spaced) cell
        let text_x = x + (letter_spacing / 2.0).floor();

        if pass == 0 {
            if bg != default_bg {
                // Cells on the edge of the grid stretch their background to the
                // window edge (so e.g. tmux's status bar sits flush at the bottom)
                let left = if col == 0 { 0.0 } else { x };
                let top = if row == 0 { 0.0 } else { y };
                let right = if col == l.cols - 1 { screen_width() } else { x + cell_width };
                let bottom = if row == l.rows - 1 { screen_height() } else { y + line_height };
                draw_rectangle(left, top, right - left, bottom - top, bg);
            }
            continue;
        }

        if cell.underline() {
            draw_line(x, baseline + 2.0, x + cell_width, baseline + 2.0, 1.0, fg);
        }
        if (col as usize) < joined_until {
            continue;
        }
        let span = |cell: &vt100::Cell| if cell.is_wide() { 2 } else { 1 };
        // Where the drawable width of cells from `col` up to `end` starts, and how wide it is
        let width = |end: u16| l.x(end) - x - letter_spacing;
        let contents = cell.contents();
        // Some emoji are spread over several cells, and drawn as one picture over all of
        // them: 👨‍ + 💻 = 👨‍💻 (a joiner), 👍 + 🏽 = 👍🏽 (a skin tone), 🇯 + 🇵 = 🇯🇵 (a flag)
        let mut text = contents.to_string();
        let mut end = col + span(cell);
        while let Some(Some(next)) = cells.get(end as usize) {
            if !joins(&text, next.contents()) {
                break;
            }
            text.push_str(next.contents());
            end += span(next);
        }
        if text.chars().nth(1).is_some() {
            // Several code points in one character (also an accent, an emoji variant...)
            joined_until = end as usize;
            run.flush(glyphs, baseline);
            glyphs.draw_cluster(&text, cell.bold(), cell.italic(), text_x, width(end), baseline, fg);
            continue;
        }
        let Some(ch) = contents.chars().next() else {
            run.flush(glyphs, baseline);
            continue;
        };
        // Block/box characters fill the whole cell (up to where the next one starts)
        let line = (font_size / 14.0).round().max(1.0);
        if draw_cell_graphic(ch, Rect::new(x, y, l.x(col + 1) - x, line_height), line, fg) {
            run.flush(glyphs, baseline);
            continue;
        }
        // Wide characters and ones from fallback fonts (icons...) are drawn on their own
        if cell.is_wide() || glyphs.needs_fallback(ch) {
            run.flush(glyphs, baseline);
            glyphs.draw(ch, cell.bold(), cell.italic(), text_x, width(col + span(cell)), baseline, fg);
            continue;
        }
        if !run.chars.is_empty() && run.style != (cell.bold(), cell.italic()) {
            run.flush(glyphs, baseline);
        }
        run.style = (cell.bold(), cell.italic());
        run.chars.push(ch);
        run.xs.push(text_x);
        run.colors.push(fg);
    }
    run.flush(glyphs, baseline);
}

/// Whether the next cell's `next` continues the emoji in `text` (see draw_row).
fn joins(text: &str, next: &str) -> bool {
    let regional = |c: char| ('\u{1F1E6}'..='\u{1F1FF}').contains(&c);
    let Some(first) = next.chars().next() else { return false };
    text.ends_with('\u{200d}')
        || ('\u{1F3FB}'..='\u{1F3FF}').contains(&first) // skin tones
        // flags are pairs of regional indicator letters
        || (regional(first) && text.chars().filter(|&c| regional(c)).count() % 2 == 1)
}

/// Consecutive same-style characters on a row, waiting to be shaped and drawn.
#[derive(Default)]
struct Run {
    chars: Vec<char>,
    xs: Vec<f32>,
    colors: Vec<Color>,
    style: (bool, bool), // bold, italic
}

impl Run {
    fn flush(&mut self, glyphs: &mut Glyphs, baseline: f32) {
        if !self.chars.is_empty() {
            let (bold, italic) = self.style;
            glyphs.draw_run(&self.chars, bold, italic, &self.xs, baseline, &self.colors);
        }
        self.chars.clear();
        self.xs.clear();
        self.colors.clear();
    }
}

fn window_conf(c: &Config) -> Conf {
    Conf {
        window_title: "myterminal".to_owned(),
        sample_count: c.msaa, // MSAA: smooth (anti-aliased) edges on the cursor trail
        platform: macroquad::miniquad::conf::Platform {
            // Native Wayland skips the Xwayland hop (lower input-to-screen latency)
            linux_backend: macroquad::miniquad::conf::LinuxBackend::WaylandWithX11Fallback,
            ..Default::default()
        },
        ..Default::default()
    }
}

/// Mesa's entry in glvnd's list of EGL drivers.
const MESA_EGL: &str = "/usr/share/glvnd/egl_vendor.d/50_mesa.json";

/// Where crashes are written down: $XDG_STATE_HOME/mt/crash.log (~/.local/state/mt).
/// mt is usually started from a launcher, where nothing would show what went wrong.
fn log_crashes() {
    let dir = match std::env::var_os("XDG_STATE_HOME").filter(|d| !d.is_empty()) {
        Some(dir) => std::path::PathBuf::from(dir),
        None => match std::env::var_os("HOME") {
            Some(home) => std::path::PathBuf::from(home).join(".local/state"),
            None => return,
        },
    };
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        default_hook(info);
        let log = dir.join("mt");
        let _ = std::fs::create_dir_all(&log);
        let time = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |t| t.as_secs());
        let report = format!("--- crash at unix time {time}\n{info}\n{}\n", std::backtrace::Backtrace::force_capture());
        if let Ok(mut file) = std::fs::OpenOptions::new().create(true).append(true).open(log.join("crash.log")) {
            let _ = file.write_all(report.as_bytes());
        }
    }));
}

fn main() {
    log_crashes();
    // glvnd loads every EGL driver it knows, NVIDIA's first. On a laptop with an NVIDIA
    // GPU we still end up drawing with Mesa (the GPU sway runs on), but NVIDIA's libraries
    // (~100MB) stay loaded for nothing. Ask for Mesa only, unless the user chose a driver.
    let only_mesa = std::env::var_os("__EGL_VENDOR_LIBRARY_FILENAMES").is_none() && std::path::Path::new(MESA_EGL).exists();
    if only_mesa {
        // Safety: no other threads exist yet
        unsafe { std::env::set_var("__EGL_VENDOR_LIBRARY_FILENAMES", MESA_EGL) };
    }
    let (cfg, mut errors) = config::load();
    let fonts = config::find_fonts(&cfg, &mut errors);
    macroquad::Window::from_config(window_conf(&cfg), run(only_mesa, cfg, fonts, errors));
}

async fn run(only_mesa: bool, mut cfg: Config, fonts: config::Fonts, errors: Vec<String>) {
    let mut glyphs = Glyphs::new(&fonts, cfg.text_gamma);
    let mut m = Metrics::new(&mut glyphs, cfg.font_size, &cfg);
    let (mut rows, mut cols) = m.grid_size();

    // Spawn the user's shell inside a pseudo-terminal
    let pty = native_pty_system()
        .openpty(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })
        .unwrap();
    let shell = std::env::var("SHELL").unwrap_or("/bin/sh".into());
    let mut cmd = CommandBuilder::new(shell);
    cmd.env("TERM", "xterm-256color");
    cmd.env("COLORTERM", "truecolor"); // tells apps 24-bit color works
    // Don't inherit tmux's variables from whatever terminal launched us, otherwise
    // the shell thinks it's already inside tmux (and e.g. skips auto-attaching)
    cmd.env_remove("TMUX");
    cmd.env_remove("TMUX_PANE");
    // That driver choice was only for us: programs run from the shell (games, prime-run...)
    // should see every driver
    if only_mesa {
        cmd.env_remove("__EGL_VENDOR_LIBRARY_FILENAMES");
    }
    let _child = pty.slave.spawn_command(cmd).unwrap();
    drop(pty.slave); // so reads hit EOF when the shell exits
    let mut reader = pty.master.try_clone_reader().unwrap();
    let writer = Arc::new(Mutex::new(pty.master.take_writer().unwrap()));

    // vt100 parses escape sequences into a grid of cells
    let nz = |n: u16| NonZeroU16::new(n).unwrap();
    let term = Arc::new(Mutex::new(vt100::Parser::new_with_callbacks(
        nz(rows),
        nz(cols),
        cfg.scrollback,
        Replies::default(),
    )));
    let shell_exited = Arc::new(AtomicBool::new(false));

    // Read + parse shell output on a background thread, answering queries the moment
    // they arrive (nvim waits for these, e.g. when quitting) instead of once per frame.
    std::thread::spawn({
        let (term, writer, shell_exited) = (term.clone(), writer.clone(), shell_exited.clone());
        move || {
            let mut buf = [0u8; 65536];
            while let Ok(n @ 1..) = reader.read(&mut buf) {
                let replies = {
                    let mut term = term.lock().unwrap();
                    term.process(&buf[..n]);
                    std::mem::take(&mut term.callbacks_mut().bytes)
                };
                if !replies.is_empty() {
                    let _ = writer.lock().unwrap().write_all(&replies);
                }
            }
            shell_exited.store(true, Ordering::Relaxed);
        }
    });

    let input_id = macroquad::input::utils::register_input_subscriber();
    let mut input = Input {
        bytes: vec![],
        font_size: cfg.font_size,
        default_font_size: cfg.font_size,
        font_step: cfg.font_step,
        scroll_lines: cfg.scroll_lines,
        scroll: 0,
        paste: false,
        open_at: None,
        app_cursor: false,
        alt_screen: false,
        mouse_mode: Default::default(),
        mouse_encoding: Default::default(),
        metrics: m,
        rows,
        cols,
        held: None,
        keys_down: vec![],
        skip_char: false,
        held_button: None,
        last_motion: (f32::NAN, f32::NAN),
        motion_repeats: 1,
        pointer_copies: 1,
        wheel_events: 0,
        last_cell: (0, 0),
    };
    let mut trail = Trail::default();
    let mut glow = Glow::default();
    let mut smooth = scroll::SmoothScroll::default();
    let mut pointer = false; // showing the hand pointer (over a link)
    let mut pending_resize: Option<((u16, u16), Instant)> = None;
    // What we draw: a copy of the visible cells, taken each frame
    let mut cells: Vec<Option<vt100::Cell>> = vec![];
    let mut cursor: Option<(u16, u16)> = None;
    let mut cursor_style = vt100::CursorStyle::Default; // block, bar or underline (nvim/zsh change it per mode)
    // Watching the config file for changes, and showing what's wrong with it
    let mut config_modified = config::modified();
    let mut config_checked = Instant::now();
    let mut errors = (errors, Instant::now());
    let mut background = background::Background::default();

    loop {
        if shell_exited.load(Ordering::Relaxed) {
            return;
        }

        {
            let mut term = term.lock().unwrap();

            // Keyboard/mouse -> shell. Sending anything jumps back to the bottom of the history.
            let screen = term.screen();
            input.app_cursor = screen.application_cursor();
            input.alt_screen = screen.alternate_screen();
            input.mouse_mode = screen.mouse_protocol_mode();
            input.mouse_encoding = screen.mouse_protocol_encoding();
            (input.metrics, input.rows, input.cols) = (m, rows, cols);
            macroquad::input::utils::repeat_all_miniquad_input(&mut input, input_id);
            if std::mem::take(&mut input.paste) {
                if let Some(text) = macroquad::miniquad::window::clipboard_get() {
                    // Terminals send Enter as \r, so pasted newlines are too
                    let text = text.replace("\r\n", "\r").replace('\n', "\r");
                    if term.screen().bracketed_paste() {
                        // Wrapped in markers so the app knows it's a paste, not typing (zsh
                        // won't run pasted lines). Strip any end marker inside the text so it
                        // can't break out of the paste.
                        let text = text.replace("\x1b[201~", "");
                        input.bytes.extend(format!("\x1b[200~{text}\x1b[201~").as_bytes());
                    } else {
                        input.bytes.extend(text.as_bytes());
                    }
                }
            }
            if !input.bytes.is_empty() {
                let _ = writer.lock().unwrap().write_all(&input.bytes);
                input.bytes.clear();
                term.screen_mut().set_scrollback(0);
            }

            // Scroll our own history (mouse wheel in a plain shell, Shift+PageUp/PageDown).
            // Full-screen apps (alternate screen) have no history to scroll.
            if input.scroll != 0 && !term.screen().alternate_screen() {
                let offset = term.screen().scrollback() as i32 + input.scroll;
                term.screen_mut().set_scrollback(offset.max(0) as usize);
            }
            input.scroll = 0;

            // Config file saved -> apply it
            let mut reloaded = false;
            if config_checked.elapsed() >= CONFIG_CHECK {
                config_checked = Instant::now();
                let modified = config::modified();
                if modified != config_modified {
                    config_modified = modified;
                    let (new, mut new_errors) = config::load();
                    if new.fonts_differ(&cfg) {
                        glyphs = Glyphs::new(&config::find_fonts(&new, &mut new_errors), new.text_gamma);
                    }
                    // A new font_size replaces any Ctrl+= / Ctrl+- zoom
                    if new.font_size != cfg.font_size {
                        input.font_size = new.font_size;
                    }
                    (cfg, errors, reloaded) = (new, (new_errors, Instant::now()), true);
                }
            }
            (input.default_font_size, input.font_step, input.scroll_lines) = (cfg.font_size, cfg.font_step, cfg.scroll_lines);
            smooth.duration = cfg.scroll_duration;

            // Font size or config changed -> new cell sizes (the resize below then reflows the grid)
            if input.font_size != m.font_size || reloaded {
                m = Metrics::new(&mut glyphs, input.font_size, &cfg);
                trail = Trail::default();
            }

            term.callbacks_mut().cell_px = (m.cell_width.round() as u32, m.line_height as u32);
            term.callbacks_mut().colors = (cfg.foreground, cfg.background);

            // Window or font resized -> once the size settles, resize the grid and tell the shell
            let wanted = m.grid_size();
            if wanted == (rows, cols) {
                pending_resize = None;
            } else if pending_resize.is_none_or(|(size, _)| size != wanted) {
                pending_resize = Some((wanted, Instant::now()));
            } else if pending_resize.is_some_and(|(_, since)| since.elapsed() >= RESIZE_DELAY) {
                pending_resize = None;
                (rows, cols) = wanted;
                term.set_size(nz(rows), nz(cols));
                pty.master
                    .resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })
                    .unwrap();
            }

            // Copy the visible cells to draw, unless a program is in the middle of a
            // synchronized update (then keep showing the last complete one, up to SYNC_TIMEOUT)
            let syncing = term.callbacks().synced_since.is_some_and(|t| t.elapsed() < SYNC_TIMEOUT);
            if !syncing || cells.len() != rows as usize * cols as usize {
                let screen = term.screen();
                cells.clear();
                for row in 0..rows {
                    cells.extend((0..cols).map(|col| screen.cell(row, col).cloned()));
                }
                // No cursor while hidden, or while scrolled back into history
                let visible = !screen.hide_cursor() && screen.scrollback() == 0;
                cursor = visible.then(|| screen.cursor_position());
                cursor_style = screen.cursor_style();
                smooth.update(&cells, rows, cols);
            }
            // The grid may have just changed size: mouse positions are worked out from this
            (input.metrics, input.rows, input.cols) = (m, rows, cols);
        }

        // Ctrl+click: open the URL/path under the mouse
        if let Some((row, col)) = input.open_at.take() {
            if let Some(link) = links::find(&row_text(&cells, row, cols), col as usize) {
                links::open(&link.target, pty.master.process_group_leader());
            }
        }
        // While Ctrl is held, underline the link under the mouse and show a hand pointer
        let hovered = ctrl_down()
            .then(|| {
                let (mx, my) = mouse_position();
                let (row, col) = input.cell_at(mx, my);
                links::find(&row_text(&cells, row, cols), col as usize).map(|link| (row, link))
            })
            .flatten();
        if hovered.is_some() != pointer {
            pointer = hovered.is_some();
            use macroquad::miniquad::{CursorIcon, window::set_mouse_cursor};
            set_mouse_cursor(if pointer { CursorIcon::Pointer } else { CursorIcon::Default });
        }

        // Draw backgrounds first, then text on top (so glyphs aren't clipped by the next cell)
        if let Some(e) = background.update(&cfg.background_image, cfg.background_image_blur) {
            errors = (vec![e], Instant::now());
        }
        clear_background(cfg.background);
        background.draw(cfg.background_image_opacity);
        let Metrics { font_size, cell_width, text_height, line_height, line_spacing, .. } = m;
        let text_offset = (line_spacing / 2.0).round();
        let origin = m.origin(rows, cols);
        let layout = Layout { c: &cfg, m, origin, rows, cols };
        // The cursor hugs the text, not the whole (spaced out) row. Its shape is whatever the
        // app asked for; the trail chases it, so shape changes morph smoothly too.
        use vt100::CursorStyle as Style;
        let block_cursor = matches!(cursor_style, Style::Default | Style::BlinkBlock | Style::SteadyBlock);
        // Smooth scrolling: the region that just scrolled is drawn shifted, easing into place
        let scrolling = smooth
            .current()
            .filter(|(anim, _)| anim.bottom < rows) // made for a bigger grid (just resized)
            .map(|(anim, lines)| (anim, (lines * line_height).round()));
        let shift_of = |row: u16| match &scrolling {
            Some((anim, shift)) if (anim.top..=anim.bottom).contains(&row) => *shift,
            _ => 0.0,
        };
        let cursor_rect = cursor.map(|(row, col)| {
            let x = (origin.x + col as f32 * cell_width).round();
            let top = (origin.y + row as f32 * line_height).round() + text_offset + shift_of(row);
            let thin = (font_size / 10.0).round().max(2.0);
            match cursor_style {
                Style::BlinkVerticalBar | Style::SteadyVerticalBar => Rect::new(x, top, thin, text_height),
                Style::BlinkUnderline | Style::SteadyUnderline => Rect::new(x, top + text_height - thin, cell_width, thin),
                _ => Rect::new(x, top, cell_width, text_height),
            }
        });
        if let Some(rect) = cursor_rect {
            trail.update(rect, vec2(cell_width, line_height), get_frame_time(), &cfg);
        }
        for pass in 0..2u8 {
            if let (1, Some(rect)) = (pass, cursor_rect) {
                // On top of backgrounds, under the text
                if cfg.cursor_glow {
                    glow.draw(rect, &cfg);
                }
                trail.draw(cfg.cursor, cfg.cursor_radius);
                draw_rounded_quad(corners(rect), cfg.cursor_radius, cfg.cursor);
            }
            let row_cells = |row: u16| &cells[row as usize * cols as usize..(row as usize + 1) * cols as usize];
            let inverted = |row: u16| cursor.filter(|&(r, _)| block_cursor && r == row).map(|(_, c)| c);
            let in_region = |row: u16| scrolling.as_ref().is_some_and(|(anim, _)| (anim.top..=anim.bottom).contains(&row));
            for row in (0..rows).filter(|&row| !in_region(row)) {
                draw_row(&mut glyphs, &layout, row, row_cells(row), layout.y(row), pass, inverted(row));
            }
            // Rows in the scrolling region are clipped to it, so they slide under the
            // rows around it (nvim's statusline, tmux's bar) instead of over them.
            // The rows that just scrolled out slide away instead of vanishing.
            if let Some((anim, shift)) = &scrolling {
                let top = if anim.top == 0 { 0.0 } else { layout.y(anim.top) };
                let bottom = if anim.bottom == rows - 1 { screen_height() } else { layout.y(anim.bottom + 1) };
                set_clip(Some(Rect::new(0.0, top, screen_width(), bottom - top)));
                for row in anim.top..=anim.bottom {
                    draw_row(&mut glyphs, &layout, row, row_cells(row), layout.y(row) + shift, pass, inverted(row));
                }
                for (row, leaving) in &anim.leaving {
                    let y = (origin.y + *row as f32 * line_height).round() + shift;
                    let edge_row = (*row).clamp(0, rows as i32 - 1) as u16;
                    draw_row(&mut glyphs, &layout, edge_row, leaving, y, pass, None);
                }
                set_clip(None);
            }
        }
        if let Some((row, link)) = &hovered {
            let y = layout.y(*row) + text_offset + m.ascent + 2.0;
            draw_line(layout.x(link.start as u16), y, layout.x(link.end as u16), y, 1.0, cfg.foreground);
        }
        // Mistakes in the config file: shown in a bar along the bottom for a while
        let (problems, since) = &errors;
        if let Some(first) = problems.first().filter(|_| since.elapsed() < ERROR_TIME) {
            let more = match problems.len() {
                1 => String::new(),
                n => format!(" (and {} more)", n - 1),
            };
            let text = format!(" mt.conf {first}{more}");
            let y = screen_height() - line_height;
            draw_rectangle(0.0, y, screen_width(), line_height, cfg.palette[1]);
            for (i, ch) in text.chars().enumerate() {
                let x = (i as f32 * cell_width).round() + (m.letter_spacing / 2.0).floor();
                glyphs.draw(ch, true, false, x, cell_width, y + text_offset + m.ascent, cfg.background);
            }
        }

        next_frame().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> Input {
        let metrics = Metrics { font_size: 20.0, cell_width: 10.0, text_height: 20.0, ascent: 15.0, line_height: 20.0, line_spacing: 0.0, letter_spacing: 0.0, padding: 0.0 };
        Input {
            bytes: vec![], font_size: 20.0, default_font_size: 20.0, font_step: 2.0, scroll_lines: 3, scroll: 0, paste: false, open_at: None,
            app_cursor: false, alt_screen: false, mouse_mode: Default::default(), mouse_encoding: Default::default(), metrics, rows: 10, cols: 10,
            held: None, last_cell: (0, 0), keys_down: vec![], skip_char: false, held_button: None,
            last_motion: (f32::NAN, f32::NAN), motion_repeats: 1, pointer_copies: 1, wheel_events: 0,
        }
    }

    /// What a key press looks like from miniquad, `copies` times over (once per keyboard
    /// listener it has), then the release.
    fn press(input: &mut Input, key: KeyCode, c: Option<char>, copies: usize) {
        let mods = KeyMods::default();
        for _ in 0..copies {
            input.key_down_event(key, mods, false);
            if let Some(c) = c {
                input.char_event(c, mods, false);
            }
        }
        for _ in 0..copies {
            input.key_up_event(key, mods);
        }
    }

    #[test]
    fn copied_key_events_are_dropped() {
        let mut i = input();
        press(&mut i, KeyCode::A, Some('a'), 2);
        press(&mut i, KeyCode::A, Some('a'), 2); // pressing the same key again still works
        press(&mut i, KeyCode::Up, None, 3); // no character: mustn't swallow the next one
        press(&mut i, KeyCode::B, Some('b'), 1);
        assert_eq!(String::from_utf8(i.bytes).unwrap(), "aa\x1b[Ab");
    }

    /// Mouse moves and then wheel notches, each event arriving `copies` times.
    fn scroll(copies: u32) -> i32 {
        let mut i = input();
        for pos in [(1.0, 1.0), (2.0, 1.0), (3.0, 2.0)] {
            for _ in 0..copies {
                i.count_pointer_copies(pos.0, pos.1);
            }
        }
        for _ in 0..4 {
            for _ in 0..copies {
                i.mouse_wheel_event(0.0, 1.0);
            }
        }
        i.scroll
    }

    #[test]
    fn copied_wheel_events_are_dropped() {
        // 4 notches, 3 lines each, however many copies there are
        assert_eq!(scroll(1), 12);
        assert_eq!(scroll(2), 12);
        assert_eq!(scroll(3), 12);
    }

    #[test]
    fn emoji_spread_over_cells_join() {
        assert!(joins("👨\u{200d}", "💻"));
        assert!(joins("👍", "🏽"));
        assert!(joins("🇯", "🇵"));
        assert!(!joins("🇯🇵", "🇫")); // the next flag starts a new one
        assert!(!joins("🚀", "🚀"));
        assert!(!joins("a", "b"));
        assert!(!joins("👨\u{200d}", ""));
    }

    #[test]
    fn held_keys_still_repeat() {
        let mut i = input();
        let mods = KeyMods::default();
        i.key_down_event(KeyCode::X, mods, false);
        i.char_event('x', mods, false);
        for _ in 0..2 {
            i.key_down_event(KeyCode::X, mods, true);
            i.char_event('x', mods, true);
        }
        assert_eq!(String::from_utf8(i.bytes).unwrap(), "xxx");
    }
}
