use macroquad::miniquad::{EventHandler, KeyMods};
use macroquad::prelude::*;
use portable_pty::{CommandBuilder, PtySize, native_pty_system};
use std::io::{Read, Write};
use std::num::NonZeroU16;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const FONT_SIZE: f32 = 20.0;
const LINE_SPACING: f32 = 6.0; // extra space between rows (the cursor doesn't grow with it)
const PAD: f32 = 20.0;
// Cursor trail: time constants (seconds) for leading/trailing corners, and the
// jump size (in cells) below which the cursor just snaps
const TRAIL_FAST: f32 = 0.03;
const TRAIL_SLOW: f32 = 0.12;
const TRAIL_THRESHOLD: f32 = 2.0;
const TRAIL_RADIUS: f32 = 4.0; // corner rounding of the trail, in pixels
const SYNC_TIMEOUT: Duration = Duration::from_millis(100);
const FONT_PATH: &str = "/usr/share/fonts/TTF/JetBrainsMonoNerdFontMono-Medium.ttf";
const BOLD_FONT_PATH: &str = "/usr/share/fonts/TTF/JetBrainsMonoNerdFontMono-Bold.ttf";

const FG: Color = Color::new(0.894, 0.894, 0.894, 1.0); // #e4e4e4
const BG: Color = Color::new(0.094, 0.094, 0.094, 1.0); // #181818

/// The 16 basic ANSI colors (normal 0-7, bright 8-15).
const ANSI: [(u8, u8, u8); 16] = [
    (0, 0, 0), (205, 49, 49), (13, 188, 121), (229, 229, 16),
    (36, 114, 200), (188, 63, 188), (17, 168, 205), (229, 229, 229),
    (102, 102, 102), (241, 76, 76), (35, 209, 139), (245, 245, 67),
    (59, 142, 234), (214, 112, 214), (41, 184, 219), (255, 255, 255),
];

/// Turn a terminal color into a macroquad color (`default` for "no color set").
fn to_color(color: vt100::Color, default: Color) -> Color {
    let (r, g, b) = match color {
        vt100::Color::Default => return default,
        vt100::Color::Rgb(r, g, b) => (r, g, b),
        vt100::Color::Idx(i @ 0..16) => ANSI[i as usize],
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

/// Collects raw keyboard events (including OS key repeat) as bytes for the shell.
struct Keyboard {
    bytes: Vec<u8>,
    app_cursor: bool, // apps like zsh/vim ask for "ESC O A" instead of "ESC [ A" arrows
}

impl EventHandler for Keyboard {
    fn update(&mut self) {}
    fn draw(&mut self) {}

    fn char_event(&mut self, c: char, mods: KeyMods, _repeat: bool) {
        // Ctrl combos are handled in key_down_event
        if mods.ctrl || c.is_control() {
            return;
        }
        // Alt+x is sent as ESC x
        let seq = if mods.alt { format!("\x1b{c}") } else { c.to_string() };
        self.bytes.extend(seq.as_bytes());
    }

    fn key_down_event(&mut self, key: KeyCode, mods: KeyMods, _repeat: bool) {
        // xterm modifier code for special keys: 1 + shift + 2*alt + 4*ctrl
        let m = 1 + mods.shift as u8 + 2 * mods.alt as u8 + 4 * mods.ctrl as u8;
        let special = |c: char| match (m, self.app_cursor) {
            (1, true) => format!("\x1bO{c}"),
            (1, false) => format!("\x1b[{c}"),
            _ => format!("\x1b[1;{m}{c}"), // e.g. Ctrl+Up = ESC [1;5A
        };
        let alt = if mods.alt { "\x1b" } else { "" };
        let seq = match key {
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
#[derive(Default)]
struct Replies {
    bytes: Vec<u8>,
    synced_since: Option<Instant>,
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
        // "what is your background color?" (nvim uses this to pick light/dark)
        if matches!(params, [b"11", b"?"]) {
            self.bytes.extend(b"\x1b]11;rgb:0000/0000/0000\x1b\\");
        }
    }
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
    fn update(&mut self, target: Rect, cell: Vec2, dt: f32) {
        let goal = [
            vec2(target.x, target.y),
            vec2(target.right(), target.y),
            vec2(target.right(), target.bottom()),
            vec2(target.x, target.bottom()),
        ];
        // Small jumps (typing) snap instantly, like kitty's start threshold.
        // So does the very first frame (no previous target yet).
        if target != self.target {
            let first_frame = self.target.w == 0.0;
            let jump = (target.point() - self.target.point()) / cell;
            if first_frame || jump.x.abs() + jump.y.abs() <= TRAIL_THRESHOLD {
                self.corners = goal;
            }
            self.target = target;
        }

        let center = target.center();
        let dir = (center - self.corners.iter().sum::<Vec2>() / 4.0).normalize_or_zero();
        for (corner, goal) in self.corners.iter_mut().zip(goal) {
            let leading = dir.dot((goal - center).normalize_or_zero()) > 0.0;
            let time = if leading { TRAIL_FAST } else { TRAIL_SLOW };
            *corner += (goal - *corner) * (1.0 - (-dt / time).exp());
        }
    }

    /// Draws the quad with each corner replaced by a curve, as a triangle fan from the center.
    fn draw(&self, color: Color) {
        const STEPS: usize = 6; // points per rounded corner
        let c = self.corners;
        let mut outline = Vec::with_capacity(4 * (STEPS + 1));
        for i in 0..4 {
            let (prev, corner, next) = (c[(i + 3) % 4], c[i], c[(i + 1) % 4]);
            // Where the curve starts/ends on the two edges (at most half of each edge)
            let start = corner + (prev - corner).normalize_or_zero() * TRAIL_RADIUS.min(corner.distance(prev) / 2.0);
            let end = corner + (next - corner).normalize_or_zero() * TRAIL_RADIUS.min(corner.distance(next) / 2.0);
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
}

/// How many rows/cols of text fit in the window.
fn grid_size(cell_width: f32, line_height: f32) -> (u16, u16) {
    let rows = ((screen_height() - 2.0 * PAD) / line_height) as u16;
    let cols = ((screen_width() - 2.0 * PAD) / cell_width) as u16;
    (rows.max(1), cols.max(1))
}

fn window_conf() -> Conf {
    Conf {
        window_title: "myterminal".to_owned(),
        sample_count: 8, // MSAA: smooth (anti-aliased) edges on the cursor trail
        ..Default::default()
    }
}

#[macroquad::main(window_conf)]
async fn main() {
    let font = load_ttf_font(FONT_PATH).await.unwrap();
    let bold_font = load_ttf_font(BOLD_FONT_PATH).await.unwrap();
    let cell_width = measure_text("M", Some(&font), FONT_SIZE as u16, 1.0).width;
    // A full block glyph spans the font's whole ascent + descent: that's our text box
    let block = measure_text("█", Some(&font), FONT_SIZE as u16, 1.0);
    let (text_height, ascent) = (block.height.round(), block.offset_y.round());
    let line_height = text_height + LINE_SPACING;
    let (mut rows, mut cols) = grid_size(cell_width, line_height);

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
    let _child = pty.slave.spawn_command(cmd).unwrap();
    drop(pty.slave); // so reads hit EOF when the shell exits
    let mut reader = pty.master.try_clone_reader().unwrap();
    let writer = Arc::new(Mutex::new(pty.master.take_writer().unwrap()));

    // vt100 parses escape sequences into a grid of cells
    let nz = |n: u16| NonZeroU16::new(n).unwrap();
    let term = Arc::new(Mutex::new(vt100::Parser::new_with_callbacks(
        nz(rows),
        nz(cols),
        0,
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
    let mut keyboard = Keyboard { bytes: vec![], app_cursor: false };
    let mut trail = Trail::default();
    let mut screen = term.lock().unwrap().screen().clone();

    loop {
        if shell_exited.load(Ordering::Relaxed) {
            return;
        }

        {
            let mut term = term.lock().unwrap();

            // Keyboard -> shell
            keyboard.app_cursor = term.screen().application_cursor();
            macroquad::input::utils::repeat_all_miniquad_input(&mut keyboard, input_id);
            if !keyboard.bytes.is_empty() {
                let _ = writer.lock().unwrap().write_all(&keyboard.bytes);
                keyboard.bytes.clear();
            }

            // Window resized -> resize grid and tell the shell
            if grid_size(cell_width, line_height) != (rows, cols) {
                (rows, cols) = grid_size(cell_width, line_height);
                term.set_size(nz(rows), nz(cols));
                pty.master
                    .resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 })
                    .unwrap();
            }

            // Take a copy of the screen to draw, unless a program is in the middle of a
            // synchronized update (then keep showing the last complete one, up to SYNC_TIMEOUT)
            let syncing = term.callbacks().synced_since.is_some_and(|t| t.elapsed() < SYNC_TIMEOUT);
            if !syncing {
                screen = term.screen().clone();
            }
        }

        // Draw backgrounds first, then text on top (so glyphs aren't clipped by the next cell)
        clear_background(BG);
        let (cur_row, cur_col) = screen.cursor_position();
        let show_cursor = !screen.hide_cursor();
        let cursor_rect = Rect::new(
            (PAD + cur_col as f32 * cell_width).round(),
            (PAD + cur_row as f32 * line_height).round() + (LINE_SPACING / 2.0).round(),
            cell_width,
            text_height,
        );
        trail.update(cursor_rect, vec2(cell_width, line_height), get_frame_time());
        for pass in 0..2 {
            if pass == 1 && show_cursor {
                trail.draw(FG); // on top of backgrounds, under the text
            }
            for row in 0..rows {
                for col in 0..cols {
                    let Some(cell) = screen.cell(row, col) else { continue };
                    let mut fg = to_color(cell.fgcolor(), FG);
                    let mut bg = to_color(cell.bgcolor(), BG);
                    if cell.inverse() {
                        std::mem::swap(&mut fg, &mut bg);
                    }
                    if show_cursor && (row, col) == (cur_row, cur_col) {
                        (fg, bg) = (BG, FG);
                    }
                    if cell.dim() {
                        fg.a = 0.5;
                    }

                    // Snap to whole pixels so glyphs stay crisp
                    let x = (PAD + col as f32 * cell_width).round();
                    let y = (PAD + row as f32 * line_height).round();
                    let text_top = y + (LINE_SPACING / 2.0).round();
                    if pass == 0 {
                        if show_cursor && (row, col) == (cur_row, cur_col) {
                            // Cursor hugs the text, not the whole (spaced out) row
                            draw_rectangle(x, text_top, cell_width, text_height, bg);
                        } else if bg != BG {
                            draw_rectangle(x, y, cell_width, line_height, bg);
                        }
                        continue;
                    }
                    if !cell.has_contents() {
                        continue;
                    }
                    let params = TextParams {
                        font: Some(if cell.bold() { &bold_font } else { &font }),
                        font_size: FONT_SIZE as u16,
                        color: fg,
                        ..Default::default()
                    };
                    let baseline = text_top + ascent;
                    draw_text_ex(cell.contents(), x, baseline, params);
                    if cell.underline() {
                        draw_line(x, baseline + 2.0, x + cell_width, baseline + 2.0, 1.0, fg);
                    }
                }
            }
        }

        next_frame().await
    }
}
