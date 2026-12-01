//! An animated WebP's frames for playback, decoded several at once on helper threads and
//! composited in order. `image-webp` alone decodes a 3840 × 2160 lossy frame in about 130 ms, so
//! one thread plays a 30 fps 4K WebP at about 8 frames a second. Unlike a GIF's, an animated
//! WebP's frames are independent bitstreams (each `ANMF` chunk holds its own `VP8L`, or `VP8` with
//! an optional `ALPH`); only compositing needs the frame before. So each frame is wrapped as a
//! standalone WebP and decoded by whichever helper is free, and the playback thread composites the
//! results in order.
//!
//! The frames match `image`'s sequential `WebPDecoder::into_frames` (which the decode workers use
//! for the first frame) pixel for pixel, except after a frame disposed to the background, which
//! `image` does not clear: see [`Canvas::paint`].

use std::collections::HashMap;
use std::io::Cursor;
use std::num::NonZeroUsize;
use std::ops::Range;
use std::panic::{self, AssertUnwindSafe};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::Duration;

use crate::image_file::domain::Format;
use crate::load::domain::confirm;
use crate::load::infrastructure::frames::{Frame, checked_canvas};
use crate::load::infrastructure::shrink_to_fit;

/// Helpers past this add little: compositing and the main thread's upload then set the pace.
const MAX_HELPERS: usize = 8;

/// `image-webp` refuses a frame wider or taller than this.
const MAX_FRAME_SIDE: u32 = 16384;

/// Helper threads for one animated WebP: one fewer than the cores, so the playback thread and the
/// main thread keep one between them, capped at [`MAX_HELPERS`] and at least 1.
pub(super) fn helper_count() -> usize {
    let cores = thread::available_parallelism().map_or(1, NonZeroUsize::get);
    cores.saturating_sub(1).clamp(1, MAX_HELPERS)
}

/// An animated WebP's frames as parsed from its chunks, borrowing the file's bytes. The bytes are
/// untrusted: every length and rectangle is checked against the file and canvas before use, and
/// the frames end at the first chunk that fails a check, as they end at a frame that fails to
/// decode.
pub(super) struct AnimatedWebp<'a> {
    data: &'a [u8],
    canvas: [u32; 2],
    /// The `VP8X` alpha flag is off. `image` then hands each frame out as RGB, so its alpha reads
    /// as 255 whatever the canvas holds, while compositing still uses the canvas's own alpha.
    opaque: bool,
    frames: Vec<FrameChunk>,
}

struct FrameChunk {
    /// Offset and size on the canvas, checked to lie within it.
    rect: [u32; 4],
    delay: Duration,
    blend: bool,
    /// Clear the rectangle to transparent black once this frame has been shown.
    dispose: bool,
    /// Payload of the frame's `ALPH` chunk, when it is lossy with alpha.
    alpha: Option<Range<usize>>,
    /// FourCC and payload of its `VP8 ` or `VP8L` chunk.
    image: ([u8; 4], Range<usize>),
}

/// One decoded frame rectangle, before compositing.
struct Layer {
    /// RGBA8, the frame rectangle's size; opaque frames carry alpha 255.
    pixels: Vec<u8>,
    /// Whether the bitstream carries alpha (`VP8L`, or `ALPH` with `VP8 `). A frame without it is
    /// copied over the canvas even when the file asks for blending, as `image-webp` does.
    has_alpha: bool,
}

impl<'a> AnimatedWebp<'a> {
    /// The frames of `data` if it is an animated WebP of more than one frame; `None` for a still
    /// WebP, a one-frame animation or a file that does not open, which take the sequential path.
    pub(super) fn open(data: &'a [u8]) -> Option<Self> {
        confirm(Format::Webp, data).ok()?;
        let decoder = image_webp::WebPDecoder::new(Cursor::new(data)).ok()?;
        if !decoder.is_animated() || decoder.num_frames() < 2 {
            return None;
        }
        let canvas = checked_canvas(decoder.dimensions()).ok()?;
        Some(Self {
            data,
            canvas,
            opaque: !decoder.has_alpha(),
            frames: parse_frames(data, canvas),
        })
    }

    /// Frame `index`'s rectangle, decoded on its own; `None` if it fails to decode.
    fn decode(&self, index: usize) -> Option<Layer> {
        let wrapped = self.frames[index].standalone(self.data)?;
        let mut decoder = image_webp::WebPDecoder::new(Cursor::new(&wrapped)).ok()?;
        let mut pixels = vec![0; decoder.output_buffer_size()?];
        // The wrapper's `VP8X` holds the frame's size, which `read_image` checks the bitstream
        // against, as `image-webp` checks it against the `ANMF` rectangle in an animation.
        decoder.read_image(&mut pixels).ok()?;
        let has_alpha = decoder.has_alpha();
        if !has_alpha {
            pixels = pixels
                .chunks_exact(3)
                .flat_map(|rgb| [rgb[0], rgb[1], rgb[2], 255])
                .collect();
        }
        Some(Layer { pixels, has_alpha })
    }
}

/// Every `ANMF` chunk's frame, in file order, up to the first that fails a check. Other chunks are
/// skipped; only the RIFF's own length and the file's bound the walk.
fn parse_frames(data: &[u8], canvas: [u32; 2]) -> Vec<FrameChunk> {
    let riff_end = data
        .get(4..8)
        .map_or(0, |size| {
            u32::from_le_bytes(size.try_into().unwrap()) as usize
        })
        .saturating_add(8);
    let data = &data[..data.len().min(riff_end)];
    let mut frames = Vec::new();
    // After `RIFF`, its length and `WEBP`.
    let mut at = 12;
    while let Some((fourcc, payload)) = chunk_at(data, at) {
        if &fourcc == b"ANMF" {
            let Some(frame) = parse_anmf(data, payload.clone(), canvas) else {
                break;
            };
            frames.push(frame);
        }
        at = padded_end(&payload);
    }
    frames
}

/// The chunk whose header starts at `at`: its FourCC and payload, if both lie within `data`.
fn chunk_at(data: &[u8], at: usize) -> Option<([u8; 4], Range<usize>)> {
    let header = data.get(at..at.checked_add(8)?)?;
    let fourcc = header[..4].try_into().unwrap();
    let size = u32::from_le_bytes(header[4..].try_into().unwrap()) as usize;
    let start = at + 8;
    let end = start.checked_add(size)?;
    (end <= data.len()).then_some((fourcc, start..end))
}

/// Where the chunk after one with this payload starts: chunks are padded to an even length.
fn padded_end(payload: &Range<usize>) -> usize {
    payload.end.saturating_add(payload.len() % 2)
}

fn parse_anmf(data: &[u8], anmf: Range<usize>, canvas: [u32; 2]) -> Option<FrameChunk> {
    let header = data.get(anmf.start..anmf.start.checked_add(16)?)?;
    if anmf.len() < 16 {
        return None;
    }
    let u24 = |at: usize| u32::from_le_bytes([header[at], header[at + 1], header[at + 2], 0]);
    let [x, y, width, height] = [u24(0) * 2, u24(3) * 2, u24(6) + 1, u24(9) + 1];
    if width > MAX_FRAME_SIDE
        || height > MAX_FRAME_SIDE
        || x + width > canvas[0]
        || y + height > canvas[1]
    {
        return None;
    }
    let delay = Duration::from_millis(u24(12).into());
    let blend = header[15] & 0b10 == 0;
    let dispose = header[15] & 0b01 != 0;

    // Sub-chunks must lie within the frame's own chunk.
    let inside = &data[..anmf.end];
    let (fourcc, first) = chunk_at(inside, anmf.start + 16)?;
    let (alpha, image) = match &fourcc {
        b"VP8 " | b"VP8L" => (None, (fourcc, first)),
        b"ALPH" => match chunk_at(inside, padded_end(&first))? {
            (fourcc @ [b'V', b'P', b'8', b' '], image) => (Some(first), (fourcc, image)),
            _ => return None,
        },
        _ => return None,
    };
    Some(FrameChunk {
        rect: [x, y, width, height],
        delay,
        blend,
        dispose,
        alpha,
        image,
    })
}

impl FrameChunk {
    /// The frame as a still WebP of its rectangle's size: a `VP8X` header, flagged for alpha when
    /// the bitstream has it so `image-webp` decodes to RGBA, then the frame's chunks. `None` only
    /// when the chunks are too long for one RIFF.
    fn standalone(&self, data: &[u8]) -> Option<Vec<u8>> {
        let [_, _, width, height] = self.rect;
        let has_alpha = self.alpha.is_some() || &self.image.0 == b"VP8L";
        let chunks = self
            .alpha
            .clone()
            .map(|alpha| (*b"ALPH", alpha))
            .into_iter()
            .chain([self.image.clone()]);
        let mut out = Vec::new();
        out.extend(b"RIFF\0\0\0\0WEBPVP8X");
        out.extend(10u32.to_le_bytes());
        out.extend([if has_alpha { 0x10 } else { 0 }, 0, 0, 0]);
        out.extend(&(width - 1).to_le_bytes()[..3]);
        out.extend(&(height - 1).to_le_bytes()[..3]);
        for (fourcc, payload) in chunks {
            let payload = &data[payload];
            out.extend(fourcc);
            out.extend(u32::try_from(payload.len()).ok()?.to_le_bytes());
            out.extend(payload);
            if payload.len() % 2 == 1 {
                out.push(0);
            }
        }
        let riff = u32::try_from(out.len() - 8).ok()?;
        out[4..8].copy_from_slice(&riff.to_le_bytes());
        Some(out)
    }
}

/// The canvas frames are composited onto, from transparent black at the start of each loop.
struct Canvas {
    size: [u32; 2],
    pixels: Vec<u8>,
    opaque: bool,
    /// The last frame's rectangle, when it is to be cleared before the next frame paints.
    dispose: Option<[u32; 4]>,
    /// [`BAND_PIXELS`], or fewer in tests so tiny canvases paint in bands too.
    band_pixels: usize,
}

impl Canvas {
    fn new(size: [u32; 2], opaque: bool) -> Self {
        Self {
            size,
            pixels: vec![0; size[0] as usize * size[1] as usize * 4],
            opaque,
            dispose: None,
            band_pixels: BAND_PIXELS,
        }
    }

    /// Paints `layer` over the canvas at `frame`'s rectangle and returns the frame as shown.
    ///
    /// Disposal follows the container rules as libwebp's `WebPAnimDecoder` and browsers apply
    /// them: a frame marked dispose-to-background has its rectangle cleared to transparent black
    /// before the next frame paints, whatever background colour `ANIM` gives, which the spec calls
    /// a hint. `image-webp` 0.2, under `image`, clears only when a background colour has been set
    /// on its decoder, which `image` never does, so from the frame after a disposed one these
    /// frames differ from `image`'s; the first frame, all the decode workers take, never does.
    /// Everything else follows `image-webp`'s `read_frame`, so the frames otherwise match
    /// `image`'s pixel for pixel: blending uses its integer approximation ([`blend`]), which even
    /// shifts an opaque pixel by one level.
    ///
    /// Rows are independent, so a large canvas is painted in horizontal bands on scoped threads:
    /// on one thread, blending a 3840 × 2160 frame and copying it out took about 17 ms, half a
    /// 30 fps frame's time, and the playback thread composites every frame.
    fn paint(&mut self, frame: &FrameChunk, layer: &Layer) -> Vec<u8> {
        let row_bytes = self.size[0] as usize * 4;
        let rows = self.size[1] as usize;
        let mut shown = vec![0; self.pixels.len()];
        let paint = Paint {
            row_bytes,
            frame,
            layer,
            clear: self.dispose.take(),
            opaque: self.opaque,
        };
        if frame.dispose {
            self.dispose = Some(frame.rect);
        }
        let bands = (self.pixels.len() / 4)
            .div_ceil(self.band_pixels)
            .min(thread::available_parallelism().map_or(1, NonZeroUsize::get));
        let band_rows = rows.div_ceil(bands.max(1)).max(1);
        let mut bands = self
            .pixels
            .chunks_mut(band_rows * row_bytes)
            .zip(shown.chunks_mut(band_rows * row_bytes))
            .enumerate()
            .map(|(band, (canvas, shown))| (band * band_rows, canvas, shown));
        // The first band runs here, so a small canvas starts no thread.
        let first = bands.next();
        thread::scope(|scope| {
            for (top, canvas, shown) in bands {
                scope.spawn(move || paint.band(top, canvas, shown));
            }
            if let Some((top, canvas, shown)) = first {
                paint.band(top, canvas, shown);
            }
        });
        shown
    }
}

/// Pixels per band when a canvas is painted in bands: enough that starting a thread costs little
/// beside the band's work.
const BAND_PIXELS: usize = 1 << 20;

/// One frame's paint, shared by every band.
#[derive(Clone, Copy)]
struct Paint<'a> {
    row_bytes: usize,
    frame: &'a FrameChunk,
    layer: &'a Layer,
    /// The previous frame's rectangle, when it was disposed to the background.
    clear: Option<[u32; 4]>,
    opaque: bool,
}

impl Paint<'_> {
    /// Paints the canvas rows from `top` held in `canvas`, and copies them into `shown`, the same
    /// rows of the frame handed out.
    fn band(self, top: usize, canvas: &mut [u8], shown: &mut [u8]) {
        let [x, y, width, height] = self.frame.rect.map(|n| n as usize);
        let rows = canvas.chunks_exact_mut(self.row_bytes);
        for ((row, canvas), shown) in (top..)
            .zip(rows)
            .zip(shown.chunks_exact_mut(self.row_bytes))
        {
            if let Some(clear) = self.clear {
                let [x, y, width, height] = clear.map(|n| n as usize);
                if (y..y + height).contains(&row) {
                    canvas[x * 4..][..width * 4].fill(0);
                }
            }
            if (y..y + height).contains(&row) {
                let from = &self.layer.pixels[(row - y) * width * 4..][..width * 4];
                let to = &mut canvas[x * 4..][..width * 4];
                if self.layer.has_alpha && self.frame.blend {
                    blend_row(from, to);
                } else {
                    to.copy_from_slice(from);
                }
            }
            shown.copy_from_slice(canvas);
            if self.opaque {
                shown.chunks_exact_mut(4).for_each(|pixel| pixel[3] = 255);
            }
        }
    }
}

/// One row of RGBA `src` blended over `dst` by [`blend`]. Encoders mostly mark a frame's pixels
/// either unchanged (alpha 0) or replaced (alpha 255), and a row of only those takes a branch-free
/// loop the compiler can vectorise.
fn blend_row(src: &[u8], dst: &mut [u8]) {
    let pixels = src.chunks_exact(4).zip(dst.chunks_exact_mut(4));
    if src
        .chunks_exact(4)
        .any(|pixel| pixel[3] != 0 && pixel[3] != 255)
    {
        for (src, dst) in pixels {
            let blended = blend(src.try_into().unwrap(), dst.try_into().unwrap());
            dst.copy_from_slice(&blended);
        }
        return;
    }
    for (src, dst) in pixels {
        // All ones where `src` is transparent, keeping `dst`; zero where it is opaque.
        let keep = u8::from(src[3] == 0).wrapping_neg();
        for channel in 0..3 {
            dst[channel] = (dst[channel] & keep) | (src[channel].saturating_sub(1) & !keep);
        }
        dst[3] |= !keep;
    }
}

/// `src` over `dst`, neither premultiplied: `image-webp` 0.2's `do_alpha_blending` (libwebp's
/// `BlendPixelNonPremult` with a rounder divide by 255), copied because it is private there and the
/// frames must match it exactly.
fn blend(src: [u8; 4], dst: [u8; 4]) -> [u8; 4] {
    match src[3] {
        0 => dst,
        // Worked out, for `blend_row`'s vectorised loop: `dst` drops out and the scale is
        // (2^24 − 1) / 2^24, so each channel comes out one level lower.
        255 => [
            src[0].saturating_sub(1),
            src[1].saturating_sub(1),
            src[2].saturating_sub(1),
            255,
        ],
        _ => blend_translucent(src, dst),
    }
}

fn blend_translucent(src: [u8; 4], dst: [u8; 4]) -> [u8; 4] {
    let src_a = u32::from(src[3]);
    let div_by_255 = |v: u32| (((v + 0x80) >> 8) + v + 0x80) >> 8;
    let dst_a = div_by_255(u32::from(dst[3]) * (255 - src_a));
    let blend_a = src_a + dst_a;
    let scale = (1 << 24) / blend_a;
    let channel = |n: usize| {
        let unscaled = u32::from(src[n]) * src_a + u32::from(dst[n]) * dst_a;
        ((unscaled * scale) >> 24) as u8
    };
    [channel(0), channel(1), channel(2), blend_a as u8]
}

/// Decodes `webp`'s frames on `helpers` threads for as long as `run` runs, which takes each loop's
/// frames in order from [`Parallel::pass`]. The helpers end before this returns: dropping out of
/// `run` wakes any that wait, and one decoding finishes its frame first.
pub(super) fn with_helpers<R>(
    webp: &AnimatedWebp,
    max_dim: u32,
    helpers: usize,
    run: impl FnOnce(&Parallel) -> R,
) -> R {
    let parallel = Parallel {
        webp,
        max_dim,
        helpers,
        work: Mutex::new(Work {
            pass: 0,
            next: 0,
            limit: 0,
            end: webp.frames.len(),
            decoded: HashMap::new(),
            closed: false,
        }),
        jobs: Condvar::new(),
        results: Condvar::new(),
    };
    thread::scope(|scope| {
        for _ in 0..helpers {
            thread::Builder::new()
                .name("playback helper".to_owned())
                .spawn_scoped(scope, || parallel.help())
                .expect("the OS starts a thread");
        }
        // Closes on the way out even if `run` panics, so the scope's join never waits forever.
        let _close = Close(&parallel);
        run(&parallel)
    })
}

/// The playback thread's view of the helpers.
pub(super) struct Parallel<'a> {
    webp: &'a AnimatedWebp<'a>,
    max_dim: u32,
    helpers: usize,
    work: Mutex<Work>,
    /// Signalled when helpers may take more frames, or must stop.
    jobs: Condvar,
    /// Signalled when a helper has decoded a frame.
    results: Condvar,
}

struct Work {
    /// Counts loops, so a frame decoded for a loop that has since restarted is dropped.
    pass: u64,
    /// The next frame of this loop for a helper to take.
    next: usize,
    /// Helpers take frames below this: one per helper past the frame the playback thread waits
    /// for, which bounds the decoded frames held in RAM.
    limit: usize,
    /// Frames in a loop: all parsed, cut back to the first that failed to decode, so later loops
    /// do not decode past it.
    end: usize,
    /// Decoded frames of this loop not yet composited; `None` for one that failed.
    decoded: HashMap<usize, Option<Layer>>,
    closed: bool,
}

impl Parallel<'_> {
    /// Nothing panics while holding the lock (decoding runs unlocked and its panics are caught),
    /// so poisoning means nothing here.
    fn lock(&self) -> MutexGuard<'_, Work> {
        self.work
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn wait<'g>(&self, condvar: &Condvar, guard: MutexGuard<'g, Work>) -> MutexGuard<'g, Work> {
        condvar
            .wait(guard)
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// One loop's frames from frame 1 on a fresh canvas, ending where the frames end or at the
    /// first that fails to decode or composite. Starting a pass abandons the one before.
    pub(super) fn pass(&self) -> Pass<'_> {
        let mut work = self.lock();
        work.pass += 1;
        work.next = 0;
        work.limit = self.helpers;
        work.decoded.clear();
        drop(work);
        self.jobs.notify_all();
        Pass {
            parallel: self,
            canvas: Canvas::new(self.webp.canvas, self.webp.opaque),
            index: 0,
            ended: false,
        }
    }

    /// A helper's loop: take the next frame allowed, decode it unlocked, hand it back.
    fn help(&self) {
        loop {
            let (pass, index) = {
                let mut work = self.lock();
                while !work.closed && work.next >= work.end.min(work.limit) {
                    work = self.wait(&self.jobs, work);
                }
                if work.closed {
                    return;
                }
                work.next += 1;
                (work.pass, work.next - 1)
            };
            // The decoder is third-party and the file untrusted: a panic is a failed frame.
            let layer = panic::catch_unwind(AssertUnwindSafe(|| self.webp.decode(index)))
                .ok()
                .flatten();
            let mut work = self.lock();
            if work.pass == pass {
                work.decoded.insert(index, layer);
                drop(work);
                self.results.notify_all();
            }
        }
    }
}

struct Close<'a, 'b>(&'a Parallel<'b>);

impl Drop for Close<'_, '_> {
    fn drop(&mut self) {
        self.0.lock().closed = true;
        self.0.jobs.notify_all();
    }
}

/// One loop's frames, composited in order as the helpers deliver them.
pub(super) struct Pass<'a> {
    parallel: &'a Parallel<'a>,
    canvas: Canvas,
    index: usize,
    ended: bool,
}

impl Pass<'_> {
    /// Frames from here on are not part of the loop, in this pass or later ones.
    fn end_here(&mut self) {
        let mut work = self.parallel.lock();
        work.end = work.end.min(self.index);
        self.ended = true;
    }
}

impl Iterator for Pass<'_> {
    type Item = Frame;

    fn next(&mut self) -> Option<Frame> {
        if self.ended {
            return None;
        }
        let parallel = self.parallel;
        let layer = {
            let mut work = parallel.lock();
            if self.index >= work.end {
                self.ended = true;
                return None;
            }
            // Frame `index` is below both `end` and `limit`, so a helper takes it.
            let layer = loop {
                if let Some(layer) = work.decoded.remove(&self.index) {
                    break layer;
                }
                work = parallel.wait(&parallel.results, work);
            };
            work.limit = self.index + 1 + parallel.helpers;
            drop(work);
            parallel.jobs.notify_all();
            layer
        };
        let Some(layer) = layer else {
            self.end_here();
            return None;
        };
        let frame = &parallel.webp.frames[self.index];
        // `shrink_to_fit` runs a third-party resizer, caught as the decoders are.
        let shown = panic::catch_unwind(AssertUnwindSafe(|| {
            let pixels = self.canvas.paint(frame, &layer);
            shrink_to_fit(parallel.webp.canvas, pixels, parallel.max_dim)
        }));
        let Ok((size, pixels)) = shown else {
            self.end_here();
            return None;
        };
        self.index += 1;
        Some(Frame {
            size,
            pixels,
            delay: frame.delay,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use image::AnimationDecoder;
    use image::codecs::webp::WebPDecoder;

    use super::*;

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures")
                .join(name),
        )
        .unwrap()
    }

    /// `image`'s own frames, decoded one after another: the oracle.
    fn sequential(data: &[u8]) -> Vec<(Vec<u8>, Duration)> {
        let decoder = WebPDecoder::new(Cursor::new(data)).unwrap();
        decoder
            .into_frames()
            .map_while(Result::ok)
            .map(|frame| {
                let delay = Duration::from(frame.delay());
                (frame.into_buffer().into_raw(), delay)
            })
            .collect()
    }

    /// Two loops' frames through three helpers, so several decode at once even in tests.
    fn parallel(data: &[u8], max_dim: u32) -> [Vec<Frame>; 2] {
        let webp = AnimatedWebp::open(data).expect("an animated WebP");
        with_helpers(&webp, max_dim, 3, |parallel| {
            [parallel.pass().collect(), parallel.pass().collect()]
        })
    }

    fn assert_matches_image(data: &[u8], name: &str) {
        let expected = sequential(data);
        assert!(expected.len() > 1, "{name}");
        for (pass, frames) in parallel(data, 16384).into_iter().enumerate() {
            let frames: Vec<_> = frames
                .into_iter()
                .map(|frame| (frame.pixels, frame.delay))
                .collect();
            assert!(frames == expected, "{name}, loop {pass}");
        }
    }

    /// Byte offsets of each `ANMF` chunk's header.
    fn anmf_offsets(data: &[u8]) -> Vec<usize> {
        let mut offsets = Vec::new();
        let mut at = 12;
        while let Some((fourcc, payload)) = chunk_at(data, at) {
            if &fourcc == b"ANMF" {
                offsets.push(at);
            }
            at = padded_end(&payload);
        }
        offsets
    }

    /// `data` with each frame's flags byte (bit 1: no blending; bit 0: dispose to background)
    /// replaced by `flags(frame)`.
    fn with_flags(data: &[u8], flags: impl Fn(usize) -> u8) -> Vec<u8> {
        let mut data = data.to_vec();
        for (n, at) in anmf_offsets(&data).into_iter().enumerate() {
            data[at + 8 + 15] = flags(n);
        }
        data
    }

    #[test]
    fn frames_match_images_sequential_frames() {
        // ImageMagick's choices, in each fixture: full-canvas frames, VP8L, the VP8X alpha flag
        // off, blending opaque frames (animated.webp); lossy sub-canvas frames, blended
        // (animated-lossy.webp); lossy with ALPH and lossless with alpha, sub-canvas frames with
        // no blending (animated-lossy-alpha.webp, animated-lossless-alpha.webp).
        for name in [
            "animated.webp",
            "animated-lossy.webp",
            "animated-lossy-alpha.webp",
            "animated-lossless-alpha.webp",
        ] {
            assert_matches_image(&fixture(name), name);
        }
        // Flags ImageMagick did not choose: translucent frames blended over the ones before, all
        // or every other one. Disposal is left out, as `image` ignores it: see
        // `a_frame_disposed_to_the_background_is_cleared_before_the_next`.
        for name in ["animated-lossy-alpha.webp", "animated-lossless-alpha.webp"] {
            let data = fixture(name);
            let blended = with_flags(&data, |_| 0);
            assert_matches_image(&blended, &format!("{name}, blended"));
            let mixed = with_flags(&data, |n| if n % 2 == 0 { 0 } else { 0b10 });
            assert_matches_image(&mixed, &format!("{name}, every other frame blended"));
        }
        // Translucent frames in a file whose VP8X alpha flag is off.
        let mut unflagged = fixture("animated-lossless-alpha.webp");
        assert_eq!(&unflagged[12..16], b"VP8X");
        unflagged[20] &= !0x10;
        assert_matches_image(&unflagged, "animated-lossless-alpha.webp, alpha flag off");
    }

    /// A 4 × 2 animated WebP whose frames are solid colours, each `(colour, [x, y, width,
    /// height], flags)` with the flags byte as stored (bit 1: no blending; bit 0: dispose to
    /// background), encoded lossless so the colours come back exact. `ANIM`'s background is
    /// opaque white, which disposal must not use.
    fn solid_frames(frames: &[([u8; 4], [u32; 4], u8)]) -> Vec<u8> {
        let mut chunks = Vec::new();
        chunks.extend(b"VP8X");
        chunks.extend(10u32.to_le_bytes());
        chunks.extend([0x12, 0, 0, 0, 3, 0, 0, 1, 0, 0]);
        chunks.extend(b"ANIM");
        chunks.extend(6u32.to_le_bytes());
        chunks.extend([255, 255, 255, 255, 0, 0]);
        for &(colour, [x, y, width, height], flags) in frames {
            let mut still = Vec::new();
            let pixels = colour.repeat((width * height) as usize);
            image::codecs::webp::WebPEncoder::new_lossless(&mut still)
                .encode(&pixels, width, height, image::ExtendedColorType::Rgba8)
                .unwrap();
            let (fourcc, payload) = chunk_at(&still, 12).unwrap();
            assert_eq!(&fourcc, b"VP8L");
            let mut anmf = Vec::new();
            for value in [x / 2, y / 2, width - 1, height - 1, 100] {
                anmf.extend(&value.to_le_bytes()[..3]);
            }
            anmf.push(flags);
            anmf.extend(&still[payload.start - 8..padded_end(&payload)]);
            chunks.extend(b"ANMF");
            chunks.extend(u32::try_from(anmf.len()).unwrap().to_le_bytes());
            chunks.extend(&anmf);
        }
        let mut data = Vec::from(*b"RIFF");
        data.extend(u32::try_from(chunks.len() + 4).unwrap().to_le_bytes());
        data.extend(b"WEBP");
        data.extend(chunks);
        data
    }

    #[test]
    fn a_frame_disposed_to_the_background_is_cleared_before_the_next() {
        const RED: [u8; 4] = [255, 0, 0, 255];
        const GREEN: [u8; 4] = [0, 255, 0, 255];
        const BLUE: [u8; 4] = [0, 0, 255, 255];
        const CLEAR: [u8; 4] = [0, 0, 0, 0];
        let data = solid_frames(&[
            // The whole canvas red, then disposed.
            (RED, [0, 0, 4, 2], 0b11),
            // Green on the right half, kept.
            (GREEN, [2, 0, 2, 2], 0b10),
            // Blue on the left half, over what is left.
            (BLUE, [0, 0, 2, 2], 0b10),
        ]);
        // Rows of four pixels, two rows each.
        let canvas = |left: [u8; 4], right: [u8; 4]| [left, left, right, right].concat().repeat(2);
        let expected = [canvas(RED, RED), canvas(CLEAR, GREEN), canvas(BLUE, GREEN)];
        for (pass, frames) in parallel(&data, 16384).into_iter().enumerate() {
            let frames: Vec<_> = frames.into_iter().map(|frame| frame.pixels).collect();
            assert_eq!(frames, expected, "loop {pass}");
        }
        // `image` leaves the red under the green, the divergence `Canvas::paint` describes.
        let image_frames: Vec<_> = sequential(&data)
            .into_iter()
            .map(|(pixels, _)| pixels)
            .collect();
        assert_eq!(image_frames[0], expected[0]);
        assert_eq!(image_frames[1], canvas(RED, GREEN));
    }

    #[test]
    fn painting_in_bands_paints_the_same_frames() {
        let disposed = solid_frames(&[
            ([255, 0, 0, 255], [0, 0, 4, 2], 0b11),
            ([0, 255, 0, 128], [2, 0, 2, 2], 0b00),
            ([0, 0, 255, 255], [0, 0, 2, 2], 0b01),
        ]);
        let blended = with_flags(&fixture("animated-lossy-alpha.webp"), |_| 0);
        for (name, data) in [
            ("animated-lossy.webp", fixture("animated-lossy.webp")),
            (
                "animated-lossless-alpha.webp",
                fixture("animated-lossless-alpha.webp"),
            ),
            ("animated-lossy-alpha.webp, blended", blended),
            ("solid frames, disposed", disposed),
        ] {
            let webp = AnimatedWebp::open(&data).unwrap();
            let mut whole = Canvas::new(webp.canvas, webp.opaque);
            // A band a row, or as many as there are cores.
            let mut banded = Canvas {
                band_pixels: 1,
                ..Canvas::new(webp.canvas, webp.opaque)
            };
            for (index, frame) in webp.frames.iter().enumerate() {
                let layer = webp.decode(index).unwrap();
                let expected = whole.paint(frame, &layer);
                assert!(
                    banded.paint(frame, &layer) == expected,
                    "{name}, frame {index}"
                );
            }
        }
    }

    #[test]
    fn frames_are_downscaled_to_fit() {
        let [frames, _] = parallel(&fixture("animated-lossy.webp"), 16);
        assert_eq!(frames.len(), 3);
        for frame in frames {
            assert_eq!(frame.size, [16, 12]);
            assert_eq!(frame.pixels.len(), 16 * 12 * 4);
        }
    }

    #[test]
    fn a_still_webp_or_one_frame_is_left_to_the_sequential_path() {
        assert!(AnimatedWebp::open(&fixture("still-lossy.webp")).is_none());
        let data = fixture("animated.webp");
        let second = anmf_offsets(&data)[1];
        let mut one_frame = data[..second].to_vec();
        let riff = u32::try_from(one_frame.len() - 8).unwrap();
        one_frame[4..8].copy_from_slice(&riff.to_le_bytes());
        assert!(AnimatedWebp::open(&one_frame).is_none());
    }

    /// The frames of a damaged copy of `animated.webp` (three frames), which must be the
    /// undamaged file's first `count`, in both loops.
    fn assert_ends_after(damaged: &[u8], count: usize, case: &str) {
        let expected = sequential(&fixture("animated.webp"));
        for (pass, frames) in parallel(damaged, 16384).into_iter().enumerate() {
            let frames: Vec<_> = frames
                .into_iter()
                .map(|frame| (frame.pixels, frame.delay))
                .collect();
            assert!(frames == expected[..count], "{case}, loop {pass}");
        }
    }

    #[test]
    fn a_damaged_chunk_ends_the_frames_before_it() {
        let data = fixture("animated.webp");
        let [_, second, third] = anmf_offsets(&data)[..] else {
            panic!("three frames");
        };
        let size_at = |anmf: usize| anmf + 4;
        // The frame's VP8L header follows the ANMF header (8 bytes) and its own 16-byte header.
        let vp8l_at = |anmf: usize| anmf + 8 + 16;

        assert_ends_after(
            &data[..third + 40],
            2,
            "cut inside the last frame's bitstream",
        );
        // `image-webp` will not open a file cut inside a frame header, so neither path gets this
        // far with one; the parsing is checked on its own.
        assert_eq!(parse_frames(&data[..second + 20], [8, 4]).len(), 1);

        let mut past_file = data.clone();
        past_file[size_at(third)..][..4].copy_from_slice(&0xFFFF_FFF0u32.to_le_bytes());
        assert_ends_after(&past_file, 2, "a frame's length past the file");

        let mut past_frame = data.clone();
        past_frame[size_at(vp8l_at(second))..][..4].copy_from_slice(&1000u32.to_le_bytes());
        assert_ends_after(&past_frame, 1, "a bitstream's length past its frame");

        let mut off_canvas = data.clone();
        // X offset, stored halved: 2 × 1 + 8 wide passes the 8-pixel canvas.
        off_canvas[second + 8] = 1;
        assert_ends_after(&off_canvas, 1, "a frame rectangle past the canvas");

        let mut undecodable = data.clone();
        // The VP8L signature byte.
        assert_eq!(undecodable[vp8l_at(third) + 8], 0x2F);
        undecodable[vp8l_at(third) + 8] = 0;
        assert_ends_after(&undecodable, 2, "a frame that fails to decode");

        let mut unknown = data.clone();
        unknown[vp8l_at(second)..][..4].copy_from_slice(b"JUNK");
        assert_ends_after(&unknown, 1, "a frame with no bitstream");
    }

    #[test]
    fn blending_an_opaque_pixel_takes_the_general_formulas_result() {
        for value in 0..=255 {
            for dst in [[0, 0, 0, 0], [200, 100, 50, 128], [255, 255, 255, 255]] {
                let src = [value, 255 - value, value / 2, 255];
                assert_eq!(
                    blend(src, dst),
                    blend_translucent(src, dst),
                    "{src:?} over {dst:?}"
                );
            }
        }
    }

    /// Times a real animated WebP's frames through the helpers, as playback takes them:
    /// `SUPERSLIDE_WEBP_SAMPLE=<webp> cargo test --release webp_frame_time -- --ignored --nocapture`.
    #[test]
    #[ignore = "needs a sample file"]
    fn webp_frame_time() {
        let path = std::env::var_os("SUPERSLIDE_WEBP_SAMPLE").expect("SUPERSLIDE_WEBP_SAMPLE");
        let data = std::fs::read(path).unwrap();
        let webp = AnimatedWebp::open(&data).expect("an animated WebP");
        let helpers = helper_count();
        let started = std::time::Instant::now();
        let mut slowest_paint = Duration::ZERO;
        let count = with_helpers(&webp, 16384, helpers, |parallel| {
            u32::try_from(parallel.pass().count()).unwrap()
        });
        let elapsed = started.elapsed();
        let mut canvas = Canvas::new(webp.canvas, webp.opaque);
        let (mut decoding, mut painting) = (Duration::ZERO, Duration::ZERO);
        let sampled = webp.frames.len().min(30);
        for index in 0..sampled {
            let start = std::time::Instant::now();
            let layer = webp.decode(index).unwrap();
            decoding += start.elapsed();
            let start = std::time::Instant::now();
            canvas.paint(&webp.frames[index], &layer);
            painting += start.elapsed();
            slowest_paint = slowest_paint.max(start.elapsed());
        }
        let sampled = u32::try_from(sampled).unwrap();
        println!(
            "{count} frames on {helpers} helpers in {elapsed:?}, {:?} a frame; alone, a decode \
             takes {:?} and a paint {:?} (slowest {slowest_paint:?})",
            elapsed / count,
            decoding / sampled,
            painting / sampled,
        );
    }

    #[test]
    fn decoding_runs_at_most_one_frame_per_helper_ahead() {
        let data = fixture("animated-lossy-alpha.webp");
        let webp = AnimatedWebp::open(&data).unwrap();
        with_helpers(&webp, 16384, 2, |parallel| {
            let mut pass = parallel.pass();
            pass.next().unwrap();
            // Frame 1 taken, so frames 2 and 3 may decode and frame 4 may not.
            thread::sleep(Duration::from_millis(200));
            let work = parallel.lock();
            assert_eq!(work.next, 3);
            let mut decoded: Vec<_> = work.decoded.keys().copied().collect();
            decoded.sort_unstable();
            assert_eq!(decoded, [1, 2]);
        });
    }
}
