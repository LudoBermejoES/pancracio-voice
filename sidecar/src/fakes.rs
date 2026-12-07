//! Scripted stand-ins for the microphone, the model and the clock.

use crate::session::{AudioChunk, AudioSink, AudioSource, Clock, Loader, Recognizer};
use pancracio_voice_core::protocol::ErrorCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const RATE: u32 = 48_000;

pub enum Step {
    /// A 440 Hz tone for this many ms.
    Burst(u32),
    Silence(u32),
}

/// 48 kHz stereo. Delivers the whole script synchronously inside `start`, so every chunk is
/// queued before any later request (deterministic ordering in tests).
pub struct ScriptedSource {
    pub steps: Vec<Step>,
    pub chunk_ms: u32,
    pub stops: Arc<AtomicU64>,
}

impl ScriptedSource {
    pub fn new(steps: Vec<Step>) -> Self {
        Self {
            steps,
            chunk_ms: 20,
            stops: Arc::default(),
        }
    }
}

impl AudioSource for ScriptedSource {
    fn start(&mut self, sink: AudioSink) -> Result<(), (ErrorCode, String)> {
        let mut phase = 0f32;
        for step in &self.steps {
            let (ms, tone) = match step {
                Step::Burst(ms) => (*ms, true),
                Step::Silence(ms) => (*ms, false),
            };
            let mut left = ms;
            while left > 0 {
                let n = left.min(self.chunk_ms);
                left -= n;
                let frames = (RATE / 1000 * n) as usize;
                let mut samples = Vec::with_capacity(frames * 2);
                for _ in 0..frames {
                    let s = if tone { 0.3 * phase.sin() } else { 0.0 };
                    phase += 2.0 * std::f32::consts::PI * 440.0 / RATE as f32;
                    samples.extend([s, s]);
                }
                sink(AudioChunk {
                    samples,
                    rate: RATE,
                    channels: 2,
                });
            }
        }
        Ok(())
    }

    fn stop(&mut self) {
        self.stops.fetch_add(1, Ordering::SeqCst);
    }
}

pub struct FailingSource(pub ErrorCode);

impl AudioSource for FailingSource {
    fn start(&mut self, _: AudioSink) -> Result<(), (ErrorCode, String)> {
        Err((self.0, "scripted failure".into()))
    }
    fn stop(&mut self) {}
}

/// Returns `text` after `delay` and records `(samples, rate)` of every call.
pub struct FakeRecognizer {
    pub delay: Duration,
    pub text: String,
    pub calls: Mutex<Vec<(usize, u32)>>,
}

impl FakeRecognizer {
    pub fn new(delay: Duration, text: &str) -> Arc<Self> {
        Arc::new(Self {
            delay,
            text: text.into(),
            calls: Mutex::default(),
        })
    }
}

impl Recognizer for FakeRecognizer {
    fn decode(&self, samples: &[f32], rate: u32) -> Result<String, String> {
        self.calls.lock().unwrap().push((samples.len(), rate));
        std::thread::sleep(self.delay);
        Ok(self.text.clone())
    }
}

/// A loader that takes `delay` and then hands out `rec`.
pub fn fake_loader(delay: Duration, rec: Arc<FakeRecognizer>) -> Loader {
    Box::new(move || {
        std::thread::sleep(delay);
        Ok(rec)
    })
}

#[derive(Default)]
pub struct FakeClock(AtomicU64);

impl FakeClock {
    pub fn advance(&self, d: Duration) {
        self.0.fetch_add(d.as_millis() as u64, Ordering::SeqCst);
    }
}

impl Clock for FakeClock {
    fn now(&self) -> Duration {
        Duration::from_millis(self.0.load(Ordering::SeqCst))
    }
}
