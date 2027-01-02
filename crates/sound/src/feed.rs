//! What a decoder queues its chunks on and the output pulls them from, one sample at a time. The
//! output asks for close to a hundred thousand samples a second, so everything there is to look at,
//! whether the player is paused, whether a chunk was retired, what comes next, is looked at once per
//! `RUN` and the samples in between are only handed out.

use std::collections::VecDeque;
use std::num::NonZero;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use rodio::{ChannelCount, SampleRate, Source};

use crate::sink::Chunk;

/// How many frames are handed out between looks at what else there is to do. It is under a
/// millisecond at any rate a device runs at, and how late a pause or a clear can be heard.
const RUN: usize = 32;

/// The format an empty queue plays its silence in until a chunk has said otherwise.
const FIRST_CHANNELS: ChannelCount = NonZero::new(2).unwrap();
const FIRST_RATE: SampleRate = NonZero::new(48_000).unwrap();

/// A player that is not paused, and the source that plays what is appended to it. The source goes
/// on with silence whenever it has nothing to play, and ends once the player is dropped.
pub(crate) fn feed() -> (Player, Feed) {
    let shared = Arc::new(Shared::default());
    let player = Player(shared.clone());
    // a mixer asks for the format as it takes the source and pulls later, so what it is told has to
    // hold even when a chunk comes in between
    let feed = Feed {
        shared,
        current: None,
        silent: true,
        run: run_of(FIRST_CHANNELS),
        channels: FIRST_CHANNELS,
        rate: FIRST_RATE,
    };
    (player, feed)
}

#[derive(Default)]
struct Shared {
    chunks: Mutex<VecDeque<Chunk>>,
    /// How many chunks `chunks` holds, so an empty queue is seen without the lock.
    waiting: AtomicUsize,
    paused: AtomicBool,
    closed: AtomicBool,
}

impl Shared {
    fn chunks(&self) -> MutexGuard<'_, VecDeque<Chunk>> {
        self.chunks.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// The end of the queue a decoder holds.
pub(crate) struct Player(Arc<Shared>);

impl Player {
    pub fn append(&self, chunk: Chunk) {
        self.0.chunks().push_back(chunk);
        self.0.waiting.fetch_add(1, Ordering::Release);
    }

    /// Whether chunks are still waiting in the queue to be played. A capture uses this to tell
    /// the silence of an empty queue from the silence before a queued chunk starts.
    pub(crate) fn waiting(&self) -> usize {
        self.0.waiting.load(Ordering::Acquire)
    }

    pub fn play(&self) {
        self.0.paused.store(false, Ordering::Relaxed);
    }

    /// Holds the queue where it is, retired chunks included, and plays silence until `play`.
    pub fn pause(&self) {
        self.0.paused.store(true, Ordering::Relaxed);
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.0.closed.store(true, Ordering::Relaxed);
    }
}

/// The end of the queue the output pulls from.
pub(crate) struct Feed {
    shared: Arc<Shared>,
    /// The chunk playing, which stays here while paused.
    current: Option<Chunk>,
    /// Whether the run under way is silence rather than samples of `current`.
    silent: bool,
    /// Samples left of the run under way. The next pull starts another one at zero.
    run: usize,
    /// The format of the last chunk that played, which silence after it goes on in.
    channels: ChannelCount,
    rate: SampleRate,
}

/// What the next run plays, as far as can be told before it starts.
struct Ahead {
    channels: ChannelCount,
    rate: SampleRate,
    samples: usize,
}

impl Feed {
    /// Starts the next run, on whichever chunk is next in line or on silence. `None` once the
    /// player is gone.
    fn start(&mut self) -> Option<()> {
        if self.shared.closed.load(Ordering::Relaxed) {
            return None;
        }
        let lined_up = match self.shared.paused.load(Ordering::Relaxed) {
            true => None,
            false => self.line_up(),
        };
        self.silent = lined_up.is_none();
        self.run = lined_up.unwrap_or_else(|| run_of(self.channels));
        Some(())
    }

    /// Makes `current` a chunk with something left to play, letting go of the ones that ended or
    /// were retired on the way, and has it announce its format. Returns how many samples of it the
    /// next run plays, or `None` when there was no such chunk. A clear can retire the chunk at any
    /// moment, so what it has left is read once here and never again before the run is over.
    fn line_up(&mut self) -> Option<usize> {
        loop {
            if let Some(chunk) = &self.current {
                let left = chunk.left();
                if left > 0 {
                    self.channels = chunk.channels();
                    self.rate = chunk.rate();
                    chunk.announce();
                    return Some(left.min(run_of(self.channels)));
                }
                // counted out before the next chunk announces its format
                self.current = None;
            }
            if self.shared.waiting.load(Ordering::Acquire) == 0 {
                return None;
            }
            self.current = self.shared.chunks().pop_front();
            self.shared.waiting.fetch_sub(1, Ordering::Relaxed);
        }
    }

    /// What the run under way has left, or else what the next one would play if it started now. The
    /// mixer converts by this, and asks for it only where a run ends.
    fn ahead(&self) -> Ahead {
        let resting = Ahead {
            channels: self.channels,
            rate: self.rate,
            samples: match self.run {
                0 => run_of(self.channels),
                left => left,
            },
        };
        if self.run > 0 || self.shared.paused.load(Ordering::Relaxed) {
            return resting;
        }
        let of = |chunk: &Chunk| {
            let samples = chunk.left().min(run_of(chunk.channels()));
            (samples > 0).then(|| Ahead {
                channels: chunk.channels(),
                rate: chunk.rate(),
                samples,
            })
        };
        if let Some(ahead) = self.current.as_ref().and_then(of) {
            return ahead;
        }
        if self.shared.waiting.load(Ordering::Acquire) == 0 {
            return resting;
        }
        self.shared.chunks().iter().find_map(of).unwrap_or(resting)
    }
}

impl Iterator for Feed {
    type Item = f32;

    #[inline]
    fn next(&mut self) -> Option<f32> {
        if self.run == 0 {
            self.start()?;
        }
        self.run -= 1;
        let Some(chunk) = self.current.as_mut().filter(|_| !self.silent) else {
            return Some(0.);
        };
        let sample = chunk.next_sample();
        if self.run == 0 {
            chunk.report();
        }
        Some(sample)
    }
}

impl Source for Feed {
    /// What is left of the run, though rodio's docs ask for the whole span. Its mixer reads this as
    /// what is left, and asks for the format again only once that has played, so a run that went
    /// on past its packet would play the next one in this one's channel count.
    fn current_span_len(&self) -> Option<usize> {
        Some(self.ahead().samples)
    }

    fn channels(&self) -> ChannelCount {
        self.ahead().channels
    }

    fn sample_rate(&self) -> SampleRate {
        self.ahead().rate
    }

    fn total_duration(&self) -> Option<Duration> {
        None
    }
}

/// How many samples a run of `channels` channels holds, always whole frames.
fn run_of(channels: ChannelCount) -> usize {
    RUN * usize::from(channels.get())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The mixer keeps a source for as long as it answers, so an engine that closed its output has
    /// to end its own, and one with nothing to play must not.
    #[test]
    fn a_feed_goes_on_until_its_player_is_dropped() {
        let (player, mut feed) = feed();
        assert!(feed.by_ref().take(1_000).all(|sample| sample == 0.));
        drop(player);
        assert!(feed.count() <= run_of(FIRST_CHANNELS));
    }
}
