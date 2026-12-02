//! Image file input/output.

use std::io::Cursor;
use std::path::Path;

use image::codecs::jpeg::{JpegEncoder, PixelDensity};
use image::{DynamicImage, ImageDecoder, ImageEncoder, ImageReader};
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::sync::LockExt;
use crate::types::{Image, Image16, Mask, Rgba, Rgba16};

/// File extensions that can be opened (the formats the `image` crate is built with). The first frame of a GIF is read.
pub const IMAGE_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "bmp", "tif", "tiff", "webp", "gif", "jxl"];

/// Largest picture ever accepted, in pixels (500 megapixels). It only guards against a header that lies about its
/// size; what the machine can really hold is decided by [`check_dimensions`] from the memory budget.
pub const MAX_PIXELS: u64 = 500_000_000;
/// Memory one open picture costs per pixel, in bytes: the working copy, the masks, the rendering buffers and the
/// copies the document keeps. Measured at about 20 on a 24-megapixel edit and export (docs/PERF.md), plus a margin
/// for the decoder's own buffers.
pub const OPEN_BYTES_PER_PIXEL: u64 = 24;

/// Memory in MB that a picture of `w` x `h` pixels needs once opened.
pub fn open_cost_mb(w: u64, h: u64) -> u64 {
    (w * h * OPEN_BYTES_PER_PIXEL) >> 20
}

/// The decision of [`check_dimensions`], from the numbers it looks at: the memory budget of the application and the
/// memory still free, in MB (`None` when the platform does not tell).
fn open_verdict(w: u64, h: u64, budget_mb: Option<u64>, free_mb: Option<u64>) -> Result<()> {
    if w == 0 || h == 0 {
        return Err(Error::msg("the picture is empty"));
    }
    if w.saturating_mul(h) > MAX_PIXELS {
        return Err(Error::msg(format!(
            "the picture is {w} x {h} pixels; the application accepts up to {} megapixels",
            MAX_PIXELS / 1_000_000
        )));
    }
    let need = open_cost_mb(w, h);
    if let Some(budget) = budget_mb.filter(|&b| need > b) {
        return Err(Error::msg(format!(
            "a {w} x {h} px picture needs about {need} MB, more than the {budget} MB the application may use (the memory limit in the settings can be raised)"
        )));
    }
    if let Some(free) = free_mb.filter(|&f| need > f) {
        return Err(Error::msg(format!(
            "not enough free memory for a {w} x {h} px picture: about {need} MB are needed and {free} MB are free; close other applications"
        )));
    }
    Ok(())
}

/// Refuse work that needs `need_mb` more megabytes when the process already holds `held_mb`: over the budget of the
/// application (`budget_mb`), or over the memory still free. `what` names it in the message.
fn work_verdict(what: &str, need_mb: u64, held_mb: Option<u64>, budget_mb: Option<u64>, free_mb: Option<u64>) -> Result<()> {
    if let (Some(budget), Some(held)) = (budget_mb, held_mb) {
        if held + need_mb > budget {
            return Err(Error::msg(format!(
                "{what} needs about {need_mb} MB more, over the {budget} MB the application may use (the memory limit in the settings can be raised, or the output made smaller)"
            )));
        }
    }
    if let Some(free) = free_mb.filter(|&f| need_mb > f) {
        return Err(Error::msg(format!(
            "not enough free memory: {what} needs about {need_mb} MB and {free} MB are free; close other applications"
        )));
    }
    Ok(())
}

/// Refuse an export that needs `need_mb` megabytes the machine does not have: a failed allocation would end the
/// application at once, losing the work.
pub fn check_export_memory(need_mb: u64) -> Result<()> {
    work_verdict(
        "this export",
        need_mb,
        crate::sysmem::process_memory_mb(),
        crate::sysmem::budget_mb(),
        crate::sysmem::available_memory_mb(),
    )
}

/// Refuse a picture that would not fit, from its size alone and before anything is allocated for it: too big to be
/// believable, over the memory budget of the application, or more than the memory that is free.
pub fn check_dimensions(w: u64, h: u64) -> Result<()> {
    open_verdict(w, h, crate::sysmem::budget_mb(), crate::sysmem::available_memory_mb())
}

/// Largest allocation a decoder may make, in bytes: the memory budget of the application, never less than the
/// decoder's own default (512 MB), 16 GB when the budget is unknown.
fn decode_alloc_limit(budget_mb: Option<u64>) -> u64 {
    budget_mb.map_or(16 << 30, |mb| (mb << 20).max(512 << 20))
}

/// An opened image: the 8-bit working copy, plus the 16-bit samples when the file has them.
pub struct Loaded {
    pub image: Image,
    pub deep: Option<Image16>,
    /// The transparency of a picture that is already cut out (a PNG, WebP or TIFF with an alpha channel that is not
    /// fully opaque). `None` for a picture with no transparency.
    pub alpha: Option<Mask>,
    /// The file carried a colour profile other than sRGB and the pixels were converted to sRGB.
    pub converted: bool,
}

/// The colour profile `icc` when it describes an RGB space other than sRGB (the only case that needs a conversion).
/// A profile is judged by what it does, not by its name: one that leaves colours where they are is sRGB whatever it
/// is called ("sRGB built-in", no name at all), and one named "Linear sRGB" is not.
fn foreign_profile(icc: &[u8]) -> Option<moxcms::ColorProfile> {
    let profile = moxcms::ColorProfile::new_from_slice(icc).ok()?;
    (profile.color_space == moxcms::DataColorSpace::Rgb && !acts_as_srgb(&profile)).then_some(profile)
}

/// Whether converting from `profile` to sRGB leaves every colour of a 5 x 5 x 5 grid within one level.
fn acts_as_srgb(profile: &moxcms::ColorProfile) -> bool {
    let srgb = moxcms::ColorProfile::new_srgb();
    let Ok(t) = profile.create_transform_8bit(moxcms::Layout::Rgb, &srgb, moxcms::Layout::Rgb, moxcms::TransformOptions::default()) else {
        return false;
    };
    let levels = [0u8, 64, 128, 192, 255];
    let mut grid = Vec::with_capacity(levels.len().pow(3) * 3);
    for r in levels {
        for g in levels {
            for b in levels {
                grid.extend_from_slice(&[r, g, b]);
            }
        }
    }
    let mut out = vec![0u8; grid.len()];
    t.transform(&grid, &mut out).is_ok() && grid.iter().zip(&out).all(|(a, b)| a.abs_diff(*b) <= 1)
}

/// Samples converted per call: the transform reads and writes separate buffers, so the picture goes through in pieces.
const CONVERT_CHUNK: usize = 3 << 20;

/// Convert RGB samples (3 per pixel) from `profile` to sRGB, in place. False if the profile cannot be used.
fn to_srgb<T: Copy + Default + Send + Sync>(data: &mut [T], transform: &dyn moxcms::TransformExecutor<T>) -> bool {
    let mut scratch = vec![T::default(); CONVERT_CHUNK.min(data.len())];
    for chunk in data.chunks_mut(CONVERT_CHUNK) {
        let tmp = &mut scratch[..chunk.len()];
        tmp.copy_from_slice(chunk);
        if transform.transform(tmp, chunk).is_err() {
            return false;
        }
    }
    true
}

/// The sRGB colour profile, as written into the exports of a picture that was colour-converted.
pub fn srgb_profile() -> &'static [u8] {
    static ICC: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    ICC.get_or_init(|| moxcms::ColorProfile::new_srgb().encode().unwrap_or_default())
}

/// Write `bytes` to `path` so that a crash or a full disk never leaves a half-written file: the data goes to a
/// temporary file in the same folder, is flushed to disk, then replaces the target in one step.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    write_atomic_with(path, |out| std::io::Write::write_all(out, bytes))
}

/// Like [`write_atomic`], for data that is produced as it is written (a big project is not built in memory first).
pub fn write_atomic_with(
    path: &Path,
    write: impl FnOnce(&mut std::io::BufWriter<std::fs::File>) -> std::io::Result<()>,
) -> std::io::Result<()> {
    use std::io::Write;
    // One temporary file per write, even for two writes of the same file at once (saving twice in a row).
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = path.with_file_name(format!(".{name}.{}.{n}.tmp", std::process::id()));
    unfinished().guard().insert(tmp.clone());
    let result = (|| {
        let mut out = std::io::BufWriter::new(std::fs::File::create(&tmp)?);
        write(&mut out)?;
        out.flush()?;
        out.get_ref().sync_all()?;
        drop(out);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    unfinished().guard().remove(&tmp);
    result
}

/// The temporary files of the writes in progress.
fn unfinished() -> &'static std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>> {
    static SET: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<std::path::PathBuf>>> = std::sync::OnceLock::new();
    SET.get_or_init(Default::default)
}

/// Remove the temporary files of the writes that have not finished: the application is closing while an export or a
/// save still runs, and would otherwise leave a hidden `.name.tmp` next to the file.
pub fn remove_unfinished_writes() {
    remove_unfinished(|_| true);
}

fn remove_unfinished(which: impl Fn(&Path) -> bool) {
    unfinished().guard().retain(|tmp| {
        let remove = which(tmp);
        if remove {
            let _ = std::fs::remove_file(tmp);
        }
        !remove
    });
}

/// Read an image as 8-bit RGB: EXIF orientation applied, colour profile converted to sRGB, alpha dropped (see
/// [`load_image_deep`] for the transparency and the 16-bit samples).
pub fn load_image(path: &Path) -> Result<Image> {
    Ok(load_image_deep(path)?.image)
}

/// Like [`load_image`], and keeps the 16-bit samples of 16-bit PNG and TIFF files.
pub fn load_image_deep(path: &Path) -> Result<Loaded> {
    register_extra_formats();
    load_reader(ImageReader::open(path)?.with_guessed_format()?)
}

/// Formats `image` does not read by itself, plugged into its readers once: JPEG XL (`jxl-oxide`, pure Rust).
fn register_extra_formats() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        jxl_oxide::integration::register_image_decoding_hook();
    });
}

/// Like [`load_image_deep`], for a file already in memory (read from a pipe).
pub fn load_image_bytes(bytes: &[u8]) -> Result<Loaded> {
    register_extra_formats();
    load_reader(ImageReader::new(Cursor::new(bytes)).with_guessed_format()?)
}

fn load_reader<R: std::io::BufRead + std::io::Seek>(mut reader: ImageReader<R>) -> Result<Loaded> {
    // The size is checked from the header ([`check_dimensions`]). The decoder's own allocation limit (512 MB) would
    // refuse a large 16-bit picture that fits the budget, so it follows the budget instead; it still stops a file
    // whose metadata (a profile, a text chunk) claims more than the machine allows.
    let mut limits = image::Limits::default();
    limits.max_alloc = Some(decode_alloc_limit(crate::sysmem::budget_mb()));
    reader.limits(limits);
    let mut decoder = reader.into_decoder()?;
    let (w, h) = decoder.dimensions();
    check_dimensions(w as u64, h as u64)?;
    let orientation = decoder.orientation()?;
    let profile = decoder.icc_profile().ok().flatten().as_deref().and_then(foreign_profile);
    let mut img = DynamicImage::from_decoder(decoder)?;
    img.apply_orientation(orientation);
    let alpha = cut_out_alpha(&img);
    let is_deep = matches!(
        img,
        DynamicImage::ImageRgb16(_) | DynamicImage::ImageRgba16(_) | DynamicImage::ImageLuma16(_) | DynamicImage::ImageLumaA16(_)
    );
    let mut deep = is_deep.then(|| {
        let d = img.to_rgb16();
        Image16 { w: d.width() as usize, h: d.height() as usize, data: d.into_raw() }
    });
    let mut rgb = img.to_rgb8();
    drop(img);
    let mut converted = false;
    if let Some(profile) = &profile {
        let srgb = moxcms::ColorProfile::new_srgb();
        let options = moxcms::TransformOptions::default();
        if let Ok(t) = profile.create_transform_8bit(moxcms::Layout::Rgb, &srgb, moxcms::Layout::Rgb, options) {
            converted = to_srgb(&mut rgb, t.as_ref());
        }
        if let (Some(d), Ok(t)) = (&mut deep, profile.create_transform_16bit(moxcms::Layout::Rgb, &srgb, moxcms::Layout::Rgb, options)) {
            to_srgb(&mut d.data, t.as_ref());
        }
    }
    Ok(Loaded { image: Image { w: rgb.width() as usize, h: rgb.height() as usize, data: rgb.into_raw() }, deep, alpha, converted })
}

/// The alpha channel of `img` when it really makes the picture transparent somewhere.
fn cut_out_alpha(img: &DynamicImage) -> Option<Mask> {
    if !img.color().has_alpha() {
        return None;
    }
    let rgba = img.to_rgba8();
    let data: Vec<u8> = rgba.as_raw().chunks_exact(4).map(|p| p[3]).collect();
    data.iter().any(|&a| a < 255).then(|| Mask { w: rgba.width() as usize, h: rgba.height() as usize, data })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Format {
    Png,
    Jpeg,
    Webp,
    /// Written only: the build has an AVIF encoder, no decoder.
    Avif,
    Bmp,
    Tiff,
}

impl Format {
    pub fn from_path(path: &Path) -> Option<Self> {
        match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "png" => Some(Self::Png),
            "jpg" | "jpeg" => Some(Self::Jpeg),
            "webp" => Some(Self::Webp),
            "avif" => Some(Self::Avif),
            "bmp" => Some(Self::Bmp),
            "tif" | "tiff" => Some(Self::Tiff),
            _ => None,
        }
    }
    /// JPEG, WebP and AVIF are compressed with a quality setting (and can be made to fit a file size).
    pub fn has_quality(self) -> bool {
        matches!(self, Self::Jpeg | Self::Webp | Self::Avif)
    }
    pub fn supports_alpha(self) -> bool {
        !matches!(self, Self::Jpeg | Self::Bmp)
    }
    pub fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
            Self::Webp => "webp",
            Self::Avif => "avif",
            Self::Bmp => "bmp",
            Self::Tiff => "tiff",
        }
    }
}

/// Composite straight-alpha RGBA over a flat colour.
pub fn flatten(rgba: &Rgba, bg: [u8; 3]) -> Image {
    let mut out = Vec::with_capacity(rgba.w * rgba.h * 3);
    for p in rgba.data.chunks_exact(4) {
        let a = p[3] as u32;
        for c in 0..3 {
            out.push(((p[c] as u32 * a + bg[c] as u32 * (255 - a) + 127) / 255) as u8);
        }
    }
    Image { w: rgba.w, h: rgba.h, data: out }
}

/// AVIF encoder effort, 1 (slowest, smallest) to 10: 6 keeps a 12-megapixel export within a few seconds.
const AVIF_SPEED: u8 = 6;

/// Longest side the WebP format can hold (libwebp refuses more; its Rust wrapper panics on it).
pub const WEBP_MAX_SIDE: usize = 16_383;

/// Save `rgba` in `format`. Formats without alpha are flattened on `flatten_color`.
/// `quality` (10-100) applies to JPEG, WebP and AVIF; WebP at 100 is lossless (and keeps the colour profile tag).
/// The file is encoded in memory first and written with [`write_atomic`], so a failure never leaves a truncated file.
pub fn save_rgba(path: &Path, rgba: &Rgba, format: Format, quality: u8, flatten_color: [u8; 3]) -> Result<()> {
    save_rgba_tagged(path, rgba, format, quality, flatten_color, false, 0)
}

/// Like [`save_rgba`]; with `srgb_tag` the sRGB colour profile is embedded (formats that can hold one), which tells
/// colour-managed software that the colours of a picture converted at opening ([`Loaded::converted`]) are sRGB.
/// A `dpi` above 0 is written as the print resolution of PNG, JPEG and TIFF files (the others have no field for it).
pub fn save_rgba_tagged(
    path: &Path,
    rgba: &Rgba,
    format: Format,
    quality: u8,
    flatten_color: [u8; 3],
    srgb_tag: bool,
    dpi: u16,
) -> Result<()> {
    write_atomic(path, &encode_rgba(rgba, format, quality, flatten_color, srgb_tag, dpi)?)?;
    Ok(())
}

/// Like [`encode_rgba`] for the formats with a quality (JPEG, WebP, AVIF), with the highest quality whose file holds
/// in `max_bytes`: a search over the quality, seven encodings at most. Fails when even the lowest quality is too big.
pub fn encode_rgba_within(
    rgba: &Rgba,
    format: Format,
    max_bytes: u64,
    flatten_color: [u8; 3],
    srgb_tag: bool,
    dpi: u16,
) -> Result<Vec<u8>> {
    if !format.has_quality() {
        return Err(Error::msg("A largest file size works with JPEG, WebP and AVIF."));
    }
    // 95 at most: WebP at 100 is lossless and does not get smaller with the quality.
    let (mut low, mut high, mut best) = (10u8, 95u8, None);
    while low <= high {
        let quality = low + (high - low) / 2;
        let bytes = encode_rgba(rgba, format, quality, flatten_color, srgb_tag, dpi)?;
        if bytes.len() as u64 <= max_bytes {
            best = Some(bytes);
            low = quality + 1;
        } else if quality == 10 {
            break;
        } else {
            high = quality - 1;
        }
    }
    best.ok_or_else(|| {
        Error::msg(format!(
            "The result does not hold in {} KB even at the lowest quality: choose a smaller output size.",
            max_bytes.div_ceil(1000)
        ))
    })
}

/// The file [`save_rgba_tagged`] writes, in memory.
pub fn encode_rgba(rgba: &Rgba, format: Format, quality: u8, flatten_color: [u8; 3], srgb_tag: bool, dpi: u16) -> Result<Vec<u8>> {
    let (w, h) = (rgba.w as u32, rgba.h as u32);
    if format == Format::Webp && rgba.w.max(rgba.h) > WEBP_MAX_SIDE {
        return Err(Error::msg(format!(
            "WebP cannot hold a {} x {} px picture (at most {WEBP_MAX_SIDE} px per side): choose PNG, TIFF or AVIF, or an output width",
            rgba.w, rgba.h
        )));
    }
    let mut out = Cursor::new(Vec::new());
    // Encoders that cannot hold a profile say so; the picture is then written without one.
    let tag = |e: &mut dyn ImageEncoder| {
        if srgb_tag {
            let _ = e.set_icc_profile(srgb_profile().to_vec());
        }
    };
    if format.supports_alpha() {
        if rgba.data.len() != rgba.w * rgba.h * 4 {
            return Err(Error::msg("bad RGBA buffer"));
        }
        let buf = rgba.data.as_slice();
        let color = image::ExtendedColorType::Rgba8;
        match format {
            Format::Png => {
                let mut e = image::codecs::png::PngEncoder::new(&mut out);
                tag(&mut e);
                e.write_image(buf, w, h, color)?
            }
            Format::Webp if quality >= 100 => {
                let mut e = image::codecs::webp::WebPEncoder::new_lossless(&mut out);
                tag(&mut e);
                e.write_image(buf, w, h, color)?
            }
            Format::Webp => {
                // libwebp: the colours are compressed with loss, the transparency is kept exact.
                let lossy = webp::Encoder::from_rgba(buf, w, h)
                    .encode_simple(false, quality.max(10) as f32)
                    .map_err(|e| Error::msg(format!("WebP encoding failed: {e:?}")))?;
                std::io::Write::write_all(&mut out, &lossy)?
            }
            Format::Avif => {
                let mut e = image::codecs::avif::AvifEncoder::new_with_speed_quality(&mut out, AVIF_SPEED, quality.clamp(10, 100));
                tag(&mut e);
                e.write_image(buf, w, h, color)?
            }
            _ => return encode_tiff::<tiff::encoder::colortype::RGBA8>(buf, w, h, srgb_tag, dpi),
        }
    } else {
        let flat = flatten(rgba, flatten_color);
        let buf = image::RgbImage::from_raw(w, h, flat.data).ok_or_else(|| Error::msg("bad RGB buffer"))?;
        match format {
            Format::Jpeg => {
                let mut e = JpegEncoder::new_with_quality(&mut out, quality.clamp(10, 100));
                tag(&mut e);
                if dpi > 0 {
                    e.set_pixel_density(PixelDensity::dpi(dpi));
                }
                e.write_image(buf.as_raw(), w, h, image::ExtendedColorType::Rgb8)?
            }
            _ => DynamicImage::ImageRgb8(buf).write_to(&mut out, image::ImageFormat::Bmp)?,
        }
    }
    let mut bytes = out.into_inner();
    if format == Format::Png && dpi > 0 {
        png_density(&mut bytes, dpi);
    }
    Ok(bytes)
}

/// Write the print resolution in an encoded PNG: a `pHYs` chunk (pixels per metre) right after the header chunk,
/// which the format allows anywhere before the picture data.
fn png_density(png: &mut Vec<u8>, dpi: u16) {
    // The signature (8 bytes), then IHDR: length, type, 13 bytes of data, CRC.
    let at = 8 + 4 + 4 + 13 + 4;
    if png.get(12..16) != Some(b"IHDR") || png.len() < at {
        return;
    }
    let per_metre = (f64::from(dpi) / 0.0254).round() as u32;
    let mut chunk = Vec::with_capacity(21);
    chunk.extend_from_slice(&9u32.to_be_bytes());
    chunk.extend_from_slice(b"pHYs");
    chunk.extend_from_slice(&per_metre.to_be_bytes());
    chunk.extend_from_slice(&per_metre.to_be_bytes());
    chunk.push(1); // the unit is the metre
    let crc = crc32(&chunk[4..]);
    chunk.extend_from_slice(&crc.to_be_bytes());
    png.splice(at..at, chunk);
}

/// The CRC-32 of PNG chunks (ISO 3309, polynomial 0xEDB88320).
fn crc32(bytes: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in bytes {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = if c & 1 == 1 { 0xEDB8_8320 ^ (c >> 1) } else { c >> 1 };
        }
    }
    !c
}

/// Save 16-bit RGBA as PNG or TIFF (atomically, like [`save_rgba`]).
pub fn save_rgba16(path: &Path, rgba: &Rgba16, format: Format) -> Result<()> {
    save_rgba16_tagged(path, rgba, format, false, 0)
}

/// Like [`save_rgba16`], embedding the sRGB profile with `srgb_tag` and the print resolution `dpi` in a PNG (see
/// [`save_rgba_tagged`]).
pub fn save_rgba16_tagged(path: &Path, rgba: &Rgba16, format: Format, srgb_tag: bool, dpi: u16) -> Result<()> {
    write_atomic(path, &encode_rgba16(rgba, format, srgb_tag, dpi)?)?;
    Ok(())
}

/// The file [`save_rgba16_tagged`] writes, in memory.
pub fn encode_rgba16(rgba: &Rgba16, format: Format, srgb_tag: bool, dpi: u16) -> Result<Vec<u8>> {
    let (w, h) = (rgba.w as u32, rgba.h as u32);
    if format == Format::Tiff {
        return encode_tiff::<tiff::encoder::colortype::RGBA16>(&rgba.data, w, h, srgb_tag, dpi);
    }
    let bytes: Vec<u8> = rgba.data.iter().flat_map(|v| v.to_ne_bytes()).collect();
    let mut out = Cursor::new(Vec::new());
    let tag = |e: &mut dyn ImageEncoder| {
        if srgb_tag {
            let _ = e.set_icc_profile(srgb_profile().to_vec());
        }
    };
    match format {
        Format::Png => {
            let mut e = image::codecs::png::PngEncoder::new(&mut out);
            tag(&mut e);
            e.write_image(&bytes, w, h, image::ExtendedColorType::Rgba16)?
        }
        _ => return Err(Error::msg("16-bit output needs PNG or TIFF")),
    }
    let mut bytes = out.into_inner();
    if format == Format::Png && dpi > 0 {
        png_density(&mut bytes, dpi);
    }
    Ok(bytes)
}

/// A TIFF compressed without loss (Deflate, with the horizontal predictor that makes photos compress better), with
/// the sRGB profile and the print resolution when asked. `data` holds the samples of the colour type `C`.
fn encode_tiff<C: tiff::encoder::colortype::ColorType>(data: &[C::Inner], w: u32, h: u32, srgb_tag: bool, dpi: u16) -> Result<Vec<u8>>
where
    [C::Inner]: tiff::encoder::TiffValue,
{
    use tiff::encoder::{Compression, DeflateLevel, Predictor, Rational, TiffEncoder};
    let failed = |e: tiff::TiffError| Error::msg(format!("TIFF encoding failed: {e}"));
    let mut out = Cursor::new(Vec::new());
    let mut encoder = TiffEncoder::new(&mut out)
        .map_err(failed)?
        .with_compression(Compression::Deflate(DeflateLevel::Balanced))
        .with_predictor(Predictor::Horizontal);
    let mut image = encoder.new_image::<C>(w, h).map_err(failed)?;
    if srgb_tag {
        image.encoder().write_tag(tiff::tags::Tag::IccProfile, srgb_profile()).map_err(failed)?;
    }
    if dpi > 0 {
        image.resolution(tiff::tags::ResolutionUnit::Inch, Rational { n: u32::from(dpi), d: 1 });
    }
    image.write_data(data).map_err(failed)?;
    Ok(out.into_inner())
}

/// Save a mask as a grey PNG, atomically like [`save_rgba`].
pub fn save_mask_png(path: &Path, mask: &crate::types::Mask) -> Result<()> {
    if mask.data.len() != mask.w * mask.h {
        return Err(Error::msg("bad mask buffer"));
    }
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out).write_image(&mask.data, mask.w as u32, mask.h as u32, image::ExtendedColorType::L8)?;
    write_atomic(path, &out)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_roundtrip_keeps_alpha_and_jpeg_flattens() {
        let dir = std::env::temp_dir().join(format!("osc-io-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut rgba = Rgba::new(4, 2);
        for (i, p) in rgba.data.chunks_exact_mut(4).enumerate() {
            p.copy_from_slice(&[200, 100, 50, if i % 2 == 0 { 255 } else { 0 }]);
        }
        let png = dir.join("a.png");
        save_rgba(&png, &rgba, Format::Png, 95, [255; 3]).unwrap();
        let back = image::open(&png).unwrap().to_rgba8();
        assert_eq!(back.get_pixel(0, 0).0, [200, 100, 50, 255]);
        assert_eq!(back.get_pixel(1, 0).0[3], 0);
        let jpg = dir.join("a.jpg");
        save_rgba(&jpg, &rgba, Format::Jpeg, 95, [255; 3]).unwrap();
        let j = load_image(&jpg).unwrap();
        assert!(j.data[3] > 240 && j.data[4] > 240); // transparent pixel became ~white
        std::fs::remove_dir_all(dir).ok();
    }

    fn png_with_profile(path: &Path, pixels: &[[u8; 3]], profile: Option<Vec<u8>>) {
        let mut out = Vec::new();
        let mut e = image::codecs::png::PngEncoder::new(&mut out);
        if let Some(p) = profile {
            e.set_icc_profile(p).unwrap();
        }
        let raw: Vec<u8> = pixels.iter().flatten().copied().collect();
        e.write_image(&raw, pixels.len() as u32, 1, image::ExtendedColorType::Rgb8).unwrap();
        std::fs::write(path, out).unwrap();
    }

    #[test]
    fn colours_are_converted_from_the_embedded_profile_to_srgb() {
        let dir = std::env::temp_dir().join(format!("osc-icc-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pixels = [[128, 128, 128], [200, 100, 50]];
        let p3 = moxcms::ColorProfile::new_display_p3().encode().unwrap();
        let srgb = moxcms::ColorProfile::new_srgb().encode().unwrap();

        png_with_profile(&dir.join("p3.png"), &pixels, Some(p3));
        let loaded = load_image_deep(&dir.join("p3.png")).unwrap();
        assert!(loaded.converted);
        let (grey, colour) = (&loaded.image.data[..3], &loaded.image.data[3..6]);
        assert!(grey.iter().all(|&v| v.abs_diff(128) <= 2), "a neutral grey stays grey: {grey:?}");
        assert!(colour[0] > 205 && colour[1] < 95, "a Display P3 colour is more saturated in sRGB: {colour:?}");
        // A profile that is called sRGB but is not (Display P3 under that name) is still converted.
        let mut misnamed = moxcms::ColorProfile::new_display_p3();
        misnamed.description = Some(moxcms::ProfileText::PlainString("sRGB IEC61966-2.1".into()));
        png_with_profile(&dir.join("misnamed.png"), &pixels, Some(misnamed.encode().unwrap()));
        assert!(load_image_deep(&dir.join("misnamed.png")).unwrap().converted, "judged by what it does, not by its name");

        // No profile, or an sRGB one (whatever its name): the pixels are what the file says.
        let mut renamed = moxcms::ColorProfile::new_srgb();
        renamed.description = Some(moxcms::ProfileText::PlainString("Camera standard".into()));
        png_with_profile(&dir.join("none.png"), &pixels, None);
        png_with_profile(&dir.join("srgb.png"), &pixels, Some(srgb));
        png_with_profile(&dir.join("renamed.png"), &pixels, Some(renamed.encode().unwrap()));
        for name in ["none.png", "srgb.png", "renamed.png"] {
            let l = load_image_deep(&dir.join(name)).unwrap();
            assert!(!l.converted, "{name}");
            assert_eq!(l.image.data, vec![128, 128, 128, 200, 100, 50], "{name}");
        }
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_picture_that_is_already_cut_out_keeps_its_transparency() {
        let dir = std::env::temp_dir().join(format!("osc-alpha-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut rgba = Rgba::new(4, 2);
        for (i, p) in rgba.data.chunks_exact_mut(4).enumerate() {
            p.copy_from_slice(&[10, 20, 30, [0, 60, 200, 255][i % 4]]);
        }
        save_rgba(&dir.join("cut.png"), &rgba, Format::Png, 95, [255; 3]).unwrap();
        let loaded = load_image_deep(&dir.join("cut.png")).unwrap();
        let alpha = loaded.alpha.expect("the transparency is kept");
        assert_eq!((alpha.w, alpha.h), (4, 2));
        assert_eq!(alpha.data, vec![0, 60, 200, 255, 0, 60, 200, 255]);
        assert_eq!(&loaded.image.data[3..6], &[10, 20, 30], "the colours are still there");
        // An alpha channel with nothing transparent in it is not a cut-out.
        rgba.data.chunks_exact_mut(4).for_each(|p| p[3] = 255);
        save_rgba(&dir.join("opaque.png"), &rgba, Format::Png, 95, [255; 3]).unwrap();
        assert!(load_image_deep(&dir.join("opaque.png")).unwrap().alpha.is_none());
        save_rgba(&dir.join("plain.jpg"), &rgba, Format::Jpeg, 90, [255; 3]).unwrap();
        assert!(load_image_deep(&dir.join("plain.jpg")).unwrap().alpha.is_none());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn exports_can_carry_the_srgb_profile() {
        let dir = std::env::temp_dir().join(format!("osc-tag-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rgba = Rgba::new(3, 3);
        let profile_of = |name: &str| {
            let mut reader = ImageReader::open(dir.join(name)).unwrap().with_guessed_format().unwrap();
            reader.no_limits();
            reader.into_decoder().unwrap().icc_profile().unwrap()
        };
        for (name, format) in [("t.png", Format::Png), ("t.jpg", Format::Jpeg), ("t.webp", Format::Webp)] {
            save_rgba_tagged(&dir.join(name), &rgba, format, 100, [255; 3], true, 0).unwrap(); // 100: WebP stays lossless
            assert_eq!(profile_of(name).as_deref(), Some(srgb_profile()), "{name}");
        }
        // The TIFF decoder of the `image` crate does not hand the profile back: look for it in the file.
        save_rgba_tagged(&dir.join("t.tiff"), &rgba, Format::Tiff, 90, [255; 3], true, 0).unwrap();
        let tiff = std::fs::read(dir.join("t.tiff")).unwrap();
        assert!(tiff.windows(srgb_profile().len()).any(|w| w == srgb_profile()), "the profile is stored in the TIFF");
        save_rgba(&dir.join("plain.png"), &rgba, Format::Png, 90, [255; 3]).unwrap();
        assert!(profile_of("plain.png").is_none());
        let deep = Rgba16 { w: 2, h: 2, data: vec![1000; 16] };
        save_rgba16_tagged(&dir.join("d.png"), &deep, Format::Png, true, 0).unwrap();
        assert_eq!(profile_of("d.png").as_deref(), Some(srgb_profile()));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_file_size_is_reached_with_the_highest_quality_that_fits() {
        let (w, h) = (96usize, 64usize);
        let mut rgba = Rgba::new(w, h);
        for (i, p) in rgba.data.chunks_exact_mut(4).enumerate() {
            let v = ((i * 7919) % 251) as u8; // noise: the quality matters for the size
            p.copy_from_slice(&[v, v.wrapping_mul(3), 255 - v, 255]);
        }
        for format in [Format::Jpeg, Format::Webp] {
            let big = encode_rgba(&rgba, format, 95, [255; 3], false, 0).unwrap().len() as u64;
            let small = encode_rgba(&rgba, format, 10, [255; 3], false, 0).unwrap().len() as u64;
            let limit = (big + small) / 2;
            let fitted = encode_rgba_within(&rgba, format, limit, [255; 3], false, 0).unwrap();
            assert!(fitted.len() as u64 <= limit, "{format:?}: {} > {limit}", fitted.len());
            assert!(fitted.len() as u64 > small, "{format:?}: not the lowest quality when a higher one fits");
            assert!(encode_rgba_within(&rgba, format, small / 2, [255; 3], false, 0).is_err(), "{format:?}: cannot fit");
        }
        assert!(encode_rgba_within(&rgba, Format::Png, 1_000_000, [255; 3], false, 0).is_err(), "no quality in PNG");
    }

    #[test]
    fn a_tiff_is_compressed_without_loss_and_carries_the_resolution() {
        // A photo-like gradient: what the horizontal predictor and Deflate are for.
        let (w, h) = (64usize, 48usize);
        let mut rgba = Rgba::new(w, h);
        for (i, p) in rgba.data.chunks_exact_mut(4).enumerate() {
            let (x, y) = (i % w, i / w);
            p.copy_from_slice(&[(x * 3) as u8, (y * 4) as u8, 120, if x < 8 { 0 } else { 255 }]);
        }
        let tiff = encode_rgba(&rgba, Format::Tiff, 90, [255; 3], true, 300).unwrap();
        assert!(tiff.len() < w * h * 4 / 2, "compressed: {} bytes for {} of samples", tiff.len(), w * h * 4);
        let back = load_image_bytes(&tiff).unwrap();
        assert_eq!(&back.image.data[..], &rgba.data.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect::<Vec<_>>()[..], "no loss");
        assert_eq!(back.alpha.map(|a| a.data[0]), Some(0));
        assert!(tiff.windows(srgb_profile().len()).any(|x| x == srgb_profile()), "the profile");
        let mut decoder = tiff::decoder::Decoder::new(Cursor::new(&tiff)).unwrap();
        assert_eq!(decoder.get_tag(tiff::tags::Tag::XResolution).unwrap(), tiff::decoder::ifd::Value::Rational(300, 1));
        assert_eq!(decoder.get_tag_u32(tiff::tags::Tag::ResolutionUnit).unwrap(), 2, "inches");
        let deep = Rgba16 { w: 3, h: 2, data: (0..24).map(|v| v * 2000).collect() };
        let back = load_image_bytes(&encode_rgba16(&deep, Format::Tiff, false, 0).unwrap()).unwrap();
        assert_eq!(back.deep.map(|d| d.data[3]), Some(8000), "16-bit samples survive");
    }

    #[test]
    fn jpeg_xl_pictures_are_read() {
        use zune_core::bit_depth::BitDepth;
        use zune_core::colorspace::ColorSpace;
        use zune_core::options::EncoderOptions;
        let (w, h) = (5usize, 3usize);
        let pixels: Vec<u8> = (0..w * h * 3).map(|i| (i * 13 % 256) as u8).collect();
        let jxl =
            zune_jpegxl::JxlSimpleEncoder::new(&pixels, EncoderOptions::new(w, h, ColorSpace::RGB, BitDepth::Eight)).encode().unwrap();
        let back = load_image_bytes(&jxl).unwrap();
        assert_eq!((back.image.w, back.image.h), (w, h));
        assert_eq!(back.image.data, pixels, "lossless");
        let dir = std::env::temp_dir().join(format!("osc-jxl-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.jxl"), &jxl).unwrap();
        assert_eq!(load_image(&dir.join("a.jxl")).unwrap().data, pixels, "from a file too");
        assert!(IMAGE_EXTENSIONS.contains(&"jxl"));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_picture_is_read_and_written_in_memory_as_from_a_file() {
        let mut rgba = Rgba::new(3, 2);
        rgba.data
            .chunks_exact_mut(4)
            .enumerate()
            .for_each(|(i, p)| p.copy_from_slice(&[10 * i as u8, 50, 90, if i == 0 { 0 } else { 255 }]));
        let png = encode_rgba(&rgba, Format::Png, 95, [255; 3], false, 0).unwrap();
        let back = load_image_bytes(&png).unwrap();
        assert_eq!((back.image.w, back.image.h), (3, 2));
        assert_eq!(&back.image.data[3..6], &[10, 50, 90]);
        assert_eq!(back.alpha.map(|a| a.data[0]), Some(0), "the transparency is read too");
        assert!(load_image_bytes(b"not a picture").is_err());
        let deep = encode_rgba16(&Rgba16 { w: 1, h: 1, data: vec![65535, 0, 0, 65535] }, Format::Png, false, 0).unwrap();
        assert!(load_image_bytes(&deep).unwrap().deep.is_some(), "16-bit stays 16-bit");
    }

    #[test]
    fn exports_can_carry_the_print_resolution() {
        assert_eq!(crc32(b"IEND"), 0xAE42_6082, "the CRC every PNG ends with");
        let dir = std::env::temp_dir().join(format!("osc-dpi-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rgba = Rgba::new(3, 2);
        // pHYs: 300 dpi is 11811 pixels per metre, in both directions, unit 1 (metre).
        let phys = |bytes: &[u8]| {
            let i = bytes.windows(4).position(|w| w == b"pHYs")?;
            Some((
                u32::from_be_bytes(bytes[i + 4..i + 8].try_into().unwrap()),
                u32::from_be_bytes(bytes[i + 8..i + 12].try_into().unwrap()),
                bytes[i + 12],
            ))
        };
        save_rgba_tagged(&dir.join("a.png"), &rgba, Format::Png, 95, [255; 3], true, 300).unwrap();
        let png = std::fs::read(dir.join("a.png")).unwrap();
        assert_eq!(phys(&png), Some((11811, 11811, 1)));
        // The decoder checks every CRC and still finds the profile and the pixels.
        let mut reader = ImageReader::open(dir.join("a.png")).unwrap().with_guessed_format().unwrap();
        reader.no_limits();
        assert_eq!(reader.into_decoder().unwrap().icc_profile().unwrap().as_deref(), Some(srgb_profile()));
        assert_eq!(image::open(dir.join("a.png")).unwrap().to_rgba8().dimensions(), (3, 2));
        save_rgba16_tagged(&dir.join("d.png"), &Rgba16 { w: 2, h: 2, data: vec![1000; 16] }, Format::Png, false, 72).unwrap();
        let deep = std::fs::read(dir.join("d.png")).unwrap();
        assert_eq!(phys(&deep), Some((2835, 2835, 1)));
        assert!(image::open(dir.join("d.png")).is_ok());
        // JPEG: the JFIF header right after the start marker, units 1 (dots per inch), then the two densities.
        save_rgba_tagged(&dir.join("a.jpg"), &rgba, Format::Jpeg, 90, [255; 3], false, 300).unwrap();
        let jpg = std::fs::read(dir.join("a.jpg")).unwrap();
        assert_eq!(&jpg[6..11], b"JFIF\0");
        assert_eq!((jpg[13], u16::from_be_bytes([jpg[14], jpg[15]]), u16::from_be_bytes([jpg[16], jpg[17]])), (1, 300, 300));
        // Without a resolution, nothing is written.
        save_rgba(&dir.join("plain.png"), &rgba, Format::Png, 95, [255; 3]).unwrap();
        assert_eq!(phys(&std::fs::read(dir.join("plain.png")).unwrap()), None);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_gif_is_opened_and_listed_with_the_other_pictures() {
        let dir = std::env::temp_dir().join(format!("osc-gif-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.gif");
        let mut frame = image::RgbaImage::new(6, 4);
        frame.pixels_mut().for_each(|p| *p = image::Rgba([250, 10, 10, 255]));
        image::codecs::gif::GifEncoder::new(std::fs::File::create(&file).unwrap()).encode_frame(image::Frame::new(frame)).unwrap();
        let img = load_image(&file).unwrap();
        assert_eq!((img.w, img.h), (6, 4));
        assert!(img.data[0] > 200 && img.data[1] < 60, "the colour survives the palette");
        assert!(IMAGE_EXTENSIONS.contains(&"gif"));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn webp_is_lossy_below_100_and_lossless_at_100_and_avif_is_written() {
        let dir = std::env::temp_dir().join(format!("osc-lossy-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // A noisy picture with a transparent half: lossy files are smaller, the transparency stays exact.
        let mut rgba = Rgba::new(64, 64);
        let mut seed = 7u32;
        for (i, p) in rgba.data.chunks_exact_mut(4).enumerate() {
            seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
            p.copy_from_slice(&[(seed >> 24) as u8, (seed >> 16) as u8, (seed >> 8) as u8, if i % 64 < 32 { 255 } else { 0 }]);
        }
        let size = |name: &str, q: u8| {
            save_rgba(&dir.join(name), &rgba, Format::from_path(Path::new(name)).unwrap(), q, [255; 3]).unwrap();
            std::fs::metadata(dir.join(name)).unwrap().len()
        };
        let (lossless, lossy) = (size("a.webp", 100), size("b.webp", 60));
        assert!(lossy < lossless, "{lossy} < {lossless}");
        let back = image::open(dir.join("b.webp")).unwrap().to_rgba8();
        assert_eq!((back.get_pixel(0, 0).0[3], back.get_pixel(40, 0).0[3]), (255, 0), "the transparency is kept exact");
        let exact = image::open(dir.join("a.webp")).unwrap().to_rgba8();
        assert_eq!(exact.get_pixel(3, 3).0[..3], rgba.data[(3 * 64 + 3) * 4..][..3], "100 is lossless");
        assert!(size("c.avif", 60) > 0);
        let head = std::fs::read(dir.join("c.avif")).unwrap();
        assert_eq!(&head[4..12], b"ftypavif", "an AVIF container");
        assert_eq!(Format::from_path(Path::new("x.AVIF")), Some(Format::Avif));
        assert!(Format::Avif.supports_alpha() && !IMAGE_EXTENSIONS.contains(&"avif"), "written, not read");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_webp_too_wide_for_the_format_is_an_error_not_a_crash() {
        let dir = std::env::temp_dir().join(format!("osc-webp-wide-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let wide = Rgba::new(WEBP_MAX_SIDE + 1, 2);
        for q in [60, 100] {
            let err = save_rgba(&dir.join("w.webp"), &wide, Format::Webp, q, [255; 3]).unwrap_err().to_string();
            assert!(err.contains("16383"), "quality {q}: {err}");
        }
        assert!(!dir.join("w.webp").exists());
        save_rgba(&dir.join("ok.webp"), &Rgba::new(WEBP_MAX_SIDE, 2), Format::Webp, 60, [255; 3]).unwrap();
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn format_detection() {
        assert_eq!(Format::from_path(Path::new("x.JPEG")), Some(Format::Jpeg));
        assert_eq!(Format::from_path(Path::new("x.txt")), None);
        assert!(!Format::Jpeg.supports_alpha() && Format::Png.supports_alpha());
    }

    #[test]
    fn atomic_write_replaces_the_file_and_leaves_nothing_behind() {
        let dir = std::env::temp_dir().join(format!("osc-atomic-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.json");
        write_atomic(&file, b"first").unwrap();
        write_atomic(&file, b"second").unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"second");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no temporary file is left");
        // A folder that does not exist is an error, not a silent loss.
        assert!(write_atomic(&dir.join("missing").join("b.json"), b"x").is_err());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_write_cut_by_closing_leaves_no_temporary_file() {
        let dir = std::env::temp_dir().join(format!("osc-atomic-close-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("big.png");
        let started = std::sync::Arc::new(std::sync::Barrier::new(2));
        let go = started.clone();
        let writer = {
            let file = file.clone();
            std::thread::spawn(move || {
                write_atomic_with(&file, |out| {
                    std::io::Write::write_all(out, b"half of it")?;
                    std::io::Write::flush(out)?;
                    go.wait();
                    std::thread::sleep(std::time::Duration::from_millis(200));
                    std::io::Write::write_all(out, b" and the rest")
                })
            })
        };
        started.wait();
        remove_unfinished(|p| p.starts_with(&dir)); // the application closes now (the other tests write too)
        let _ = writer.join().unwrap(); // the write may fail or finish: it must not leave its temporary file behind
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name()).filter(|n| n != "big.png").collect();
        assert!(left.is_empty(), "{left:?}");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn two_writes_of_the_same_file_at_once_never_mix() {
        let dir = std::env::temp_dir().join(format!("osc-atomic-race-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("out.bin");
        // Each write comes in pieces with pauses, as a big encoder output does: two of them overlap for sure.
        let slow = |v: u8| {
            move |out: &mut std::io::BufWriter<std::fs::File>| {
                for _ in 0..8 {
                    std::io::Write::write_all(out, &[v; 1 << 12])?;
                    std::io::Write::flush(out)?;
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                Ok(())
            }
        };
        for _ in 0..3 {
            std::thread::scope(|s| {
                let f = &file;
                let (ra, rb) = (s.spawn(move || write_atomic_with(f, slow(1))), s.spawn(move || write_atomic_with(f, slow(2))));
                // Replacing a file another thread just replaced may be refused on Windows; it must never be mixed.
                let _ = (ra.join().unwrap(), rb.join().unwrap());
            });
            let got = std::fs::read(&file).unwrap();
            assert!(got.len() == 8 << 12 && (got.iter().all(|&v| v == 1) || got.iter().all(|&v| v == 2)), "never a mix");
        }
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no temporary file is left");
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_failed_export_keeps_the_previous_file_and_leaves_no_temporary_file() {
        let dir = std::env::temp_dir().join(format!("osc-save-atomic-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("out.png");
        std::fs::write(&file, b"previous export").unwrap();
        // A buffer whose length does not match its size cannot be encoded.
        let broken = Rgba { w: 4, h: 4, data: vec![0; 3] };
        assert!(save_rgba(&file, &broken, Format::Png, 95, [255; 3]).is_err());
        assert!(save_rgba(&file, &broken, Format::Jpeg, 95, [255; 3]).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"previous export", "the old file is untouched");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no temporary file is left");
        // A good export replaces it, in every format that is written.
        let ok = Rgba::new(3, 3);
        for (name, f) in
            [("a.png", Format::Png), ("a.webp", Format::Webp), ("a.tiff", Format::Tiff), ("a.jpg", Format::Jpeg), ("a.bmp", Format::Bmp)]
        {
            save_rgba(&dir.join(name), &ok, f, 90, [255; 3]).unwrap();
            assert_eq!(load_image(&dir.join(name)).unwrap().w, 3, "{name}");
        }
        let deep = Rgba16 { w: 2, h: 2, data: vec![40_000; 16] };
        save_rgba16(&dir.join("d.png"), &deep, Format::Png).unwrap();
        assert!(load_image_deep(&dir.join("d.png")).unwrap().deep.is_some());
        assert!(save_rgba16(&dir.join("d.bmp"), &deep, Format::Bmp).is_err());
        assert!(!dir.join("d.bmp").exists());
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_picture_is_accepted_only_if_it_fits_the_memory() {
        let gb = 1024;
        // 8K on a machine that allows 2 GB and has 6 GB free: about 760 MB.
        assert!(open_verdict(7680, 4320, Some(2 * gb), Some(6 * gb)).is_ok());
        // 100 megapixels need about 2.3 GB: over a 2 GB budget, fine under a 4 GB one.
        let over = open_verdict(10_000, 10_000, Some(2 * gb), Some(32 * gb)).unwrap_err().to_string();
        assert!(over.contains("2288 MB") && over.contains("2048 MB"), "{over}");
        assert!(open_verdict(10_000, 10_000, Some(4 * gb), Some(32 * gb)).is_ok());
        // Enough budget but not enough free memory.
        let busy = open_verdict(7680, 4320, Some(8 * gb), Some(300)).unwrap_err().to_string();
        assert!(busy.contains("free memory"), "{busy}");
        // Nothing known about the machine: only the absolute limit applies.
        assert!(open_verdict(20_000, 20_000, None, None).is_ok());
        assert!(open_verdict(30_000, 30_000, None, None).is_err(), "900 megapixels is not believable");
        assert!(open_verdict(0, 5, None, None).is_err());
        assert_eq!(open_cost_mb(1000, 1000), 22);
    }

    #[test]
    fn a_mask_is_saved_atomically() {
        let dir = std::env::temp_dir().join(format!("osc-mask-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("m.png");
        std::fs::write(&file, b"previous").unwrap();
        assert!(save_mask_png(&file, &Mask { w: 3, h: 3, data: vec![0; 2] }).is_err());
        assert_eq!(std::fs::read(&file).unwrap(), b"previous", "a failure keeps the old file");
        save_mask_png(&file, &Mask::filled(3, 2, 200)).unwrap();
        assert_eq!(image::open(&file).unwrap().to_luma8().get_pixel(2, 1).0[0], 200);
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn the_decoders_may_allocate_up_to_the_budget_and_no_more() {
        assert_eq!(decode_alloc_limit(Some(4096)), 4096 << 20);
        assert_eq!(decode_alloc_limit(Some(100)), 512 << 20, "never below the decoder's default");
        assert_eq!(decode_alloc_limit(None), 16 << 30);
    }

    #[test]
    fn work_is_refused_over_the_budget_or_the_free_memory() {
        assert!(work_verdict("x", 500, Some(1000), Some(2000), Some(4000)).is_ok());
        let over = work_verdict("this export", 1500, Some(1000), Some(2000), Some(9000)).unwrap_err().to_string();
        assert!(over.contains("1500 MB") && over.contains("2000 MB"), "{over}");
        let busy = work_verdict("this export", 1500, Some(100), Some(8000), Some(1000)).unwrap_err().to_string();
        assert!(busy.contains("free memory"), "{busy}");
        assert!(work_verdict("x", 1 << 30, None, None, None).is_ok(), "nothing known: allowed");
    }

    #[test]
    fn a_header_that_claims_a_huge_picture_is_refused_before_decoding() {
        // A PNG that only claims 30 000 x 30 000 pixels: its header is enough to be refused, nothing is allocated.
        fn chunk(kind: &[u8; 4], data: &[u8]) -> Vec<u8> {
            let mut crc = 0xFFFF_FFFFu32;
            for &b in kind.iter().chain(data) {
                crc ^= b as u32;
                for _ in 0..8 {
                    crc = if crc & 1 == 1 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
                }
            }
            let mut v = (data.len() as u32).to_be_bytes().to_vec();
            v.extend_from_slice(kind);
            v.extend_from_slice(data);
            v.extend_from_slice(&(!crc).to_be_bytes());
            v
        }
        let mut ihdr = Vec::new();
        ihdr.extend_from_slice(&30_000u32.to_be_bytes());
        ihdr.extend_from_slice(&30_000u32.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]); // 8 bits, RGB
        let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
        png.extend(chunk(b"IHDR", &ihdr));
        png.extend(chunk(b"IDAT", &[0x78, 0x9C, 0x03, 0x00, 0x00, 0x00, 0x00, 0x01]));
        png.extend(chunk(b"IEND", &[]));
        let file = std::env::temp_dir().join(format!("osc-huge-{}.png", std::process::id()));
        std::fs::write(&file, png).unwrap();
        let err = load_image_deep(&file).err().expect("refused").to_string();
        std::fs::remove_file(&file).ok();
        assert!(err.contains("30000 x 30000") && err.contains("megapixels"), "{err}");
    }
}
