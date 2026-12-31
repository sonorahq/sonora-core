//! Frame-by-frame Monkey's Audio playback over a seekable input.

use std::io;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result, ensure};
use ape_decoder::ApeDecoder;
use rodio::source::SeekError;

use crate::decode::Media;

/// The most samples one frame may hold, all channels together. Frames are decoded whole on the thread
/// that takes a skip or a pause, and encoders stay under 1,200,000 blocks a frame.
const LARGEST_FRAME: u64 = 10_000_000;

/// A decoder that keeps at most one frame of PCM and seeks by the file's frame table.
pub(super) struct Ape {
    decoder: ApeDecoder<Media>,
    pcm: Vec<u8>,
    offset: usize,
    next_frame: u32,
}

impl Ape {
    pub(super) fn new(media: Media) -> Result<Self> {
        let decoder = ApeDecoder::new(media).context("cannot read monkey's audio header")?;
        let info = decoder.info();
        ensure!(
            info.channels != 0 && info.sample_rate != 0 && info.blocks_per_frame != 0,
            "invalid monkey's audio stream"
        );
        // Frame decoding returns little-endian integer PCM before source-format post-processing.
        ensure!(
            !info.is_floating_point && matches!(info.bits_per_sample, 8 | 16 | 24 | 32),
            "unsupported monkey's audio sample format"
        );
        ensure!(
            u64::from(info.blocks_per_frame) * u64::from(info.channels) <= LARGEST_FRAME,
            "the frames of the monkey's audio stream are too large"
        );
        let mut source = Self {
            decoder,
            pcm: Vec::new(),
            offset: 0,
            next_frame: 0,
        };
        source
            .read_frame()
            .context("cannot decode first monkey's audio frame")?;
        Ok(source)
    }

    pub(super) fn channels(&self) -> u16 {
        self.decoder.info().channels
    }

    pub(super) fn sample_rate(&self) -> u32 {
        self.decoder.info().sample_rate
    }

    pub(super) fn duration(&self) -> Duration {
        Duration::from_secs_f64(
            self.decoder.info().total_samples as f64 / f64::from(self.sample_rate()),
        )
    }

    fn read_frame(&mut self) -> Result<()> {
        self.pcm = self.decoder.decode_frame(self.next_frame)?;
        self.offset = 0;
        self.next_frame += 1;
        Ok(())
    }

    pub(super) fn try_seek(&mut self, position: Duration) -> Result<(), SeekError> {
        let info = self.decoder.info();
        let sample = position.as_nanos() * u128::from(info.sample_rate) / 1_000_000_000;
        if sample >= u128::from(info.total_samples) {
            self.pcm.clear();
            self.offset = 0;
            self.next_frame = info.total_frames;
            return Ok(());
        }
        let block_align = usize::from(info.block_align);
        let locate = |source: &mut Self| -> Result<()> {
            let at = source.decoder.seek(sample as u64)?;
            let pcm = source.decoder.decode_frame(at.frame_index)?;
            source.pcm = pcm;
            source.offset = at.skip_samples as usize * block_align;
            source.next_frame = at.frame_index + 1;
            Ok(())
        };
        locate(self).map_err(|error| SeekError::Other(Arc::new(io::Error::other(error))))
    }
}

impl Iterator for Ape {
    type Item = f32;

    fn next(&mut self) -> Option<Self::Item> {
        if self.offset >= self.pcm.len() {
            if self.next_frame >= self.decoder.total_frames() {
                return None;
            }
            if let Err(error) = self.read_frame() {
                log::warn!("ape: cannot decode frame: {error:#}");
                self.next_frame = self.decoder.total_frames();
                return None;
            }
        }
        let width = usize::from(self.decoder.info().bytes_per_sample);
        let bytes = self.pcm.get(self.offset..self.offset + width)?;
        self.offset += width;
        let sample = match *bytes {
            [a] => (f32::from(a) - 128.) / 128.,
            [a, b] => f32::from(i16::from_le_bytes([a, b])) / 32768.,
            [a, b, c] => i32::from_le_bytes([0, a, b, c]) as f32 / 2147483648.,
            [a, b, c, d] => i32::from_le_bytes([a, b, c, d]) as f32 / 2147483648.,
            _ => return None,
        };
        Some(sample)
    }
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    /// A file of one silent frame of `blocks`, at the slowest compression level.
    fn silent(blocks: u32, channels: u16) -> Vec<u8> {
        let mut file = b"MAC ".to_vec();
        file.extend(3990_u16.to_le_bytes());
        file.extend([0; 2]);
        for size in [52_u32, 24, 4, 0, 0, 0, 0] {
            file.extend(size.to_le_bytes());
        }
        file.extend([0; 16]);
        for field in [5000_u16, 0] {
            file.extend(field.to_le_bytes());
        }
        for count in [blocks, blocks, 1] {
            file.extend(count.to_le_bytes());
        }
        for field in [16, channels] {
            file.extend(field.to_le_bytes());
        }
        for field in [44_100_u32, 80] {
            file.extend(field.to_le_bytes());
        }
        file.extend([0; 16]);
        file
    }

    #[test]
    fn a_frame_too_large_to_decode_in_time_is_refused() {
        let refusal = |blocks, channels| {
            let opened = Ape::new(Media::new(Cursor::new(silent(blocks, channels))));
            opened.err().map(|error| error.to_string())
        };
        for (blocks, channels) in [(10_000_000, 2), (2_000_000, 32)] {
            let error = refusal(blocks, channels).unwrap();
            assert!(error.contains("too large"), "{error}");
        }
        assert!(refusal(1_000, 2).is_none_or(|error| !error.contains("too large")));
    }
}
