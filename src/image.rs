//! Decoding image attachments for the self-drawn canvas.
//!
//! RSFusion's `RgbaImage` intentionally carries already-decoded RGBA8 pixels;
//! this module is the app-side decoding seam. PNG attachments from
//! opencode-kit (`Attachment::is_image`) are decoded here with a pixel-count
//! guard and converted to non-premultiplied RGBA8. Other compressed formats
//! (JPEG/WebP) are left as a clear extension point: add a decoder here and the
//! layout/paint path (`Decor::Image` -> `Canvas::draw_image`) needs no changes.

use std::collections::{HashMap, VecDeque};
use std::hash::{Hash, Hasher};
use std::sync::{Mutex, OnceLock};

use opencode_kit::model::Attachment;
use rsfusion::canvas::RgbaImage;

/// Upper bound on decoded pixels accepted from an attachment (16M px ≈ 64 MB
/// RGBA). Protects layout from decompression bombs / unexpectedly huge images.
pub const MAX_IMAGE_PIXELS: u64 = 16_000_000;
/// Decoded-byte LRU budget for the inline image cache. Individual images
/// larger than this are decoded but not retained.
pub const MAX_IMAGE_CACHE_BYTES: usize = 64 * 1024 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum ImageCacheKey {
    Content {
        digest: u64,
        len: usize,
        mime: String,
        name: String,
    },
}

struct CachedImage {
    image: DecodedImage,
    bytes: usize,
}

struct ImageCache {
    map: HashMap<ImageCacheKey, CachedImage>,
    order: VecDeque<ImageCacheKey>,
    total_bytes: usize,
    limit: usize,
}

impl ImageCache {
    fn new(limit: usize) -> Self {
        Self {
            map: HashMap::new(),
            order: VecDeque::new(),
            total_bytes: 0,
            limit,
        }
    }

    fn get(&mut self, key: &ImageCacheKey) -> Option<DecodedImage> {
        let image = self.map.get(key)?.image.clone();
        // Refresh recency (move to back of LRU order).
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            self.order.remove(pos);
        }
        self.order.push_back(key.clone());
        Some(image)
    }

    fn insert(&mut self, key: ImageCacheKey, image: DecodedImage) {
        let bytes = image.image.rgba().len();
        if bytes > self.limit {
            return;
        }
        if let Some(existing) = self.map.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(existing.bytes);
            if let Some(pos) = self.order.iter().position(|k| k == &key) {
                self.order.remove(pos);
            }
        }
        while self.total_bytes.saturating_add(bytes) > self.limit {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            if let Some(evicted) = self.map.remove(&oldest) {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.bytes);
            }
        }
        self.total_bytes = self.total_bytes.saturating_add(bytes);
        self.map.insert(key.clone(), CachedImage { image, bytes });
        self.order.push_back(key);
    }

    #[cfg(test)]
    fn clear(&mut self) {
        self.map.clear();
        self.order.clear();
        self.total_bytes = 0;
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.map.len()
    }
}

fn image_cache() -> &'static Mutex<ImageCache> {
    static CACHE: OnceLock<Mutex<ImageCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(ImageCache::new(MAX_IMAGE_CACHE_BYTES)))
}

fn image_cache_key(attachment: &Attachment) -> ImageCacheKey {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    attachment.bytes.as_ref().hash(&mut h);
    ImageCacheKey::Content {
        digest: h.finish(),
        len: attachment.bytes.len(),
        mime: attachment.mime.to_string(),
        name: attachment.name.to_string(),
    }
}

#[derive(Clone, Debug)]
pub struct DecodedImage {
    pub image: RgbaImage,
    pub width: i32,
    pub height: i32,
    pub name: String,
}

impl DecodedImage {
    pub fn aspect_height(&self, width: i32) -> i32 {
        if self.width <= 0 {
            return 0;
        }
        (((self.height as i64) * (width.max(1) as i64)) / (self.width as i64))
            .clamp(1, i32::MAX as i64) as i32
    }
}

/// Decode an opencode-kit attachment if it carries inline image bytes.
/// `media:<hash>` refs have no bytes here; a live client would fetch them
/// through `Server::media` before decoding.
pub fn decode_attachment(attachment: &Attachment) -> Option<DecodedImage> {
    if !attachment.is_image() || attachment.media.is_some() || attachment.bytes.is_empty() {
        return None;
    }
    decode_image_bytes(&attachment.mime, &attachment.bytes, &attachment.name)
}

/// Cached inline-only decode keyed by a stable content digest (plus length and
/// mime/name), so allocator address reuse can never produce a stale hit. The
/// cache stores decoded pixels with a bounded LRU byte budget. Media-ref
/// attachments are intentionally skipped because live pages request inline
/// bytes for our synchronous layout path.
pub fn decode_attachment_cached(attachment: &Attachment) -> Option<DecodedImage> {
    if !attachment.is_image() || attachment.media.is_some() || attachment.bytes.is_empty() {
        return None;
    }
    let key = image_cache_key(attachment);
    if let Ok(mut cache) = image_cache().lock()
        && let Some(image) = cache.get(&key)
    {
        return Some(image);
    }
    let decoded = decode_attachment(attachment)?;
    if let Ok(mut cache) = image_cache().lock() {
        cache.insert(key, decoded.clone());
    }
    Some(decoded)
}

#[cfg(test)]
pub(crate) fn clear_image_cache() {
    if let Ok(mut cache) = image_cache().lock() {
        cache.clear();
    }
}

pub fn decode_image_bytes(mime: &str, bytes: &[u8], name: &str) -> Option<DecodedImage> {
    let mime = mime
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    match mime.as_str() {
        "image/png" => decode_png(bytes, name),
        // A tiny raw helper useful for tests/fixtures passed as bytes directly.
        "image/x-rgba" if bytes.len() >= 8 => {
            let w = u32::from_be_bytes(bytes[0..4].try_into().ok()?);
            let h = u32::from_be_bytes(bytes[4..8].try_into().ok()?);
            let pixels = (w as u64).checked_mul(h as u64)?;
            if pixels == 0 || pixels > MAX_IMAGE_PIXELS {
                return None;
            }
            let image = RgbaImage::from_rgba_slice(w, h, &bytes[8..])?;
            Some(DecodedImage {
                image,
                width: w as i32,
                height: h as i32,
                name: name.to_string(),
            })
        }
        _ => None,
    }
}

/// Decode PNG bytes to tightly packed RGBA8 using the `png` crate.
pub fn decode_png(bytes: &[u8], name: &str) -> Option<DecodedImage> {
    let mut decoder = png::Decoder::new(std::io::Cursor::new(bytes));
    decoder.set_transformations(
        png::Transformations::normalize_to_color8() | png::Transformations::ALPHA,
    );
    let mut reader = decoder.read_info().ok()?;
    let info = reader.info();
    let pixels = (info.width as u64).checked_mul(info.height as u64)?;
    if pixels == 0 || pixels > MAX_IMAGE_PIXELS {
        return None;
    }
    let width = info.width;
    let height = info.height;
    let buffer_size = reader.output_buffer_size()?;
    let mut buf = vec![0u8; buffer_size];
    let frame = reader.next_frame(&mut buf).ok()?;
    let data = &buf[..frame.buffer_size()];
    let rgba = match frame.color_type {
        png::ColorType::Rgba => data.to_vec(),
        png::ColorType::Rgb => {
            let mut out = Vec::with_capacity((width as usize) * (height as usize) * 4);
            for px in data.as_chunks::<3>().0 {
                out.extend_from_slice(&[px[0], px[1], px[2], 255]);
            }
            out
        }
        png::ColorType::GrayscaleAlpha => {
            let mut out = Vec::with_capacity((width as usize) * (height as usize) * 4);
            for px in data.as_chunks::<2>().0 {
                out.extend_from_slice(&[px[0], px[0], px[0], px[1]]);
            }
            out
        }
        png::ColorType::Grayscale => {
            let mut out = Vec::with_capacity((width as usize) * (height as usize) * 4);
            for &g in data {
                out.extend_from_slice(&[g, g, g, 255]);
            }
            out
        }
        png::ColorType::Indexed => return None,
    };
    let expected = (width as usize)
        .checked_mul(height as usize)?
        .checked_mul(4)?;
    if rgba.len() != expected {
        return None;
    }
    let image = RgbaImage::from_rgba(width, height, rgba)?;
    Some(DecodedImage {
        image,
        width: i32::try_from(width).ok()?,
        height: i32::try_from(height).ok()?,
        name: name.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tiny_png() -> Vec<u8> {
        // 2x1 RGBA PNG generated with the `png` encoder from known pixels.
        let mut out = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut out, 2, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer
                .write_image_data(&[255, 0, 0, 255, 0, 255, 0, 128])
                .unwrap();
        }
        out
    }

    #[test]
    fn decodes_png_into_rgba_image() {
        let png = tiny_png();
        let decoded = decode_png(&png, "tiny.png").expect("png should decode");
        assert_eq!((decoded.width, decoded.height), (2, 1));
        assert_eq!(decoded.image.width(), 2);
        assert_eq!(decoded.image.height(), 1);
        assert_eq!(decoded.image.rgba(), &[255, 0, 0, 255, 0, 255, 0, 128]);
        assert_eq!(decoded.name, "tiny.png");
    }

    #[test]
    fn rejects_non_images_and_bad_data_without_panicking() {
        assert!(decode_image_bytes("text/plain", b"hello", "x").is_none());
        assert!(decode_png(b"not a png", "bad.png").is_none());
        let att = Attachment {
            mime: "image/png".into(),
            name: "remote.png".into(),
            media: Some("a".repeat(64)),
            ..Default::default()
        };
        assert!(decode_attachment(&att).is_none());
        let good = Attachment {
            mime: "image/png".into(),
            name: "inline.png".into(),
            bytes: tiny_png().into(),
            media: None,
        };
        assert!(decode_attachment(&good).is_some());
    }

    #[test]
    fn cached_decode_reuses_inline_identity_and_skips_media_refs() {
        clear_image_cache();
        let good = Attachment {
            mime: "image/png".into(),
            name: "inline.png".into(),
            bytes: tiny_png().into(),
            media: None,
        };
        let first = decode_attachment_cached(&good).expect("inline decode");
        let second = decode_attachment_cached(&good).expect("cached decode");
        assert_eq!(first.width, second.width);
        assert_eq!(first.image.rgba(), second.image.rgba());

        // Fixture-style wire page with a media ref (bytes omitted by server).
        let wire = serde_json::json!({"data": [{
            "id": "media_user",
            "type": "user",
            "time": {"created": 1},
            "text": "look",
            "files": [{"type": "file", "mime": "image/png", "name": "remote.png", "uri": "media:MEDIA_HASH"}]
        }]});
        let wire_text = wire.to_string().replace("MEDIA_HASH", &"a".repeat(64));
        let wire: serde_json::Value = serde_json::from_str(&wire_text).unwrap();
        let parsed = opencode_kit::model::parse_messages(&wire);
        let files = opencode_kit::model::user_files("media_user");
        assert_eq!(files.len(), 1);
        assert!(files[0].media.is_some());
        assert!(files[0].bytes.is_empty());
        assert!(decode_attachment_cached(&files[0]).is_none());
        // Inline fixture attachments in the rich demo session still decode and cache.
        let sessions = crate::source::demo_sessions().expect("demo fixture");
        let rich = sessions
            .iter()
            .find(|s| s.id == crate::source::DEMO_RICH_SESSION_ID)
            .expect("rich fixture session");
        let user = rich
            .messages
            .iter()
            .find(|m| m.id() == "msg_demo_user1")
            .expect("user fixture");
        let _ = user;
        let inline_files = opencode_kit::model::user_files("msg_demo_user1");
        assert_eq!(inline_files.len(), 1);
        assert!(decode_attachment_cached(&inline_files[0]).is_some());
        let _ = parsed;
    }

    #[test]
    fn cache_key_uses_content_digest_and_lru_evicts_within_byte_budget() {
        let png_a = tiny_png();
        let att_a = Attachment {
            mime: "image/png".into(),
            name: "same.png".into(),
            bytes: png_a.clone().into(),
            media: None,
        };
        let att_same = att_a.clone();
        assert_eq!(image_cache_key(&att_a), image_cache_key(&att_same));

        let mut png_b = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut png_b, 2, 1);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().unwrap();
            writer
                .write_image_data(&[0, 0, 255, 255, 9, 8, 7, 255])
                .unwrap();
        }
        let att_b = Attachment {
            mime: "image/png".into(),
            name: "same.png".into(),
            bytes: png_b.into(),
            media: None,
        };
        assert_ne!(image_cache_key(&att_a), image_cache_key(&att_b));
        clear_image_cache();
        let dec_a = decode_attachment_cached(&att_a).unwrap();
        let dec_b = decode_attachment_cached(&att_b).unwrap();
        assert_ne!(dec_a.image.rgba(), dec_b.image.rgba());

        // LRU budget: each 1x1 raw RGBA image occupies 4 decoded bytes.
        let raw = |v: u8| {
            let mut bytes = Vec::new();
            bytes.extend_from_slice(&1u32.to_be_bytes());
            bytes.extend_from_slice(&1u32.to_be_bytes());
            bytes.extend_from_slice(&[v, v, v, 255]);
            bytes
        };
        let key = |v: u8| {
            let att = Attachment {
                mime: "image/x-rgba".into(),
                name: format!("{v}.raw"),
                bytes: raw(v).into(),
                media: None,
            };
            image_cache_key(&att)
        };
        let img = |v: u8| decode_image_bytes("image/x-rgba", &raw(v), &format!("{v}.raw")).unwrap();
        let (ka, kb, kc, kd) = (key(1), key(2), key(3), key(4));
        let mut cache = ImageCache::new(8);
        cache.insert(ka.clone(), img(1));
        cache.insert(kb.clone(), img(2));
        assert_eq!(cache.len(), 2);
        cache.insert(kc.clone(), img(3)); // evicts A (8 bytes would exceed 8)
        assert_eq!(cache.len(), 2);
        assert!(cache.get(&ka).is_none());
        assert!(cache.get(&kb).is_some()); // touch B -> MRU
        cache.insert(kd.clone(), img(4)); // evicts C, keeps B
        assert_eq!(cache.len(), 2);
        assert!(cache.get(&kb).is_some());
        assert!(cache.get(&kc).is_none());
        assert!(cache.get(&kd).is_some());
        assert!(cache.total_bytes <= 8);

        // An image larger than the whole budget is decoded but never retained.
        let mut tiny = ImageCache::new(2);
        tiny.insert(ka, img(1));
        assert_eq!(tiny.len(), 0);
    }

    #[test]
    fn decodes_raw_rgba_helper() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&1u32.to_be_bytes());
        bytes.extend_from_slice(&1u32.to_be_bytes());
        bytes.extend_from_slice(&[1, 2, 3, 4]);
        let img = decode_image_bytes("image/x-rgba", &bytes, "raw").unwrap();
        assert_eq!(img.width, 1);
        assert_eq!(img.image.rgba(), &[1, 2, 3, 4]);
    }
}
