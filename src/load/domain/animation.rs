//! Playback's rules, kept apart from its thread so they are tested without one: how long each frame
//! stays up, when the next one is due, and whether the first loop is kept in RAM for the loops
//! after it.

use std::time::{Duration, Instant};

/// Bytes of frames the first loop may keep in RAM. A loop that fits replays from RAM with no
/// further decoding, which covers most GIFs; a larger one is decoded again every loop.
pub const KEEP_BYTES: u64 = 256 << 20;

/// Old encoders wrote a delay of 0 or 1 to mean "as fast as possible"; browsers show any delay up
/// to this for [`FAST_DELAY_SHOWN`] instead, and so does this viewer.
const FAST_DELAY: Duration = Duration::from_millis(10);
const FAST_DELAY_SHOWN: Duration = Duration::from_millis(100);

/// How long a frame stays up, given the delay the file stores for it.
pub fn shown_for(delay: Duration) -> Duration {
    if delay <= FAST_DELAY {
        FAST_DELAY_SHOWN
    } else {
        delay
    }
}

/// When each frame is due. Each is due its delay after the previous frame was *due*, not after it
/// reached the screen, so vsync's rounding to whole display frames averages out instead of adding
/// up. A frame that arrives too late for that (by more than its own delay, so the frame after it
/// would already be overdue) shows on arrival and the timeline restarts from then: a slow decode
/// plays slowly rather than in a catch-up burst.
#[derive(Debug)]
pub struct FrameClock {
    due: Instant,
}

impl FrameClock {
    /// A clock whose first frame is due at `start`: when the animation went on screen, showing
    /// that frame from the preload cache.
    pub fn starting(start: Instant) -> Self {
        Self { due: start }
    }

    /// When the next frame is due.
    pub fn due(&self) -> Instant {
        self.due
    }

    /// Records a frame whose stored delay is `delay` as shown at `now`, and returns when the frame
    /// after it is due.
    pub fn shown(&mut self, now: Instant, delay: Duration) -> Instant {
        let shown_for = shown_for(delay);
        let due = if now <= self.due + shown_for {
            self.due
        } else {
            now
        };
        self.due = due + shown_for;
        self.due
    }

    /// Moves the timeline `by` later, for a pause of that long: the frame on screen when playback
    /// paused gets the rest of its time once it resumes, rather than the next frame showing at
    /// once.
    pub fn delay(&mut self, by: Duration) {
        self.due += by;
    }
}

/// The first loop's frames, kept while their total is at most the cap. Once the next frame would
/// pass it, every kept frame is dropped and later loops are decoded again: keeping part of a loop
/// would save part of the decoding at the cost of holding the cap's worth of RAM for as long as
/// the animation shows.
#[derive(Debug)]
pub struct FirstLoop<T> {
    cap: u64,
    bytes: u64,
    /// `None` once the loop passed the cap.
    kept: Option<Vec<T>>,
    count: usize,
}

/// What the first loop left for the loops after it.
#[derive(Debug)]
pub struct LaterLoops<T> {
    /// Frames in a loop: every frame that decoded, up to any damage.
    pub count: usize,
    /// The whole loop, to replay without decoding; `None` when it passed the cap, so each loop is
    /// decoded again.
    pub kept: Option<Vec<T>>,
}

impl<T> FirstLoop<T> {
    pub fn new(cap: u64) -> Self {
        Self {
            cap,
            bytes: 0,
            kept: Some(Vec::new()),
            count: 0,
        }
    }

    /// The next frame of the first loop, holding `bytes` of pixels.
    pub fn decoded(&mut self, frame: T, bytes: u64) {
        self.count += 1;
        self.bytes = self.bytes.saturating_add(bytes);
        if self.bytes > self.cap {
            self.kept = None;
        } else if let Some(kept) = &mut self.kept {
            kept.push(frame);
        }
    }

    /// The first loop has ended: the decoder ran out of frames or hit damage.
    pub fn end(self) -> LaterLoops<T> {
        LaterLoops {
            count: self.count,
            kept: self.kept,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    #[test]
    fn fast_delays_show_for_100_ms_and_others_as_stored() {
        assert_eq!(shown_for(Duration::ZERO), 100 * MS);
        assert_eq!(shown_for(10 * MS), 100 * MS);
        assert_eq!(shown_for(11 * MS), 11 * MS);
        assert_eq!(shown_for(100 * MS), 100 * MS);
    }

    #[test]
    fn frames_shown_up_to_a_display_frame_late_keep_the_ideal_timeline() {
        let start = Instant::now();
        let mut clock = FrameClock::starting(start);
        assert_eq!(clock.due(), start);
        // Ten 20 ms frames, each shown when a 60 Hz display next refreshes after it is due.
        let mut due = start;
        for late in [5, 16, 3, 9, 0, 12, 16, 7, 1, 14] {
            due = clock.shown(due + late * MS, 20 * MS);
        }
        assert_eq!(due, start + 200 * MS);
        assert_eq!(clock.due(), due);
    }

    #[test]
    fn a_frame_more_than_one_delay_late_restarts_the_clock_without_a_burst() {
        let start = Instant::now();
        let mut clock = FrameClock::starting(start);
        let due = clock.shown(start, 20 * MS);
        // Exactly one delay late still keeps the timeline.
        let due = clock.shown(due + 20 * MS, 20 * MS);
        assert_eq!(due, start + 40 * MS);
        // A slow decode: 21 ms late.
        let arrived = due + 21 * MS;
        let due = clock.shown(arrived, 20 * MS);
        assert_eq!(due, arrived + 20 * MS);
        // The next frame keeps the new timeline, so nothing is overdue on arrival.
        let shown = due + 5 * MS;
        assert_eq!(clock.shown(shown, 20 * MS), arrived + 40 * MS);
    }

    #[test]
    fn a_pause_moves_the_timeline_by_its_length() {
        let start = Instant::now();
        let mut clock = FrameClock::starting(start);
        let due = clock.shown(start, 20 * MS);
        // Paused 5 ms into the frame for a second: it still has 15 ms to go afterwards.
        clock.delay(1000 * MS);
        assert_eq!(clock.due(), due + 1000 * MS);
        // Taken when due, the frame after keeps the moved timeline.
        assert_eq!(clock.shown(clock.due(), 20 * MS), start + 1040 * MS,);
    }

    #[test]
    fn a_loop_is_kept_while_it_fits_the_cap() {
        let mut fits = FirstLoop::new(30);
        for n in 0..3 {
            fits.decoded(n, 10);
        }
        let later = fits.end();
        assert_eq!(later.count, 3);
        assert_eq!(later.kept, Some(vec![0, 1, 2]));

        let mut passes = FirstLoop::new(30);
        for n in 0..4 {
            passes.decoded(n, 10);
        }
        let later = passes.end();
        assert_eq!(later.count, 4);
        assert_eq!(later.kept, None);
    }
}
