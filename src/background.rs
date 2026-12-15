//! The background image: decoded, shrunk and blurred on a thread (a big photo takes a
//! while), then drawn behind the text, scaled to cover the window.

use image::imageops::{self, FilterType};
use macroquad::prelude::*;
use std::thread::JoinHandle;

#[derive(Default)]
pub struct Background {
    wanted: (String, f32), // the image (path, blur) the config asks for
    loading: Option<JoinHandle<Result<Image, String>>>,
    texture: Option<Texture2D>,
}

impl Background {
    /// Call every frame with the config's image and blur. Returns an error to show when
    /// the image can't be loaded.
    pub fn update(&mut self, path: &str, blur: f32) -> Option<String> {
        if (path, blur) != (self.wanted.0.as_str(), self.wanted.1) {
            self.wanted = (path.to_string(), blur);
            self.texture = None;
            self.loading = None; // a load still running for the old image is just ignored
            if !path.is_empty() {
                let (path, size) = (path.to_string(), (screen_width(), screen_height()));
                self.loading = Some(std::thread::spawn(move || load(&path, blur, size)));
            }
        }
        if !self.loading.as_ref()?.is_finished() {
            return None;
        }
        match self.loading.take()?.join().ok()? {
            Ok(image) => {
                self.texture = Some(Texture2D::from_image(&image));
                None
            }
            Err(e) => Some(format!("background_image: {e}")),
        }
    }

    /// Draw the image over the whole window at `opacity` (0-1), cropped to fill it.
    pub fn draw(&self, opacity: f32) {
        let Some(texture) = &self.texture else { return };
        let (sw, sh) = (screen_width(), screen_height());
        let scale = (sw / texture.width()).max(sh / texture.height());
        let size = vec2(texture.width(), texture.height()) * scale;
        let params = DrawTextureParams { dest_size: Some(size), ..Default::default() };
        draw_texture_ex(texture, (sw - size.x) / 2.0, (sh - size.y) / 2.0, Color::new(1.0, 1.0, 1.0, opacity), params);
    }
}

/// Decode the image, shrink it to about the window's size (no point keeping a 4K photo
/// for a smaller window), and blur it by `blur` pixels.
fn load(path: &str, blur: f32, (window_w, window_h): (f32, f32)) -> Result<Image, String> {
    let image = image::open(path).map_err(|e| format!("can't open {path}: {e}"))?.to_rgba8();
    // Blurred images are kept at a quarter of the size: the blur hides it, and blurring
    // fewer pixels is much faster (the blur radius shrinks to match)
    let detail = if blur > 0.0 { 4.0 } else { 1.0 };
    let (w, h) = (image.width() as f32, image.height() as f32);
    let fit = ((window_w / w).max(window_h / h) / detail).min(1.0);
    let (w, h) = (((w * fit).round() as u32).clamp(1, u16::MAX as u32), ((h * fit).round() as u32).clamp(1, u16::MAX as u32));
    let mut image = imageops::resize(&image, w, h, FilterType::Triangle);
    if blur > 0.0 {
        // `blur` is in window pixels: scale it to the image's (which is stretched to cover)
        let stretch = (window_w / w as f32).max(window_h / h as f32);
        image = imageops::blur(&image, blur / stretch);
    }
    Ok(Image { width: w as u16, height: h as u16, bytes: image.into_raw() })
}
