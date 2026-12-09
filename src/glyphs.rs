//! Text rendering the way Emacs (and GTK apps) do it: FreeType with slight hinting, so
//! letter stems and the x-height land on whole pixels and stay crisp. Glyphs are drawn
//! from our own texture atlas at exact pixel positions, with no filtering.

use freetype::face::LoadFlag;
use freetype::{Face, Library, RenderMode};
use macroquad::prelude::*;
use std::collections::HashMap;

const ATLAS_SIZE: u16 = 2048;

/// Light text on a dark background looks thinner than it should with plain alpha
/// blending. Raising glyph coverage to 1/TEXT_GAMMA thickens it a little (1.0 = off).
const TEXT_GAMMA: f32 = 1.25;

/// Where a rendered glyph lives in the atlas, and how to place it relative to the pen.
#[derive(Clone, Copy)]
struct Glyph {
    uv: Rect,  // pixel rect in the atlas (empty for glyphs with no pixels, like space)
    left: f32, // from the pen position to the bitmap's left edge
    top: f32,  // from the baseline up to the bitmap's top edge
}

pub struct Glyphs {
    _library: Library,
    styles: Vec<Face>,    // regular, bold, italic, bold italic
    fallbacks: Vec<Face>, // for characters the main font doesn't have (icons, symbols...)
    fallback_for: HashMap<char, Option<usize>>,
    cache: HashMap<(usize, char, u32), Glyph>, // (face, char, pixel size)
    size: u32,

    atlas: Texture2D,
    // Shelf packing: glyphs are placed left to right in rows ("shelves")
    pen: (u16, u16),
    shelf_height: u16,
}

impl Glyphs {
    /// `styles`: regular, bold, italic, bold italic. Missing fallback files are skipped.
    pub fn new(styles: [&str; 4], fallbacks: &[&str]) -> Self {
        let library = Library::init().expect("FreeType init failed");
        let styles = styles
            .iter()
            .map(|path| library.new_face(path, 0).unwrap_or_else(|e| panic!("can't load font {path}: {e}")))
            .collect();
        let fallbacks = fallbacks.iter().filter_map(|path| library.new_face(path, 0).ok()).collect();
        let atlas = Texture2D::from_rgba8(ATLAS_SIZE, ATLAS_SIZE, &vec![0; ATLAS_SIZE as usize * ATLAS_SIZE as usize * 4]);
        atlas.set_filter(FilterMode::Nearest);
        Glyphs {
            _library: library,
            styles,
            fallbacks,
            fallback_for: HashMap::new(),
            cache: HashMap::new(),
            size: 0,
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
        let cell_width = (face.glyph().advance().x as f32 / 64.0).round();
        (cell_width, ascent, descent)
    }

    /// Draw one character with its pen at (x, baseline).
    pub fn draw(&mut self, c: char, bold: bool, italic: bool, x: f32, baseline: f32, color: Color) {
        let face = self.face_for(c, bold, italic);
        let Some(glyph) = self.glyph(face, c) else { return };
        if glyph.uv.w == 0.0 {
            return;
        }
        let params = DrawTextureParams { source: Some(glyph.uv), ..Default::default() };
        draw_texture_ex(&self.atlas, x + glyph.left, baseline - glyph.top, color, params);
    }

    /// Which face to use: the requested style, or the first fallback that has `c`.
    /// Faces are numbered styles first, then fallbacks.
    fn face_for(&mut self, c: char, bold: bool, italic: bool) -> usize {
        let Glyphs { styles, fallbacks, fallback_for, .. } = self;
        let fallback = *fallback_for.entry(c).or_insert_with(|| {
            if styles[0].get_char_index(c as usize).is_some() {
                return None;
            }
            fallbacks.iter().position(|face| face.get_char_index(c as usize).is_some())
        });
        match fallback {
            Some(i) => styles.len() + i,
            None => bold as usize + 2 * italic as usize,
        }
    }

    fn glyph(&mut self, face: usize, c: char) -> Option<Glyph> {
        let key = (face, c, self.size);
        if let Some(glyph) = self.cache.get(&key) {
            return Some(*glyph);
        }
        let ft = if face < self.styles.len() { &self.styles[face] } else { &self.fallbacks[face - self.styles.len()] };
        // TARGET_LIGHT = "slight" hinting: snaps vertically only, keeps letter shapes
        ft.load_char(c as usize, LoadFlag::TARGET_LIGHT).ok()?;
        let slot = ft.glyph();
        slot.render_glyph(RenderMode::Light).ok()?;
        let bitmap = slot.bitmap();
        let (w, h) = (bitmap.width() as u16, bitmap.rows() as u16);
        let (left, top) = (slot.bitmap_left() as f32, slot.bitmap_top() as f32);

        // Coverage -> white pixels with that alpha (the draw color tints them)
        let mut rgba = Vec::with_capacity(w as usize * h as usize * 4);
        let (pitch, buffer) = (bitmap.pitch().unsigned_abs() as usize, bitmap.buffer());
        for row in 0..h as usize {
            for col in 0..w as usize {
                let coverage = buffer[row * pitch + col] as f32 / 255.0;
                let alpha = (coverage.powf(1.0 / TEXT_GAMMA) * 255.0).round() as u8;
                rgba.extend([255, 255, 255, alpha]);
            }
        }

        let uv = self.pack(w, h, rgba);
        let glyph = Glyph { uv, left, top };
        self.cache.insert(key, glyph);
        Some(glyph)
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
