//! Scripted stand-ins for the microphone, the model and the clock.

use crate::session::{AudioChunk, AudioSink, AudioSource, Clock, Loader, Recognizer};
use pancracio_voice_core::protocol::ErrorCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Condvar;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const RATE: u32 = 48_000;

pub enum Step {
    /// A 440 Hz tone for this many ms.
    Burst(u32),
    Silence(u32),
    /// A capture error mid-turn.
    Fail(ErrorCode),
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
                Step::Fail(code) => {
                    sink(Err((*code, "scripted capture error".into())));
                    continue;
                }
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
                sink(Ok(AudioChunk {
                    samples,
                    rate: RATE,
                    channels: 2,
                }));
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

/// Blocks whoever waits on it until `open` is called (a test-controlled "slow").
#[derive(Default)]
pub struct Gate(Mutex<bool>, Condvar);

impl Gate {
    pub fn open(&self) {
        *self.0.lock().unwrap() = true;
        self.1.notify_all();
    }

    /// Waits for `open`, giving up after 10 s so a broken test fails instead of hanging.
    pub fn wait(&self) {
        let g = self.0.lock().unwrap();
        let _ = self
            .1
            .wait_timeout_while(g, Duration::from_secs(10), |open| !*open)
            .unwrap();
    }
}

/// Returns `text`, after `gate` opens if there is one, and records `(samples, rate)` of every
/// call. `panics` calls panic (one each) before it answers.
pub struct FakeRecognizer {
    pub gate: Option<Arc<Gate>>,
    pub text: String,
    pub panics: AtomicU64,
    pub calls: Mutex<Vec<(usize, u32)>>,
}

impl FakeRecognizer {
    pub fn new(text: &str, gate: Option<Arc<Gate>>) -> Arc<Self> {
        Arc::new(Self {
            gate,
            text: text.into(),
            panics: AtomicU64::new(0),
            calls: Mutex::default(),
        })
    }
}

impl Recognizer for FakeRecognizer {
    fn decode(&self, samples: &[f32], rate: u32) -> Result<String, String> {
        self.calls.lock().unwrap().push((samples.len(), rate));
        if let Some(g) = &self.gate {
            g.wait();
        }
        // Decodes never overlap, so load-then-subtract is race free.
        if self.panics.load(Ordering::SeqCst) > 0 {
            self.panics.fetch_sub(1, Ordering::SeqCst);
            panic!("scripted decoder panic");
        }
        Ok(self.text.clone())
    }
}

/// A loader that hands out `rec` once `gate` opens (at once without a gate).
pub fn fake_loader(gate: Option<Arc<Gate>>, rec: Arc<FakeRecognizer>) -> Loader {
    Box::new(move || {
        if let Some(g) = gate {
            g.wait();
        }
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
