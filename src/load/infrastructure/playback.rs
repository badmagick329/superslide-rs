//! The playback thread: one per animation on screen, decoding its frames in order into a short
//! queue the main thread takes them from when each is due. The decode workers are left to the
//! preload window, since a long animation would otherwise hold a worker for as long as it shows.
//! An animated WebP's frames are decoded on helper threads the playback thread owns
//! (`webp_frames`), since one thread decodes a large one too slowly to keep up.

use std::collections::VecDeque;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread;
use std::time::Instant;

use crate::image_file::domain::Format;
use crate::load::domain::animation::{FirstLoop, FrameClock, KEEP_BYTES};
use crate::load::infrastructure::frames::{Frame, Frames};
use crate::load::infrastructure::webp_frames::{self, AnimatedWebp, helper_count};

/// Frames decoded ahead of the one on screen: enough to ride out one slow frame without holding
/// many full-canvas frames in RAM.
const QUEUE_DEPTH: usize = 3;

/// The main thread's end of one animation's playback. Nothing here blocks: the main thread asks
/// [`Playback::next_due`] when to come back, takes the frame then with [`Playback::take_due`],
/// and is woken through `wake` when a frame lands while none was waiting. Dropping it stops the
/// thread and any helpers promptly, even while the thread waits on a full queue; a frame decode
/// already running finishes first. The thread drops `wake` only after its helpers have ended.
pub struct Playback {
    shared: Arc<Shared>,
    clock: FrameClock,
    /// Position in the loop, from 0, of the frame last taken.
    index: Option<usize>,
    /// When playback paused, while it is paused.
    paused_at: Option<Instant>,
}

struct Shared {
    state: Mutex<State>,
    /// Signalled when the queue gains space or the handle is dropped.
    space: Condvar,
}

#[derive(Default)]
struct State {
    queue: VecDeque<Queued>,
    /// Frames in a loop, once the first loop has ended.
    count: Option<usize>,
    closed: bool,
}

struct Queued {
    index: usize,
    /// Shared, so a loop kept in RAM is replayed without copying its pixels.
    frame: Arc<Frame>,
}

impl Playback {
    /// Starts playing the animation at `path`, whose first frame goes on screen now from the
    /// preload cache: frame 1 is due at once and each later frame its delay after the one before.
    /// Frames are downscaled to fit `max_dim`, as the decode workers do. `wake` is called from the
    /// playback thread when a frame lands in an empty queue, so the main thread can sleep until
    /// then; when it is already holding a frame it knows when to come back.
    ///
    /// A file that no longer reads, or no longer decodes, gives no frames: the first frame stays
    /// on screen.
    pub fn spawn<W>(path: PathBuf, max_dim: u32, wake: W) -> Self
    where
        W: Fn() + Send + 'static,
    {
        Self::spawn_keeping(path, max_dim, KEEP_BYTES, wake)
    }

    /// As [`Playback::spawn`], keeping the first loop in RAM only while it fits `keep_bytes`.
    fn spawn_keeping<W>(path: PathBuf, max_dim: u32, keep_bytes: u64, wake: W) -> Self
    where
        W: Fn() + Send + 'static,
    {
        let shared = Arc::new(Shared {
            state: Mutex::default(),
            space: Condvar::new(),
        });
        let thread_shared = shared.clone();
        thread::Builder::new()
            .name("playback".to_owned())
            .spawn(move || play(&thread_shared, &path, max_dim, keep_bytes, &wake))
            .expect("the OS starts a thread");
        Self {
            shared,
            clock: FrameClock::starting(Instant::now()),
            index: None,
            paused_at: None,
        }
    }

    /// When the next frame is due, which may be past; `None` while no frame has arrived, and a
    /// wake follows when one does. Never `None` for long unless playback has nothing more to show:
    /// a one-frame animation, or a file that would not read again. Always `None` while paused.
    pub fn next_due(&self) -> Option<Instant> {
        if self.paused_at.is_some() {
            return None;
        }
        let waiting = !self.shared.lock().queue.is_empty();
        waiting.then(|| self.clock.due())
    }

    /// The next frame, if it has arrived and is due by `now`; it then counts as shown at `now`.
    /// Pixels and delay are the file's; the delay is already applied to [`Playback::next_due`].
    /// Nothing while paused.
    pub fn take_due(&mut self, now: Instant) -> Option<Arc<Frame>> {
        if self.paused_at.is_some() || now < self.clock.due() {
            return None;
        }
        let queued = self.shared.lock().queue.pop_front()?;
        self.shared.space.notify_one();
        self.clock.shown(now, queued.frame.delay);
        self.index = Some(queued.index);
        Some(queued.frame)
    }

    /// Position in the loop, from 0, of the frame last taken; `None` before the first.
    pub fn index(&self) -> Option<usize> {
        self.index
    }

    /// Frames in a loop, known once the playback thread has decoded the whole first loop.
    pub fn count(&self) -> Option<usize> {
        self.shared.lock().count
    }

    /// Stops handing out frames from `now`, for a minimised window. The thread fills the queue
    /// and then waits on it, so a paused animation costs no CPU. Pausing twice keeps the first
    /// time.
    pub fn pause(&mut self, now: Instant) {
        self.paused_at.get_or_insert(now);
    }

    /// Plays on from the frame paused at, which keeps whatever was left of its time: the timeline
    /// moves by the pause's length, so nothing is overdue and no frames burst.
    pub fn resume(&mut self, now: Instant) {
        if let Some(paused_at) = self.paused_at.take() {
            self.clock.delay(now.saturating_duration_since(paused_at));
        }
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.shared.lock().closed = true;
        self.shared.space.notify_all();
    }
}

impl Shared {
    /// Neither side panics while holding the lock (decoding runs unlocked), so poisoning means
    /// nothing here.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Queues a frame, waiting while the queue is full. False once the handle is dropped.
    fn push(&self, index: usize, frame: Arc<Frame>, wake: &impl Fn()) -> bool {
        let mut state = self.lock();
        while state.queue.len() >= QUEUE_DEPTH && !state.closed {
            state = self
                .space
                .wait(state)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
        }
        if state.closed {
            return false;
        }
        let was_empty = state.queue.is_empty();
        state.queue.push_back(Queued { index, frame });
        drop(state);
        if was_empty {
            wake();
        }
        true
    }
}

fn play(shared: &Shared, path: &Path, max_dim: u32, keep_bytes: u64, wake: &impl Fn()) {
    let Some(format) = Format::from_path(path) else {
        return;
    };
    // Read whole and closed at once, so the file can be deleted or moved while it plays.
    let Ok(data) = std::fs::read(path) else {
        return;
    };

    // Opening reads untrusted chunk headers through a third-party decoder, caught as decoding is.
    let webp = match format {
        Format::Webp => panic::catch_unwind(|| AnimatedWebp::open(&data))
            .ok()
            .flatten(),
        _ => None,
    };
    match webp {
        Some(webp) => webp_frames::with_helpers(&webp, max_dim, helper_count(), |parallel| {
            play_loops(shared, keep_bytes, wake, || parallel.pass());
        }),
        None => play_loops(shared, keep_bytes, wake, || frames(&data, format, max_dim)),
    }
}

/// Plays the loops `frames` gives, one call per loop, each from frame 1: the first loop to its
/// end, then the kept loop from RAM or each loop decoded again. Returns when the handle is
/// dropped, or at once when there is nothing more to show.
fn play_loops<I>(shared: &Shared, keep_bytes: u64, wake: &impl Fn(), mut frames: impl FnMut() -> I)
where
    I: Iterator<Item = Frame>,
{
    let mut first = FirstLoop::new(keep_bytes);
    for (index, frame) in frames().enumerate() {
        let frame = Arc::new(frame);
        first.decoded(frame.clone(), frame.pixels.len() as u64);
        if !shared.push(index, frame, wake) {
            return;
        }
    }
    let later = first.end();
    shared.lock().count = Some(later.count);
    // One frame, as when damage follows the first, is already on screen: nothing moves.
    if later.count < 2 {
        return;
    }

    match later.kept {
        Some(kept) => loop {
            for (index, frame) in kept.iter().enumerate() {
                if !shared.push(index, frame.clone(), wake) {
                    return;
                }
            }
        },
        None => loop {
            // The bytes and decoder are the same each pass, so damage ends every loop where it
            // ended the first.
            let mut decoded = 0;
            for (index, frame) in frames().enumerate() {
                decoded += 1;
                if !shared.push(index, Arc::new(frame), wake) {
                    return;
                }
            }
            if decoded == 0 {
                return;
            }
        },
    }
}

/// The frames in order, ending at the first error or decoder panic: what decoded before either is
/// the whole animation. Files are untrusted and the decoders third-party, so a panic costs the
/// rest of the animation, not the app.
fn frames(data: &[u8], format: Format, max_dim: u32) -> impl Iterator<Item = Frame> + '_ {
    let mut frames = panic::catch_unwind(|| Frames::open(data, format, max_dim))
        .ok()
        .and_then(Result::ok);
    std::iter::from_fn(move || {
        let next = panic::catch_unwind(AssertUnwindSafe(|| frames.as_mut()?.next()));
        match next {
            Ok(Some(Ok(frame))) => Some(frame),
            _ => {
                frames = None;
                None
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
    use std::time::Duration;

    use super::*;
    use crate::load::domain::animation::shown_for;

    const CANVAS: [u16; 2] = [8, 4];
    /// Delays in hundredths of a second, all different so a frame out of place shows.
    const DELAYS: [u16; 3] = [2, 5, 1];

    /// Three full-canvas frames, each one solid colour.
    fn gif() -> Vec<u8> {
        let mut data = Vec::new();
        let mut encoder = gif::Encoder::new(&mut data, CANVAS[0], CANVAS[1], &[]).unwrap();
        for (n, delay) in DELAYS.into_iter().enumerate() {
            let colour = [[255, 0, 0, 255], [0, 255, 0, 255], [0, 0, 255, 255]][n];
            let mut pixels = colour.repeat(usize::from(CANVAS[0] * CANVAS[1]));
            let mut frame = gif::Frame::from_rgba(CANVAS[0], CANVAS[1], &mut pixels);
            frame.delay = delay;
            encoder.write_frame(&frame).unwrap();
        }
        drop(encoder);
        data
    }

    struct Played {
        playback: Playback,
        wakes: Receiver<()>,
        _dir: tempfile::TempDir,
        path: PathBuf,
    }

    /// Plays `data` as a GIF file, with the loop kept in RAM, as these tiny ones are by default,
    /// or with nothing kept, so every loop is decoded again.
    fn play(data: &[u8], streamed: bool) -> Played {
        play_file(data, "animation.gif", streamed)
    }

    /// As [`play`], for a file named `name`, whose extension gives the format.
    fn play_file(data: &[u8], name: &str, streamed: bool) -> Played {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(name);
        std::fs::write(&path, data).unwrap();
        let (sender, wakes) = mpsc::channel();
        let wake = move || {
            let _ = sender.send(());
        };
        let playback = if streamed {
            Playback::spawn_keeping(path.clone(), 16384, 0, wake)
        } else {
            Playback::spawn(path.clone(), 16384, wake)
        };
        Played {
            playback,
            wakes,
            _dir: dir,
            path,
        }
    }

    impl Played {
        /// The next frame, taken the moment it is due, sleeping between wakes as the main thread
        /// would. Returns when it was due too.
        fn next(&mut self) -> (Instant, Arc<Frame>) {
            loop {
                if let Some(due) = self.playback.next_due() {
                    let frame = self.playback.take_due(due).expect("a frame is due");
                    return (due, frame);
                }
                self.wakes
                    .recv_timeout(Duration::from_secs(10))
                    .expect("a wake when a frame lands");
            }
        }

        /// `loops` loops' frames, checking each one's position and that each was due its
        /// predecessor's delay after it.
        fn loops(&mut self, loops: usize, count: usize) -> Vec<Arc<Frame>> {
            let mut frames = Vec::new();
            let mut previous: Option<(Instant, Duration)> = None;
            for n in 0..loops * count {
                let (due, frame) = self.next();
                assert_eq!(self.playback.index(), Some(n % count));
                if let Some((was_due, delay)) = previous {
                    assert_eq!(due, was_due + shown_for(delay));
                }
                previous = Some((due, frame.delay));
                frames.push(frame);
            }
            frames
        }
    }

    fn colour(frame: &Frame) -> [u8; 4] {
        frame.pixels[..4].try_into().unwrap()
    }

    #[test]
    fn three_loops_play_the_same_frames_whether_kept_or_streamed() {
        let data = gif();
        let mut kept = play(&data, false);
        let kept_frames = kept.loops(3, 3);
        assert_eq!(kept.playback.count(), Some(3));
        let mut streamed = play(&data, true);
        let streamed_frames = streamed.loops(3, 3);
        assert_eq!(streamed.playback.count(), Some(3));

        let first_loop: Vec<_> = kept_frames[..3]
            .iter()
            .map(|frame| (colour(frame), frame.delay))
            .collect();
        let ms = Duration::from_millis;
        assert_eq!(
            first_loop,
            [
                ([255, 0, 0, 255], ms(20)),
                ([0, 255, 0, 255], ms(50)),
                ([0, 0, 255, 255], ms(10)),
            ]
        );
        for (n, (a, b)) in kept_frames.iter().zip(&streamed_frames).enumerate() {
            let original = &kept_frames[n % 3];
            for frame in [a, b] {
                assert_eq!(frame.size, [8, 4], "frame {n}");
                assert_eq!(frame.pixels, original.pixels, "frame {n}");
                assert_eq!(frame.delay, original.delay, "frame {n}");
            }
        }
        // Each mode was forced: a kept loop replays the very frames decoded first, a streamed one
        // decodes them again.
        for n in 3..9 {
            assert!(Arc::ptr_eq(&kept_frames[n], &kept_frames[n % 3]), "{n}");
            assert!(
                !Arc::ptr_eq(&streamed_frames[n], &streamed_frames[n % 3]),
                "{n}"
            );
        }
    }

    #[test]
    fn a_frame_is_not_taken_before_it_is_due() {
        let mut played = play(&gif(), false);
        played.next();
        let due = loop {
            if let Some(due) = played.playback.next_due() {
                break due;
            }
            played.wakes.recv_timeout(Duration::from_secs(10)).unwrap();
        };
        assert!(
            played
                .playback
                .take_due(due - Duration::from_millis(1))
                .is_none()
        );
        assert_eq!(played.playback.index(), Some(0));
        assert!(played.playback.take_due(due).is_some());
        assert_eq!(played.playback.index(), Some(1));
    }

    #[test]
    fn a_paused_playback_resumes_on_its_frame_with_the_rest_of_its_time() {
        let mut played = play(&gif(), false);
        played.next();
        let due = loop {
            if let Some(due) = played.playback.next_due() {
                break due;
            }
            played.wakes.recv_timeout(Duration::from_secs(10)).unwrap();
        };
        let second = Duration::from_secs(1);
        // Paused 5 ms before the second frame was due.
        let paused = due - Duration::from_millis(5);
        played.playback.pause(paused);
        assert_eq!(played.playback.next_due(), None);
        assert!(played.playback.take_due(due + 10 * second).is_none());
        assert_eq!(played.playback.index(), Some(0));

        played.playback.resume(paused + second);
        assert_eq!(played.playback.next_due(), Some(due + second));
        let early = due + second - Duration::from_millis(1);
        assert!(played.playback.take_due(early).is_none());
        assert!(played.playback.take_due(due + second).is_some());
        assert_eq!(played.playback.index(), Some(1));
    }

    #[test]
    fn damage_after_frame_k_loops_the_frames_before_it() {
        let data = gif();
        // The trailer and the end of the third frame's pixel data.
        let cut = &data[..data.len() - 4];
        for streamed in [false, true] {
            let mut played = play(cut, streamed);
            let frames = played.loops(3, 2);
            assert_eq!(played.playback.count(), Some(2), "streamed: {streamed}");
            let colours: Vec<_> = frames.iter().map(|frame| colour(frame)).collect();
            assert_eq!(
                colours,
                [[255, 0, 0, 255], [0, 255, 0, 255]].repeat(3),
                "streamed: {streamed}"
            );
        }
    }

    fn fixture(name: &str) -> Vec<u8> {
        std::fs::read(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("tests/fixtures")
                .join(name),
        )
        .unwrap()
    }

    /// `data`'s frames as the decode workers' sequential `Frames` gives them.
    fn sequential(data: &[u8], format: Format) -> Vec<(Vec<u8>, Duration)> {
        Frames::open(data, format, 16384)
            .unwrap()
            .map_while(Result::ok)
            .map(|frame| (frame.pixels, frame.delay))
            .collect()
    }

    #[test]
    fn an_animated_webp_plays_its_frames_from_the_helpers_kept_or_streamed() {
        // Four lossy frames with alpha, of different rectangles.
        let data = fixture("animated-lossy-alpha.webp");
        let expected = sequential(&data, Format::Webp);
        assert_eq!(expected.len(), 4);
        for streamed in [false, true] {
            let mut played = play_file(&data, "animation.webp", streamed);
            let frames = played.loops(3, 4);
            assert_eq!(played.playback.count(), Some(4), "streamed: {streamed}");
            for (n, frame) in frames.iter().enumerate() {
                let (pixels, delay) = &expected[n % 4];
                assert!(frame.pixels == *pixels, "frame {n}, streamed: {streamed}");
                assert_eq!(frame.delay, *delay, "frame {n}, streamed: {streamed}");
                let replayed = Arc::ptr_eq(frame, &frames[n % 4]);
                assert_eq!(
                    replayed,
                    !streamed || n < 4,
                    "frame {n}, streamed: {streamed}"
                );
            }
        }
    }

    #[test]
    fn damage_in_an_animated_webp_loops_the_frames_before_it() {
        let mut data = fixture("animated.webp");
        // The third frame's VP8L signature byte: the last 15-byte bitstream's first byte.
        let at = data.len() - 15 - 1;
        assert_eq!(data[at], 0x2F);
        data[at] = 0;
        let expected = sequential(&data, Format::Webp);
        assert_eq!(expected.len(), 2);
        for streamed in [false, true] {
            let mut played = play_file(&data, "animation.webp", streamed);
            let frames = played.loops(3, 2);
            assert_eq!(played.playback.count(), Some(2), "streamed: {streamed}");
            for (n, frame) in frames.iter().enumerate() {
                assert!(
                    frame.pixels == expected[n % 2].0,
                    "frame {n}, streamed: {streamed}"
                );
            }
        }
    }

    #[test]
    fn a_file_deleted_while_it_plays_keeps_playing() {
        let mut played = play(&gif(), true);
        // The file is read before the first frame lands.
        played
            .wakes
            .recv_timeout(Duration::from_secs(10))
            .expect("a frame lands");
        // On Windows this fails while any handle to the file is open.
        std::fs::remove_file(&played.path).unwrap();
        // The thread may start the second loop before the file is gone, but with the queue full
        // it cannot start the third until frames are taken after it.
        let frames = played.loops(3, 3);
        assert_eq!(frames.len(), 9);
    }

    #[test]
    fn dropping_the_handle_with_a_full_queue_ends_the_thread_promptly() {
        assert_dropping_ends_promptly(play(&gif(), false));
    }

    #[test]
    fn dropping_the_handle_ends_an_animated_webps_helpers_promptly() {
        // Streamed, so the helpers are still decoding loops when the handle goes.
        let data = fixture("animated-lossy-alpha.webp");
        assert_dropping_ends_promptly(play_file(&data, "animation.webp", true));
    }

    /// The thread, and any helpers it joins before it ends, stop within 100 ms of the drop.
    fn assert_dropping_ends_promptly(played: Played) {
        played
            .wakes
            .recv_timeout(Duration::from_secs(10))
            .expect("a frame lands");
        // Frames this small fill the queue at once; the thread then waits for space.
        thread::sleep(Duration::from_millis(200));
        let Played {
            playback, wakes, ..
        } = played;
        let dropped = Instant::now();
        drop(playback);
        // The thread owns the wake closure, so the channel disconnects when the thread ends,
        // which is after its helpers have.
        loop {
            match wakes.recv_timeout(Duration::from_millis(100)) {
                Ok(()) => {}
                Err(RecvTimeoutError::Disconnected) => break,
                Err(RecvTimeoutError::Timeout) => panic!("the thread is still running"),
            }
        }
        assert!(dropped.elapsed() < Duration::from_millis(100));
    }
}
