//! Turns a picture into a WhatsApp sticker: a square crop scaled to 512
//! pixels, encoded as a still WebP under WhatsApp's 100 KB limit, with the
//! chosen emojis in its metadata.

use crate::model::StickerCrop;

/// WhatsApp's sticker side, in pixels.
pub const SIDE: u32 = 512;
/// WhatsApp rejects still stickers larger than this.
const LIMIT: usize = 100 * 1024;

/// Only the selected local video can be read. Cap duration, frame rate, size and runtime.
pub fn animated(
    path: &std::path::Path,
    dir: &std::path::Path,
) -> Result<std::path::PathBuf, String> {
    use std::process::{Command, Stdio};
    let format = match path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "mp4" | "mov" => "mov",
        "webm" => "matroska",
        "gif" => "gif",
        _ => return Err("Choose an MP4, MOV, WebM or GIF".into()),
    };
    let work = tempfile::tempdir().map_err(|e| e.to_string())?;
    let output = work.path().join("sticker.webp");
    for (fps, quality) in [(12, "65"), (8, "35"), (5, "20")] {
        let filter = format!(
            "fps={fps},scale=512:512:force_original_aspect_ratio=decrease,format=yuva420p,pad=512:512:(ow-iw)/2:(oh-ih)/2:color=black@0"
        );
        let mut child = Command::new("ffmpeg")
            .args([
                "-nostdin",
                "-v",
                "error",
                "-y",
                "-protocol_whitelist",
                "file",
                "-f",
                format,
                "-i",
            ])
            .arg(path)
            .args([
                "-t",
                "3",
                "-an",
                "-vf",
                &filter,
                "-c:v",
                "libwebp_anim",
                "-loop",
                "0",
                "-quality",
                quality,
                "-fs",
                "524288",
            ])
            .arg(&output)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|_| "Animated stickers require FFmpeg".to_owned())?;
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => break,
                Ok(Some(_)) => return Err("Could not decode this video or GIF".into()),
                Ok(None) if std::time::Instant::now() < deadline => {
                    std::thread::sleep(std::time::Duration::from_millis(40))
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err("Sticker conversion timed out".into());
                }
            }
        }
        let bytes = std::fs::read(&output).map_err(|e| e.to_string())?;
        if bytes.len() > 500 * 1024 {
            continue;
        }
        if !image::codecs::webp::WebPDecoder::new(std::io::Cursor::new(&bytes))
            .is_ok_and(|d| d.has_animation())
        {
            return Err("Choose a clip with more than one frame".into());
        }
        std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        let dest = dir.join(format!(
            "{}.webp",
            super::sticker_store::content_hash(&bytes)
        ));
        let mut temp = tempfile::NamedTempFile::new_in(dir).map_err(|e| e.to_string())?;
        std::io::Write::write_all(&mut temp, &bytes).map_err(|e| e.to_string())?;
        temp.persist(&dest).map_err(|e| e.to_string())?;
        return Ok(dest);
    }
    Err("Choose a shorter clip for a sticker under 500 KB".into())
}

/// A picture's size and whether it has any transparent pixel.
pub fn inspect(bytes: &[u8]) -> Result<(u32, u32, bool), String> {
    let picture = crate::bounded_image::decode_photo(bytes)
        .map_err(|error| format!("This picture could not be read: {error}"))?;
    let transparent =
        picture.color().has_alpha() && picture.to_rgba8().pixels().any(|pixel| pixel[3] < 255);
    Ok((picture.width(), picture.height(), transparent))
}

/// Makes the sticker. Without `transparent`, see-through areas become white.
pub fn make(
    bytes: &[u8],
    crop: StickerCrop,
    transparent: bool,
    emojis: &[String],
) -> Result<Vec<u8>, String> {
    let picture = crate::bounded_image::decode_photo(bytes)
        .map_err(|error| format!("This picture could not be read: {error}"))?
        .to_rgba8();
    let crop = crop.clamped(picture.width(), picture.height());
    let square =
        image::imageops::crop_imm(&picture, crop.x, crop.y, crop.side, crop.side).to_image();
    let mut sticker =
        image::imageops::resize(&square, SIDE, SIDE, image::imageops::FilterType::Lanczos3);
    if !transparent {
        for pixel in sticker.pixels_mut() {
            let alpha = f32::from(pixel[3]) / 255.0;
            for channel in 0..3 {
                pixel[channel] =
                    (f32::from(pixel[channel]) * alpha + 255.0 * (1.0 - alpha)).round() as u8;
            }
            pixel[3] = 255;
        }
    }
    let webp = encode(&sticker)?;
    let info = crate::sticker_meta::StickerInfo {
        pack_id: "zapfast".to_owned(),
        pack_name: "ZapFast".to_owned(),
        emojis: emojis.to_vec(),
        ..Default::default()
    };
    Ok(crate::sticker_meta::write(&webp, &info).unwrap_or(webp))
}

/// A lossy still WebP, lowering quality until it fits WhatsApp's limit.
fn encode(sticker: &image::RgbaImage) -> Result<Vec<u8>, String> {
    let mut smallest = Vec::new();
    for quality in [85.0, 70.0, 55.0, 40.0, 25.0] {
        let webp = encode_at(sticker, quality)?;
        if webp.len() <= LIMIT {
            return Ok(webp);
        }
        smallest = webp;
    }
    Ok(smallest)
}

/// One pass of libwebp's simple lossy encoder, which keeps the alpha channel.
fn encode_at(sticker: &image::RgbaImage, quality: f32) -> Result<Vec<u8>, String> {
    let (width, height) = sticker.dimensions();
    let mut output: *mut u8 = std::ptr::null_mut();
    // SAFETY: the buffer holds width * height RGBA pixels with a stride of
    // width * 4, and libwebp allocates `output`, which is copied out and
    // released with WebPFree before returning.
    let bytes = unsafe {
        let size = libwebp_sys::WebPEncodeRGBA(
            sticker.as_raw().as_ptr(),
            width as i32,
            height as i32,
            (width * 4) as i32,
            quality,
            &mut output,
        );
        if output.is_null() {
            return Err("Could not encode the sticker".to_owned());
        }
        let bytes = std::slice::from_raw_parts(output, size).to_vec();
        libwebp_sys::WebPFree(output.cast());
        bytes
    };
    if bytes.is_empty() {
        return Err("Could not encode the sticker".to_owned());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The crop is chosen on the picture as the dialog shows it, upright.
    #[test]
    fn a_sideways_photo_makes_an_upright_sticker() {
        let photo = crate::bounded_image::sideways_jpeg();
        assert_eq!(inspect(&photo), Ok((20, 40, false)));
        let middle = StickerCrop {
            x: 0,
            y: 10,
            side: 20,
        };
        let sticker = make(&photo, middle, false, &[]).expect("made");
        let sticker = image::load_from_memory(&sticker).expect("decodes");
        assert!(crate::bounded_image::is_upright(&sticker));
    }

    fn png(width: u32, height: u32, see_through: bool) -> Vec<u8> {
        use image::ImageEncoder;
        let picture = image::RgbaImage::from_fn(width, height, |x, _| {
            let alpha = if see_through && x < width / 2 { 0 } else { 255 };
            image::Rgba([200, (x % 256) as u8, 40, alpha])
        });
        let mut bytes = Vec::new();
        image::codecs::png::PngEncoder::new(&mut bytes)
            .write_image(&picture, width, height, image::ExtendedColorType::Rgba8)
            .expect("encodes");
        bytes
    }

    #[test]
    fn a_gif_becomes_a_looping_sticker_within_the_size_limit() {
        if std::process::Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_err()
        {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("clip.gif");
        let mut encoder =
            image::codecs::gif::GifEncoder::new(std::fs::File::create(&file).unwrap());
        for c in [0, 120, 240] {
            encoder
                .encode_frame(image::Frame::from_parts(
                    image::RgbaImage::from_pixel(100, 60, image::Rgba([c, 10, 10, 255])),
                    0,
                    0,
                    image::Delay::from_numer_denom_ms(200, 1),
                ))
                .unwrap();
        }
        drop(encoder);
        let output = super::animated(&file, temp.path()).unwrap();
        let bytes = std::fs::read(output).unwrap();
        assert!(bytes.len() <= 500 * 1024);
        let decoder = image::codecs::webp::WebPDecoder::new(std::io::Cursor::new(bytes)).unwrap();
        assert!(decoder.has_animation());
        assert_eq!(image::ImageDecoder::dimensions(&decoder), (512, 512));
    }

    #[test]
    fn a_picture_becomes_a_still_512_pixel_sticker_with_its_emojis() {
        let source = png(800, 600, true);
        assert_eq!(inspect(&source).expect("reads"), (800, 600, true));
        let crop = StickerCrop::centered(800, 600);
        assert_eq!((crop.x, crop.y, crop.side), (100, 0, 600));
        let sticker = make(&source, crop, true, &["🎨".to_owned()]).expect("makes");
        assert!(sticker.len() <= LIMIT);
        let decoder =
            image::codecs::webp::WebPDecoder::new(std::io::Cursor::new(&sticker)).expect("webp");
        assert!(!decoder.has_animation(), "a still sticker");
        let picture = image::load_from_memory(&sticker)
            .expect("decodes")
            .to_rgba8();
        assert_eq!(picture.dimensions(), (SIDE, SIDE));
        assert!(
            picture.get_pixel(5, 256)[3] < 16,
            "the see-through half stays"
        );
        assert_eq!(crate::sticker_meta::emojis(&sticker), vec!["🎨"]);
    }

    #[test]
    fn without_transparency_the_background_turns_white() {
        let source = png(64, 64, true);
        let sticker = make(&source, StickerCrop::centered(64, 64), false, &[]).expect("makes");
        let picture = image::load_from_memory(&sticker)
            .expect("decodes")
            .to_rgba8();
        let corner = picture.get_pixel(5, 256);
        assert_eq!(corner[3], 255);
        assert!(corner[0] > 240 && corner[1] > 240 && corner[2] > 240);
        assert!(!inspect(&png(8, 8, false)).expect("reads").2);
    }
}
