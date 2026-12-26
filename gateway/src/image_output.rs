//! Decode and render an Images API result. The CLI's generated-file limit bounds the input
//! bytes. Separate bounds cover decoded pixels, work in progress and the final encoded bytes.

use std::io::{self, Cursor, Write};
use std::sync::Arc;

use image::codecs::{jpeg::JpegEncoder, png::PngEncoder};
use image::{DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder, ImageReader, RgbaImage};
use tokio::sync::Semaphore;

use crate::image::Image;
use crate::image_work::Lease;

pub const MIN_DIMENSION: u32 = 64;
pub const MAX_DIMENSION: u32 = 4096;
const MAX_SOURCE_DIMENSION: u32 = 8192;
const MAX_PIXELS: u64 = (MAX_DIMENSION as u64).pow(2);
const MAX_DECODE_BYTES: u64 = 128 * 1024 * 1024;

// A single codec may hold several pixel buffers. Keep this limit even if an HTTP client
// disconnects while its blocking job is running.
static RENDERER: Semaphore = Semaphore::const_new(1);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Format {
    Png,
    Jpeg,
    Webp,
}

impl Format {
    pub fn name(self) -> &'static str {
        match self {
            Format::Png => "png",
            Format::Jpeg => "jpeg",
            Format::Webp => "webp",
        }
    }
}

#[derive(Clone, Copy)]
pub struct Settings {
    pub size: Option<(u32, u32)>,
    pub format: Format,
    pub compression: u8,
}

pub struct Rendered {
    pub image: Image,
    pub size: (u32, u32),
}

pub enum Error {
    TooLarge,
    Decode,
    Encode,
}

impl Error {
    pub fn code(&self) -> &'static str {
        match self {
            Self::TooLarge => "image_output_too_large",
            _ => "image_processing_failed",
        }
    }

    pub fn message(&self) -> &'static str {
        match self {
            Self::TooLarge => "the generated image exceeds the pixel budget or --max-image-bytes",
            Self::Decode => "the generated image could not be decoded",
            Self::Encode => "the generated image could not be rendered in the requested form",
        }
    }

    fn decode(error: image::ImageError) -> Self {
        match error {
            image::ImageError::Limits(_) => Self::TooLarge,
            _ => Self::Decode,
        }
    }
}

impl Settings {
    pub async fn render(self, image: Image, lease: Arc<Lease>, live_limit: usize) -> Result<Rendered, Error> {
        let permit = RENDERER.acquire().await.map_err(|_| Error::Encode)?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            self.render_blocking(image, live_limit.min(lease.max_bytes))
        })
        .await
        .map_err(|_| Error::Encode)?
    }

    fn render_blocking(self, image: Image, max_bytes: usize) -> Result<Rendered, Error> {
        let bytes = image.bytes().ok_or(Error::Decode)?;
        if bytes.len() > max_bytes {
            return Err(Error::TooLarge);
        }
        let mut limits = decode_limits(MAX_DECODE_BYTES);
        let mut decoder = open_header(&bytes, limits.clone())?;
        let (width, height) = checked_dimensions(&decoder)?;
        let size = self.size.unwrap_or((width, height));
        limits.reserve(decoder.total_bytes()).map_err(Error::decode)?;
        decoder.set_limits(limits).map_err(Error::decode)?;
        let decoded = DynamicImage::from_decoder(decoder).map_err(Error::decode)?;
        if self.format == Format::Png && image.media_type == "image/png" && size == (width, height) {
            return Ok(Rendered { image, size });
        }
        drop(bytes);
        let has_alpha = decoded.color().has_alpha();
        let mut pixels = decoded.into_rgba8();
        if size != (width, height) {
            pixels = cover(pixels, size)?;
        }
        let encoded = self.encode(pixels, has_alpha, max_bytes)?;
        let image = Image::from_bytes(&encoded).ok_or(Error::Encode)?;
        Ok(Rendered { image, size })
    }

    fn encode(self, mut pixels: RgbaImage, has_alpha: bool, max_bytes: usize) -> Result<Vec<u8>, Error> {
        let (width, height) = pixels.dimensions();
        if self.format == Format::Webp {
            let source =
                webp_rust::ImageBuffer { width: width as usize, height: height as usize, rgba: pixels.into_raw() };
            let config = webp_rust::LossyEncodingConfig {
                quality: f32::from(self.compression),
                method: 1,
                ..Default::default()
            };
            let bytes = webp_rust::encode_lossy_with_config(&source, &config, None).map_err(|_| Error::Encode)?;
            return if bytes.len() <= max_bytes { Ok(bytes) } else { Err(Error::TooLarge) };
        }

        let mut output = BoundedBytes { bytes: Vec::new(), max: max_bytes, exceeded: false };
        let result = if self.format == Format::Png && has_alpha {
            PngEncoder::new(&mut output).write_image(pixels.as_raw(), width, height, ExtendedColorType::Rgba8)
        } else {
            if has_alpha {
                // JPEG has no alpha. Composite translucent pixels onto white before dropping it.
                for pixel in pixels.pixels_mut() {
                    let alpha = u16::from(pixel[3]);
                    for channel in &mut pixel.0[..3] {
                        *channel = ((u16::from(*channel) * alpha + 255 * (255 - alpha) + 127) / 255) as u8;
                    }
                }
            }
            let rgb = DynamicImage::ImageRgba8(pixels).into_rgb8();
            if self.format == Format::Jpeg {
                JpegEncoder::new_with_quality(&mut output, self.compression.max(1)).encode(
                    rgb.as_raw(),
                    width,
                    height,
                    ExtendedColorType::Rgb8,
                )
            } else {
                PngEncoder::new(&mut output).write_image(rgb.as_raw(), width, height, ExtendedColorType::Rgb8)
            }
        };
        if output.exceeded {
            return Err(Error::TooLarge);
        }
        result.map_err(|_| Error::Encode)?;
        Ok(output.bytes)
    }
}

fn decode_limits(max_alloc: u64) -> image::Limits {
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_SOURCE_DIMENSION);
    limits.max_image_height = Some(MAX_SOURCE_DIMENSION);
    limits.max_alloc = Some(max_alloc);
    limits
}

fn open_header(bytes: &[u8], limits: image::Limits) -> Result<impl ImageDecoder + '_, Error> {
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format().map_err(|_| Error::Decode)?;
    reader.limits(limits);
    reader.into_decoder().map_err(Error::decode)
}

fn checked_dimensions(decoder: &impl ImageDecoder) -> Result<(u32, u32), Error> {
    let (width, height) = decoder.dimensions();
    if width == 0 || height == 0 {
        return Err(Error::Decode);
    }
    if u64::from(width) * u64::from(height) > MAX_PIXELS {
        return Err(Error::TooLarge);
    }
    Ok((width, height))
}

/// Checks attachment dimensions without reading pixels. Charge at least an RGBA8 buffer,
/// since a consumer may expand a palette, grayscale image or RGB image to four channels.
pub(crate) fn attachment_bytes(bytes: &[u8]) -> Result<u64, Error> {
    let decoder = open_header(bytes, decode_limits(4 * 1024 * 1024))?;
    let (width, height) = checked_dimensions(&decoder)?;
    let decoded = decoder.total_bytes().max(u64::from(width) * u64::from(height) * 4);
    if decoded > MAX_DECODE_BYTES {
        return Err(Error::TooLarge);
    }
    Ok(decoded)
}

fn cover(source: RgbaImage, (width, height): (u32, u32)) -> Result<RgbaImage, Error> {
    use fast_image_resize::{images::Image, PixelType, ResizeOptions, Resizer};

    let source = Image::from_vec_u8(source.width(), source.height(), source.into_raw(), PixelType::U8x4)
        .map_err(|_| Error::Encode)?;
    let mut target = Image::new(width, height, PixelType::U8x4);
    // Crop in source coordinates and resample directly to the final size. Scaling the whole
    // source first could need an enormous intermediate for extreme aspect ratios.
    let options = ResizeOptions::new().fit_into_destination(None);
    Resizer::new().resize(&source, &mut target, &options).map_err(|_| Error::Encode)?;
    RgbaImage::from_raw(width, height, target.into_vec()).ok_or(Error::Encode)
}

/// The most bytes of one picture in a tool result that AGY 1.6.4 shows the model (8,560 were
/// shown, 15,652 were not). There can be several in one result: 12 were all seen.
const MAX_PIECE_BYTES: usize = 8_000;
/// Each costs the model about 1,100 tokens, whatever its size.
const MAX_PIECES: usize = 16;
const PIECE_SIDE: u32 = 512;
const SMALLEST_SIDE: u32 = 96;
const LONGEST_SIDE: u32 = 1568;

// Its own, so that AGY's pictures do not delay the Images API. The others wait: a model may read
// many pictures at once, and one that goes with a tool result cannot be asked for again.
static AGY_RENDERER: Semaphore = Semaphore::const_new(1);

/// A picture as MCP content AGY shows its model: whole if it is small, else in pieces with a list
/// of where each belongs.
pub(crate) async fn pieces(image: Arc<Image>) -> Result<Vec<serde_json::Value>, &'static str> {
    use serde_json::json;
    const FAILED: &str = "This picture could not be decoded or resized within the gateway's limits. Tell the user.";
    let permit = AGY_RENDERER.acquire().await.map_err(|_| FAILED)?;
    let cut = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        cut_up(&image)
    });
    let Ok(Ok((about, images))) = cut.await else { return Err(FAILED) };
    let about = about.map(|text| json!({"type": "text", "text": text}));
    Ok(about.into_iter().chain(images.iter().map(Image::mcp_block)).collect())
}

fn cut_up(image: &Image) -> Result<(Option<String>, Vec<Image>), Error> {
    let bytes = image.bytes().ok_or(Error::Decode)?;
    let mut limits = decode_limits(MAX_DECODE_BYTES);
    let mut decoder = open_header(&bytes, limits.clone())?;
    let (width, height) = checked_dimensions(&decoder)?;
    let side = width.max(height);
    limits.reserve(decoder.total_bytes()).map_err(Error::decode)?;
    decoder.set_limits(limits).map_err(Error::decode)?;
    let decoded = DynamicImage::from_decoder(decoder).map_err(Error::decode)?;
    if bytes.len() <= MAX_PIECE_BYTES && side <= LONGEST_SIDE && matches!(image.media_type, "image/png" | "image/jpeg")
    {
        return Ok((None, vec![image.clone()]));
    }
    drop(bytes);
    let mut pixels = decoded.into_rgba8();
    for pixel in pixels.pixels_mut() {
        let alpha = u16::from(pixel[3]);
        for channel in &mut pixel.0[..3] {
            *channel = ((u16::from(*channel) * alpha + 255 * (255 - alpha) + 127) / 255) as u8;
        }
        pixel[3] = 255;
    }
    let mut longest = LONGEST_SIDE.min(side);
    loop {
        let scaled = |n: u32| (n * longest / side).max(1);
        let size = (scaled(width), scaled(height));
        let resized;
        let shown = if size == (width, height) {
            &pixels
        } else {
            resized = scale_picture(&pixels, size)?;
            &resized
        };
        match tiles(shown) {
            Ok(out) => {
                let mut about = format!(
                    "[A picture of {width}x{height} pixels, shown at {}x{} in {} pieces that join without gaps. \
                     Take them as one picture. Their places (left, top, width, height), in order:",
                    size.0,
                    size.1,
                    out.len()
                );
                for ((x, y, w, h), _) in &out {
                    about.push_str(&format!(" ({x},{y},{w},{h})"));
                }
                about.push(']');
                return Ok((Some(about), out.into_iter().map(|(_, image)| image).collect()));
            }
            Err(Error::TooLarge) if longest > 1 => longest = longest * 3 / 4,
            Err(error) => return Err(error),
        }
    }
}

fn scale_picture(source: &RgbaImage, (width, height): (u32, u32)) -> Result<RgbaImage, Error> {
    use fast_image_resize::{
        images::{Image, ImageRef},
        PixelType, Resizer,
    };

    let source =
        ImageRef::new(source.width(), source.height(), source.as_raw(), PixelType::U8x4).map_err(|_| Error::Encode)?;
    let mut target = Image::new(width, height, PixelType::U8x4);
    Resizer::new().resize(&source, &mut target, None).map_err(|_| Error::Encode)?;
    RgbaImage::from_raw(width, height, target.into_vec()).ok_or(Error::Encode)
}

type Area = (u32, u32, u32, u32);

fn tiles(pixels: &RgbaImage) -> Result<Vec<(Area, Image)>, Error> {
    let (width, height) = pixels.dimensions();
    let mut out = Vec::new();
    for y in (0..height).step_by(PIECE_SIDE as usize) {
        for x in (0..width).step_by(PIECE_SIDE as usize) {
            piece(pixels, (x, y, PIECE_SIDE.min(width - x), PIECE_SIDE.min(height - y)), &mut out)?;
        }
    }
    Ok(out)
}

/// One area as a picture that is small enough, or cut in two until it is.
fn piece(pixels: &RgbaImage, area: Area, out: &mut Vec<(Area, Image)>) -> Result<(), Error> {
    if out.len() == MAX_PIECES {
        return Err(Error::TooLarge);
    }
    let (x, y, w, h) = area;
    let part = image::imageops::crop_imm(pixels, x, y, w, h).to_image();
    let small = w.max(h) <= SMALLEST_SIDE;
    let tries = [(Format::Png, 0), (Format::Jpeg, 80), (Format::Jpeg, 60), (Format::Jpeg, 45)];
    let last = [(Format::Jpeg, 20), (Format::Jpeg, 1)];
    for &(format, compression) in tries.iter().chain(last.iter().filter(|_| small)) {
        let settings = Settings { size: None, format, compression };
        match settings.encode(part.clone(), false, MAX_PIECE_BYTES) {
            Ok(bytes) => {
                out.push((area, Image::from_bytes(&bytes).ok_or(Error::Encode)?));
                return Ok(());
            }
            Err(Error::TooLarge) => {}
            Err(error) => return Err(error),
        }
    }
    if small {
        return Err(Error::TooLarge);
    }
    let (first, second) = if w >= h {
        ((x, y, w / 2, h), (x + w / 2, y, w - w / 2, h))
    } else {
        ((x, y, w, h / 2), (x, y + h / 2, w, h - h / 2))
    };
    piece(pixels, first, out)?;
    piece(pixels, second, out)
}

struct BoundedBytes {
    bytes: Vec<u8>,
    max: usize,
    exceeded: bool,
}

impl Write for BoundedBytes {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if buf.len() > self.max - self.bytes.len() {
            self.exceeded = true;
            return Err(io::Error::other("encoded image exceeds the byte limit"));
        }
        self.bytes.extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(pixels: &RgbaImage) -> Image {
        let mut bytes = Vec::new();
        PngEncoder::new(&mut bytes)
            .write_image(pixels.as_raw(), pixels.width(), pixels.height(), ExtendedColorType::Rgba8)
            .unwrap();
        Image::from_bytes(&bytes).unwrap()
    }

    #[tokio::test]
    async fn many_agy_pictures_at_once_wait_for_each_other() {
        let image = Arc::new(png(&RgbaImage::from_fn(1024, 1024, |x, y| image::Rgba([x as u8, y as u8, 0, 255]))));
        let mut all = tokio::task::JoinSet::new();
        for _ in 0..8 {
            all.spawn(pieces(image.clone()));
        }
        while let Some(shown) = all.join_next().await {
            assert!(shown.unwrap().is_ok());
        }
    }

    #[test]
    fn agy_pictures_validate_even_small_inputs_and_bound_the_pieces() {
        let broken = Image::from_bytes(b"\x89PNG\r\n\x1a\n").unwrap();
        assert!(matches!(cut_up(&broken), Err(Error::Decode)));
        assert!(matches!(cut_up(&png(&RgbaImage::new(8193, 1))), Err(Error::TooLarge)));

        let mut random = 1u32;
        let pixels = RgbaImage::from_fn(512, 512, |_, _| {
            random ^= random << 13;
            random ^= random >> 17;
            random ^= random << 5;
            image::Rgba(random.to_le_bytes())
        });
        let (about, pieces) = cut_up(&png(&pixels)).ok().unwrap();
        assert!(about.unwrap().contains("512x512 pixels"));
        assert!((2..=MAX_PIECES).contains(&pieces.len()));
        assert!(pieces.iter().all(|piece| piece.bytes().unwrap().len() <= MAX_PIECE_BYTES));
    }

    #[test]
    fn agy_pictures_scale_extreme_aspect_ratios_without_cropping() {
        let pixels =
            RgbaImage::from_fn(1, 8192, |_, y| image::Rgba(if y < 4096 { [255, 0, 0, 255] } else { [0, 0, 0, 0] }));
        let (about, pieces) = cut_up(&png(&pixels)).ok().unwrap();
        assert!(about.unwrap().contains("shown at 1x1568"));
        let pixels_at = |index: usize| image::load_from_memory(&pieces[index].bytes().unwrap()).unwrap().into_rgb8();
        assert_eq!(pixels_at(0).get_pixel(0, 0).0, [255, 0, 0]);
        assert_eq!(pixels_at(pieces.len() - 1).get_pixel(0, 0).0, [255, 255, 255]);
    }

    #[test]
    fn agy_pictures_decode_gif_webp_and_sixteen_bit_png() {
        let red = RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]));
        let mut gif = Vec::new();
        {
            let mut encoder = image::codecs::gif::GifEncoder::new(&mut gif);
            encoder.encode_frame(image::Frame::new(red.clone())).unwrap();
            encoder.encode_frame(image::Frame::new(RgbaImage::new(2, 2))).unwrap();
        }
        let mut webp = Vec::new();
        image::codecs::webp::WebPEncoder::new_lossless(&mut webp)
            .write_image(red.as_raw(), 2, 2, ExtendedColorType::Rgba8)
            .unwrap();
        for bytes in [gif, webp] {
            let (_, pieces) = cut_up(&Image::from_bytes(&bytes).unwrap()).ok().unwrap();
            assert_eq!(pieces.len(), 1);
            assert_eq!(pieces[0].media_type, "image/png");
            let pixels = image::load_from_memory(&pieces[0].bytes().unwrap()).unwrap().into_rgba8();
            assert_eq!(pixels, red);
        }
        let mut png = Vec::new();
        PngEncoder::new(&mut png).write_image(&[255; 4], 1, 2, ExtendedColorType::L16).unwrap();
        let (_, pieces) = cut_up(&Image::from_bytes(&png).unwrap()).ok().unwrap();
        assert_eq!(pieces[0].bytes().unwrap(), png);
    }
}
