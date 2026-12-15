//! Settings from ~/.config/mt/mt.conf: plain `key = value` lines. The file is created
//! with every setting (and its default) on first run, and re-read whenever it's saved.
//! Fonts are given by name and found with fontconfig (`fc-match`), like other apps do.

use macroquad::prelude::Color;
use std::path::PathBuf;
use std::process::Command;

/// The default config file: every setting, its default value and what it does.
pub const DEFAULT_FILE: &str = include_str!("../mt.conf");

#[derive(Clone, PartialEq, Debug)]
pub struct Config {
    // Fonts
    pub font: String,
    pub font_weight: String,
    pub bold_weight: String,
    pub fallback_fonts: Vec<String>,
    pub font_size: f32,
    pub font_step: f32,
    pub text_gamma: f32,
    // Spacing
    pub line_spacing: f32,
    pub letter_spacing: f32,
    pub padding: f32,
    // Colors
    pub foreground: Color,
    pub background: Color,
    pub cursor: Color,
    pub palette: [Color; 16],
    // Background image
    pub background_image: String, // a path, or empty for none
    pub background_image_opacity: f32,
    pub background_image_blur: f32,
    // Scrolling
    pub scrollback: usize,
    pub scroll_lines: i32,
    pub scroll_duration: f32,
    // Cursor
    pub cursor_radius: f32,
    pub cursor_trail: bool,
    pub trail_fast: f32,
    pub trail_slow: f32,
    pub trail_threshold: f32,
    pub cursor_glow: bool,
    pub glow_spread: f32,
    pub glow_strength: f32,
    pub glow_pulse: f32,
    pub glow_delay: f32,
    pub glow_pulse_time: f32,
    // Window
    pub msaa: i32,
}

impl Default for Config {
    fn default() -> Self {
        let palette = [
            0x000000, 0xcd3131, 0x0dbc79, 0xe5e510, 0x2472c8, 0xbc3fbc, 0x11a8cd, 0xe5e5e5, // normal
            0x666666, 0xf14c4c, 0x23d18b, 0xf5f543, 0x3b8eea, 0xd670d6, 0x29b8db, 0xffffff, // bright
        ];
        Config {
            font: "Iosevka Term".into(),
            font_weight: "medium".into(),
            bold_weight: "extrabold".into(),
            fallback_fonts: ["Iosevka Nerd Font Mono", "Noto Sans Symbols 2", "Noto Sans Symbols", "Noto Sans Mono", "DejaVu Sans", "Noto Sans CJK JP", "Noto Color Emoji"]
                .map(String::from)
                .to_vec(),
            font_size: 20.0,
            font_step: 2.0,
            text_gamma: 1.25,
            line_spacing: 6.0,
            letter_spacing: 1.0,
            padding: 0.0,
            foreground: Color::from_hex(0xe4e4e4),
            background: Color::from_hex(0x181818),
            cursor: Color::from_hex(0xe4e4e4),
            palette: palette.map(Color::from_hex),
            background_image: String::new(),
            background_image_opacity: 0.3,
            background_image_blur: 0.0,
            scrollback: 10_000,
            scroll_lines: 3,
            scroll_duration: 0.15,
            cursor_radius: 4.0,
            cursor_trail: true,
            trail_fast: 0.03,
            trail_slow: 0.12,
            trail_threshold: 2.0,
            cursor_glow: true,
            glow_spread: 10.0,
            glow_strength: 0.12,
            glow_pulse: 0.25,
            glow_delay: 0.3,
            glow_pulse_time: 0.8,
            msaa: 8,
        }
    }
}

/// fontconfig's weight names, lightest to heaviest.
const WEIGHTS: &[&str] = &[
    "thin", "extralight", "ultralight", "light", "demilight", "semilight", "book", "regular", "normal", "medium",
    "demibold", "semibold", "bold", "extrabold", "ultrabold", "black", "heavy", "extrablack", "ultrablack",
];

impl Config {
    /// Parse a config file. Bad lines are reported and skipped (their settings keep
    /// the default), so one typo never stops the terminal from starting.
    pub fn parse(text: &str) -> (Config, Vec<String>) {
        let mut c = Config::default();
        let mut errors = vec![];
        for (n, line) in text.lines().enumerate() {
            let line = line.trim();
            // Comments are whole lines (a # inside a value is a color)
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((key, value)) = line.split_once('=') else {
                errors.push(format!("line {}: expected `setting = value`", n + 1));
                continue;
            };
            if let Err(e) = c.set(key.trim(), value.trim()) {
                errors.push(format!("line {}: {e}", n + 1));
            }
        }
        (c, errors)
    }

    fn set(&mut self, key: &str, value: &str) -> Result<(), String> {
        let num = |min: f32, max: f32| -> Result<f32, String> {
            let n: f32 = value.parse().map_err(|_| format!("{key}: `{value}` isn't a number"))?;
            if !(min..=max).contains(&n) {
                return Err(format!("{key}: must be between {min} and {max}"));
            }
            Ok(n)
        };
        let flag = || match value {
            "true" | "yes" | "on" => Ok(true),
            "false" | "no" | "off" => Ok(false),
            _ => Err(format!("{key}: `{value}` should be true or false")),
        };
        let weight = || {
            let w = value.to_lowercase().replace(['-', ' ', '_'], "");
            match WEIGHTS.contains(&w.as_str()) {
                true => Ok(w),
                false => Err(format!("{key}: unknown weight `{value}` (try regular, medium, bold, extrabold...)")),
            }
        };
        let color = || parse_color(value).ok_or(format!("{key}: `{value}` isn't a color like #e4e4e4"));
        match key {
            "font" if value.is_empty() => return Err("font: needs a font name".into()),
            "font" => self.font = value.into(),
            "font_weight" => self.font_weight = weight()?,
            "bold_weight" => self.bold_weight = weight()?,
            "fallback_fonts" => {
                self.fallback_fonts = value.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect()
            }
            "font_size" => self.font_size = num(crate::MIN_FONT_SIZE, crate::MAX_FONT_SIZE)?,
            "font_step" => self.font_step = num(1.0, 20.0)?,
            "text_gamma" => self.text_gamma = num(0.5, 3.0)?,
            "line_spacing" => self.line_spacing = num(0.0, 50.0)?.round(),
            "letter_spacing" => self.letter_spacing = num(0.0, 20.0)?.round(),
            "padding" => self.padding = num(0.0, 200.0)?.round(),
            "foreground" => self.foreground = color()?,
            "background" => self.background = color()?,
            "cursor" => self.cursor = color()?,
            "background_image" => self.background_image = expand_home(value),
            "background_image_opacity" => self.background_image_opacity = num(0.0, 1.0)?,
            "background_image_blur" => self.background_image_blur = num(0.0, 100.0)?,
            "scrollback" => self.scrollback = num(0.0, 1_000_000.0)? as usize,
            "scroll_lines" => self.scroll_lines = num(1.0, 50.0)? as i32,
            "scroll_duration" => self.scroll_duration = num(0.0, 2.0)?,
            "cursor_radius" => self.cursor_radius = num(0.0, 20.0)?,
            "cursor_trail" => self.cursor_trail = flag()?,
            "trail_fast" => self.trail_fast = num(0.001, 2.0)?,
            "trail_slow" => self.trail_slow = num(0.001, 2.0)?,
            "trail_threshold" => self.trail_threshold = num(0.0, 100.0)?,
            "cursor_glow" => self.cursor_glow = flag()?,
            "glow_spread" => self.glow_spread = num(0.0, 100.0)?,
            "glow_strength" => self.glow_strength = num(0.0, 1.0)?,
            "glow_pulse" => self.glow_pulse = num(0.0, 1.0)?,
            "glow_delay" => self.glow_delay = num(0.0, 10.0)?,
            "glow_pulse_time" => self.glow_pulse_time = num(0.01, 10.0)?,
            "msaa" => self.msaa = num(1.0, 16.0)? as i32,
            _ => match key.strip_prefix("color").and_then(|n| n.parse::<usize>().ok()).filter(|&n| n < 16) {
                Some(n) => self.palette[n] = color()?,
                None => return Err(format!("unknown setting `{key}`")),
            },
        }
        Ok(())
    }

    /// Whether going from `self` to `other` needs the fonts loaded again.
    pub fn fonts_differ(&self, other: &Config) -> bool {
        (&self.font, &self.font_weight, &self.bold_weight, &self.fallback_fonts, self.text_gamma)
            != (&other.font, &other.font_weight, &other.bold_weight, &other.fallback_fonts, other.text_gamma)
    }
}

/// `~/x` -> `$HOME/x`.
fn expand_home(path: &str) -> String {
    match (path.strip_prefix("~/"), std::env::var("HOME")) {
        (Some(rest), Ok(home)) => format!("{home}/{rest}"),
        _ => path.to_string(),
    }
}

/// `#rrggbb` (or `rrggbb`).
fn parse_color(s: &str) -> Option<Color> {
    let hex = s.strip_prefix('#').unwrap_or(s);
    (hex.len() == 6).then(|| u32::from_str_radix(hex, 16).ok().map(Color::from_hex))?
}

/// Where the config file lives: $XDG_CONFIG_HOME/mt/mt.conf (~/.config/mt/mt.conf).
pub fn path() -> Option<PathBuf> {
    let dir = match std::env::var_os("XDG_CONFIG_HOME").filter(|d| !d.is_empty()) {
        Some(dir) => PathBuf::from(dir),
        None => PathBuf::from(std::env::var_os("HOME")?).join(".config"),
    };
    Some(dir.join("mt").join("mt.conf"))
}

/// Read the config file, creating it (with every setting at its default) if there's none.
pub fn load() -> (Config, Vec<String>) {
    let Some(path) = path() else { return (Config::default(), vec![]) };
    match std::fs::read_to_string(&path) {
        Ok(text) => Config::parse(&text),
        Err(_) => {
            // First run: write out the defaults so there's something to edit
            if let Some(dir) = path.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            let _ = std::fs::write(&path, DEFAULT_FILE);
            (Config::default(), vec![])
        }
    }
}

/// When the config file was last saved (to notice edits).
pub fn modified() -> Option<std::time::SystemTime> {
    std::fs::metadata(path()?).ok()?.modified().ok()
}

/// A font file, and which font inside it (for collections that hold several).
#[derive(Clone, Debug)]
pub struct FontFile {
    pub path: String,
    pub index: isize,
}

/// The font files to use: regular, bold, italic, bold italic, then the fallbacks.
pub struct Fonts {
    pub styles: [FontFile; 4],
    pub fallbacks: Vec<FontFile>,
}

/// Find the font files for the config's font names. A font that isn't installed falls
/// back to the default font (reported in `errors`); missing fallback fonts are skipped.
pub fn find_fonts(c: &Config, errors: &mut Vec<String>) -> Fonts {
    let styles = |family: &str| {
        let (regular, bold) = (&c.font_weight, &c.bold_weight);
        [format!("{family}:{regular}"), format!("{family}:{bold}"), format!("{family}:{regular}:italic"), format!("{family}:{bold}:italic")]
    };
    let mut patterns: Vec<(String, String)> = styles(&c.font).into_iter().map(|p| (c.font.clone(), p)).collect();
    patterns.extend(c.fallback_fonts.iter().map(|f| (f.clone(), format!("{f}:{}", c.font_weight))));
    let mut found = fc_match_all(&patterns);
    let fallbacks = found.split_off(4).into_iter().flatten().collect();

    let styles = match <[Option<FontFile>; 4]>::try_from(found).unwrap() {
        [Some(a), Some(b), Some(c), Some(d)] => [a, b, c, d],
        _ => {
            let default = Config::default().font;
            errors.push(format!("font `{}` isn't installed (fc-list shows the names), using {default}", c.font));
            let patterns: Vec<_> = styles(&default).into_iter().map(|p| (default.clone(), p)).collect();
            let found: Vec<FontFile> = fc_match_all(&patterns).into_iter().flatten().collect();
            found.try_into().unwrap_or_else(|_| panic!("can't find the font {default}; is fontconfig (fc-match) installed?"))
        }
    };
    Fonts { styles, fallbacks }
}

/// Run `fc-match` for each (family, pattern), all at once (each takes ~15ms). A result
/// is None when fontconfig had to substitute another family (the font isn't installed).
fn fc_match_all(patterns: &[(String, String)]) -> Vec<Option<FontFile>> {
    std::thread::scope(|s| {
        let jobs: Vec<_> = patterns.iter().map(|(family, pattern)| s.spawn(move || fc_match(family, pattern))).collect();
        jobs.into_iter().map(|job| job.join().ok().flatten()).collect()
    })
}

fn fc_match(family: &str, pattern: &str) -> Option<FontFile> {
    let out = Command::new("fc-match").args(["-f", "%{family}\n%{file}\n%{index}", pattern]).output().ok()?;
    let out = String::from_utf8(out.stdout).ok()?;
    let mut lines = out.lines();
    // fontconfig always finds *something*; make sure it's the font that was asked for
    let names = lines.next()?;
    if !names.split(',').any(|name| name.trim().eq_ignore_ascii_case(family)) {
        return None;
    }
    let path = lines.next()?.to_string();
    let index = lines.next().and_then(|i| i.parse().ok()).unwrap_or(0);
    Some(FontFile { path, index })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_file_matches_defaults() {
        let (config, errors) = Config::parse(DEFAULT_FILE);
        assert_eq!(errors, Vec::<String>::new());
        assert_eq!(config, Config::default());
    }

    #[test]
    fn parses_settings_and_reports_mistakes() {
        let (c, errors) = Config::parse(
            "# comment\nfont = Terminess Nerd Font Mono\nfont_size = 24\nbackground = #000000\ncolor4 = 112233\n\
             bold_weight = Extra Bold\ncursor_glow = off\nfnot = x\nfont_size = huge\nletter_spacing\n",
        );
        assert_eq!(c.font, "Terminess Nerd Font Mono");
        assert_eq!(c.font_size, 24.0); // the bad font_size line later doesn't undo this one
        assert_eq!(c.background, Color::from_hex(0x000000));
        assert_eq!(c.palette[4], Color::from_hex(0x112233));
        assert_eq!(c.bold_weight, "extrabold");
        assert!(!c.cursor_glow);
        assert_eq!(errors.len(), 3);
        assert!(errors[0].starts_with("line 8: unknown setting `fnot`"));
    }
}
