// SPDX-License-Identifier: Apache-2.0
//! The Mac side of text on a frame: the Mac's own text drawing (Core Text), so the letters have the Mac's fonts.
//!
//! This file only builds on a Mac. It has been type-checked for the Mac from a Windows computer but has never been
//! run. Treat every line of it as unproven.
//!
//! It works the way the Windows side does. The text is drawn white into a clear picture of its own the size of the
//! box, smoothed at the edges but without coloured fringes (those would not survive being laid over a video). How
//! solid each pixel came out is how much of the text's colour goes over the frame there. Lines are broken by the
//! layout in the render crate, measured with this font. The font is the Mac's own system font (San Francisco), in
//! its bold form for bold text, with the font's height in pixels the same number as on Windows. Scripts that need
//! shaping are shaped by Core Text; right-to-left paragraphs are not laid out from the right.

use objc2_core_foundation::{CFAttributedString, CFBoolean, CFDictionary, CFRetained, CFString, CFType, CGFloat};
use objc2_core_graphics::{CGBitmapContextCreate, CGColorSpace, CGContext, CGImageAlphaInfo, CGImageByteOrderInfo};
use objc2_core_text::{
    kCTFontAttributeName, kCTForegroundColorFromContextAttributeName, CTFont, CTFontUIFontType, CTLine,
};
use openstage_capture_render::{
    line_start, padding, wrap_lines, Canvas, TextFit, TextRenderer, TextRequest, LINE_SPACING,
};
use std::sync::atomic::{AtomicBool, Ordering};

/// Whether the first piece of text has been announced on standard error yet (a diagnosis for the test logs).
static ANNOUNCED: AtomicBool = AtomicBool::new(false);

/// Draws text with the Mac's fonts.
pub struct MacText;

impl TextRenderer for MacText {
    fn draw(&self, canvas: &mut Canvas, request: &TextRequest) -> Result<TextFit, String> {
        if let Some(background) = request.background {
            canvas.fill_rect(request.area, background);
        }
        if request.area.is_empty() || request.text.trim().is_empty() {
            return Ok(TextFit { complete: true });
        }
        let first = !ANNOUNCED.swap(true, Ordering::Relaxed);
        if first {
            eprintln!("export: drawing the first piece of text with the Mac's fonts");
        }
        let drawn = objc2::rc::autoreleasepool(|_| draw_text(canvas, request));
        if first {
            eprintln!("export: the first piece of text was drawn");
        }
        drawn
    }
}

/// The font and what a piece of text is drawn with.
struct Style {
    font: CFRetained<CTFont>,
    attributes: CFRetained<CFDictionary<CFString, CFType>>,
}

impl Style {
    fn new(font_px: f32, bold: bool) -> Result<Style, String> {
        let kind = if bold { CTFontUIFontType::EmphasizedSystem } else { CTFontUIFontType::System };
        let font = unsafe { CTFont::new_ui_font_for_language(kind, font_px.max(1.0) as CGFloat, None) }
            .ok_or("The Mac would not give its system font.")?;
        let font_value: &CFType = &font;
        let yes: &CFType = CFBoolean::new(true);
        // The colour comes from the surface drawn on (white), not from the text.
        let keys: [&CFString; 2] = unsafe { [kCTFontAttributeName, kCTForegroundColorFromContextAttributeName] };
        let attributes = CFDictionary::<CFString, CFType>::from_slices(&keys, &[font_value, yes]);
        Ok(Style { font, attributes })
    }

    /// One line of text, ready to measure and draw.
    fn line(&self, text: &str) -> Option<CFRetained<CTLine>> {
        let string = CFString::from_str(text);
        let attributed = unsafe { CFAttributedString::new(None, Some(&string), Some(self.attributes.as_opaque())) }?;
        Some(unsafe { CTLine::with_attributed_string(&attributed) })
    }

    /// How wide `text` is, in pixels.
    fn width_of(&self, text: &str) -> f32 {
        if text.is_empty() {
            return 0.0;
        }
        match self.line(text) {
            Some(line) => {
                let width = unsafe {
                    line.typographic_bounds(std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut())
                };
                width as f32
            }
            None => text.chars().count() as f32 * 8.0,
        }
    }
}

fn draw_text(canvas: &mut Canvas, request: &TextRequest) -> Result<TextFit, String> {
    let (box_w, box_h) = (request.area.w, request.area.h);
    if box_w > 16_384 || box_h > 16_384 {
        return Err("A text box this large cannot be drawn.".to_string());
    }
    let style = Style::new(request.font_px, request.bold)?;
    let font_px = request.font_px.round().max(1.0) as i32;
    let ascent = unsafe { style.font.ascent() } as f32;

    // Blue, green, red, then how solid, each colour already multiplied by how solid: the Mac's usual layout.
    let (w, h) = (box_w as usize, box_h as usize);
    let mut mask = vec![0u8; w * h * 4];
    let space = CGColorSpace::new_device_rgb().ok_or("The Mac would not make a surface to draw text on.")?;
    let info = CGImageAlphaInfo::PremultipliedFirst.0 | CGImageByteOrderInfo::Order32Little.0;
    let context = unsafe { CGBitmapContextCreate(mask.as_mut_ptr().cast(), w, h, 8, w * 4, Some(&space), info) }
        .ok_or("The Mac would not make a surface to draw text on.")?;
    CGContext::set_should_antialias(Some(&context), true);
    // No coloured fringes: they would not survive being laid over a video.
    CGContext::set_allows_font_smoothing(Some(&context), false);
    CGContext::set_should_smooth_fonts(Some(&context), false);
    CGContext::set_rgb_fill_color(Some(&context), 1.0, 1.0, 1.0, 1.0);

    let pad = padding(request.font_px);
    let inner = (box_w - 2 * pad) as f32;
    let lines = wrap_lines(&request.text, inner, &|s| style.width_of(s));
    let step = request.font_px * LINE_SPACING;
    let mut complete = true;
    for (i, text) in lines.iter().enumerate() {
        let top = pad + (i as f32 * step).round() as i32;
        if top + font_px > box_h - pad / 2 {
            complete = false;
            break;
        }
        let width = style.width_of(text);
        if width > inner {
            complete = false;
        }
        let left = line_start(request.align, box_w, pad, width);
        if text.is_empty() {
            continue;
        }
        let Some(line) = style.line(text) else { continue };
        // The Mac counts up from the bottom of the surface; the text's baseline sits one ascent below its top.
        let baseline = box_h as f32 - (top as f32 + ascent);
        CGContext::set_text_position(Some(&context), left as CGFloat, baseline as CGFloat);
        unsafe { line.draw(&context) };
    }
    CGContext::flush(Some(&context));
    drop(context);

    // How solid each pixel came out is how much of the text's colour goes over the frame there.
    for y in 0..box_h {
        let cy = request.area.y + y;
        if cy < 0 || cy >= canvas.height as i32 {
            continue;
        }
        for x in 0..box_w {
            let cx = request.area.x + x;
            if cx < 0 || cx >= canvas.width as i32 {
                continue;
            }
            let coverage = mask[(y as usize * w + x as usize) * 4 + 3] as u32;
            if coverage > 0 {
                canvas.blend_pixel(cx as u32, cy as u32, request.color, coverage);
            }
        }
    }
    Ok(TextFit { complete })
}
