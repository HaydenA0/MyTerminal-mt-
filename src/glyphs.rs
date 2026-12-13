//! Text rendering the way Emacs (and GTK apps) do it: FreeType with slight hinting, so
//! letter stems and the x-height land on whole pixels and stay crisp, and HarfBuzz-style
//! shaping (rustybuzz) for ligatures. Glyphs are drawn from our own texture atlas at
//! exact pixel positions, with no filtering.

use crate::config::{FontFile, Fonts};
use freetype::face::LoadFlag;
use freetype::bitmap::PixelMode;
use freetype::{Face, Library, RenderMode};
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
}

/// One glyph out of the shaper: which glyph, which character (cell) it belongs to,
/// and how far to nudge it (in ems).
#[derive(Clone, Copy)]
struct Shaped {
    glyph: u32,
    char_index: usize,
    x_offset: f32,
}

pub struct Glyphs {
    _library: Library,
    styles: Vec<Face>, // regular, bold, italic, bold italic
    style_bytes: Vec<(Mmap, u32)>, // the same font files (and font index), for the shaper
    fallbacks: Vec<Face>, // for characters the main font doesn't have (icons, symbols...)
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
        let (styles, style_bytes) = fonts
            .styles
            .iter()
            .map(|font| open(font).unwrap_or_else(|e| panic!("can't read font {}: {e}", font.path)))
            .unzip();
        let fallbacks = fonts.fallbacks.iter().filter_map(|font| library.new_face(&font.path, font.index).ok()).collect();
        let atlas = Texture2D::from_rgba8(ATLAS_SIZE, ATLAS_SIZE, &vec![0; ATLAS_SIZE as usize * ATLAS_SIZE as usize * 4]);
        atlas.set_filter(FilterMode::Nearest);
        Glyphs {
            _library: library,
            styles,
            style_bytes,
            fallbacks,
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
            let _ = face.set_pixel_sizes(0, self.size);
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
        self.fallback_index(c).is_some()
    }

    /// Draw one character on its own, with its pen at (x, baseline).
    pub fn draw(&mut self, c: char, bold: bool, italic: bool, x: f32, baseline: f32, color: Color) {
        let face = match self.fallback_index(c) {
            Some(i) => self.styles.len() + i,
            None => style(bold, italic),
        };
        let glyph = self.face(face).get_char_index(c as usize).unwrap_or(0);
        self.draw_glyph(face, glyph, x, baseline, color);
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
        let (bytes, index) = &self.style_bytes[face];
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
                    })
                    .collect()
            }
            // Can't shape: one glyph per character
            None => text
                .chars()
                .enumerate()
                .map(|(i, c)| Shaped {
                    glyph: self.styles[face].get_char_index(c as usize).unwrap_or(0),
                    char_index: i,
                    x_offset: 0.0,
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
        draw_texture_ex(&self.atlas, x + g.left, baseline - g.top, color, params);
    }

    fn rasterize(&mut self, face: usize, glyph: u32) -> Option<Glyph> {
        let key = (face, glyph, self.size);
        if let Some(g) = self.cache.get(&key) {
            return Some(*g);
        }
        let gamma = self.gamma;
        let ft = self.face(face);
        // TARGET_LIGHT = "slight" hinting: snaps vertically only, keeps letter shapes
        ft.load_glyph(glyph, LoadFlag::TARGET_LIGHT).ok()?;
        let slot = ft.glyph();
        slot.render_glyph(RenderMode::Light).ok()?;
        let bitmap = slot.bitmap();
        // Grey (outlines) and 1-bit (bitmap fonts) are understood; skip anything else (color emoji)
        if !matches!(bitmap.pixel_mode().ok()?, PixelMode::Gray | PixelMode::Mono) {
            return None;
        }
        let (w, h) = (bitmap.width() as u16, bitmap.rows() as u16);
        let (left, top) = (slot.bitmap_left() as f32, slot.bitmap_top() as f32);

        // Coverage -> white pixels with that alpha (the draw color tints them)
        let mut rgba = Vec::with_capacity(w as usize * h as usize * 4);
        let (pitch, buffer) = (bitmap.pitch().unsigned_abs() as usize, bitmap.buffer());
        let mono = bitmap.pixel_mode().ok() == Some(PixelMode::Mono);
        for row in 0..h as usize {
            for col in 0..w as usize {
                let coverage = if mono {
                    // Bitmap fonts (like Terminess at its designed sizes) come as 1 bit per pixel
                    (buffer[row * pitch + col / 8] >> (7 - col % 8) & 1) as f32
                } else {
                    buffer[row * pitch + col] as f32 / 255.0
                };
                let alpha = (coverage.powf(1.0 / gamma) * 255.0).round() as u8;
                rgba.extend([255, 255, 255, alpha]);
            }
        }

        let uv = self.pack(w, h, rgba);
        let g = Glyph { uv, left, top };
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
