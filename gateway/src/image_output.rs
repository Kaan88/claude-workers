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

// A model can point at a part of a blurry preview more reliably by name than in pixels.
pub(crate) const REGIONS: [&str; 9] =
    ["top-left", "top", "top-right", "left", "center", "right", "bottom-left", "bottom", "bottom-right"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum View {
    Overview,
    Region(usize, Option<usize>),
    Full,
}

impl View {
    fn parse(region: &serde_json::Value) -> Result<Self, &'static str> {
        if region.is_null() || region == "overview" {
            return Ok(Self::Overview);
        }
        if region == "full" {
            return Ok(Self::Full);
        }
        let index = Self::position(region)?;
        Ok(Self::Region(index, None))
    }

    fn position(value: &serde_json::Value) -> Result<usize, &'static str> {
        REGIONS
            .iter()
            .position(|name| value == *name)
            .ok_or("Unknown position. Use a position such as top-right or center.")
    }

    fn from_arguments(args: &serde_json::Value) -> Result<Self, &'static str> {
        let view = Self::parse(&args["region"])?;
        if args["subregion"].is_null() {
            return Ok(view);
        }
        let Self::Region(index, _) = view else {
            return Err("A subregion needs a named region, not overview or full.");
        };
        Ok(Self::Region(index, Some(Self::position(&args["subregion"])?)))
    }
}

pub(crate) struct PictureView {
    pub content: Vec<serde_json::Value>,
    /// A short tool result must keep this original if the overview offers a zoom.
    pub zoom_source: Option<Arc<Image>>,
}

/// MCP content for AGY. Show one overview by default, with detail available from the original.
pub(crate) async fn pieces(
    image: Arc<Image>,
    arguments: &serde_json::Value,
    viewer: &str,
) -> Result<PictureView, &'static str> {
    use serde_json::json;
    const FAILED: &str = "This picture could not be decoded or resized within the gateway's limits. Tell the user.";
    let view = View::from_arguments(arguments)?;
    let permit = AGY_RENDERER.acquire().await.map_err(|_| FAILED)?;
    let cut = tokio::task::spawn_blocking(move || {
        let _permit = permit;
        let (about, images) = render_view(&image, view)?;
        let source = (view == View::Overview && about.is_some()).then_some(image);
        Ok::<_, Error>((about, images, source))
    });
    let Ok(Ok((mut about, images, zoom_source))) = cut.await else { return Err(FAILED) };
    if let (Some(original), Some(note)) = (&zoom_source, &mut about) {
        let id = original.id();
        note.push_str(&format!(
            " Use this overview alone for colors or layout. For small text or numbers, zoom before answering: \
             call {viewer} with picture={id} and region set to the relevant position. Use full only for detail across the whole picture."
        ));
    }
    let about = about.map(|text| json!({"type": "text", "text": text}));
    let content = about.into_iter().chain(images.iter().map(Image::mcp_block)).collect();
    Ok(PictureView { content, zoom_source })
}

// Each region spans half of each axis, so text near a boundary is visible in both neighbours.
fn region_area(width: u32, height: u32, index: usize) -> Area {
    let w = width.div_ceil(2);
    let h = height.div_ceil(2);
    ((width - w) * (index % 3) as u32 / 2, (height - h) * (index / 3) as u32 / 2, w, h)
}

fn render_view(image: &Image, view: View) -> Result<(Option<String>, Vec<Image>), Error> {
    let bytes = image.bytes().ok_or(Error::Decode)?;
    let mut limits = decode_limits(MAX_DECODE_BYTES);
    let mut decoder = open_header(&bytes, limits.clone())?;
    let (width, height) = checked_dimensions(&decoder)?;
    limits.reserve(decoder.total_bytes()).map_err(Error::decode)?;
    decoder.set_limits(limits).map_err(Error::decode)?;
    let decoded = DynamicImage::from_decoder(decoder).map_err(Error::decode)?;
    if !matches!(view, View::Region(..))
        && bytes.len() <= MAX_PIECE_BYTES
        && width.max(height) <= LONGEST_SIDE
        && matches!(image.media_type, "image/png" | "image/jpeg")
    {
        return Ok((None, vec![image.clone()]));
    }
    drop(bytes);
    let mut pixels = decoded.into_rgba8();
    let (limit, label) = match view {
        View::Overview => (1, "Overview".to_owned()),
        View::Full => (MAX_PIECES, "Full picture".to_owned()),
        View::Region(index, subregion) => {
            let (x, y, w, h) = region_area(width, height, index);
            // Work in original pixels, never in the already downscaled first zoom.
            let (x, y, w, h, name) = if let Some(inner) = subregion {
                let (dx, dy, sw, sh) = region_area(w, h, inner);
                (x + dx, y + dy, sw, sh, format!("{} within {}", REGIONS[inner], REGIONS[index]))
            } else {
                (x, y, w, h, REGIONS[index].to_owned())
            };
            pixels = image::imageops::crop_imm(&pixels, x, y, w, h).to_image();
            (4, format!("{name} region at ({x},{y}) of {width}x{height}"))
        }
    };
    let (width, height) = pixels.dimensions();
    let side = width.max(height);
    for pixel in pixels.pixels_mut() {
        let alpha = u16::from(pixel[3]);
        for channel in &mut pixel.0[..3] {
            *channel = ((u16::from(*channel) * alpha + 255 * (255 - alpha) + 127) / 255) as u8;
        }
        pixel[3] = 255;
    }
    let mut longest = side.min(match view {
        View::Overview => 768,
        View::Region(..) => 1024,
        View::Full => LONGEST_SIDE,
    });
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
        match tiles(shown, limit) {
            Ok(out) => {
                if view == View::Overview && size == (width, height) && out[0].1.media_type == "image/png" {
                    return Ok((None, out.into_iter().map(|(_, image)| image).collect()));
                }
                let mut about = format!(
                    "[{label}: {width}x{height} pixels, shown at {}x{} in {} pieces that join without gaps. \
                     Take them as one picture. Their places (left, top, width, height), in order:",
                    size.0,
                    size.1,
                    out.len()
                );
                for ((x, y, w, h), _) in &out {
                    about.push_str(&format!(" ({x},{y},{w},{h})"));
                }
                about.push(']');
                if let View::Region(index, None) = view {
                    if size != (width, height) {
                        about.push_str(&format!(
                            " For finer detail use region={} and add a subregion such as center.",
                            REGIONS[index]
                        ));
                    }
                }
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

fn tiles(pixels: &RgbaImage, limit: usize) -> Result<Vec<(Area, Image)>, Error> {
    let (width, height) = pixels.dimensions();
    let mut out = Vec::new();
    // A sparse preview or crop often fits whole even when wider than PIECE_SIDE.
    if limit < MAX_PIECES {
        piece(pixels, (0, 0, width, height), &mut out, limit)?;
        return Ok(out);
    }
    for y in (0..height).step_by(PIECE_SIDE as usize) {
        for x in (0..width).step_by(PIECE_SIDE as usize) {
            piece(pixels, (x, y, PIECE_SIDE.min(width - x), PIECE_SIDE.min(height - y)), &mut out, limit)?;
        }
    }
    Ok(out)
}

/// One area as a picture that is small enough, or cut in two until it is.
fn piece(pixels: &RgbaImage, area: Area, out: &mut Vec<(Area, Image)>, limit: usize) -> Result<(), Error> {
    if out.len() == limit {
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
    if small || out.len() + 1 >= limit {
        return Err(Error::TooLarge);
    }
    let (first, second) = if w >= h {
        ((x, y, w / 2, h), (x + w / 2, y, w - w / 2, h))
    } else {
        ((x, y, w, h / 2), (x, y + h / 2, w, h - h / 2))
    };
    piece(pixels, first, out, limit)?;
    piece(pixels, second, out, limit)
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

    fn cut_up(image: &Image) -> Result<(Option<String>, Vec<Image>), Error> {
        render_view(image, View::Full)
    }

    #[test]
    fn zoom_regions_overlap_and_reach_every_edge() {
        use serde_json::json;
        for (i, name) in REGIONS.iter().enumerate() {
            assert!(View::parse(&json!(name)) == Ok(View::Region(i, None)));
            assert_eq!(region_area(801, 601, i), ((i % 3) as u32 * 200, (i / 3) as u32 * 150, 401, 301));
            assert_eq!(region_area(1, 1, i), (0, 0, 1, 1));
        }
        assert!(View::parse(&json!("overview")) == Ok(View::Overview));
        assert!(View::parse(&json!("full")) == Ok(View::Full));
        assert!(View::parse(&json!("somewhere")).is_err());
        assert!(View::parse(&json!(2)).is_err());
    }

    #[tokio::test]
    async fn overview_identifies_the_original_and_zoom_reads_its_pixels() {
        use serde_json::json;
        let pixels = RgbaImage::from_fn(1601, 11, |x, y| {
            image::Rgba(if x == 1600 && y == 10 { [255, 0, 0, 255] } else { [0, 0, 0, 255] })
        });
        let image = Arc::new(png(&pixels));
        let preview = pieces(image.clone(), &serde_json::Value::Null, "viewer_2").await.unwrap();
        assert!(Arc::ptr_eq(&image, &preview.zoom_source.unwrap()));
        let preview = preview.content;
        assert_eq!(preview.len(), 2);
        assert!(preview[0]["text"].as_str().unwrap().contains(&format!("viewer_2 with picture={}", image.id())));
        assert_eq!(preview[1]["type"], "image");
        let (note, zoom) = render_view(&image, View::parse(&json!("bottom-right")).unwrap()).ok().unwrap();
        assert!(note.unwrap().contains("bottom-right"));
        assert_eq!(zoom.len(), 1);
        let crop = image::load_from_memory(&zoom[0].bytes().unwrap()).unwrap().into_rgb8();
        assert_eq!(crop.dimensions(), (801, 6));
        assert_eq!(crop.get_pixel(800, 5).0, [255, 0, 0]);
    }

    #[test]
    fn second_zoom_reads_native_pixels_even_when_the_first_zoom_scales_down() {
        use serde_json::json;
        for bad in [
            json!({"subregion":"top"}),
            json!({"region":"full","subregion":"top"}),
            json!({"region":"left","subregion":"unknown"}),
        ] {
            assert!(View::from_arguments(&bad).is_err());
        }
        // A strip of a 4K display. Preserve single-pixel strokes at the far edge.
        let image = png(&RgbaImage::from_fn(3840, 65, |x, _| {
            let v = if x % 2 == 0 { 0 } else { 255 };
            image::Rgba([v, v, v, 255])
        }));
        let (note, _) = render_view(&image, View::Region(8, None)).ok().unwrap();
        assert!(note.unwrap().contains("shown at 1024x"));
        let view = View::from_arguments(&json!({"region":"bottom-right","subregion":"bottom-right"})).unwrap();
        let (note, images) = render_view(&image, view).ok().unwrap();
        assert!(note.unwrap().contains("at (2880,48) of 3840x65: 960x17 pixels, shown at 960x17"));
        assert_eq!(images.len(), 1);
        let crop = image::load_from_memory(&images[0].bytes().unwrap()).unwrap().into_rgb8();
        assert_eq!(crop.get_pixel(958, 16).0, [0; 3]);
        assert_eq!(crop.get_pixel(959, 16).0, [255; 3]);
    }

    #[tokio::test]
    async fn many_agy_pictures_at_once_wait_for_each_other() {
        let image = Arc::new(png(&RgbaImage::from_fn(1024, 1024, |x, y| image::Rgba([x as u8, y as u8, 0, 255]))));
        let mut all = tokio::task::JoinSet::new();
        for _ in 0..8 {
            all.spawn(pieces(image.clone(), &serde_json::Value::Null, "viewer"));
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
        let dense = png(&pixels);
        for (view, limit) in [(View::Overview, 1), (View::Region(4, None), 4), (View::Region(4, Some(4)), 4)] {
            let (note, images) = render_view(&dense, view).ok().unwrap();
            assert!(note.is_some());
            assert!((1..=limit).contains(&images.len()));
            assert!(images.iter().all(|image| image.bytes().unwrap().len() <= MAX_PIECE_BYTES));
        }
        let (about, pieces) = cut_up(&dense).ok().unwrap();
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
