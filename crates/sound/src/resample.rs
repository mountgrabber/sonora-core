//! One stream at another rate brought to the device's with ardftsrc at its good preset.
//! ardftsrc's own streaming resampler keeps five spare spans of filters and buffers from the
//! moment it is made, about 8 MiB, so this drives its chunk resampler directly and holds one.

use std::collections::VecDeque;

use ardftsrc::{Error, InterleavedResampler, PRESET_GOOD};

/// Resamples packets of one rate and channel count. A stream in another format takes a new one.
pub(crate) struct Resampler {
    inner: InterleavedResampler<f64>,
    rate: u32,
    channels: usize,
    /// Written samples short of the chunk `inner` works in.
    pending: Vec<f64>,
    /// Where `inner` puts a finished chunk.
    chunk: Vec<f64>,
    /// Finished samples not read yet.
    ready: VecDeque<f32>,
    /// Samples written and read since the stream started.
    written: usize,
    read: usize,
    /// Whether the end of the stream has been let out. The next write starts another one.
    finished: bool,
}

impl Resampler {
    /// A resampler from `rate` to `device` Hz, which fails for a format ardftsrc cannot take.
    pub(crate) fn new(rate: u32, channels: usize, device: u32) -> Result<Self, Error> {
        let config = PRESET_GOOD
            .with_input_rate(rate as usize)
            .with_output_rate(device as usize)
            .with_channels(channels);
        let inner = InterleavedResampler::new(config)?;
        Ok(Self {
            pending: Vec::with_capacity(inner.input_buffer_size()),
            chunk: vec![0.; inner.output_buffer_size()],
            ready: VecDeque::with_capacity(inner.output_buffer_size() * 2),
            inner,
            rate,
            channels,
            written: 0,
            read: 0,
            finished: false,
        })
    }

    /// Whether it takes packets of this format.
    pub(crate) fn takes(&self, rate: u32, channels: usize) -> bool {
        self.rate == rate && self.channels == channels
    }

    pub(crate) fn channels(&self) -> usize {
        self.channels
    }

    /// Adds interleaved samples. What they finish is there to `read` afterwards.
    pub(crate) fn write(&mut self, samples: &[f32]) -> Result<(), Error> {
        if self.finished {
            self.reset();
        }
        self.written += samples.len();
        let wanted = self.inner.input_buffer_size();
        let mut rest = samples;
        while !rest.is_empty() {
            let (now, later) = rest.split_at(rest.len().min(wanted - self.pending.len()));
            self.pending
                .extend(now.iter().map(|&sample| f64::from(sample)));
            rest = later;
            if self.pending.len() == wanted {
                let made = self.inner.process_chunk(&self.pending, &mut self.chunk);
                self.pending.clear();
                self.keep(made?);
            }
        }
        Ok(())
    }

    /// Ends the stream and makes its last samples ready.
    pub(crate) fn finish(&mut self) -> Result<(), Error> {
        if !self.pending.is_empty() {
            let made = self
                .inner
                .process_chunk_final(&self.pending, &mut self.chunk);
            self.pending.clear();
            self.keep(made?);
        }
        let made = self.inner.finalize(&mut self.chunk)?;
        self.keep(made);
        self.finished = true;
        Ok(())
    }

    /// Takes `frames` frames, or nothing until that many are ready. The end of a finished stream
    /// comes out however short it is.
    pub(crate) fn read(&mut self, frames: usize) -> Option<impl ExactSizeIterator<Item = f32>> {
        let wanted = frames.max(1) * self.channels;
        let ready = self.ready.len();
        let count = match ready >= wanted {
            true => wanted,
            false if self.finished => ready - ready % self.channels,
            false => return None,
        };
        if count == 0 {
            return None;
        }
        self.read += count;
        Some(self.ready.drain(..count))
    }

    /// Whether it holds no audio.
    pub(crate) fn is_empty(&self) -> bool {
        self.ready.is_empty() && (self.finished || self.written == 0)
    }

    /// Samples the audio written so far has yet to hand out, to within a frame.
    pub(crate) fn outstanding(&self) -> usize {
        if self.finished {
            return self.ready.len();
        }
        let frames = self
            .inner
            .expected_output_size(self.written / self.channels);
        (frames * self.channels).saturating_sub(self.read)
    }

    /// Drops what it holds, so the next write starts a stream of its own.
    pub(crate) fn reset(&mut self) {
        self.inner.reset();
        self.pending.clear();
        self.ready.clear();
        self.written = 0;
        self.read = 0;
        self.finished = false;
    }

    fn keep(&mut self, made: usize) {
        self.ready
            .extend(self.chunk[..made].iter().map(|&sample| sample as f32));
    }
}

#[cfg(test)]
mod tests {
    use super::Resampler;

    /// A stream comes out sample for sample as ardftsrc's own streaming resampler makes it,
    /// across a seek and a second stream too.
    #[test]
    fn a_stream_matches_the_realtime_resampler() {
        for (rate, channels) in [(44_100, 2), (96_000, 2), (22_050, 1)] {
            let config = ardftsrc::PRESET_GOOD
                .with_input_rate(rate as usize)
                .with_output_rate(48_000)
                .with_channels(channels);
            let mut theirs = ardftsrc::RealtimeResampler::<f64>::new(config).unwrap();
            let mut ours = Resampler::new(rate, channels, 48_000).unwrap();
            let tone: Vec<f32> = (0..40_000 * channels)
                .map(|i| (i as f32 * 0.013).sin() * 0.7)
                .collect();
            for stream in 0..3 {
                let (mut expected, mut heard) = (Vec::new(), Vec::new());
                for packet in tone.chunks(1_152 * channels) {
                    let samples = packet.iter().map(|&sample| f64::from(sample));
                    theirs.write_span(rate as usize, channels, samples).unwrap();
                    ours.write(packet).unwrap();
                    assert_eq!(ours.outstanding(), theirs.samples_outstanding());
                    while let Some(span) = theirs.read_span(500) {
                        expected.extend(span.map(|sample| sample as f32));
                    }
                    while let Some(span) = ours.read(500) {
                        heard.extend(span);
                    }
                }
                if stream == 0 {
                    theirs.reset();
                    ours.reset();
                } else {
                    theirs.finalize().unwrap();
                    ours.finish().unwrap();
                    while let Some(span) = theirs.read_span(500) {
                        expected.extend(span.map(|sample| sample as f32));
                    }
                    while let Some(span) = ours.read(500) {
                        heard.extend(span);
                    }
                }
                assert!(ours.is_empty() && theirs.is_empty());
                assert!(
                    !heard.is_empty() && heard == expected,
                    "{rate} Hz, stream {stream}"
                );
            }
        }
    }
}
