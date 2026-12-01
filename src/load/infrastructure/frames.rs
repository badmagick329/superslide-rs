//! The frames of a GIF or WebP, decoded in order from the file's bytes, each composited to the full
//! canvas. A decode worker takes the first frame for the preload cache; playback takes every frame
//! of a GIF from bytes it holds in memory, so both decode the same way. An animated WebP plays
//! through `webp_frames` instead, which decodes its frames in parallel and matches these.

use std::io::Cursor;
use std::time::Duration;

use image::codecs::gif::GifDecoder;
use image::codecs::webp::WebPDecoder;
use image::{AnimationDecoder, DynamicImage, ImageDecoder};

use crate::image_file::domain::Format;
use crate::load::domain::{DecodeError, check_size, confirm};
use crate::load::infrastructure::{image_error, shrink_to_fit};

/// The `gif` crate refuses a frame whose RGBA buffer passes 50 MB, and `image` offers no way to
/// raise that, so a canvas past it is refused up front rather than as a confusing decode error.
const GIF_FRAME_BYTES: u64 = 50_000_000;

/// One frame, ready to upload.
pub struct Frame {
    /// Size of `pixels`: the canvas, or smaller when it was downscaled to fit the GPU.
    pub size: [u32; 2],
    /// RGBA8 in sRGB, row-major, no row padding: the whole canvas with this frame painted over
    /// the ones before it.
    pub pixels: Vec<u8>,
    /// How long the file asks for this frame to stay up, as stored; a still WebP's is zero.
    /// Playback shows it for `animation::shown_for` of this.
    pub delay: Duration,
}

/// The frames of one GIF or WebP, decoded one at a time on each `next`. Frames mostly paint over
/// the frame before them, so they come only in order; to start again, open again. A still file
/// yields one frame. The first error ends the frames: what decoded before it is the whole
/// animation.
pub struct Frames<'a> {
    inner: image::Frames<'a>,
    canvas: [u32; 2],
    max_dim: u32,
    /// From the WebP header. GIF has no frame count, so only a second frame settles it.
    animated: Option<bool>,
    ended: bool,
}

impl<'a> Frames<'a> {
    /// Opens a GIF or WebP whose bytes are `data`, borrowed or owned, for frames downscaled to fit
    /// `max_dim` (the GPU's texture limit). The bytes are untrusted: they are checked against
    /// `format` and the canvas against `check_size` before any frame is decoded.
    ///
    /// # Panics
    ///
    /// If `format` is neither GIF nor WebP.
    pub fn open<D: AsRef<[u8]> + 'a>(
        data: D,
        format: Format,
        max_dim: u32,
    ) -> Result<Self, DecodeError> {
        confirm(format, data.as_ref())?;
        let (canvas, inner, animated) = match format {
            Format::Gif => open_gif(data)?,
            Format::Webp => open_webp(data)?,
            _ => panic!("{format:?} has no frames to iterate"),
        };
        Ok(Self {
            inner,
            canvas,
            max_dim,
            animated,
            ended: false,
        })
    }

    /// The size every frame is composited to, as stored in the file.
    pub fn canvas(&self) -> [u32; 2] {
        self.canvas
    }

    /// Whether a second frame follows the first, called once the first frame is taken. For a GIF
    /// this decodes the second frame and drops it, so the frames after it are off by one: only
    /// the decode workers call it, and they stop at the first frame.
    pub(super) fn second_frame_follows(&mut self) -> bool {
        self.animated
            .unwrap_or_else(|| matches!(self.next_canvas(), Some(Ok(_))))
    }

    /// The next frame at the canvas size, before any downscale.
    fn next_canvas(&mut self) -> Option<Result<(Vec<u8>, Duration), DecodeError>> {
        if self.ended {
            return None;
        }
        let result = match self.inner.next()? {
            Ok(frame) => {
                let delay = Duration::from(frame.delay());
                let buffer = frame.into_buffer();
                if buffer.dimensions() == (self.canvas[0], self.canvas[1]) {
                    Ok((buffer.into_raw(), delay))
                } else {
                    Err(DecodeError::damaged("a frame is not the canvas size"))
                }
            }
            Err(error) => Err(image_error(error)),
        };
        // `image`'s GIF frames repeat an error rather than end, which would loop playback on it.
        self.ended = result.is_err();
        Some(result)
    }
}

impl Iterator for Frames<'_> {
    type Item = Result<Frame, DecodeError>;

    fn next(&mut self) -> Option<Self::Item> {
        Some(self.next_canvas()?.map(|(pixels, delay)| {
            let (size, pixels) = shrink_to_fit(self.canvas, pixels, self.max_dim);
            Frame {
                size,
                pixels,
                delay,
            }
        }))
    }
}

type Opened<'a> = ([u32; 2], image::Frames<'a>, Option<bool>);

fn open_gif<'a, D: AsRef<[u8]> + 'a>(data: D) -> Result<Opened<'a>, DecodeError> {
    // The logical screen size follows the signature. It is read here, before the decoder,
    // because the `gif` crate reports a huge one as damage, not as too large.
    let Some(screen) = data.as_ref().get(6..10) else {
        return Err(DecodeError::cut_short());
    };
    let width = u16::from_le_bytes([screen[0], screen[1]]);
    let height = u16::from_le_bytes([screen[2], screen[3]]);
    let canvas = checked_canvas((width.into(), height.into()))?;
    if u64::from(width) * u64::from(height) * 4 > GIF_FRAME_BYTES {
        return Err(DecodeError::Unsupported(format!(
            "Too large to open: a GIF of {width} × {height} pixels"
        )));
    }
    let decoder = GifDecoder::new(Cursor::new(data)).map_err(image_error)?;
    Ok((canvas, decoder.into_frames(), None))
}

fn open_webp<'a, D: AsRef<[u8]> + 'a>(data: D) -> Result<Opened<'a>, DecodeError> {
    // `image` exposes only the animation flag, and a flagged WebP may hold a single frame.
    let frame_count = image_webp::WebPDecoder::new(Cursor::new(data.as_ref()))
        .map_err(webp_error)?
        .num_frames();
    let decoder = WebPDecoder::new(Cursor::new(data)).map_err(image_error)?;
    let canvas = checked_canvas(decoder.dimensions())?;
    if decoder.has_animation() {
        return Ok((canvas, decoder.into_frames(), Some(frame_count > 1)));
    }
    // `image`'s WebP frames panic on a still WebP, so it decodes as a still image.
    let still = std::iter::once_with(move || {
        let image = DynamicImage::from_decoder(decoder)?;
        Ok(image::Frame::new(image.into_rgba8()))
    });
    Ok((canvas, image::Frames::new(Box::new(still)), Some(false)))
}

/// Checked before any frame is decoded: the frames are allocated at this size.
pub(super) fn checked_canvas((width, height): (u32, u32)) -> Result<[u32; 2], DecodeError> {
    if width == 0 || height == 0 {
        return Err(DecodeError::damaged("the image has no pixels"));
    }
    check_size(width, height)?;
    Ok([width, height])
}

fn webp_error(error: image_webp::DecodingError) -> DecodeError {
    match error {
        // The data is in memory, so an I/O error means it ran out.
        image_webp::DecodingError::IoError(_) => DecodeError::cut_short(),
        image_webp::DecodingError::ImageTooLarge
        | image_webp::DecodingError::MemoryLimitExceeded => {
            DecodeError::Unsupported("Too large to open".to_owned())
        }
        e => DecodeError::damaged(e),
    }
}
