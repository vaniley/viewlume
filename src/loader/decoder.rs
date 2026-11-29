use std::fs;
use std::io::Cursor;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use image::{AnimationDecoder, DynamicImage, ImageFormat};

const MAX_FILE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_IMAGE_PIXELS: u64 = 200_000_000;
const MAX_DECODED_BYTES: u64 = 800 * 1024 * 1024;
const MAX_ANIMATION_FRAMES: usize = 500;

#[derive(Clone)]
pub struct AnimationFrame {
    pub color_image: Arc<egui::ColorImage>,
    pub delay: Duration,
}

#[derive(Clone)]
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub bytes_size: usize,
    pub color_image: Arc<egui::ColorImage>,
    pub animation_frames: Arc<[AnimationFrame]>,
}

enum DecodedSource {
    Static(DynamicImage),
    Animated(Vec<AnimationFrame>),
}

fn read_exif_orientation(file_bytes: &[u8]) -> u32 {
    let mut cursor = Cursor::new(file_bytes);
    let exifreader = exif::Reader::new();
    if let Ok(exif_data) = exifreader.read_from_container(&mut cursor) {
        if let Some(field) = exif_data.get_field(exif::Tag::Orientation, exif::In::PRIMARY) {
            if let Some(val) = field.value.get_uint(0) {
                return val;
            }
        }
    }
    1
}

fn apply_orientation(image: DynamicImage, orientation: u32) -> DynamicImage {
    match orientation {
        2 => image.fliph(),
        3 => image.rotate180(),
        4 => image.flipv(),
        5 => image.rotate90().fliph(),
        6 => image.rotate90(),
        7 => image.rotate270().fliph(),
        8 => image.rotate270(),
        _ => image,
    }
}

fn validate_dimensions(width: u32, height: u32) -> Result<(), String> {
    let pixels = u64::from(width)
        .checked_mul(u64::from(height))
        .ok_or_else(|| "Image dimensions overflow".to_string())?;
    let bytes = pixels
        .checked_mul(4)
        .ok_or_else(|| "Decoded image size overflow".to_string())?;
    if pixels > MAX_IMAGE_PIXELS || bytes > MAX_DECODED_BYTES {
        return Err(format!(
            "Image is too large to open safely ({width}×{height}); limit is {MAX_IMAGE_PIXELS} pixels"
        ));
    }
    Ok(())
}

fn frame_to_color(frame: image::Frame, orientation: u32) -> AnimationFrame {
    let (numerator, denominator) = frame.delay().numer_denom_ms();
    let delay_ms = if denominator == 0 {
        100
    } else {
        (u64::from(numerator) / u64::from(denominator)).max(10)
    };
    let buffer = frame.into_buffer();
    let buffer = if matches!(orientation, 2..=8) {
        apply_orientation(DynamicImage::ImageRgba8(buffer), orientation).to_rgba8()
    } else {
        buffer
    };
    let size = [buffer.width() as usize, buffer.height() as usize];
    AnimationFrame {
        color_image: Arc::new(egui::ColorImage::from_rgba_unmultiplied(
            size,
            buffer.as_raw(),
        )),
        delay: Duration::from_millis(delay_ms),
    }
}

fn next_frame(frames: &mut image::Frames<'_>) -> Result<Option<image::Frame>, String> {
    match frames.next() {
        Some(Ok(frame)) => Ok(Some(frame)),
        Some(Err(error)) => Err(format!("Failed to decode animation: {error}")),
        None => Ok(None),
    }
}

fn decode_frames_with_limits(
    mut frames: image::Frames<'_>,
    orientation: u32,
    max_frames: usize,
    max_decoded_bytes: u64,
) -> Result<Option<DecodedSource>, String> {
    let Some(first_frame) = next_frame(&mut frames)? else {
        return Ok(None);
    };
    validate_dimensions(first_frame.buffer().width(), first_frame.buffer().height())?;

    let Some(second_frame) = next_frame(&mut frames)? else {
        let buffer = first_frame.into_buffer();
        let image = apply_orientation(DynamicImage::ImageRgba8(buffer), orientation);
        return Ok(Some(DecodedSource::Static(image)));
    };
    let second_buf = second_frame.buffer();
    validate_dimensions(second_buf.width(), second_buf.height())?;

    if max_frames < 2 {
        return Err(format!(
            "Animation has too many frames; limit is {max_frames}"
        ));
    }

    let first_bytes = first_frame.buffer().len() as u64;
    let second_bytes = second_frame.buffer().len() as u64;
    let mut decoded_bytes = first_bytes.saturating_add(second_bytes);
    if decoded_bytes > max_decoded_bytes {
        return Err("Animation requires too much decoded memory".to_string());
    }

    let mut decoded = vec![
        frame_to_color(first_frame, orientation),
        frame_to_color(second_frame, orientation),
    ];

    while let Some(frame) = next_frame(&mut frames)? {
        if decoded.len() >= max_frames {
            return Err(format!(
                "Animation has too many frames; limit is {max_frames}"
            ));
        }
        validate_dimensions(frame.buffer().width(), frame.buffer().height())?;
        decoded_bytes = decoded_bytes.saturating_add(frame.buffer().len() as u64);
        if decoded_bytes > max_decoded_bytes {
            return Err("Animation requires too much decoded memory".to_string());
        }
        decoded.push(frame_to_color(frame, orientation));
    }

    Ok(Some(DecodedSource::Animated(decoded)))
}

fn decode_animation_source(
    bytes: &[u8],
    format: ImageFormat,
    orientation: u32,
) -> Result<Option<DecodedSource>, String> {
    let frames = match format {
        ImageFormat::Gif => image::codecs::gif::GifDecoder::new(Cursor::new(bytes))
            .map_err(|error| format!("Failed to decode GIF: {error}"))?
            .into_frames(),
        ImageFormat::WebP => image::codecs::webp::WebPDecoder::new(Cursor::new(bytes))
            .map_err(|error| format!("Failed to decode WebP: {error}"))?
            .into_frames(),
        _ => return Ok(None),
    };
    decode_frames_with_limits(frames, orientation, MAX_ANIMATION_FRAMES, MAX_DECODED_BYTES)
}

fn read_image_source(path: &Path) -> Result<(Vec<u8>, ImageFormat, u32), String> {
    let metadata = fs::metadata(path).map_err(|e| format!("Failed to inspect file: {e}"))?;
    if metadata.len() > MAX_FILE_BYTES {
        return Err(format!(
            "File is too large to open safely ({} MiB); limit is {} MiB",
            metadata.len() / 1024 / 1024,
            MAX_FILE_BYTES / 1024 / 1024
        ));
    }
    let file_bytes = fs::read(path).map_err(|e| format!("Failed to read file: {}", e))?;
    let orientation = read_exif_orientation(&file_bytes);
    let format = ImageFormat::from_path(path)
        .or_else(|_| image::guess_format(&file_bytes))
        .map_err(|error| format!("Unknown or unsupported image format: {error}"))?;
    let (width, height) = image::ImageReader::with_format(Cursor::new(&file_bytes), format)
        .into_dimensions()
        .map_err(|error| format!("Failed to read image dimensions: {error}"))?;
    validate_dimensions(width, height)?;
    Ok((file_bytes, format, orientation))
}

fn decode_static_from_bytes(
    file_bytes: &[u8],
    format: ImageFormat,
    orientation: u32,
) -> Result<DynamicImage, String> {
    // Decode static formats from memory so EXIF orientation can be read from
    // the same byte buffer without a second filesystem read.
    let dyn_img = image::load_from_memory_with_format(file_bytes, format)
        .map_err(|e| format!("Failed to decode image: {}", e))?;
    validate_dimensions(dyn_img.width(), dyn_img.height())?;
    Ok(apply_orientation(dyn_img, orientation))
}

fn decode_static_oriented_image(path: &Path) -> Result<DynamicImage, String> {
    let (file_bytes, format, orientation) = read_image_source(path)?;
    decode_static_from_bytes(&file_bytes, format, orientation)
}

fn decode_oriented_source(path: &Path) -> Result<DecodedSource, String> {
    let (file_bytes, format, orientation) = read_image_source(path)?;
    if let Some(source) = decode_animation_source(&file_bytes, format, orientation)? {
        return Ok(source);
    }
    let image = decode_static_from_bytes(&file_bytes, format, orientation)?;
    Ok(DecodedSource::Static(image))
}

fn into_decoded_static(image: DynamicImage) -> Arc<DecodedImage> {
    let rgba = image.to_rgba8();
    let width = rgba.width();
    let height = rgba.height();
    let raw_bytes = rgba.into_raw();
    let bytes_size = raw_bytes.len();

    let color_image =
        egui::ColorImage::from_rgba_unmultiplied([width as usize, height as usize], &raw_bytes);

    Arc::new(DecodedImage {
        width,
        height,
        bytes_size,
        color_image: Arc::new(color_image),
        animation_frames: Arc::from([]),
    })
}

fn into_decoded_animation(animation_frames: Vec<AnimationFrame>) -> Arc<DecodedImage> {
    let first = Arc::clone(&animation_frames[0].color_image);
    let width = first.size[0] as u32;
    let height = first.size[1] as u32;
    let bytes_size = animation_frames
        .iter()
        .map(|frame| frame.color_image.as_raw().len())
        .sum();

    Arc::new(DecodedImage {
        width,
        height,
        bytes_size,
        color_image: first,
        animation_frames: animation_frames.into(),
    })
}

fn into_decoded(source: DecodedSource) -> Arc<DecodedImage> {
    match source {
        DecodedSource::Static(image) => into_decoded_static(image),
        DecodedSource::Animated(frames) => into_decoded_animation(frames),
    }
}

pub fn decode_full_image(path: &Path) -> Result<Arc<DecodedImage>, String> {
    decode_oriented_source(path).map(into_decoded)
}

pub fn decode_full_image_with_preview<F>(
    path: &Path,
    preview_max_dim: u32,
    on_preview: F,
) -> Result<Arc<DecodedImage>, String>
where
    F: FnOnce(u32, u32, Arc<egui::ColorImage>),
{
    match decode_oriented_source(path)? {
        DecodedSource::Static(image) => {
            let (width, height) = (image.width(), image.height());
            if width.max(height) > preview_max_dim.saturating_mul(2) {
                let preview = image.thumbnail(preview_max_dim, preview_max_dim).to_rgba8();
                let preview_size = [preview.width() as usize, preview.height() as usize];
                let preview = Arc::new(egui::ColorImage::from_rgba_unmultiplied(
                    preview_size,
                    preview.as_raw(),
                ));
                on_preview(width, height, preview);
            }
            Ok(into_decoded_static(image))
        }
        DecodedSource::Animated(frames) => {
            let decoded = into_decoded_animation(frames);
            if decoded.width.max(decoded.height) > preview_max_dim.saturating_mul(2) {
                if let Ok(preview) = generate_thumbnail(&decoded, preview_max_dim) {
                    on_preview(decoded.width, decoded.height, Arc::new(preview));
                }
            }
            Ok(decoded)
        }
    }
}

pub fn decode_thumbnail(path: &Path, max_dim: u32) -> Result<egui::ColorImage, String> {
    let thumbnail = decode_static_oriented_image(path)?
        .thumbnail(max_dim, max_dim)
        .to_rgba8();
    let size = [thumbnail.width() as usize, thumbnail.height() as usize];
    Ok(egui::ColorImage::from_rgba_unmultiplied(
        size,
        thumbnail.as_raw(),
    ))
}

pub fn generate_thumbnail(
    full_image: &DecodedImage,
    max_dim: u32,
) -> Result<egui::ColorImage, String> {
    let (src_w, src_h) = (full_image.width, full_image.height);
    if src_w == 0 || src_h == 0 {
        return Err("Zero dimension image".to_string());
    }

    let scale = (max_dim as f32 / src_w.max(src_h) as f32).min(1.0);
    let dst_w = ((src_w as f32 * scale).round() as u32).max(1);
    let dst_h = ((src_h as f32 * scale).round() as u32).max(1);

    if dst_w == src_w && dst_h == src_h {
        return Ok((*full_image.color_image).clone());
    }

    use fast_image_resize::images::{Image, ImageRef};
    use fast_image_resize::{PixelType, ResizeOptions, Resizer};

    let src_bytes = full_image.color_image.as_raw();
    let src_image = ImageRef::new(src_w, src_h, src_bytes, PixelType::U8x4)
        .map_err(|e| format!("fast_image_resize src error: {:?}", e))?;

    let mut dst_image = Image::new(dst_w, dst_h, PixelType::U8x4);
    let mut resizer = Resizer::new();
    let options = ResizeOptions::new();

    resizer
        .resize(&src_image, &mut dst_image, &options)
        .map_err(|e| format!("Resize error: {:?}", e))?;

    Ok(egui::ColorImage::from_rgba_unmultiplied(
        [dst_w as usize, dst_h as usize],
        dst_image.buffer(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(extension: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "viewlume-decoder-test-{}-{extension}.{extension}",
            std::process::id()
        ))
    }

    #[test]
    fn preview_keeps_full_dimensions_with_a_small_pixel_buffer() {
        let path =
            std::env::temp_dir().join(format!("viewlume-preview-test-{}.png", std::process::id()));
        image::RgbaImage::from_pixel(800, 400, image::Rgba([20, 40, 60, 255]))
            .save(&path)
            .expect("save preview fixture");

        let mut preview_size = None;
        let decoded = decode_full_image_with_preview(&path, 128, |width, height, preview| {
            assert_eq!((width, height), (800, 400));
            preview_size = Some(preview.size);
        })
        .expect("decode image with preview");

        assert_eq!((decoded.width, decoded.height), (800, 400));
        assert_eq!(preview_size, Some([128, 64]));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn rejects_dimensions_that_exceed_the_memory_limit() {
        let error = validate_dimensions(50_000, 50_000).expect_err("must reject huge image");
        assert!(error.contains("too large"));
    }

    #[test]
    fn decodes_multiple_gif_frames_with_delays() {
        use image::codecs::gif::GifEncoder;
        use image::{Delay, Frame};

        let path = temp_path("gif");
        let file = std::fs::File::create(&path).expect("create GIF fixture");
        let mut encoder = GifEncoder::new(file);
        let frames = [egui::Color32::RED, egui::Color32::BLUE].map(|color| {
            let [r, g, b, a] = color.to_array();
            Frame::from_parts(
                image::RgbaImage::from_pixel(2, 2, image::Rgba([r, g, b, a])),
                0,
                0,
                Delay::from_numer_denom_ms(80, 1),
            )
        });
        encoder.encode_frames(frames).expect("encode GIF fixture");
        drop(encoder);

        let decoded = decode_full_image(&path).expect("decode animated GIF");
        assert_eq!(decoded.animation_frames.len(), 2);
        assert_eq!(decoded.animation_frames[0].delay, Duration::from_millis(80));
        assert_eq!(decoded.bytes_size, 2 * 2 * 4 * 2);
        assert!(Arc::ptr_eq(
            &decoded.color_image,
            &decoded.animation_frames[0].color_image
        ));
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn thumbnail_decodes_animated_gif_without_animation_frame_limit() {
        use image::codecs::gif::GifEncoder;
        use image::{Delay, Frame};

        let name = format!("viewlume-anim-thumb-{}.gif", std::process::id());
        let path = std::env::temp_dir().join(name);
        let file = std::fs::File::create(&path).expect("create GIF fixture");
        let mut encoder = GifEncoder::new(file);
        let frames = (0..=MAX_ANIMATION_FRAMES).map(|index| {
            let shade = (index % 256) as u8;
            Frame::from_parts(
                image::RgbaImage::from_pixel(1, 1, image::Rgba([shade, 0, 0, 255])),
                0,
                0,
                Delay::from_numer_denom_ms(20, 1),
            )
        });
        encoder.encode_frames(frames).expect("encode GIF fixture");
        drop(encoder);

        let error = decode_full_image(&path).expect_err("must reject oversized animation");
        assert!(error.contains("too many frames"));

        let thumb = decode_thumbnail(&path, 64).expect("decode animated GIF thumbnail");
        assert_eq!(thumb.size, [1, 1]);
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn decodes_built_in_static_formats() {
        let rgba = DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            3,
            2,
            image::Rgba([20, 80, 160, 255]),
        ));
        for (extension, format) in [
            ("webp", ImageFormat::WebP),
            ("ico", ImageFormat::Ico),
            ("tga", ImageFormat::Tga),
            ("pnm", ImageFormat::Pnm),
        ] {
            let path = temp_path(extension);
            rgba.save_with_format(&path, format)
                .unwrap_or_else(|error| panic!("encode {extension} fixture: {error}"));
            let decoded = decode_full_image(&path)
                .unwrap_or_else(|error| panic!("decode {extension} fixture: {error}"));
            assert_eq!((decoded.width, decoded.height), (3, 2));
            let _ = std::fs::remove_file(path);
        }

        let ff_path = temp_path("ff");
        DynamicImage::ImageRgba16(image::ImageBuffer::from_pixel(
            3,
            2,
            image::Rgba([1000, 2000, 3000, u16::MAX]),
        ))
        .save_with_format(&ff_path, ImageFormat::Farbfeld)
        .expect("encode Farbfeld fixture");
        let decoded = decode_full_image(&ff_path).expect("decode Farbfeld fixture");
        assert_eq!((decoded.width, decoded.height), (3, 2));
        let _ = std::fs::remove_file(ff_path);

        // Minimal 4×4 DXT1 DDS fixture (DDS has no encoder in `image`).
        let dds_path = temp_path("dds");
        let mut dds = Vec::from(*b"DDS ");
        for value in [124_u32, 0x0008_1007, 4, 4, 8, 0, 0] {
            dds.extend_from_slice(&value.to_le_bytes());
        }
        dds.extend_from_slice(&[0; 44]);
        for value in [32_u32, 0x4, 0x3154_5844, 0, 0, 0, 0, 0, 0x1000, 0, 0, 0, 0] {
            dds.extend_from_slice(&value.to_le_bytes());
        }
        dds.extend_from_slice(&[0x00, 0xf8, 0x00, 0x00, 0, 0, 0, 0]);
        std::fs::write(&dds_path, dds).expect("write DDS fixture");
        let decoded = decode_full_image(&dds_path).expect("decode DDS fixture");
        assert_eq!((decoded.width, decoded.height), (4, 4));
        let _ = std::fs::remove_file(dds_path);

        let float_image = DynamicImage::ImageRgb32F(image::Rgb32FImage::from_pixel(
            3,
            2,
            image::Rgb([0.1, 0.4, 0.8]),
        ));
        for (extension, format) in [("hdr", ImageFormat::Hdr), ("exr", ImageFormat::OpenExr)] {
            let path = temp_path(extension);
            float_image
                .save_with_format(&path, format)
                .unwrap_or_else(|error| panic!("encode {extension} fixture: {error}"));
            let decoded = decode_full_image(&path)
                .unwrap_or_else(|error| panic!("decode {extension} fixture: {error}"));
            assert_eq!((decoded.width, decoded.height), (3, 2));
            let _ = std::fs::remove_file(path);
        }
    }
}
