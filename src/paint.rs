//! Low-level canvas painting helpers.
//!
//! These are thin wrappers over RSFusion's generic Canvas primitives
//! (`fill_round_rect`, `draw_round_rect`, `draw_image`, `push_clip` in the
//! widget) that resolve application palette roles to concrete theme colours.
//! Viewport/message clipping is done with `Canvas::push_clip`/`pop_clip` in
//! `widget.rs`; no pixel-by-pixel clipping or rounded-corner fallback lives
//! here anymore.

use rsfusion::canvas::{Canvas, RgbaImage};

use crate::layout::Rect;
use crate::theme::{Palette, PaletteRole};

/// Fill an axis-aligned rectangle resolved through the application palette.
pub fn fill_rect(c: &mut Canvas, palette: &Palette, rect: Rect, role: PaletteRole) {
    if rect.width <= 0 || rect.height <= 0 {
        return;
    }
    c.set_fill(palette.color(role));
    c.fill_rect(rect.x, rect.y, rect.width, rect.height);
}

/// Filled rounded rectangle using RSFusion's native Canvas rounded-rect
/// command (radius clamping is handled by the backend).
pub fn fill_round_rect(
    c: &mut Canvas,
    palette: &Palette,
    rect: Rect,
    radius: i32,
    role: PaletteRole,
) {
    if rect.width <= 0 || rect.height <= 0 {
        return;
    }
    c.set_fill(palette.color(role));
    c.fill_round_rect(rect.x, rect.y, rect.width, rect.height, radius);
}

/// Rounded rectangle outline using RSFusion's native Canvas command.
pub fn stroke_round_rect(
    c: &mut Canvas,
    palette: &Palette,
    rect: Rect,
    radius: i32,
    role: PaletteRole,
) {
    if rect.width <= 0 || rect.height <= 0 {
        return;
    }
    c.set_color(palette.color(role));
    c.set_stroke_width(1);
    c.draw_round_rect(rect.x, rect.y, rect.width, rect.height, radius);
}

/// Paint a panel with optional fill and optional 1px border. Partial visibility
/// and rounded corners are handled by the active canvas clip.
pub fn paint_panel(
    c: &mut Canvas,
    palette: &Palette,
    rect: Rect,
    radius: i32,
    fill: Option<PaletteRole>,
    border: Option<PaletteRole>,
) {
    if rect.width <= 0 || rect.height <= 0 {
        return;
    }
    if let Some(fill) = fill {
        fill_round_rect(c, palette, rect, radius, fill);
    }
    if let Some(border) = border {
        stroke_round_rect(c, palette, rect, radius, border);
    }
}

pub fn paint_line(
    c: &mut Canvas,
    palette: &Palette,
    x1: i32,
    y1: i32,
    x2: i32,
    y2: i32,
    role: PaletteRole,
) {
    c.set_color(palette.color(role));
    c.set_stroke_width(1);
    c.draw_line(x1, y1, x2, y2);
}

pub fn paint_dot(c: &mut Canvas, palette: &Palette, rect: Rect, role: PaletteRole) {
    if rect.width <= 0 || rect.height <= 0 {
        return;
    }
    c.set_fill(palette.color(role));
    c.fill_ellipse(rect.x, rect.y, rect.width, rect.height);
}

/// Paint a decoded RGBA image into `rect` via `Canvas::draw_image`. The active
/// canvas clip keeps it inside the viewport/message clip.
pub fn paint_image(c: &mut Canvas, rect: &Rect, image: &RgbaImage) {
    if rect.width <= 0 || rect.height <= 0 || image.is_empty() {
        return;
    }
    c.draw_image(image, rect.x, rect.y, rect.width, rect.height);
}
