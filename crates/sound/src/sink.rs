//! The output queue every engine feeds. A decoder runs on its own thread and hands finished
//! samples to `Paced`, which appends them to the shared rodio output and blocks the writer once
//! enough is queued. Nothing here decodes or reaches the network, so the audio thread never
//! waits on either.

use std::num::NonZero;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use anyhow::Result;
use rodio::{ChannelCount, SampleRate};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};

use crate::audio::{Chain, PublishedFormat};
use crate::capture::{Capture, CaptureHandle};
use crate::feed::Player;
use crate::output::{self, Output};
use crate::resample::Resampler;

/// How many packets stay queued while a decoder keeps up, which rides out network hiccups.
const LEAST_CHUNKS: usize = 26;
/// How many packets a decoder lets play out of a full queue before it fills it again. Waking once
/// for several costs less than once for each.
const REFILL_CHUNKS: usize = 6;
/// How many packets stay queued before a write blocks. This is what paces the decoder to real
/// time, and how far the decoder's position runs ahead of what is heard.
const QUEUED_CHUNKS: usize = LEAST_CHUNKS + REFILL_CHUNKS;
/// How many frames each piece of a flushed resampler tail is queued in.
const TAIL_FRAMES: usize = 1024;
/// How many played-out sample buffers are kept for the next packets. A clear retires the whole
/// queue at once, so this covers all of it and refilling after a seek allocates nothing.
const SPARES: usize = QUEUED_CHUNKS + 2;
/// How long a blocked write sleeps between looks at the queue.
const DRAIN_POLL: Duration = Duration::from_millis(10);
/// How often a watch looks for an output device to come back once none could be opened.
const WATCH_POLL: Duration = Duration::from_secs(1);

/// What the cue does with the next write. It rides in an `AtomicU8`, so it converts at that
/// boundary and stays a type everywhere else.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
enum Admit {
    /// Writes pass through and nothing is reported.
    Open,
    /// A clear was asked for and the engine has not announced the new track or position yet,
    /// so every write is still the old one and is dropped.
    Cleared,
    /// The engine announced the new track or position; the next write is its first audio.
    Armed,
}

impl Admit {
    fn of(value: u8) -> Self {
        match value {
            1 => Self::Cleared,
            2 => Self::Armed,
            _ => Self::Open,
        }
    }
}

/// The output device went away, another one is wanted, or its rate changed. The engine reopens
/// rather than carrying on into silence or into a conversion.
#[derive(Debug)]
pub struct Gone;

impl std::fmt::Display for Gone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "audio output changed")
    }
}

impl std::error::Error for Gone {}

/// The queue's link to the event stream. `clear` retires every packet queued so far and refuses
/// the ones a decoder still writes from the old position, so the old audio stops when the user
/// acts. `arm` lets writes through again and has the first one reported, which is how a provider
/// marks audio from the new track or position rather than a decoder merely being ready.
#[derive(Clone)]
pub struct Cue {
    state: Arc<AtomicU8>,
    generation: Arc<AtomicU32>,
    /// Samples that have reached the output since the last clear, counted a run of the feed at a
    /// time.
    played: Arc<AtomicU64>,
    written: UnboundedSender<()>,
}

impl Cue {
    pub fn new() -> (Self, UnboundedReceiver<()>) {
        let (written, receiver) = unbounded_channel();
        let cue = Self {
            state: Arc::default(),
            generation: Arc::default(),
            played: Arc::default(),
            written,
        };
        (cue, receiver)
    }

    /// Moves the queue on a generation. Every chunk from before ends at its next sample, and
    /// nothing here touches rodio's own bookkeeping, which does not survive a clear that races
    /// a chunk ending on its own. The refusal goes up before the generation moves, so a write
    /// that sees the new generation also sees that it is refused.
    pub fn clear(&self) {
        self.state.store(Admit::Cleared as u8, Ordering::Relaxed);
        self.generation.fetch_add(1, Ordering::Release);
        self.played.store(0, Ordering::Relaxed);
    }

    /// Lets writes through again and has the next one reported.
    pub fn arm(&self) {
        self.state.store(Admit::Armed as u8, Ordering::Relaxed);
    }

    /// Whether a clear is still waiting for the engine to announce where it went.
    pub fn cleared(&self) -> bool {
        self.state() == Admit::Cleared
    }

    fn state(&self) -> Admit {
        Admit::of(self.state.load(Ordering::Relaxed))
    }

    /// Samples heard since the last clear, across every channel, short by the run of the chunk
    /// playing, which is under a millisecond of it.
    pub fn played(&self) -> u64 {
        self.played.load(Ordering::Relaxed)
    }

    /// Decides a write: refused after a clear, reported when armed, plain otherwise. A clear
    /// that lands during the armed write wins, since that packet predates the seek behind it.
    ///
    /// Returns the generation the write belongs to, read before the decision, so its chunks
    /// are retired by a clear that lands while the write is still being resampled and queued.
    fn admit(&self) -> Option<u32> {
        let born = self.generation();
        match self.state() {
            Admit::Cleared => None,
            Admit::Armed => {
                let armed = self
                    .state
                    .compare_exchange(
                        Admit::Armed as u8,
                        Admit::Open as u8,
                        Ordering::Relaxed,
                        Ordering::Relaxed,
                    )
                    .is_ok();
                if armed {
                    self.written.send(()).ok();
                }
                armed.then_some(born)
            }
            Admit::Open => Some(born),
        }
    }

    /// The generation the queue is on.
    fn generation(&self) -> u32 {
        self.generation.load(Ordering::Acquire)
    }
}

/// A packet of interleaved samples at one rate, ready for the queue.
pub struct Packet {
    samples: Vec<f32>,
    channels: ChannelCount,
    rate: SampleRate,
}

/// Sample buffers that have played out, handed back to the decoder for its next packets, so
/// steady playback reuses the same few buffers instead of allocating one per packet. The output
/// callback only ever tries the lock, so it never waits on the decoder.
#[derive(Clone)]
struct Spares(Arc<Mutex<Vec<Vec<f32>>>>);

impl Spares {
    fn new() -> Self {
        Self(Arc::new(Mutex::new(Vec::with_capacity(SPARES))))
    }

    /// An empty buffer with room for `wanted` samples, a spare one when there is one.
    fn take(&self, wanted: usize) -> Vec<f32> {
        let spare = self.0.lock().unwrap_or_else(PoisonError::into_inner).pop();
        let mut buffer = spare.unwrap_or_default();
        buffer.clear();
        buffer.reserve(wanted);
        buffer
    }

    /// Keeps `buffer` for a later packet. It is freed instead when the lock is busy or enough
    /// are kept already, and keeping one never allocates, because the list is sized up front.
    fn keep(&self, buffer: Vec<f32>) {
        if let Ok(mut spares) = self.0.try_lock()
            && spares.len() < SPARES
            && buffer.capacity() > 0
        {
            spares.push(buffer);
        }
    }
}

/// Where a chunk lies in the output queue.
#[derive(Clone)]
struct Place {
    /// How many samples were queued before it since the last clear.
    start: u64,
    /// The sample of the queue it may not go past, which `Queue::cut` moves in from the far end.
    limit: Arc<AtomicU64>,
}

/// One packet in the output queue, which ends once the cue moves on a generation. When it drops it
/// counts itself out of `live`, the last one out clears the published format, and its buffer goes
/// back to the spares.
pub(crate) struct Chunk {
    samples: Vec<f32>,
    /// The next sample to hand out.
    at: usize,
    place: Place,
    channels: ChannelCount,
    rate: SampleRate,
    /// Where the chunk announces its format to the chain as it starts playing.
    format: PublishedFormat,
    born: u32,
    generation: Arc<AtomicU32>,
    played: Arc<AtomicU64>,
    /// Samples handed out and not yet added to `played`.
    unreported: usize,
    live: Arc<AtomicUsize>,
    spares: Spares,
}

impl Place {
    /// The start of an empty queue, with nothing cut from it.
    fn first() -> Self {
        Self {
            start: 0,
            limit: Arc::new(AtomicU64::new(u64::MAX)),
        }
    }
}

impl Chunk {
    /// A chunk of `packet` for cue generation `born`, which a clear since retires.
    fn new(
        packet: Packet,
        place: Place,
        born: u32,
        format: &PublishedFormat,
        cue: &Cue,
        live: &Arc<AtomicUsize>,
        spares: &Spares,
    ) -> Self {
        live.fetch_add(1, Ordering::Relaxed);
        Self {
            samples: packet.samples,
            at: 0,
            place,
            channels: packet.channels,
            rate: packet.rate,
            format: format.clone(),
            born,
            generation: cue.generation.clone(),
            played: cue.played.clone(),
            unreported: 0,
            live: live.clone(),
            spares: spares.clone(),
        }
    }

    /// How many samples it still has to play, which is none once a clear has retired it or a cut
    /// took it back. A cut inside a frame leaves that frame whole, so the channels stay in step.
    pub fn left(&self) -> usize {
        if self.generation.load(Ordering::Relaxed) != self.born {
            return 0;
        }
        let allowed = self
            .place
            .limit
            .load(Ordering::Relaxed)
            .saturating_sub(self.place.start);
        let end = usize::try_from(allowed).map_or(self.samples.len(), |allowed| {
            let whole = usize::from(self.channels.get());
            let length = self.samples.len();
            let end = allowed.max(self.at).min(length);
            end.next_multiple_of(whole).min(length)
        });
        end.saturating_sub(self.at)
    }

    pub fn channels(&self) -> ChannelCount {
        self.channels
    }

    pub fn rate(&self) -> SampleRate {
        self.rate
    }

    /// Tells the chain the chunk's format as it starts playing, and nothing once it has.
    pub fn announce(&self) {
        if self.at == 0 {
            self.format.publish(self.rate, self.channels, self.born);
        }
    }

    /// Hands out the next sample. Only up to `left` samples may be asked for, and `report` counts
    /// them once a run of them is over.
    #[inline]
    pub fn next_sample(&mut self) -> f32 {
        let sample = self.samples[self.at];
        self.at += 1;
        self.unreported += 1;
        sample
    }

    /// Counts what was handed out since the last report as played. What a retired chunk played
    /// belongs to the old position, whose count the clear has set back to zero, so it is dropped.
    pub fn report(&mut self) {
        let unreported = std::mem::take(&mut self.unreported);
        if unreported > 0 && self.generation.load(Ordering::Relaxed) == self.born {
            self.played.fetch_add(unreported as u64, Ordering::Relaxed);
        }
    }
}

impl Drop for Chunk {
    /// The last chunk out leaves the queue empty, which the chain is told.
    fn drop(&mut self) {
        self.report();
        if self.live.fetch_sub(1, Ordering::Relaxed) == 1 {
            self.format.clear();
        }
        self.spares.keep(std::mem::take(&mut self.samples));
    }
}

/// The output behind a [`Paced`] queue: either the shared cpal device every desktop engine plays
/// on, or a device-free [`Capture`] whose consumer pulls samples through its [`CaptureHandle`].
enum Backend {
    Device(Output),
    Capture(Capture),
}

impl Backend {
    fn sink(&self) -> &Arc<Player> {
        match self {
            Self::Device(output) => output.sink(),
            Self::Capture(capture) => capture.sink(),
        }
    }

    fn format(&self) -> &PublishedFormat {
        match self {
            Self::Device(output) => output.format(),
            Self::Capture(capture) => capture.format(),
        }
    }

    fn play(&self) {
        match self {
            Self::Device(output) => output.play(),
            Self::Capture(capture) => capture.play(),
        }
    }

    fn pause(&self) {
        match self {
            Self::Device(output) => output.pause(),
            Self::Capture(capture) => capture.pause(),
        }
    }

    fn rest(&self) {
        match self {
            Self::Device(output) => output.rest(),
            Self::Capture(capture) => capture.rest(),
        }
    }

    fn rate(&self) -> u32 {
        match self {
            Self::Device(output) => output.rate(),
            Self::Capture(capture) => capture.rate(),
        }
    }

    fn held(&self) -> u32 {
        match self {
            Self::Device(output) => output.held(),
            Self::Capture(_) => 0,
        }
    }

    fn set_volume(&self, gain: f32) {
        match self {
            Self::Device(output) => output.set_volume(gain),
            Self::Capture(capture) => capture.set_volume(gain),
        }
    }

    fn failed(&self) -> bool {
        match self {
            Self::Device(output) => output.failed(),
            Self::Capture(capture) => capture.failed(),
        }
    }

    /// Tells a capture consumer that new audio was queued, so a waiting read can pull it.
    fn queued(&self) {
        if let Self::Capture(capture) = self {
            capture.queued();
        }
    }
}

/// The shared rodio output with a paced queue in front of it. A write blocks once enough is
/// queued, which keeps a decoder in step with playback. A write on an output that has to reopen
/// reports it gone; the output also says so on `changed` itself, playing or not.
///
/// It can also run device-free through [`Paced::open_capture`], feeding interleaved 48 kHz stereo
/// samples to whoever holds the [`CaptureHandle`].
pub struct Paced {
    output: Backend,
    queue: Queue,
    changed: UnboundedSender<()>,
}

/// What one player is fed, all at the device's rate already, so a pause or a clear acts on it at
/// once. A packet at another rate goes through the resampler, and one at the device's rate goes in
/// as it is.
struct Queue {
    player: Arc<Player>,
    /// Where every chunk appended to `player` publishes its format.
    format: PublishedFormat,
    /// The rate the device runs at.
    rate: u32,
    cue: Cue,
    /// Chunks appended and not yet played out or retired.
    live: Arc<AtomicUsize>,
    spares: Spares,
    /// What brings packets that are not at the device's rate to it, from the first such packet
    /// until the stream ends or a packet at the device's rate comes.
    resampler: Option<Resampler>,
    /// The cue generation the audio the resampler holds belongs to.
    generation: u32,
    /// Where the next chunk goes.
    end: Place,
    /// Whether the player runs while the output is paused, only to let retired chunks out.
    draining: bool,
}

impl Paced {
    /// Claims the output device, paused until the caller starts it.
    pub fn open(cue: Cue, chain: Chain, changed: UnboundedSender<()>) -> Result<Self> {
        let output = Backend::Device(Output::open(chain, changed.clone())?);
        output.sink().pause();
        let queue = Queue::new(
            output.sink().clone(),
            output.format().clone(),
            output.rate(),
            cue,
        );
        Ok(Self {
            output,
            queue,
            changed,
        })
    }

    /// Opens a [capture](crate::capture) output instead of a cpal device, paused until the
    /// caller starts it. Nothing here touches or acquires an audio device: every sample the chain
    /// produces is pulled through the returned [`CaptureHandle`] at the fixed 48 kHz stereo `f32`
    /// format, paced by the engine's bounded queue.
    ///
    /// `wake` is called when a read frees a place in the queue, so the engine's audio thread can
    /// wake from a full queue and decode the next packet.
    pub fn open_capture(
        cue: Cue,
        chain: Chain,
        changed: UnboundedSender<()>,
        wake: impl Fn() + Send + Sync + 'static,
    ) -> (Self, CaptureHandle) {
        let (capture, handle) = Capture::open(chain, wake);
        capture.sink().pause();
        let queue = Queue::new(
            capture.sink().clone(),
            capture.format().clone(),
            capture.rate(),
            cue,
        );
        capture.attach_live(queue.live.clone());
        let output = Backend::Capture(capture);
        (
            Self {
                output,
                queue,
                changed,
            },
            handle,
        )
    }

    pub fn play(&mut self) -> Result<(), Gone> {
        if self.output.failed() {
            return Err(self.disconnected());
        }
        self.queue.draining = false;
        self.output.play();
        // a stream that paused on a device the system no longer plays on retires as it wakes
        if self.output.failed() {
            return Err(self.disconnected());
        }
        Ok(())
    }

    /// Holds the output silent until `play`. After a clear nothing queued can sound any more, so
    /// the player runs on to let the retired chunks out, and its chain idles rather than
    /// filtering the silence of a paused player for as long as another engine plays. The first
    /// chunk queued after that pauses the player again.
    pub fn pause(&mut self) {
        match self.queue.cue.cleared() {
            true => {
                self.output.rest();
                self.queue.drain();
            }
            false => self.output.pause(),
        }
    }

    pub fn set_volume(&self, gain: f32) {
        self.output.set_volume(gain);
    }

    /// An empty sample buffer with room for `wanted` samples, for the next packet. It is one
    /// that has played out when there is one, so filling the queue in step with the output
    /// allocates nothing.
    pub fn buffer(&self, wanted: usize) -> Vec<f32> {
        self.queue.spares.take(wanted)
    }

    /// Queues one packet. A packet the cue refuses is dropped, so a decoder that has been
    /// retired makes no sound while it winds down. This never blocks: a caller with nothing
    /// else to do waits through `drain`, one with commands to answer waits through `full`.
    ///
    /// Returns how many samples, at the device's rate, it added to the queue. Resampling holds
    /// some audio back until more is written or `flush` lets it out, so that is not always the
    /// packet's length.
    pub fn write(&mut self, packet: Packet) -> Result<usize, Gone> {
        if self.output.failed() {
            return Err(self.disconnected());
        }
        let queued = self.queue.write(packet);
        if queued > 0 {
            self.output.queued();
        }
        Ok(queued)
    }

    /// Whether the queue holds all it should, so the next packet can wait.
    pub fn full(&self) -> bool {
        self.queue.full()
    }

    /// Flush the resampler. This ends the stream, so it is for when nothing follows: the end of
    /// the queue, or a writer that stops.
    pub fn flush(&mut self) -> usize {
        let born = self.queue.cue.generation();
        let queued = self.queue.flush(born);
        if queued > 0 {
            self.output.queued();
        }
        queued
    }

    /// Takes back everything queued from sample `at` on, counted since the last clear, while what
    /// lies before it plays on. Returns where the next write starts, which is `at` or a frame
    /// before it.
    pub fn cut(&mut self, at: u64) -> u64 {
        self.queue.cut(at)
    }

    /// Samples already written that the resampler has yet to queue, at the device's rate. Added
    /// to what the writes returned, it is where the next write starts, to within a frame.
    pub fn held_back(&self) -> usize {
        self.queue.held_back()
    }

    /// The rate the device runs at. A packet at any other rate is resampled before it is heard.
    pub fn rate(&self) -> u32 {
        self.output.rate()
    }

    /// Whether `follow_rate` would reopen the output for a track made at `rate` Hz.
    pub fn moves_rate(&self, rate: u32) -> bool {
        output::track_moves_rate(rate)
    }

    /// Queues enough silence to play out what the device buffers, so once the queue has been heard
    /// the output can close without cutting the sound off. Call it after `flush`. Returns how many
    /// samples it added.
    pub fn play_out(&mut self) -> usize {
        let silence = vec![0.; self.output.held() as usize * 2];
        packet(silence, 2, self.rate()).map_or(0, |silence| self.queue.write(silence))
    }

    /// Has the output run at the rate a track made at `rate` Hz plays best at, when following each
    /// track's rate is on, and returns whether it reopens for that. Call it before anything of the
    /// track is written. Every packet is resampled to the device's rate either way, so a device
    /// that refuses, or one that cannot follow, changes nothing.
    pub fn follow_rate(&self, rate: u32) -> bool {
        output::follow_track_rate(rate)
    }

    /// How long a full queue that holds `queued` of sound plays before it is worth filling again.
    pub fn refill(queued: Duration) -> Duration {
        queued.mul_f64(REFILL_CHUNKS as f64 / QUEUED_CHUNKS as f64)
    }

    /// The short wait between looks at the queue, for a writer that has to see the moment a
    /// given sample is heard, as at a gapless join.
    pub const fn poll() -> Duration {
        DRAIN_POLL
    }

    /// Tells the engine the output is gone.
    pub fn disconnected(&self) -> Gone {
        self.changed.send(()).ok();
        Gone
    }
}

impl Queue {
    /// A queue for `player`, whose chunks publish into `format`, on a device that runs at `rate`.
    fn new(player: Arc<Player>, format: PublishedFormat, rate: u32, cue: Cue) -> Self {
        let generation = cue.generation.load(Ordering::Relaxed);
        Self {
            player,
            format,
            rate,
            cue,
            live: Arc::default(),
            spares: Spares::new(),
            resampler: None,
            generation,
            end: Place::first(),
            draining: false,
        }
    }

    /// Lets the player run while the output is paused, so the chunks a clear retired play out
    /// and the chain idles. The next chunk appended pauses it again, to wait for `play`.
    fn drain(&mut self) {
        self.player.play();
        self.draining = true;
    }

    /// `Paced::write` past the check on the output.
    fn write(&mut self, packet: Packet) -> usize {
        let Some(born) = self.cue.admit() else {
            self.spares.keep(packet.samples);
            return 0;
        };

        self.forget_cleared(born);
        let device = self.rate;
        let rate = packet.rate.get();
        if rate == device {
            // What the resampler holds of another rate goes first, as the span this packet
            // would have started lets it out, and then the packet itself, as it is.
            let tail = self.flush(born);
            return tail + self.append(packet, born);
        }
        let channels = usize::from(packet.channels.get());

        // pieces about as long as the packet, so a resampled queue paces like the packets did
        let frames = packet.samples.len() / channels;
        let piece = (frames as u64 * u64::from(device)).div_ceil(u64::from(rate)) as usize;
        let tail = match &self.resampler {
            Some(resampler) if !resampler.takes(rate, channels) => self.end_stream(piece, born),
            _ => 0,
        };
        let written = match &mut self.resampler {
            Some(resampler) => resampler.write(&packet.samples),
            none => Resampler::new(rate, channels, device)
                .and_then(|resampler| none.insert(resampler).write(&packet.samples)),
        };
        // the resampler has copied what it needs, so the buffer goes round for the next packet
        self.spares.keep(packet.samples);
        if let Err(error) = written {
            log::error!("sink: cannot resample a packet: {error}");
            self.resampler = None;
            return tail;
        }
        tail + self.queue_ready(piece, born)
    }

    fn full(&self) -> bool {
        self.live.load(Ordering::Relaxed) > QUEUED_CHUNKS
    }

    /// `Paced::flush`, for audio written in cue generation `born`.
    fn flush(&mut self, born: u32) -> usize {
        self.forget_cleared(born);
        if self.cue.cleared() {
            self.resampler = None;
        }
        self.end_stream(TAIL_FRAMES, born)
    }

    /// Lets out what the resampler still holds in pieces of `frames` frames and gives its memory
    /// back, and returns how many samples that added.
    fn end_stream(&mut self, frames: usize, born: u32) -> usize {
        let Some(resampler) = &mut self.resampler else {
            return 0;
        };
        let queued = match resampler.is_empty() {
            true => 0,
            false => match resampler.finish() {
                Ok(()) => self.queue_ready(frames, born),
                Err(error) => {
                    log::error!("sink: cannot flush the resampler: {error}");
                    0
                }
            },
        };
        self.resampler = None;
        queued
    }

    fn held_back(&self) -> usize {
        self.resampler.as_ref().map_or(0, Resampler::outstanding)
    }

    /// `Paced::cut`. After a clear nothing is left to take back.
    fn cut(&mut self, at: u64) -> u64 {
        let born = self.cue.generation();
        if self.cue.cleared() {
            return at;
        }
        // The resampler may still hold the last samples before `at`.
        self.flush(born);
        let at = at.min(self.end.start);
        let taken = std::mem::replace(
            &mut self.end,
            Place {
                start: at,
                ..Place::first()
            },
        );
        taken.limit.store(at, Ordering::Relaxed);
        at
    }

    /// Queues what the resampler has ready in pieces of `frames` frames, as audio of cue
    /// generation `born`, and returns how many samples that added. A partial piece waits for the
    /// next write (except the tail of a span, which is queued as it is).
    fn queue_ready(&mut self, frames: usize, born: u32) -> usize {
        let mut queued = 0;
        loop {
            let Some(resampler) = &mut self.resampler else {
                return queued;
            };
            let (channels, rate) = (resampler.channels() as u16, self.rate);
            let Some(span) = resampler.read(frames) else {
                return queued;
            };
            let mut samples = self.spares.take(span.len());
            samples.extend(span);
            let Some(packet) = packet(samples, channels, rate) else {
                continue;
            };
            queued += self.append(packet, born);
        }
    }

    /// Puts `packet` on the player as one chunk of cue generation `born`, and returns how many
    /// samples it holds.
    fn append(&mut self, packet: Packet, born: u32) -> usize {
        let queued = packet.samples.len();
        if queued == 0 {
            self.spares.keep(packet.samples);
            return 0;
        }
        if std::mem::take(&mut self.draining) {
            self.player.pause();
        }
        let place = self.end.clone();
        self.end.start += queued as u64;
        let chunk = Chunk::new(
            packet,
            place,
            born,
            &self.format,
            &self.cue,
            &self.live,
            &self.spares,
        );
        self.player.append(chunk);
        queued
    }

    /// Drops what the resampler holds once audio of another cue generation, `born`, is written,
    /// since what it holds is then the old position, which is not heard. It goes by the write's
    /// own generation, so a write a clear overtakes leaves its audio to the next one to drop.
    fn forget_cleared(&mut self, born: u32) {
        if born == self.generation {
            return;
        }
        self.generation = born;
        self.end = Place::first();
        if let Some(resampler) = &mut self.resampler {
            resampler.reset();
        }
    }
}

/// Waits for an output device to come back and then tells `notify`, which the engine takes the
/// way it takes the device changing: it reopens the output and reloads where it was.
/// This is what an engine that could not open a device at all waits on. A machine whose only
/// device has gone, a Bluetooth headset that dropped its link, has nothing to reopen on and
/// nothing else asks the system again, so without the watch playback stays silent until the app
/// restarts. The watch ends when the engine listening on `notify` is gone, so the caller has to
/// keep that engine alive while it waits, and an engine's audio thread does that by staying up.
///
/// A device that is present is not enough: ALSA always names a default one, and without the
/// sound server's plugin it never opens. Reporting it anyway would restart the engine every poll,
/// so the watch waits until a stream actually opens.
pub fn watch_for_output(notify: UnboundedSender<()>) {
    std::thread::spawn(move || {
        while !notify.is_closed() {
            std::thread::sleep(WATCH_POLL);
            if !output::output_openable() {
                continue;
            }
            log::info!("sink: an output device is available again, reopening");
            notify.send(()).ok();
            return;
        }
    });
}

/// A packet of interleaved samples at one rate, ready for the queue. It takes the buffer over
/// rather than copying it, so a buffer from [`Paced::buffer`] goes round without allocating.
pub fn packet(samples: Vec<f32>, channels: u16, rate: u32) -> Option<Packet> {
    Some(Packet {
        samples,
        channels: NonZero::new(channels)?,
        rate: NonZero::new(rate)?,
    })
}

#[cfg(test)]
mod tests {
    use rodio::Source as _;

    use super::*;
    use crate::audio::{Meter, Volume};
    use crate::equalizer::{Curve, EqualizerWriter};
    use crate::feed::{Feed, feed};
    use crate::spectrum::{Analyzer, Spectrum};

    /// A stereo track comes out the same whichever way the mono one before it stopped: on its
    /// own, or cut short by a skip with more of its packets still queued. A sample counted into
    /// the wrong frame carries the mono track's filter state into the stereo one.
    #[test]
    fn a_new_track_starts_on_a_fresh_frame() {
        let (cue, _) = Cue::new();
        let (live, spares) = (Arc::default(), Spares::new());
        let append = |player: &Player, format: &PublishedFormat, samples: &[f32], channels| {
            let packet = packet(samples.to_vec(), channels, 48_000).unwrap();
            player.append(Chunk::new(
                packet,
                Place::first(),
                cue.generation(),
                format,
                &cue,
                &live,
                &spares,
            ));
        };
        let tone = |i: usize| (i as f32 * 0.05).sin();
        let mono: Vec<f32> = (0..256).map(tone).collect();
        let stereo: Vec<f32> = (1..1_025).flat_map(|i| [tone(i), 0.]).collect();

        let (player, chain, format) = open();
        append(&player, &format, &stereo, 2);
        let alone: Vec<f32> = chain.take(stereo.len()).collect();

        let (player, chain, format) = open();
        append(&player, &format, &mono[..3], 1);
        append(&player, &format, &stereo, 2);
        let ended: Vec<f32> = chain.skip(3).take(stereo.len()).collect();

        let (player, mut chain, format) = open();
        for _ in 0..3 {
            append(&player, &format, &mono, 1);
        }
        chain.by_ref().take(32).for_each(drop);
        cue.clear();
        append(&player, &format, &stereo, 2);
        let skipped: Vec<f32> = chain.take(stereo.len()).collect();

        for (case, heard) in [("ended", ended), ("skipped", skipped)] {
            assert!(
                heard == alone,
                "{case}: {:?} for {:?}",
                &heard[..6],
                &alone[..6]
            );
        }
    }

    /// A track armed while the output is paused stays silent until it plays, even though the
    /// player runs on to let out what the clear retired, as it does while another output keeps
    /// the shared stream pulling.
    #[test]
    fn a_track_armed_while_paused_waits_for_play() {
        let (cue, _) = Cue::new();
        let (player, mut chain, format) = open();
        let player = Arc::new(player);
        let mut queue = Queue::new(player.clone(), format, 48_000, cue.clone());
        cue.clear();
        queue.drain();
        cue.arm();
        let tone: Vec<f32> = (1..=512)
            .flat_map(|i| [(i as f32 * 0.05).sin(); 2])
            .collect();
        queue.write(packet(tone, 2, 48_000).unwrap());

        let paused: Vec<f32> = chain.by_ref().take(256).collect();
        assert!(
            paused.iter().all(|sample| *sample == 0.),
            "heard {:?} while paused",
            &paused[..6]
        );
        player.play();
        assert!(chain.take(256).any(|sample| sample != 0.));
    }

    /// A track taken back is cut off on its first sample, whether or not the resampler ran it
    /// into the one before, and what is written after the cut follows that one directly.
    #[test]
    fn a_cut_takes_back_a_track_on_its_first_sample() {
        const DEVICE: u32 = 48_000;
        let write = |queue: &mut Queue, level: f32, rate: u32| {
            let samples = vec![level; 2 * 1_024];
            queue.write(packet(samples, 2, rate).unwrap()) as u64
        };
        for rate in [DEVICE, 44_100] {
            for following in [0, 6] {
                let (cue, _) = Cue::new();
                let (player, source) = started();
                let format = PublishedFormat::default();
                let mut queue = Queue::new(Arc::new(player), format, DEVICE, cue.clone());
                let mut join: u64 = (0..6).map(|_| write(&mut queue, 0.25, rate)).sum();
                join += queue.held_back() as u64;
                for _ in 0..following {
                    write(&mut queue, -0.5, rate);
                }

                let end = queue.cut(join);
                assert!(end <= join && join - end <= 2, "{end} for {join}");
                let mut heard: Vec<f32> = source.take(end as usize + 512).collect();
                // the output is silent from the cut on
                assert!(
                    heard
                        .split_off(end as usize)
                        .iter()
                        .all(|&sample| sample == 0.)
                );
                assert_eq!(cue.played(), end, "the end before the cut is never heard");
                // the resampler rounds the edge of a step, so only its middle is a flat line
                assert!(
                    heard[2_048..end as usize - 2_048]
                        .iter()
                        .all(|&sample| (sample - 0.25).abs() < 0.01)
                );
                assert_eq!(write(&mut queue, 0.75, DEVICE), 2_048);
                assert_eq!(queue.end.start, end + 2_048);
            }
        }
    }

    #[test]
    fn a_cut_inside_a_frame_leaves_the_frame_whole() {
        let (cue, _) = Cue::new();
        let (player, source) = feed();
        let format = PublishedFormat::default();
        let mut queue = Queue::new(Arc::new(player), format, 48_000, cue.clone());
        queue.write(packet(vec![0.25; 101], 1, 48_000).unwrap());
        queue.write(packet(vec![0.5; 200], 2, 48_000).unwrap());
        assert_eq!(queue.cut(102), 102);
        assert_eq!(source.take(512).filter(|&sample| sample == 0.5).count(), 2);
        assert_eq!(cue.played(), 103);
    }

    /// The mixer converts a run by the format the feed names before it starts, so that has to be
    /// the format the run plays in, whatever was paused, cut or cleared on the way.
    #[test]
    fn a_feed_names_the_format_of_the_run_it_plays_next() {
        const MONO: f32 = 0.25;
        const STEREO: f32 = 0.5;
        /// Plays the next run and answers its level, which tells the packet it came from.
        fn run(source: &mut Feed) -> f32 {
            let channels = source.channels().get();
            let samples = source.current_span_len().unwrap();
            let heard: Vec<f32> = source.take(samples).collect();
            assert!(heard.iter().all(|&sample| sample == heard[0]));
            let named = match heard[0] {
                MONO => channels == 1,
                STEREO => channels == 2,
                _ => true,
            };
            assert!(named, "{} played as {channels} channels", heard[0]);
            heard[0]
        }
        let (cue, _) = Cue::new();
        let (player, mut source) = feed();
        let player = Arc::new(player);
        let format = PublishedFormat::default();
        let mut queue = Queue::new(player.clone(), format, 48_000, cue.clone());
        let mono = || packet(vec![MONO; 101], 1, 48_000).unwrap();
        let stereo = || packet(vec![STEREO; 200], 2, 48_000).unwrap();

        let (channels, samples) = (source.channels().get(), source.current_span_len());
        queue.write(mono());
        assert_eq!(channels, source.channels().get());
        assert_eq!(samples, source.current_span_len());
        assert_eq!(
            run(&mut source),
            0.,
            "the format was asked for before anything was queued"
        );

        let join = 101 + queue.write(stereo()) as u64;
        queue.write(mono());
        assert_eq!(run(&mut source), MONO);
        player.pause();
        assert_eq!(run(&mut source), 0.);
        player.play();
        queue.cut(join);
        while cue.played() < join {
            assert_ne!(run(&mut source), 0.);
        }
        assert_eq!(run(&mut source), 0., "what was cut never plays");

        queue.write(stereo());
        assert_eq!(run(&mut source), STEREO);
        cue.clear();
        cue.arm();
        queue.write(mono());
        assert_eq!(run(&mut source), MONO, "what was cleared never plays");
    }

    /// A feed past the silence it starts with, so what is queued plays from the first sample.
    fn started() -> (Player, Feed) {
        let (player, mut source) = feed();
        let silence = source.current_span_len().unwrap_or_default();
        source.by_ref().take(silence).for_each(drop);
        (player, source)
    }

    /// A player and the chain its queue plays through, as an output opens them.
    fn open() -> (Player, impl Iterator<Item = f32>, PublishedFormat) {
        let (player, queue) = started();
        let format = PublishedFormat::default();
        let writer = EqualizerWriter::new(true, false, Curve::bands(&[12.; 10]));
        let chain = Chain {
            volume: Volume::new(0.5),
            equalizer: writer.reader(),
            spectrum: Spectrum::new(),
            meter: Meter::default(),
            analyzer: Analyzer::default(),
        };
        (
            player,
            chain.apply(queue, format.clone(), 48_000, false),
            format,
        )
    }
}
