//! Decode and render an Images API result. The CLI's generated-file limit bounds the input
//! bytes. Separate bounds cover decoded pixels, work in progress and the final encoded bytes.

use std::io::{self, Cursor, Write};

use image::codecs::{jpeg::JpegEncoder, png::PngEncoder};
use image::{DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder, ImageReader, RgbaImage};
use tokio::sync::Semaphore;

use crate::image::Image;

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
    pub async fn render(self, image: Image, max_bytes: usize) -> Result<Rendered, Error> {
        let permit = RENDERER.acquire().await.map_err(|_| Error::Encode)?;
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            self.render_blocking(image, max_bytes)
        })
        .await
        .map_err(|_| Error::Encode)?
    }

    fn render_blocking(self, image: Image, max_bytes: usize) -> Result<Rendered, Error> {
        let bytes = image.bytes().ok_or(Error::Decode)?;
        if bytes.len() > max_bytes {
            return Err(Error::TooLarge);
        }
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(MAX_SOURCE_DIMENSION);
        limits.max_image_height = Some(MAX_SOURCE_DIMENSION);
        limits.max_alloc = Some(MAX_DECODE_BYTES);
        let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format().map_err(|_| Error::Decode)?;
        reader.limits(limits.clone());
        let mut decoder = reader.into_decoder().map_err(Error::decode)?;
        let (width, height) = decoder.dimensions();
        let size = self.size.unwrap_or((width, height));
        if width == 0 || height == 0 {
            return Err(Error::Decode);
        }
        if u64::from(width) * u64::from(height) > MAX_PIXELS {
            return Err(Error::TooLarge);
        }
        if self.format == Format::Png && image.media_type == "image/png" && size == (width, height) {
            return Ok(Rendered { image, size });
        }

        limits.reserve(decoder.total_bytes()).map_err(Error::decode)?;
        decoder.set_limits(limits).map_err(Error::decode)?;
        let decoded = DynamicImage::from_decoder(decoder).map_err(Error::decode)?;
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
