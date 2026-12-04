use crate::sixel;
use image::{ImageFormat, ImageReader, Rgb, RgbImage, imageops::FilterType};
use ratatui::{
    buffer::{Buffer, Cell},
    layout::Rect,
    style::Color,
};
use std::{
    collections::VecDeque,
    io::Cursor,
    sync::{
        Arc, Condvar, Mutex,
        mpsc::{self, Receiver},
    },
    time::Duration,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Renderer {
    Half,
    #[default]
    Quadrants,
    Braille,
    Sixel,
}

impl Renderer {
    pub fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "half" => Self::Half,
            "quadrants" => Self::Quadrants,
            "braille" => Self::Braille,
            "sixel" => Self::Sixel,
            _ => return None,
        })
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Half => "Half blocks",
            Self::Quadrants => "Quadrants",
            Self::Braille => "Braille",
            Self::Sixel => "Sixel",
        }
    }

    pub fn next(self, sixel_supported: bool) -> Self {
        match self {
            Self::Quadrants => Self::Half,
            Self::Half if sixel_supported => Self::Sixel,
            Self::Half | Self::Sixel => Self::Braille,
            Self::Braille => Self::Quadrants,
        }
    }

    fn text(self) -> Self {
        match self {
            Self::Sixel => Self::Quadrants,
            other => other,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CoverSource<S = String> {
    Remote(S),
    Embedded(S),
}

impl<S: AsRef<str>> CoverSource<S> {
    fn as_str(&self) -> CoverSource<&str> {
        match self {
            Self::Remote(url) => CoverSource::Remote(url.as_ref()),
            Self::Embedded(url) => CoverSource::Embedded(url.as_ref()),
        }
    }
}

impl CoverSource<&str> {
    fn into_owned(self) -> CoverSource {
        match self {
            Self::Remote(url) => CoverSource::Remote(url.to_owned()),
            Self::Embedded(url) => CoverSource::Embedded(url.to_owned()),
        }
    }
}

type Cover = Arc<RgbImage>;
type Reply = (CoverSource, Option<Cover>);

const COVER_SIZE: u32 = 192;
const MAX_IMAGE_SIZE: u32 = 2048;
const MAX_DECODE_BYTES: usize = 32 * 1024 * 1024;
const QUADRANTS: [char; 16] = [
    ' ', '▘', '▝', '▀', '▖', '▌', '▞', '▛', '▗', '▚', '▐', '▜', '▄', '▙', '▟', '█',
];
const BRAILLE_BITS: [u8; 8] = [1, 8, 2, 16, 4, 32, 64, 128];

pub fn is_cover_block(cell: &Cell) -> bool {
    let mut glyphs = cell.symbol().chars();
    matches!(glyphs.next(), Some('▀' | '▄' | '▌' | '▐' | '█' | '▖'..='▟'))
        && glyphs.next().is_none()
        && [cell.fg, cell.bg]
            .iter()
            .all(|color| matches!(color, Color::Rgb(r, g, b) if *r <= 56 && *g <= 56 && *b <= 56))
}

#[derive(Clone, Copy)]
struct CoverCell {
    glyph: char,
    fg: [u8; 3],
    bg: [u8; 3],
}

struct TextRaster {
    key: (u16, u16, Renderer),
    cells: Vec<CoverCell>,
}

fn dim(color: [u8; 3]) -> [u8; 3] {
    color.map(|channel| (u16::from(channel) * 22 / 100) as u8)
}

fn sample(image: &RgbImage, width: u32, height: u32, pixel_height: u32) -> RgbImage {
    let (source_width, source_height) = image.dimensions();
    let display_width = u64::from(width);
    let display_height = u64::from(height) * u64::from(pixel_height);
    let (crop_width, crop_height) =
        if u64::from(source_width) * display_height > u64::from(source_height) * display_width {
            (
                ((u64::from(source_height) * display_width / display_height) as u32).max(1),
                source_height,
            )
        } else {
            (
                source_width,
                ((u64::from(source_width) * display_height / display_width) as u32).max(1),
            )
        };
    let cropped = image::imageops::crop_imm(
        image,
        (source_width - crop_width) / 2,
        (source_height - crop_height) / 2,
        crop_width,
        crop_height,
    )
    .to_image();
    image::imageops::resize(&cropped, width, height, FilterType::Triangle)
}

// Find the two groups with the smallest total squared RGB error. A mask and
// its complement describe the same partition. Visit masks in Gray code so
// each candidate adds or removes only one pixel from the running sum.
fn fit_colors<const N: usize>(pixels: [[u8; 3]; N]) -> (u8, [u8; 3], [u8; 3]) {
    if pixels[1..].iter().all(|color| *color == pixels[0]) {
        return (0, pixels[0], pixels[0]);
    }
    let pixels = pixels.map(|color| color.map(i32::from));
    let total = std::array::from_fn::<_, 3, _>(|channel| {
        pixels.iter().map(|pixel| pixel[channel]).sum::<i32>()
    });
    let (mut mask, mut count, mut sum) = (0u8, 0, [0; 3]);
    let (mut best_mask, mut best_score, mut best_weight) = (1, -1, 1);
    for step in 1u8..(1 << (N - 1)) {
        let changed = step.trailing_zeros() as usize;
        mask ^= 1 << changed;
        let sign = if mask & (1 << changed) != 0 { 1 } else { -1 };
        count += sign;
        for (sum, value) in sum.iter_mut().zip(pixels[changed]) {
            *sum += sign * value;
        }
        let score: i32 = sum
            .iter()
            .zip(total)
            .map(|(sum, total)| (N as i32 * sum - count * total).pow(2))
            .sum();
        let weight = count * (N as i32 - count);
        if score * best_weight > best_score * weight {
            (best_mask, best_score, best_weight) = (mask, score, weight);
        }
    }
    if best_mask.count_ones() as usize > N / 2 {
        best_mask ^= ((1u16 << N) - 1) as u8;
    }
    let count = best_mask.count_ones() as i32;
    let foreground = std::array::from_fn::<_, 3, _>(|channel| {
        pixels
            .iter()
            .enumerate()
            .filter(|(index, _)| best_mask & (1 << index) != 0)
            .map(|(_, color)| color[channel])
            .sum::<i32>()
    });
    let average = |sum, count| ((sum + count / 2) / count) as u8;
    (
        best_mask,
        foreground.map(|sum| average(sum, count)),
        std::array::from_fn(|channel| {
            average(total[channel] - foreground[channel], N as i32 - count)
        }),
    )
}

impl TextRaster {
    fn new(image: &RgbImage, key: (u16, u16, Renderer)) -> Self {
        let (width, height, mode) = key;
        let (columns, rows) = match mode {
            Renderer::Half => (1, 2),
            Renderer::Braille => (2, 4),
            Renderer::Quadrants | Renderer::Sixel => (2, 2),
        };
        // The text cells are twice as tall as they are wide. Quadrant
        // samples themselves are rectangular, unlike the Braille samples.
        let raster = sample(
            image,
            u32::from(width) * columns,
            u32::from(height) * rows,
            if mode == Renderer::Quadrants { 2 } else { 1 },
        );
        let mut cells = Vec::with_capacity(usize::from(width) * usize::from(height));
        for y in 0..u32::from(height) {
            for x in 0..u32::from(width) {
                let pixel = |index: u32| {
                    dim(raster
                        .get_pixel(x * columns + index % columns, y * rows + index / columns)
                        .0)
                };
                let (glyph, fg, bg) = match mode {
                    Renderer::Half => ('▀', pixel(0), pixel(1)),
                    Renderer::Quadrants => {
                        let (mask, fg, bg) =
                            fit_colors(std::array::from_fn::<_, 4, _>(|i| pixel(i as u32)));
                        (
                            if mask == 0 {
                                '▀'
                            } else {
                                QUADRANTS[usize::from(mask)]
                            },
                            fg,
                            bg,
                        )
                    }
                    Renderer::Braille => {
                        let (mask, fg, bg) =
                            fit_colors(std::array::from_fn::<_, 8, _>(|i| pixel(i as u32)));
                        let dots: u8 = BRAILLE_BITS
                            .into_iter()
                            .enumerate()
                            .filter(|(index, _)| mask & (1 << index) != 0)
                            .map(|(_, bit)| bit)
                            .sum();
                        (char::from_u32(0x2800 + u32::from(dots)).unwrap(), fg, bg)
                    }
                    Renderer::Sixel => unreachable!("Sixel uses the quadrant text underlay"),
                };
                cells.push(CoverCell { glyph, fg, bg });
            }
        }
        Self { key, cells }
    }
}

#[derive(Default)]
struct Pending {
    source: Option<CoverSource>,
    closed: bool,
}

#[derive(Default)]
struct Requests {
    pending: Mutex<Pending>,
    ready: Condvar,
}

pub struct Artwork {
    wanted: Option<CoverSource>,
    submitted: Option<CoverSource>,
    requests: Arc<Requests>,
    replies: Receiver<Reply>,
    cache: VecDeque<(CoverSource, Cover)>,
    image: Option<Cover>,
    renderer: Renderer,
    raster: Option<TextRaster>,
    sixel: Option<(Rect, sixel::CellSize, Arc<sixel::Image>)>,
}

impl Artwork {
    pub fn new() -> std::io::Result<Self> {
        let requests = Arc::new(Requests::default());
        let worker_requests = requests.clone();
        let (sender, replies) = mpsc::sync_channel(1);
        std::thread::Builder::new()
            .name("artwork".into())
            .spawn(move || {
                let http: ureq::Agent = ureq::Agent::config_builder()
                    .timeout_global(Some(Duration::from_secs(8)))
                    .build()
                    .into();
                loop {
                    let source = {
                        let mut pending = worker_requests.pending.lock().unwrap();
                        while pending.source.is_none() && !pending.closed {
                            pending = worker_requests.ready.wait(pending).unwrap();
                        }
                        if pending.closed {
                            break;
                        }
                        pending.source.take().unwrap()
                    };
                    let image = fetch(&http, &source).map(Arc::new);
                    if sender.send((source, image)).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            wanted: None,
            submitted: None,
            requests,
            replies,
            cache: VecDeque::new(),
            image: None,
            renderer: Renderer::default(),
            raster: None,
            sixel: None,
        })
    }

    pub fn update(&mut self, source: Option<CoverSource<&str>>) -> bool {
        let mut changed = false;
        if self.wanted.as_ref().map(CoverSource::as_str) != source {
            self.wanted = source.map(CoverSource::into_owned);
            self.submitted = None;
            self.requests.pending.lock().unwrap().source = None;
            self.image = self
                .cache
                .iter()
                .find(|(key, _)| Some(key.as_str()) == source)
                .map(|(_, image)| image.clone());
            self.raster = None;
            self.sixel = None;
            changed = true;
        }
        while let Ok((key, image)) = self.replies.try_recv() {
            if let Some(image) = image {
                self.cache.retain(|(cached, _)| *cached != key);
                self.cache.push_back((key.clone(), image.clone()));
                while self.cache.len() > 3 {
                    self.cache.pop_front();
                }
                if self.wanted.as_ref() == Some(&key) {
                    self.image = Some(image);
                    self.raster = None;
                    self.sixel = None;
                    changed = true;
                }
            }
        }
        if self.image.is_none()
            && self.wanted != self.submitted
            && let Some(source) = &self.wanted
        {
            self.requests.pending.lock().unwrap().source = Some(source.clone());
            self.submitted = self.wanted.clone();
            self.requests.ready.notify_one();
        }
        changed
    }

    pub fn render(&mut self, area: Rect, buffer: &mut Buffer) {
        let Some(image) = &self.image else { return };
        if area.is_empty() {
            return;
        }
        let key = (area.width, area.height, self.renderer.text());
        if self.raster.as_ref().map(|raster| raster.key) != Some(key) {
            self.raster = Some(TextRaster::new(image, key));
        }
        let raster = self.raster.as_ref().unwrap();
        for (row, cells) in raster
            .cells
            .chunks_exact(usize::from(area.width))
            .enumerate()
        {
            for (
                col,
                &CoverCell {
                    glyph,
                    fg: [r, g, b],
                    bg: [br, bg, bb],
                },
            ) in cells.iter().enumerate()
            {
                buffer[(area.x + col as u16, area.y + row as u16)]
                    .set_char(glyph)
                    .set_fg(Color::Rgb(r, g, b))
                    .set_bg(Color::Rgb(br, bg, bb));
            }
        }
    }

    pub fn renderer(&self) -> Renderer {
        self.renderer
    }

    pub fn set_renderer(&mut self, renderer: Renderer) {
        self.renderer = renderer;
        if renderer != Renderer::Sixel {
            self.sixel = None;
        }
    }

    pub fn has_sixel(&self) -> bool {
        self.renderer == Renderer::Sixel && self.image.is_some()
    }

    pub fn sixel(&mut self, area: Rect, cell: sixel::CellSize) -> Option<Arc<sixel::Image>> {
        let image = self.image.as_ref()?;
        if self.renderer != Renderer::Sixel || area.is_empty() {
            return None;
        }
        if let Some((cached_area, cached_cell, image)) = &self.sixel
            && (*cached_area, *cached_cell) == (area, cell)
        {
            return Some(image.clone());
        }
        let width = u32::from(area.width) * u32::from(cell.width);
        let height = u32::from(area.height) * u32::from(cell.height);
        // A 6³ palette leaves room for the dancer's 27 visible colors.
        let mut palette = vec![[0; 3]];
        let mut lookup = [0; 216];
        let pixels = sample(image, width, height, 1)
            .pixels()
            .map(|pixel| {
                let [r, g, b] = pixel.0.map(|value| (usize::from(value) * 5 + 127) / 255);
                let index = 36 * r + 6 * g + b;
                if lookup[index] == 0 {
                    lookup[index] = palette.len() as u8;
                    palette.push(dim([r, g, b].map(|level| (level * 51) as u8)));
                }
                lookup[index]
            })
            .collect();
        let image = Arc::new(sixel::Image {
            area,
            width: width as usize,
            height: height as usize,
            palette,
            pixels,
        });
        self.sixel = Some((area, cell, image.clone()));
        Some(image)
    }

    #[cfg(any(target_os = "macos", windows))]
    pub fn image(&self, source: Option<CoverSource<&str>>) -> Option<&Arc<RgbImage>> {
        // The engine may have changed tracks before the artwork worker was polled.
        (self.wanted.as_ref().map(CoverSource::as_str) == source)
            .then_some(self.image.as_ref())
            .flatten()
    }
}

impl Drop for Artwork {
    fn drop(&mut self) {
        let mut pending = self.requests.pending.lock().unwrap();
        pending.closed = true;
        pending.source = None;
        self.requests.ready.notify_one();
    }
}

fn fetch(http: &ureq::Agent, source: &CoverSource) -> Option<RgbImage> {
    match source {
        CoverSource::Embedded(url) => {
            let path = url::Url::parse(url).ok()?.to_file_path().ok()?;
            let metadata = crate::local_metadata::read(&path).ok()?;
            decode(metadata.cover.as_deref()?)
        }
        CoverSource::Remote(url) => {
            let url = url::Url::parse(url).ok()?;
            if !matches!(url.scheme(), "http" | "https") {
                return None;
            }
            let bytes = http
                .get(url.as_str())
                .call()
                .ok()?
                .body_mut()
                .with_config()
                .limit(4 * 1024 * 1024)
                .read_to_vec()
                .ok()?;
            decode(&bytes)
        }
    }
}

fn decode(bytes: &[u8]) -> Option<RgbImage> {
    match image::guess_format(bytes).ok()? {
        ImageFormat::Jpeg => jpeg_thumbnail(bytes),
        ImageFormat::WebP => webp_thumbnail(bytes),
        ImageFormat::Png => decode_png(bytes),
        _ => None,
    }
}

fn decode_png(bytes: &[u8]) -> Option<RgbImage> {
    let mut decoder = png::Decoder::new_with_limits(
        Cursor::new(bytes),
        png::Limits {
            bytes: MAX_DECODE_BYTES,
        },
    );
    decoder.set_ignore_text_chunk(true);
    decoder.set_ignore_iccp_chunk(true);
    decoder.set_transformations(png::Transformations::normalize_to_color8());
    let info = decoder.read_header_info().ok()?;
    let longest = info.width.max(info.height);
    if longest > MAX_IMAGE_SIZE {
        return None;
    }
    if longest > COVER_SIZE {
        return png_thumbnail(decoder.read_info().ok()?);
    }
    let mut reader = ImageReader::with_format(Cursor::new(bytes), ImageFormat::Png);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_IMAGE_SIZE);
    limits.max_image_height = Some(MAX_IMAGE_SIZE);
    limits.max_alloc = Some(MAX_DECODE_BYTES as u64);
    reader.limits(limits);
    Some(
        reader
            .decode()
            .ok()?
            .thumbnail(COVER_SIZE, COVER_SIZE)
            .into_rgb8(),
    )
}

fn thumbnail_size(width: u32, height: u32) -> (u32, u32) {
    let longest = width.max(height);
    let scaled = |size: u32| ((size * COVER_SIZE + longest / 2) / longest).max(1);
    (scaled(width), scaled(height))
}

fn jpeg_thumbnail(bytes: &[u8]) -> Option<RgbImage> {
    use jpeg_decoder::PixelFormat;

    let mut decoder = jpeg_decoder::Decoder::new(Cursor::new(bytes));
    decoder.set_max_decoding_buffer_size(MAX_DECODE_BYTES);
    decoder.read_info().ok()?;
    let info = decoder.info()?;
    if info.pixel_format == PixelFormat::L16 {
        return None;
    }
    let (width, height) = (u32::from(info.width), u32::from(info.height));
    if !valid_dimensions(width, height) {
        return None;
    }
    let size = thumbnail_size(width, height);
    let (scaled_width, scaled_height) = if width.max(height) > COVER_SIZE {
        let (width, height) = decoder.scale(size.0 as u16, size.1 as u16).ok()?;
        (u32::from(width), u32::from(height))
    } else {
        (width, height)
    };
    let pixels = decoder.decode().ok()?;
    let image = match info.pixel_format {
        PixelFormat::RGB24 => RgbImage::from_raw(scaled_width, scaled_height, pixels)?,
        PixelFormat::L8 => {
            let image = image::GrayImage::from_raw(scaled_width, scaled_height, pixels)?;
            image::DynamicImage::ImageLuma8(image).into_rgb8()
        }
        PixelFormat::CMYK32 => {
            let (pixels, []) = pixels.as_chunks::<4>() else {
                return None;
            };
            let rgb = pixels
                .iter()
                .flat_map(|pixel| {
                    let black = u16::from(255 - pixel[3]);
                    [pixel[0], pixel[1], pixel[2]]
                        .map(|ink| ((u16::from(255 - ink) * black + 127) / 255) as u8)
                })
                .collect();
            RgbImage::from_raw(scaled_width, scaled_height, rgb)?
        }
        PixelFormat::L16 => return None,
    };
    if image.dimensions() == size {
        return Some(image);
    }
    Some(image::imageops::thumbnail(&image, size.0, size.1))
}

fn webp_thumbnail(bytes: &[u8]) -> Option<RgbImage> {
    use libwebp_sys::{
        VP8StatusCode::VP8_STATUS_OK, WEBP_CSP_MODE::MODE_RGB, WebPDecode, WebPDecoderConfig,
        WebPFreeDecBuffer, WebPGetFeatures, WebPRGBABuffer,
    };

    let mut config = WebPDecoderConfig::new().ok()?;
    // The input slice and the initialized feature structure are valid for this call.
    if unsafe { WebPGetFeatures(bytes.as_ptr(), bytes.len(), &mut config.input) } != VP8_STATUS_OK {
        return None;
    }
    let (width, height) = (
        u32::try_from(config.input.width).ok()?,
        u32::try_from(config.input.height).ok()?,
    );
    if !valid_dimensions(width, height) {
        return None;
    }
    let size = thumbnail_size(width, height);
    if config.input.has_animation != 0 {
        return animated_webp_thumbnail(bytes, (width, height), size);
    }
    let scale = width.max(height) > COVER_SIZE;
    let (width, height) = if scale { size } else { (width, height) };
    let stride = width as usize * 3;
    let mut pixels = vec![0; stride * height as usize];
    config.options.use_scaling = i32::from(scale);
    config.options.scaled_width = width as i32;
    config.options.scaled_height = height as i32;
    config.output.colorspace = MODE_RGB;
    config.output.is_external_memory = 1;
    config.output.u.RGBA = WebPRGBABuffer {
        rgba: pixels.as_mut_ptr(),
        stride: stride as i32,
        size: pixels.len(),
    };
    // libwebp writes RGB rows into the supplied buffer and leaves ownership with Rust.
    let status = unsafe {
        let status = WebPDecode(bytes.as_ptr(), bytes.len(), &mut config);
        WebPFreeDecBuffer(&mut config.output);
        status
    };
    if status != VP8_STATUS_OK {
        return None;
    }
    let image = RgbImage::from_raw(width, height, pixels)?;
    if image.dimensions() == size {
        return Some(image);
    }
    Some(image::imageops::thumbnail(&image, size.0, size.1))
}

fn animated_webp_thumbnail(bytes: &[u8], canvas: (u32, u32), size: (u32, u32)) -> Option<RgbImage> {
    use libwebp_sys::{
        WebPAnimDecoder, WebPAnimDecoderDelete, WebPAnimDecoderGetInfo, WebPAnimDecoderGetNext,
        WebPAnimDecoderNew, WebPAnimInfo, WebPData,
    };
    use std::{
        ptr::{self, NonNull},
        slice,
    };

    struct Animation(NonNull<WebPAnimDecoder>);
    impl Drop for Animation {
        fn drop(&mut self) {
            // The decoder keeps its canvas and input references until it is deleted.
            unsafe { WebPAnimDecoderDelete(self.0.as_ptr()) };
        }
    }

    let data = WebPData {
        bytes: bytes.as_ptr(),
        size: bytes.len(),
    };
    // The input bytes outlive the decoder and null options select RGBA output.
    let decoder = Animation(NonNull::new(unsafe {
        WebPAnimDecoderNew(&data, ptr::null())
    })?);
    let mut info = std::mem::MaybeUninit::<WebPAnimInfo>::uninit();
    if unsafe { WebPAnimDecoderGetInfo(decoder.0.as_ptr(), info.as_mut_ptr()) } == 0 {
        return None;
    }
    let info = unsafe { info.assume_init() };
    if (info.canvas_width, info.canvas_height) != canvas {
        return None;
    }
    let mut frame = ptr::null_mut();
    let mut timestamp = 0;
    if unsafe { WebPAnimDecoderGetNext(decoder.0.as_ptr(), &mut frame, &mut timestamp) } == 0
        || frame.is_null()
    {
        return None;
    }
    // The frame is borrowed from the decoder. Only the thumbnail owns Rust storage.
    let rgba = unsafe { slice::from_raw_parts(frame, canvas.0 as usize * canvas.1 as usize * 4) };
    let image = image::ImageBuffer::<image::Rgba<u8>, _>::from_raw(canvas.0, canvas.1, rgba)?;
    let image = image::imageops::thumbnail(&image, size.0, size.1);
    Some(image::DynamicImage::ImageRgba8(image).into_rgb8())
}

fn valid_dimensions(width: u32, height: u32) -> bool {
    width > 0 && height > 0 && width.max(height) <= MAX_IMAGE_SIZE
}

fn png_thumbnail(mut reader: png::Reader<Cursor<&[u8]>>) -> Option<RgbImage> {
    let (width, height) = reader.info().size();
    let (thumb_width, thumb_height) = thumbnail_size(width, height);
    let channels = reader.output_color_type().0.samples();
    let columns: Vec<_> = (0..width)
        .map(|x| (x * thumb_width / width) as usize)
        .collect();
    let mut sums = vec![[0u32; 3]; (thumb_width * thumb_height) as usize];

    // The decoder yields rows in pass order. Each tuple gives the first
    // source column and row, followed by their sampling steps.
    let passes: &[(u32, u32, usize, usize)] = if reader.info().interlaced {
        &[
            (0, 0, 8, 8),
            (4, 0, 8, 8),
            (0, 4, 4, 8),
            (2, 0, 4, 4),
            (0, 2, 2, 4),
            (1, 0, 2, 2),
            (0, 1, 1, 2),
        ]
    } else {
        &[(0, 0, 1, 1)]
    };
    for &(first_x, first_y, step_x, step_y) in passes {
        if first_x >= width {
            continue;
        }
        for y in (first_y..height).step_by(step_y) {
            let row = reader.next_row().ok()??;
            let offset = (y * thumb_height / height * thumb_width) as usize;
            let columns = columns[first_x as usize..].iter().step_by(step_x);
            for (&column, pixel) in columns.zip(row.data().chunks_exact(channels)) {
                let rgb = if channels < 3 {
                    [pixel[0]; 3]
                } else {
                    [pixel[0], pixel[1], pixel[2]]
                };
                for (sum, value) in sums[offset + column].iter_mut().zip(rgb) {
                    *sum += u32::from(value);
                }
            }
        }
    }
    if reader.next_row().ok()?.is_some() {
        return None;
    }

    let span = |index: u32, source: u32, target: u32| {
        ((index + 1) * source).div_ceil(target) - (index * source).div_ceil(target)
    };
    Some(RgbImage::from_fn(thumb_width, thumb_height, |x, y| {
        let count = span(x, width, thumb_width) * span(y, height, thumb_height);
        let rgb = sums[(y * thumb_width + x) as usize];
        Rgb(rgb.map(|sum| ((sum + count / 2) / count) as u8))
    }))
}

#[cfg(test)]
#[path = "artwork_regression.rs"]
mod regression_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wave::Wave;
    use ratatui::widgets::Widget;

    fn artwork(image: RgbImage) -> Artwork {
        let requests = Arc::new(Requests::default());
        let (_, replies) = mpsc::sync_channel(1);
        Artwork {
            wanted: Some(CoverSource::Remote("cover".into())),
            submitted: Some(CoverSource::Remote("cover".into())),
            requests,
            replies,
            cache: VecDeque::new(),
            image: Some(Arc::new(image)),
            renderer: Renderer::Quadrants,
            raster: None,
            sixel: None,
        }
    }

    #[test]
    fn quadrants_preserve_a_diagonal_edge_and_both_colors() {
        let area = Rect::new(0, 0, 1, 1);
        let mut buffer = Buffer::empty(area);
        let mut artwork = artwork(RgbImage::from_fn(2, 4, |x, y| {
            if (x + y / 2) % 2 == 0 {
                Rgb([200, 100, 50])
            } else {
                Rgb([50, 100, 200])
            }
        }));
        artwork.render(area, &mut buffer);
        let cell = &buffer[(0, 0)];
        assert_eq!(cell.symbol(), "▞");
        let Color::Rgb(r, 22, b) = cell.fg else {
            panic!("Unexpected foreground color")
        };
        assert!(r < b);
        assert_eq!(cell.bg, Color::Rgb(b, 22, r));
    }

    #[test]
    fn wave_overlays_artwork_without_erasing_its_background() {
        let area = Rect::new(0, 0, 20, 8);
        let mut buffer = Buffer::empty(area);
        let mut artwork = artwork(RgbImage::from_pixel(12, 12, image::Rgb([200, 100, 50])));
        let inner = Rect::new(1, 1, 18, 6);
        artwork.render(inner, &mut buffer);
        (&Wave::default()).render(inner, &mut buffer);
        let cells = buffer
            .content
            .iter()
            .filter(|cell| cell.bg == Color::Rgb(44, 22, 11));
        assert_eq!(cells.clone().count(), 108);
        assert!(cells.clone().any(|cell| cell.symbol() == "▀"));
        assert!(cells.clone().any(|cell| {
            cell.symbol()
                .chars()
                .any(|c| ('\u{2801}'..='\u{28ff}').contains(&c))
        }));
        let raster = artwork.raster.as_ref().unwrap().cells.as_ptr();
        artwork.render(inner, &mut buffer);
        assert_eq!(artwork.raster.as_ref().unwrap().cells.as_ptr(), raster);
        artwork.render(Rect::new(1, 1, 10, 3), &mut buffer);
        assert_eq!(
            artwork.raster.as_ref().unwrap().key,
            (10, 3, Renderer::Quadrants)
        );
    }

    #[test]
    #[cfg(any(target_os = "macos", windows))]
    fn now_playing_does_not_receive_the_previous_tracks_cover() {
        let artwork = artwork(RgbImage::new(2, 2));
        assert!(artwork.image(Some(CoverSource::Remote("cover"))).is_some());
        assert!(
            artwork
                .image(Some(CoverSource::Remote("next-cover")))
                .is_none()
        );
        assert!(artwork.image(None).is_none());
    }

    #[test]
    fn late_previous_cover_does_not_replace_the_current_album() {
        let mut artwork = artwork(RgbImage::new(2, 2));
        let (sender, receiver) = mpsc::sync_channel(1);
        artwork.replies = receiver;
        let old = CoverSource::Remote("old-cover");
        let new = CoverSource::Remote("new-cover");
        sender
            .send((old.into_owned(), Some(Arc::new(RgbImage::new(3, 3)))))
            .unwrap();
        artwork.update(Some(new));
        assert!(artwork.image.is_none());
        assert!(artwork.raster.is_none());
        artwork.update(Some(old));
        assert_eq!(artwork.image.as_ref().unwrap().dimensions(), (3, 3));
        artwork.update(None);
        assert!(artwork.image.is_none());
    }

    #[test]
    fn decode_rejects_invalid_and_oversized_images_and_keeps_small_thumbnails() {
        assert!(decode(b"not an image").is_none());
        for (width, expected) in [(600, Some((192, 1))), (2049, None)] {
            let image = RgbImage::new(width, 1);
            let mut bytes = Cursor::new(Vec::new());
            image::DynamicImage::ImageRgb8(image)
                .write_to(&mut bytes, image::ImageFormat::Png)
                .unwrap();
            assert_eq!(
                decode(bytes.get_ref()).map(|image| image.dimensions()),
                expected
            );
        }
    }

    #[test]
    fn worker_loads_embedded_front_covers_and_reuses_them_after_hiding() {
        use std::time::Instant;
        for extension in ["flac", "mp3", "m4a", "ogg"] {
            let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join(format!("tests/fixtures/tagged.{extension}"));
            let url = url::Url::from_file_path(path).unwrap();
            let source = CoverSource::Embedded(url.as_str());
            let mut artwork = Artwork::new().unwrap();
            let start = Instant::now();
            while artwork.image.is_none() {
                artwork.update(Some(source));
                assert!(start.elapsed() < Duration::from_secs(3), "{extension}");
                std::thread::sleep(Duration::from_millis(5));
            }
            let image = artwork.image.as_ref().unwrap().clone();
            assert_eq!(image.dimensions(), (192, 192), "{extension}");
            assert_eq!(image.get_pixel(0, 0).0, [20, 40, 60], "{extension}");
            artwork.update(None);
            artwork.update(Some(source));
            assert!(Arc::ptr_eq(&image, artwork.image.as_ref().unwrap()));
            assert!(artwork.submitted.is_none());
        }
    }

    #[test]
    fn invalid_local_cover_references_and_files_without_covers_do_not_produce_artwork() {
        let http = ureq::agent();
        let tagged =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tagged.flac");
        let embedded_tagged = format!(
            "{}{}",
            crate::local_metadata::COVER_PREFIX,
            url::Url::from_file_path(&tagged).unwrap()
        );
        for url in [
            embedded_tagged.as_str(),
            "file:///etc/passwd",
            "embedded:not a URL",
        ] {
            assert!(fetch(&http, &CoverSource::Remote(url.into())).is_none());
        }
        assert!(
            fetch(
                &http,
                &CoverSource::Embedded("file:///nonexistent/plavno.flac".into()),
            )
            .is_none()
        );
        assert!(
            fetch(
                &http,
                &CoverSource::Embedded(
                    url::Url::from_file_path(env!("CARGO_MANIFEST_DIR"))
                        .unwrap()
                        .into()
                ),
            )
            .is_none()
        );
        #[cfg(unix)]
        assert!(fetch(&http, &CoverSource::Embedded("file:///dev/zero".into())).is_none());
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/silence.flac");
        assert!(
            fetch(
                &http,
                &CoverSource::Embedded(url::Url::from_file_path(path).unwrap().into())
            )
            .is_none()
        );
    }

    #[test]
    fn worker_loads_http_artwork_once_and_reuses_it_after_hiding() {
        use std::{
            io::{BufRead, BufReader, Write},
            net::TcpListener,
            time::Instant,
        };
        let mut encoded = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgb8(RgbImage::from_pixel(4, 4, image::Rgb([20, 40, 60])))
            .write_to(&mut encoded, image::ImageFormat::Png)
            .unwrap();
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/cover.png", server.local_addr().unwrap());
        let serving = std::thread::spawn(move || {
            let (mut stream, _) = server.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut reader = BufReader::new(&mut stream);
            let mut request = String::new();
            loop {
                let start = request.len();
                assert!(reader.read_line(&mut request).unwrap() > 0);
                assert!(request.len() < 4096);
                if &request[start..] == "\r\n" {
                    break;
                }
            }
            assert!(request.starts_with("GET /cover.png HTTP/1.1\r\n"));
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                encoded.get_ref().len()
            )
            .unwrap();
            stream.write_all(encoded.get_ref()).unwrap();
        });
        let mut artwork = Artwork::new().unwrap();
        let source = CoverSource::Remote(url.as_str());
        let start = Instant::now();
        while artwork.image.is_none() {
            artwork.update(Some(source));
            assert!(
                start.elapsed() < Duration::from_secs(3),
                "Cover loading timed out"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        serving.join().unwrap();
        let image = artwork.image.as_ref().unwrap().clone();
        artwork.update(None);
        artwork.update(Some(source));
        assert!(Arc::ptr_eq(&image, artwork.image.as_ref().unwrap()));
        assert!(
            artwork.submitted.is_none(),
            "A cached cover triggered another HTTP request"
        );
        assert_eq!(artwork.cache.len(), 1);
    }
}
