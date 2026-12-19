//! Bundled monochrome alpha-mask icons, decoded and tinted app-side for
//! `Canvas::draw_image`. Icons are authored at 64x64 (>=2x/3x logical sizes)
//! and cached by `(icon, role, color, logical size)`; theme refresh clears the
//! cache so tinted bitmaps rebuild with the new tokens.

use std::collections::HashMap;
#[cfg(test)]
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use rsfusion::canvas::RgbaImage;
use rsfusion::types::Color;

use crate::theme::PaletteRole;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Icon {
    CheckCircle,
    AlertCircle,
    InfoCircle,
    Clock,
    Copy,
    Edit,
    Tool,
    ChevronRight,
    ChevronDown,
    Reasoning,
    Terminal,
    File,
}

impl Icon {
    fn bytes(self) -> &'static [u8] {
        match self {
            Icon::CheckCircle => include_bytes!("../assets/icons/check-circle.png"),
            Icon::AlertCircle => include_bytes!("../assets/icons/alert-circle.png"),
            Icon::InfoCircle => include_bytes!("../assets/icons/info-circle.png"),
            Icon::Clock => include_bytes!("../assets/icons/clock.png"),
            Icon::Copy => include_bytes!("../assets/icons/copy.png"),
            Icon::Edit => include_bytes!("../assets/icons/edit.png"),
            Icon::Tool => include_bytes!("../assets/icons/tool.png"),
            Icon::ChevronRight => include_bytes!("../assets/icons/chevron-right.png"),
            Icon::ChevronDown => include_bytes!("../assets/icons/chevron-down.png"),
            Icon::Reasoning => include_bytes!("../assets/icons/reasoning.png"),
            Icon::Terminal => include_bytes!("../assets/icons/terminal.png"),
            Icon::File => include_bytes!("../assets/icons/file.png"),
        }
    }

    pub const ALL: &'static [Icon] = &[
        Icon::CheckCircle,
        Icon::AlertCircle,
        Icon::InfoCircle,
        Icon::Clock,
        Icon::Copy,
        Icon::Edit,
        Icon::Tool,
        Icon::ChevronRight,
        Icon::ChevronDown,
        Icon::Reasoning,
        Icon::Terminal,
        Icon::File,
    ];
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct CacheKey {
    icon: Icon,
    role: PaletteRole,
    r: u8,
    g: u8,
    b: u8,
    w: i32,
    h: i32,
    /// Isolate parallel unit tests (which share this process-global cache and
    /// exercise theme-refresh clearing) without changing production caching.
    #[cfg(test)]
    thread: std::thread::ThreadId,
}

struct IconCache {
    raw: HashMap<Icon, RgbaImage>,
    tinted: HashMap<CacheKey, RgbaImage>,
}

const MAX_TINTED_ENTRIES: usize = 512;

fn cache() -> &'static Mutex<IconCache> {
    static CACHE: OnceLock<Mutex<IconCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(IconCache {
            raw: HashMap::new(),
            tinted: HashMap::new(),
        })
    })
}

fn color_rgb(color: Color) -> (u8, u8, u8) {
    match color {
        Color::Black | Color::Inherit => (0, 0, 0),
        Color::White => (255, 255, 255),
        Color::Red => (255, 0, 0),
        Color::Green => (0, 128, 0),
        Color::Blue => (0, 0, 255),
        Color::Custom(r, g, b) => (r, g, b),
    }
}

fn decode_mask(icon: Icon) -> Option<RgbaImage> {
    let decoded = crate::image::decode_png(icon.bytes(), "icon")?;
    Some(decoded.image)
}

fn tint_mask(mask: &RgbaImage, (r, g, b): (u8, u8, u8)) -> Option<RgbaImage> {
    let width = mask.width();
    let height = mask.height();
    let src = mask.rgba();
    let mut out = vec![0u8; src.len()];
    let (dst_chunks, _) = out.as_chunks_mut::<4>();
    let (src_chunks, _) = src.as_chunks::<4>();
    for (dst, px) in dst_chunks.iter_mut().zip(src_chunks) {
        *dst = [r, g, b, px[3]];
    }
    RgbaImage::from_rgba(width, height, out)
}

/// Resolve a tinted icon bitmap. `w`/`h` are the logical draw dimensions and
/// participate in the cache key even though the returned bitmap stays at the
/// crisp 64x64 source resolution for Canvas scaling.
pub fn icon_image(
    icon: Icon,
    role: PaletteRole,
    color: Color,
    w: i32,
    h: i32,
) -> Option<RgbaImage> {
    if w <= 0 || h <= 0 {
        return None;
    }
    let (r, g, b) = color_rgb(color);
    let key = CacheKey {
        icon,
        role,
        r,
        g,
        b,
        w,
        h,
        #[cfg(test)]
        thread: std::thread::current().id(),
    };
    {
        let guard = cache().lock().ok()?;
        if let Some(image) = guard.tinted.get(&key) {
            return Some(image.clone());
        }
    }
    let mask = {
        let mut guard = cache().lock().ok()?;
        if let Some(mask) = guard.raw.get(&icon) {
            mask.clone()
        } else {
            let mask = decode_mask(icon)?;
            guard.raw.insert(icon, mask.clone());
            mask
        }
    };
    let tinted = tint_mask(&mask, (r, g, b))?;
    {
        let mut guard = cache().lock().ok()?;
        if guard.tinted.len() >= MAX_TINTED_ENTRIES {
            guard.tinted.clear();
        }
        guard.tinted.insert(key, tinted.clone());
    }
    Some(tinted)
}

#[cfg(test)]
static CLEAR_COUNT: AtomicUsize = AtomicUsize::new(0);

/// Clear decoded/tinted icon caches (called on OS theme refresh).
pub fn clear_cache() {
    #[cfg(test)]
    CLEAR_COUNT.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut guard) = cache().lock() {
        guard.raw.clear();
        #[cfg(test)]
        {
            let current = std::thread::current().id();
            guard.tinted.retain(|key, _| key.thread != current);
        }
        #[cfg(not(test))]
        guard.tinted.clear();
    }
}

#[cfg(test)]
pub(crate) fn cache_len() -> usize {
    let current = std::thread::current().id();
    cache()
        .lock()
        .map(|guard| guard.tinted.keys().filter(|key| key.thread == current).count())
        .unwrap_or(0)
}

#[cfg(test)]
pub(crate) fn clear_count() -> usize {
    CLEAR_COUNT.load(Ordering::Relaxed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::theme::{Palette, PaletteRole};

    fn alpha_at(mask: &RgbaImage, x: usize, y: usize) -> u8 {
        mask.rgba()[(y * 64 + x) * 4 + 3]
    }

    #[test]
    fn copy_and_edit_masks_match_redesign_geometry() {
        let copy = decode_mask(Icon::Copy).expect("copy mask");
        // Filled front page, transparent back-sheet interior, opaque outline.
        assert!(alpha_at(&copy, 38, 25) > 240, "copy front page should be filled");
        assert!(alpha_at(&copy, 18, 38) < 32, "back sheet interior should be empty");
        assert!(alpha_at(&copy, 10, 36) > 200, "back sheet outline should be visible");

        let edit = decode_mask(Icon::Edit).expect("edit mask");
        assert!(alpha_at(&edit, 11, 35) > 200, "edit frame left edge");
        assert!(alpha_at(&edit, 25, 15) > 200, "edit frame top edge");
        assert!(alpha_at(&edit, 45, 10) < 32, "edit frame top-right is open");
        assert!(alpha_at(&edit, 33, 33) > 200, "solid pencil body");
        assert!(alpha_at(&edit, 18, 46) > 200, "solid pencil tip");

        // Regenerated chevrons are visibly thicker than the old 7px stroke.
        let chevron = decode_mask(Icon::ChevronRight).expect("chevron mask");
        let coverage = chevron
            .rgba()
            .iter()
            .skip(3)
            .step_by(4)
            .filter(|&&a| a > 128)
            .count();
        assert!(coverage > 550, "chevron coverage {coverage} should be bold");
    }

    #[test]
    fn all_bundled_icons_decode_and_tint_by_role_and_size() {
        clear_cache();
        let palette = Palette::default();
        for &icon in Icon::ALL {
            let mask = decode_mask(icon).unwrap_or_else(|| panic!("decode {icon:?}"));
            assert_eq!((mask.width(), mask.height()), (64, 64));
            assert!(mask.rgba().iter().skip(3).step_by(4).any(|&a| a > 0));
            let tinted = icon_image(
                icon,
                PaletteRole::TextMuted,
                palette.color(PaletteRole::TextMuted),
                14,
                14,
            )
            .unwrap_or_else(|| panic!("tint {icon:?}"));
            assert_eq!((tinted.width(), tinted.height()), (64, 64));
        }
        assert_eq!(cache_len(), Icon::ALL.len());
        let before = cache_len();
        let a = icon_image(
            Icon::Copy,
            PaletteRole::TextMuted,
            palette.color(PaletteRole::TextMuted),
            14,
            14,
        )
        .unwrap();
        let b = icon_image(
            Icon::Copy,
            PaletteRole::TextMuted,
            palette.color(PaletteRole::TextMuted),
            14,
            14,
        )
        .unwrap();
        assert_eq!(a.rgba(), b.rgba());
        assert_eq!(cache_len(), before, "cache hit should not add an entry");

        // Different role/color and logical size create distinct cache entries.
        let accent = icon_image(
            Icon::Copy,
            PaletteRole::AccentText,
            palette.color(PaletteRole::AccentText),
            14,
            14,
        )
        .unwrap();
        assert_ne!(a.rgba(), accent.rgba());
        let bigger = icon_image(
            Icon::Copy,
            PaletteRole::TextMuted,
            palette.color(PaletteRole::TextMuted),
            20,
            20,
        )
        .unwrap();
        assert_eq!(bigger.width(), 64);
        assert_eq!(cache_len(), before + 2);

        clear_cache();
        assert_eq!(cache_len(), 0);
        assert!(
            icon_image(
                Icon::ChevronRight,
                PaletteRole::TextMuted,
                palette.color(PaletteRole::TextMuted),
                14,
                14,
            )
            .is_some()
        );
        assert_eq!(cache_len(), 1);
    }
}
