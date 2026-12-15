//! Text rendering the way Emacs (and GTK apps) do it: FreeType with slight hinting, so
//! letter stems and the x-height land on whole pixels and stay crisp, and HarfBuzz-style
//! shaping (rustybuzz) for ligatures. Glyphs are drawn from our own texture atlas at
//! exact pixel positions, with no filtering.

use crate::config::{FontFile, Fonts};
use freetype::face::LoadFlag;
use freetype::bitmap::PixelMode;
use freetype::{Face, Library, RenderMode};
use image::imageops::{self, FilterType};
use macroquad::prelude::*;
use memmap2::Mmap;
use std::collections::HashMap;
use std::rc::Rc;

const ATLAS_SIZE: u16 = 2048;

/// Shaped runs are cached by their text; start over past this many (rows rarely change,
/// so this is plenty).
const MAX_SHAPED_RUNS: usize = 20_000;

/// Where a rendered glyph lives in the atlas, and how to place it relative to the pen.
#[derive(Clone, Copy)]
struct Glyph {
    uv: Rect,  // pixel rect in the atlas (empty for glyphs with no pixels, like space)
    left: f32, // from the pen position to the bitmap's left edge
    top: f32,  // from the baseline up to the bitmap's top edge
    color: bool, // has its own colors (emoji), instead of being tinted with the text color
}

/// One glyph out of the shaper: which glyph, which character (cell) it belongs to,
/// and how far to nudge it (in ems).
#[derive(Clone, Copy)]
struct Shaped {
    glyph: u32,
    char_index: usize,
    x_offset: f32,
    x_advance: f32,
}

pub struct Glyphs {
    _library: Library,
    styles: Vec<Face>, // regular, bold, italic, bold italic
    fallbacks: Vec<Face>, // for characters the main font doesn't have (icons, symbols...)
    bytes: Vec<(Mmap, u32)>, // every face's font file (and font index), for the shaper
    fallback_for: HashMap<char, Option<usize>>,
    cache: HashMap<(usize, u32, u32), Glyph>, // (face, glyph id, pixel size)
    shaped: HashMap<(usize, String), Rc<[Shaped]>>,
    size: u32,
    advance: f32, // the font's own (hinted) character width at this size
    /// Light text on a dark background looks thinner than it should with plain alpha
    /// blending. Raising glyph coverage to 1/gamma thickens it a little (1.0 = off).
    gamma: f32,

    atlas: Texture2D,
    // Shelf packing: glyphs are placed left to right in rows ("shelves")
    pen: (u16, u16),
    shelf_height: u16,
}

impl Glyphs {
    /// Fallback fonts that can't be opened are skipped.
    pub fn new(fonts: &Fonts, gamma: f32) -> Self {
        let library = Library::init().expect("FreeType init failed");
        // Font files are mapped, not read: they're ~10MB each, and only the parts in use
        // (a few glyphs and tables) ever get loaded into memory. FreeType maps them too.
        let open = |font: &FontFile| -> Result<(Face, (Mmap, u32)), String> {
            let file = std::fs::File::open(&font.path).map_err(|e| e.to_string())?;
            // Safety: font files aren't modified while we run (if one were, we'd just draw garbage)
            let bytes = unsafe { Mmap::map(&file) }.map_err(|e| e.to_string())?;
            let face = library.new_face(&font.path, font.index).map_err(|e| e.to_string())?;
            Ok((face, (bytes, font.index as u32)))
        };
        let (styles, mut bytes): (Vec<_>, Vec<_>) = fonts
            .styles
            .iter()
            .map(|font| open(font).unwrap_or_else(|e| panic!("can't read font {}: {e}", font.path)))
            .unzip();
        let (fallbacks, fallback_bytes): (Vec<_>, Vec<_>) = fonts.fallbacks.iter().filter_map(|font| open(font).ok()).unzip();
        bytes.extend(fallback_bytes);
        let atlas = Texture2D::from_rgba8(ATLAS_SIZE, ATLAS_SIZE, &vec![0; ATLAS_SIZE as usize * ATLAS_SIZE as usize * 4]);
        atlas.set_filter(FilterMode::Nearest);
        Glyphs {
            _library: library,
            styles,
            fallbacks,
            bytes,
            fallback_for: HashMap::new(),
            cache: HashMap::new(),
            shaped: HashMap::new(),
            size: 0,
            advance: 0.0,
            gamma,
            atlas,
            pen: (0, 0),
            shelf_height: 0,
        }
    }

    /// Set the font size, and return the cell metrics at that size:
    /// (cell width, ascent, descent), all whole pixels from the hinted font.
    pub fn set_size(&mut self, size: f32) -> (f32, f32, f32) {
        self.size = size.round() as u32;
        for face in self.styles.iter().chain(&self.fallbacks) {
            if face.is_scalable() {
                let _ = face.set_pixel_sizes(0, self.size);
            } else {
                // Only comes in fixed sizes (Noto Color Emoji: one, 109px); glyphs get scaled
                let _ = face.select_size(0);
            }
        }
        let face = &self.styles[0];
        let metrics = face.size_metrics().expect("font has no size metrics");
        let ascent = (metrics.ascender as f32 / 64.0).ceil();
        let descent = (-metrics.descender as f32 / 64.0).ceil();
        let _ = face.load_char('M' as usize, LoadFlag::TARGET_LIGHT);
        self.advance = (face.glyph().advance().x as f32 / 64.0).round();
        (self.advance, ascent, descent)
    }

    /// Whether `c` has to come from a fallback font (so it can't be shaped with its
    /// neighbours).
    pub fn needs_fallback(&mut self, c: char) -> bool {
        self.face_for(c, false, false, false) >= self.styles.len()
    }

    /// Draw one character on its own, with its pen at (x, baseline). Its cells are `width`
    /// wide: emoji are centered in them.
    pub fn draw(&mut self, c: char, bold: bool, italic: bool, x: f32, width: f32, baseline: f32, color: Color) {
        let face = self.face_for(c, false, bold, italic);
        let glyph = self.face(face).get_char_index(c as usize).unwrap_or(0);
        let Some(g) = self.rasterize(face, glyph) else { return };
        let x = if g.color { x + ((width - g.uv.w) / 2.0).round() - g.left } else { x };
        self.draw_glyph(face, glyph, x, baseline, color);
    }

    /// Draw a character made of several code points (an accent typed separately, an
    /// emoji variant, 👨‍💻 = 👨 + joiner + 💻...), centered in its cells, `width` wide.
    pub fn draw_cluster(&mut self, text: &str, bold: bool, italic: bool, x: f32, width: f32, baseline: f32, color: Color) {
        let Some(first) = text.chars().next() else { return };
        // A joiner or U+FE0F asks for the emoji (color) version
        let emoji = text.contains(['\u{200d}', '\u{fe0f}']);
        let face = self.face_for(first, emoji, bold, italic);
        let shaped = self.shape(face, text.to_string());
        if let [single] = &shaped[..] {
            // One glyph (a joined emoji): center what's drawn
            if let Some(g) = self.rasterize(face, single.glyph) {
                let x = x + ((width - g.uv.w) / 2.0).round() - g.left;
                self.draw_glyph(face, single.glyph, x, baseline, color);
            }
            return;
        }
        // Several (a letter and its accents): lay them out with the font's spacing, centered
        let size = self.size as f32;
        let total: f32 = shaped.iter().map(|s| s.x_advance * size).sum();
        let mut pen = x + ((width - total) / 2.0).round();
        for s in shaped.iter() {
            self.draw_glyph(face, s.glyph, pen + (s.x_offset * size).round(), baseline, color);
            pen += (s.x_advance * size).round();
        }
    }

    /// Which face draws `c`: the style's own, or a fallback. Emoji come from a color font
    /// when there is one, but only those shown as pictures by default (🚀, not ▶) or
    /// when asked for (`emoji`).
    fn face_for(&mut self, c: char, emoji: bool, bold: bool, italic: bool) -> usize {
        if emoji || emoji_presentation(c) {
            let color = self.fallbacks.iter().position(|f| f.has_color() && f.get_char_index(c as usize).is_some());
            if let Some(i) = color {
                return self.styles.len() + i;
            }
        }
        match self.fallback_index(c) {
            Some(i) => self.styles.len() + i,
            None => style(bold, italic),
        }
    }

    /// Draw a run of same-style characters, shaped together so ligatures (-> => !=)
    /// form. Character i is drawn at xs[i] in colors[i].
    pub fn draw_run(&mut self, chars: &[char], bold: bool, italic: bool, xs: &[f32], baseline: f32, colors: &[Color]) {
        let face = style(bold, italic);
        let shaped = self.shape(face, chars.iter().collect());
        // Ligature pieces are glyphs the shaper swapped in. They're designed to touch at
        // the font's own width, so letter spacing would open seams between them: draw
        // each connected ligature at that width instead, centered over its cells.
        let swapped: Vec<bool> = shaped
            .iter()
            .map(|s| self.styles[face].get_char_index(chars[s.char_index] as usize) != Some(s.glyph))
            .collect();
        let mut i = 0;
        while i < shaped.len() {
            let mut end = i + 1;
            while swapped[i] && end < shaped.len() && swapped[end] && shaped[end].char_index == shaped[end - 1].char_index + 1 {
                end += 1;
            }
            let (first, last) = (shaped[i].char_index, shaped[end - 1].char_index);
            let natural = (last - first) as f32 * self.advance;
            let start = xs[first] + ((xs[last] - xs[first] - natural) / 2.0).round();
            for s in &shaped[i..end] {
                let x = start + (s.char_index - first) as f32 * self.advance + (s.x_offset * self.size as f32).round();
                self.draw_glyph(face, s.glyph, x, baseline, colors[s.char_index]);
            }
            i = end;
        }
    }

    /// The fallback font to use for `c`, if the main font doesn't have it.
    fn fallback_index(&mut self, c: char) -> Option<usize> {
        let Glyphs { styles, fallbacks, fallback_for, .. } = self;
        *fallback_for.entry(c).or_insert_with(|| {
            if styles[0].get_char_index(c as usize).is_some() {
                return None;
            }
            fallbacks.iter().position(|face| face.get_char_index(c as usize).is_some())
        })
    }

    /// Faces are numbered styles first, then fallbacks.
    fn face(&self, face: usize) -> &Face {
        match face.checked_sub(self.styles.len()) {
            Some(i) => &self.fallbacks[i],
            None => &self.styles[face],
        }
    }

    fn shape(&mut self, face: usize, text: String) -> Rc<[Shaped]> {
        if let Some(shaped) = self.shaped.get(&(face, text.clone())) {
            return shaped.clone();
        }
        let (bytes, index) = &self.bytes[face];
        let shaped: Rc<[Shaped]> = match rustybuzz::Face::from_slice(bytes, *index) {
            Some(rb) => {
                let mut buffer = rustybuzz::UnicodeBuffer::new();
                buffer.push_str(&text);
                let out = rustybuzz::shape(&rb, &[], buffer);
                let em = rb.units_per_em() as f32;
                // Clusters are byte offsets into the text; we want character (cell) indices
                let starts: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
                out.glyph_infos()
                    .iter()
                    .zip(out.glyph_positions())
                    .map(|(info, pos)| Shaped {
                        glyph: info.glyph_id,
                        char_index: starts.partition_point(|&start| start <= info.cluster as usize) - 1,
                        x_offset: pos.x_offset as f32 / em,
                        x_advance: pos.x_advance as f32 / em,
                    })
                    .collect()
            }
            // Can't shape: one glyph per character
            None => text
                .chars()
                .enumerate()
                .map(|(i, c)| Shaped {
                    glyph: self.face(face).get_char_index(c as usize).unwrap_or(0),
                    char_index: i,
                    x_offset: 0.0,
                    x_advance: 0.5,
                })
                .collect(),
        };
        if self.shaped.len() > MAX_SHAPED_RUNS {
            self.shaped.clear();
        }
        self.shaped.insert((face, text), shaped.clone());
        shaped
    }

    fn draw_glyph(&mut self, face: usize, glyph: u32, x: f32, baseline: f32, color: Color) {
        let Some(g) = self.rasterize(face, glyph) else { return };
        if g.uv.w == 0.0 {
            return;
        }
        let params = DrawTextureParams { source: Some(g.uv), ..Default::default() };
        // Color glyphs keep their colors (and only take the text's transparency, for dim)
        let color = if g.color { Color::new(1.0, 1.0, 1.0, color.a) } else { color };
        draw_texture_ex(&self.atlas, x + g.left, baseline - g.top, color, params);
    }

    fn rasterize(&mut self, face: usize, glyph: u32) -> Option<Glyph> {
        let key = (face, glyph, self.size);
        if let Some(g) = self.cache.get(&key) {
            return Some(*g);
        }
        let (gamma, size, advance) = (self.gamma, self.size as f32, self.advance);
        let ft = self.face(face);
        // TARGET_LIGHT = "slight" hinting: snaps vertically only, keeps letter shapes.
        // COLOR: emoji come as color bitmaps.
        ft.load_glyph(glyph, LoadFlag::TARGET_LIGHT | LoadFlag::COLOR).ok()?;
        let fixed_size = !ft.is_scalable();
        let ppem = ft.size_metrics().map_or(size, |m| m.y_ppem as f32);
        let slot = ft.glyph();
        slot.render_glyph(RenderMode::Light).ok()?;
        let bitmap = slot.bitmap();
        let mode = bitmap.pixel_mode().ok()?;
        let (w, h) = (bitmap.width() as u16, bitmap.rows() as u16);
        let (mut left, mut top) = (slot.bitmap_left() as f32, slot.bitmap_top() as f32);
        let (pitch, buffer) = (bitmap.pitch().unsigned_abs() as usize, bitmap.buffer());

        let mut rgba = Vec::with_capacity(w as usize * h as usize * 4);
        let color = mode == PixelMode::Bgra;
        let (mut w, mut h) = (w, h);
        if color {
            // Premultiplied BGRA -> RGBA
            for row in 0..h as usize {
                for px in buffer[row * pitch..][..w as usize * 4].chunks(4) {
                    rgba.extend([px[2], px[1], px[0], px[3]]);
                }
            }
            // Fixed-size emoji are much bigger than text: scale to the font size, and
            // to at most two cells wide (scaled while premultiplied, so edges stay clean)
            if fixed_size && w > 0 && h > 0 {
                let scale = (size / ppem).min(2.0 * advance / w as f32);
                let (new_w, new_h) = (((w as f32 * scale).round() as u16).max(1), ((h as f32 * scale).round() as u16).max(1));
                let image = image::RgbaImage::from_raw(w as u32, h as u32, rgba)?;
                rgba = imageops::resize(&image, new_w as u32, new_h as u32, FilterType::Triangle).into_raw();
                (w, h, left, top) = (new_w, new_h, (left * scale).round(), (top * scale).round());
            }
            // Un-premultiply (the atlas is drawn with plain alpha blending)
            for px in rgba.chunks_mut(4) {
                let alpha = px[3] as u32;
                if alpha > 0 {
                    for c in &mut px[..3] {
                        *c = (*c as u32 * 255 / alpha).min(255) as u8;
                    }
                }
            }
        } else if matches!(mode, PixelMode::Gray | PixelMode::Mono) {
            // Coverage -> white pixels with that alpha (the draw color tints them)
            for row in 0..h as usize {
                for col in 0..w as usize {
                    let coverage = if mode == PixelMode::Mono {
                        // Bitmap fonts (like Terminess at its designed sizes) come as 1 bit per pixel
                        (buffer[row * pitch + col / 8] >> (7 - col % 8) & 1) as f32
                    } else {
                        buffer[row * pitch + col] as f32 / 255.0
                    };
                    let alpha = (coverage.powf(1.0 / gamma) * 255.0).round() as u8;
                    rgba.extend([255, 255, 255, alpha]);
                }
            }
        } else {
            return None; // other formats (LCD) aren't used
        }

        let uv = self.pack(w, h, rgba);
        let g = Glyph { uv, left, top, color };
        self.cache.insert(key, g);
        Some(g)
    }

    /// Copy a glyph bitmap into the atlas and return where it went.
    fn pack(&mut self, w: u16, h: u16, rgba: Vec<u8>) -> Rect {
        if w == 0 || h == 0 {
            return Rect::default();
        }
        // Next shelf if this row is full; start over if the whole atlas is full
        // (old glyphs get re-rendered when next used)
        if self.pen.0 + w > ATLAS_SIZE {
            self.pen = (0, self.pen.1 + self.shelf_height + 1);
            self.shelf_height = 0;
        }
        if self.pen.1 + h > ATLAS_SIZE {
            self.cache.clear();
            self.pen = (0, 0);
            self.shelf_height = 0;
        }
        let (x, y) = self.pen;
        let image = Image { bytes: rgba, width: w, height: h };
        self.atlas.update_part(&image, x as i32, y as i32, w as i32, h as i32);
        self.pen.0 += w + 1;
        self.shelf_height = self.shelf_height.max(h);
        Rect::new(x as f32, y as f32, w as f32, h as f32)
    }
}

/// Index of the style face: regular, bold, italic, bold italic.
fn style(bold: bool, italic: bool) -> usize {
    bold as usize + 2 * italic as usize
}

/// Characters shown as a colored picture by default (🚀 😀 ✅), rather than as text
/// (▶ ☀ ✔, which need U+FE0F after them to become pictures). Unicode's list
/// (Emoji_Presentation), roughly: everything in the emoji planes, and a few older symbols.
fn emoji_presentation(c: char) -> bool {
    matches!(c as u32,
        0x1F004 | 0x1F0CF | 0x1F18E | 0x1F191..=0x1F19A | 0x1F1E6..=0x1F1FF | 0x1F201 | 0x1F21A | 0x1F22F
        | 0x1F232..=0x1F236 | 0x1F238..=0x1F23A | 0x1F250 | 0x1F251 | 0x1F300..=0x1F64F | 0x1F680..=0x1F6FF
        | 0x1F7E0..=0x1F7EB | 0x1F7F0 | 0x1F90C..=0x1F9FF | 0x1FA70..=0x1FAFF
        | 0x231A | 0x231B | 0x23E9..=0x23EC | 0x23F0 | 0x23F3 | 0x25FD | 0x25FE | 0x2614 | 0x2615
        | 0x2648..=0x2653 | 0x267F | 0x2693 | 0x26A1 | 0x26AA | 0x26AB | 0x26BD | 0x26BE | 0x26C4 | 0x26C5
        | 0x26CE | 0x26D4 | 0x26EA | 0x26F2 | 0x26F3 | 0x26F5 | 0x26FA | 0x26FD | 0x2705 | 0x270A | 0x270B
        | 0x2728 | 0x274C | 0x274E | 0x2753..=0x2755 | 0x2757 | 0x2795..=0x2797 | 0x27B0 | 0x27BF
        | 0x2B1B | 0x2B1C | 0x2B50 | 0x2B55)
}
