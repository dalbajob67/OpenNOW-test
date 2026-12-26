//! Minimal SDL2 renderer for menus and the decoded video picture.
//!
//! Text uses the generated 5x7 font, so no SDL_ttf dependency is needed. The
//! UI texture is transparent while a game is running, allowing the video
//! texture below it to remain visible. Video uses SDL's BGR565 format, which
//! is the format paired with AVCDEC's RGBA565 output by the Vita SDK path.

use std::fmt::Display;

use anyhow::{anyhow, Result};
use sdl2::pixels::{Color, PixelFormatEnum};
use sdl2::rect::Rect;
use sdl2::render::{BlendMode, Canvas, TextureCreator};
use sdl2::video::WindowContext;
use sdl2::Sdl;

use crate::font;

pub const SCREEN_WIDTH: u32 = 960;
pub const SCREEN_HEIGHT: u32 = 544;

pub struct UiRenderer {
    _sdl: Sdl,
    _video: sdl2::VideoSubsystem,
    canvas: Canvas<sdl2::video::Window>,
    textures: TextureCreator<WindowContext>,
    pixels: Vec<u8>,
}

impl UiRenderer {
    pub fn new() -> Result<Self> {
        let sdl = sdl_result(sdl2::init())?;
        let video = sdl_result(sdl.video())?;
        let window = sdl_result(
            video
                .window("OpenNOW Vita", SCREEN_WIDTH, SCREEN_HEIGHT)
                .position_centered()
                .build(),
        )?;
        let canvas = sdl_result(window.into_canvas().build())?;
        let textures = canvas.texture_creator();
        Ok(Self {
            _sdl: sdl,
            _video: video,
            canvas,
            textures,
            pixels: vec![0_u8; (SCREEN_WIDTH * SCREEN_HEIGHT * 4) as usize],
        })
    }

    pub fn event_pump(&mut self) -> Result<sdl2::EventPump> {
        sdl_result(self._sdl.event_pump())
    }

    pub fn sdl(&self) -> &Sdl {
        &self._sdl
    }

    pub fn begin_frame(&mut self, color: [u8; 4]) {
        for pixel in self.pixels.chunks_exact_mut(4) {
            pixel.copy_from_slice(&color);
        }
    }

    pub fn draw_rect(&mut self, x: i32, y: i32, width: u32, height: u32, color: [u8; 4]) {
        let left = x.max(0) as u32;
        let top = y.max(0) as u32;
        let right = x
            .saturating_add(width.min(i32::MAX as u32) as i32)
            .clamp(0, SCREEN_WIDTH as i32) as u32;
        let bottom = y
            .saturating_add(height.min(i32::MAX as u32) as i32)
            .clamp(0, SCREEN_HEIGHT as i32) as u32;
        if left >= right || top >= bottom {
            return;
        }
        for row in top..bottom {
            for column in left..right {
                self.set_pixel(column, row, color);
            }
        }
    }

    pub fn draw_text(&mut self, x: i32, y: i32, text: &str, scale: u32, color: [u8; 4]) {
        let scale = scale.max(1);
        let mut cursor_x = x;
        let mut cursor_y = y;
        for character in text.chars() {
            if character == '\n' {
                cursor_x = x;
                cursor_y = cursor_y.saturating_add(9 * scale as i32);
                continue;
            }
            let glyph = font::glyph(character);
            for (column, bits) in glyph.iter().enumerate() {
                for row in 0..font::GLYPH_HEIGHT {
                    if bits & (1 << row) == 0 {
                        continue;
                    }
                    self.draw_rect(
                        cursor_x + column as i32 * scale as i32,
                        cursor_y + row as i32 * scale as i32,
                        scale,
                        scale,
                        color,
                    );
                }
            }
            cursor_x = cursor_x.saturating_add(6 * scale as i32);
        }
    }

    pub fn text_width(&self, text: &str, scale: u32) -> i32 {
        text.chars().count() as i32 * 6 * scale.max(1) as i32
    }

    pub fn draw_wrapped_text(
        &mut self,
        x: i32,
        mut y: i32,
        text: &str,
        max_width: u32,
        scale: u32,
        color: [u8; 4],
    ) -> i32 {
        let line_height = 10 * scale.max(1) as i32;
        for paragraph in text.split('\n') {
            let mut line = String::new();
            for word in paragraph.split_whitespace() {
                let candidate = if line.is_empty() {
                    word.to_owned()
                } else {
                    format!("{line} {word}")
                };
                if !line.is_empty() && self.text_width(&candidate, scale) > max_width as i32 {
                    self.draw_text(x, y, &line, scale, color);
                    y = y.saturating_add(line_height);
                    line = word.to_owned();
                } else {
                    line = candidate;
                }
            }
            if !line.is_empty() {
                self.draw_text(x, y, &line, scale, color);
            }
            y = y.saturating_add(line_height);
        }
        y
    }

    /// Presents the UI and, optionally, the latest decoded RGB565 picture.
    pub fn present(&mut self, video: Option<(&[u8], u32, u32)>) -> Result<()> {
        self.canvas.set_draw_color(Color::RGB(0, 0, 0));
        self.canvas.clear();
        if let Some((pixels, width, height)) = video {
            let expected = (width as usize)
                .checked_mul(height as usize)
                .and_then(|pixels| pixels.checked_mul(2));
            if width > 0 && height > 0 && expected == Some(pixels.len()) {
                let mut texture = sdl_result(self.textures.create_texture_streaming(
                    PixelFormatEnum::BGR565,
                    width,
                    height,
                ))?;
                sdl_result(texture.update(None, pixels, width as usize * 2))?;
                if let Some(destination) = video_destination(width, height) {
                    sdl_result(self.canvas.copy(&texture, None, destination))?;
                }
            }
        }
        let mut ui = sdl_result(self.textures.create_texture_streaming(
            PixelFormatEnum::RGBA32,
            SCREEN_WIDTH,
            SCREEN_HEIGHT,
        ))?;
        ui.set_blend_mode(BlendMode::Blend)
            .map_err(|error| anyhow!(error))?;
        sdl_result(ui.update(
            None,
            &self.pixels,
            SCREEN_WIDTH as usize * 4,
        ))?;
        sdl_result(self.canvas.copy(&ui, None, None))?;
        self.canvas.present();
        Ok(())
    }

    fn set_pixel(&mut self, x: u32, y: u32, color: [u8; 4]) {
        if x >= SCREEN_WIDTH || y >= SCREEN_HEIGHT {
            return;
        }
        let index = ((y * SCREEN_WIDTH + x) * 4) as usize;
        self.pixels[index..index + 4].copy_from_slice(&color);
    }
}

/// Fits a video picture inside the native screen without cropping it.
fn video_destination(width: u32, height: u32) -> Option<Rect> {
    if width == 0 || height == 0 {
        return None;
    }
    let width_limits = width as u64 * SCREEN_HEIGHT as u64
        >= height as u64 * SCREEN_WIDTH as u64;
    let (out_width, out_height) = if width_limits {
        let out_height = ((height as u64 * SCREEN_WIDTH as u64) / width as u64)
            .max(1)
            .min(SCREEN_HEIGHT as u64) as u32;
        (SCREEN_WIDTH, out_height)
    } else {
        let out_width = ((width as u64 * SCREEN_HEIGHT as u64) / height as u64)
            .max(1)
            .min(SCREEN_WIDTH as u64) as u32;
        (out_width, SCREEN_HEIGHT)
    };
    Some(Rect::new(
        ((SCREEN_WIDTH - out_width) / 2) as i32,
        ((SCREEN_HEIGHT - out_height) / 2) as i32,
        out_width,
        out_height,
    ))
}

fn sdl_result<T, E: Display>(result: std::result::Result<T, E>) -> Result<T> {
    result.map_err(|error| anyhow!(error.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_is_letterboxed_not_cropped() {
        let rect = video_destination(1280, 720).unwrap();
        assert_eq!(rect.width(), SCREEN_WIDTH);
        assert_eq!(rect.height(), 540);
        assert_eq!(rect.y(), 2);
        let rect = video_destination(640, 480).unwrap();
        assert_eq!(rect.width(), 725);
        assert_eq!(rect.height(), 544);
    }
}
