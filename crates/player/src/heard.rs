//! Whether a song gave any sound: a file that opens but holds no samples it can decode ends at
//! once, and is a failure, not a song that was played.

use rodio::source::SeekError;
use rodio::{ChannelCount, Sample, SampleRate, Source};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// A song that sets `heard` at its first sample.
pub(crate) struct Heard<I> {
    input: I,
    heard: Arc<AtomicBool>,
}

impl<I> Heard<I> {
    pub(crate) fn new(input: I, heard: Arc<AtomicBool>) -> Heard<I> {
        Heard { input, heard }
    }
}

impl<I: Source> Iterator for Heard<I> {
    type Item = Sample;

    fn next(&mut self) -> Option<Sample> {
        let v = self.input.next()?;
        if !self.heard.load(Ordering::Relaxed) {
            self.heard.store(true, Ordering::Relaxed);
        }
        Some(v)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.input.size_hint()
    }
}

impl<I: Source> Source for Heard<I> {
    fn current_span_len(&self) -> Option<usize> {
        self.input.current_span_len()
    }

    fn channels(&self) -> ChannelCount {
        self.input.channels()
    }

    fn sample_rate(&self) -> SampleRate {
        self.input.sample_rate()
    }

    fn total_duration(&self) -> Option<Duration> {
        self.input.total_duration()
    }

    fn try_seek(&mut self, pos: Duration) -> Result<(), SeekError> {
        self.input.try_seek(pos)
    }
}
