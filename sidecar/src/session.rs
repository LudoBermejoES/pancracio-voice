//! One microphone turn at a time (design.md decisions 2, 3, 5, 6).
//!
//! The session is a single-threaded loop over [`Msg`]. Workers (model load, decodes) and the
//! audio source report back through the same channel, so no state is shared. Audio is kept as
//! mono `f32` at the source's native rate; it is dropped when the turn ends.

use pancracio_voice_core::protocol::{
    downmix_to_mono, level, ErrorCode, Event, Request, Timings, LEVEL_WINDOW, MAX_LEVELS_PER_SEC,
    MAX_TURN, MIN_DECODE, PARTIAL_INTERVAL, PARTIAL_WINDOW,
};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// How often the loop wakes by itself to check the turn cap.
const TICK: Duration = Duration::from_millis(50);

/// Interleaved frames as the device delivers them.
#[derive(Debug, Clone)]
pub struct AudioChunk {
    pub samples: Vec<f32>,
    pub rate: u32,
    pub channels: u16,
}

/// Where a source delivers chunks. Cheap to call from any thread.
/// A capture error mid-turn (device unplugged, stream failed) goes through the sink too, so it
/// ends the turn right away instead of at the cap.
pub type AudioResult = Result<AudioChunk, (ErrorCode, String)>;
pub type AudioSink = Box<dyn Fn(AudioResult) + Send + Sync>;

/// The microphone. `start` returns once capture runs (or failed); chunks then arrive on `sink`.
///
/// Not `Send`: a cpal `Stream` is not, and the session runs on the thread that built it.
/// `start` may block, for example on the macOS microphone permission prompt.
pub trait AudioSource {
    /// Errors are `(code, English message)`: `mic_denied`, `no_device` or `audio`.
    fn start(&mut self, sink: AudioSink) -> Result<(), (ErrorCode, String)>;
    /// Stop delivering. Chunks already sent may still be queued; the session ignores them.
    fn stop(&mut self);
}

/// The speech model. `samples` is mono `f32` at `rate`, never shorter than `MIN_DECODE`.
pub trait Recognizer: Send + Sync {
    fn decode(&self, samples: &[f32], rate: u32) -> Result<String, String>;
}

/// Loads the model once per process, on a worker thread.
pub type Loader = Box<dyn FnOnce() -> Result<Arc<dyn Recognizer>, String> + Send>;

/// Monotonic time since an arbitrary start, replaceable in tests.
pub trait Clock: Send + Sync {
    fn now(&self) -> Duration;
}

pub struct SystemClock(Instant);

impl SystemClock {
    pub fn new() -> Self {
        Self(Instant::now())
    }
}

impl Default for SystemClock {
    fn default() -> Self {
        Self::new()
    }
}

impl Clock for SystemClock {
    fn now(&self) -> Duration {
        self.0.elapsed()
    }
}

/// stderr lines: timings and codes only, never transcript text or audio.
pub type Log = Arc<dyn Fn(&str) + Send + Sync>;

pub struct Deps {
    pub source: Box<dyn AudioSource>,
    pub loader: Loader,
    pub clock: Arc<dyn Clock>,
    pub log: Log,
}

/// Everything the loop reacts to.
pub enum Msg {
    Request(Request),
    /// A stdin line that is not a request (`len` only: its content is never logged).
    Bad {
        len: usize,
    },
    Audio {
        epoch: u64,
        chunk: AudioResult,
    },
    Loaded(Result<Arc<dyn Recognizer>, String>),
    Decoded {
        job: u64,
        result: Result<String, String>,
        took: Duration,
    },
    Eof,
}

enum Model {
    /// The loader has not run yet.
    Idle(Loader),
    Loading,
    Ready(Arc<dyn Recognizer>),
    Failed,
}

#[derive(PartialEq)]
enum Phase {
    Listening,
    /// `stop` (or the cap) arrived; the final waits for the model and for a running decode.
    Finishing {
        started: bool,
    },
}

struct Turn {
    id: u64,
    epoch: u64,
    phase: Phase,
    started: Duration,
    mono: Vec<f32>,
    rate: u32,
    /// Mono sample count when the last partial was started / level sent.
    partial_at: usize,
    level_at: Option<usize>,
    /// The model finished loading during this turn, ms after `started`.
    load_ms: u64,
}

#[derive(PartialEq, Clone, Copy)]
enum Kind {
    Partial,
    Final,
}

struct Job {
    id: u64,
    epoch: u64,
    kind: Kind,
}

pub struct Session {
    source: Box<dyn AudioSource>,
    model: Model,
    clock: Arc<dyn Clock>,
    log: Log,
    tx: Sender<Msg>,
    out: Sender<Event>,
    turn: Option<Turn>,
    /// A decode still running. Kept after a cancel so two decodes never overlap.
    job: Option<Job>,
    epoch: u64,
    next_job: u64,
}

fn samples_for(d: Duration, rate: u32) -> usize {
    (d.as_secs_f64() * f64::from(rate)) as usize
}

impl Session {
    /// `tx` is the sending half of the channel that `run` reads: workers report through it.
    pub fn new(deps: Deps, tx: Sender<Msg>, out: Sender<Event>) -> Self {
        Self {
            source: deps.source,
            model: Model::Idle(deps.loader),
            clock: deps.clock,
            log: deps.log,
            tx,
            out,
            turn: None,
            job: None,
            epoch: 0,
            next_job: 0,
        }
    }

    /// Runs until `Msg::Eof`.
    pub fn run(mut self, rx: &Receiver<Msg>) {
        loop {
            match rx.recv_timeout(TICK) {
                Ok(Msg::Eof) | Err(RecvTimeoutError::Disconnected) => break,
                Ok(m) => self.handle(m),
                Err(RecvTimeoutError::Timeout) => {}
            }
            self.check_cap();
        }
        self.source.stop();
        (self.log)("eof, exiting");
    }

    fn emit(&self, e: Event) {
        let _ = self.out.send(e);
    }

    fn error(&self, turn: u64, code: ErrorCode, message: &str) {
        (self.log)(&format!("error turn={turn} code={code:?}"));
        self.emit(Event::Error {
            turn,
            code,
            message: message.into(),
        });
    }

    fn handle(&mut self, m: Msg) {
        match m {
            Msg::Request(Request::Listen { turn, .. }) => self.listen(turn),
            Msg::Request(Request::Stop { turn }) => {
                if self.is_listening(turn) {
                    self.finish();
                }
            }
            Msg::Request(Request::Cancel { turn }) => {
                if self.turn.as_ref().is_some_and(|t| t.id == turn) {
                    self.source.stop();
                    self.turn = None;
                    (self.log)(&format!("cancel turn={turn}"));
                }
            }
            Msg::Bad { len } => {
                (self.log)(&format!("bad_request len={len}"));
                self.emit(Event::Error {
                    turn: 0,
                    code: ErrorCode::BadRequest,
                    message: "bad request".into(),
                });
            }
            Msg::Audio { epoch, chunk } => self.audio(epoch, chunk),
            Msg::Loaded(r) => self.loaded(r),
            Msg::Decoded { job, result, took } => self.decoded(job, result, took),
            Msg::Eof => {}
        }
    }

    fn is_listening(&self, turn: u64) -> bool {
        self.turn
            .as_ref()
            .is_some_and(|t| t.id == turn && t.phase == Phase::Listening)
    }

    fn listen(&mut self, id: u64) {
        if let Some(t) = &self.turn {
            // The same id again is a retry of the running turn; only another id is busy.
            if t.id != id {
                // Reported on the new id: that is the turn the app is waiting on.
                self.error(id, ErrorCode::Busy, "a turn is already running");
            }
            return;
        }
        if matches!(self.model, Model::Failed) {
            self.error(id, ErrorCode::ModelLoad, "the model failed to load");
            return;
        }
        // The model starts loading before the microphone opens, so a long permission prompt in
        // `start` overlaps the load. Audio is buffered from the moment `start` returns.
        if matches!(self.model, Model::Idle(_)) {
            let Model::Idle(loader) = std::mem::replace(&mut self.model, Model::Loading) else {
                unreachable!()
            };
            let tx = self.tx.clone();
            std::thread::spawn(move || {
                let r = catch_unwind(AssertUnwindSafe(loader))
                    .unwrap_or_else(|_| Err("loader panicked".into()));
                let _ = tx.send(Msg::Loaded(r));
            });
        }
        self.epoch += 1;
        let epoch = self.epoch;
        let tx = self.tx.clone();
        let sink: AudioSink = Box::new(move |chunk| {
            let _ = tx.send(Msg::Audio { epoch, chunk });
        });
        if let Err((code, message)) = self.source.start(sink) {
            self.error(id, code, &message);
            return;
        }
        (self.log)(&format!("listen turn={id}"));
        self.turn = Some(Turn {
            id,
            epoch,
            phase: Phase::Listening,
            started: self.clock.now(),
            mono: Vec::new(),
            rate: 0,
            partial_at: 0,
            level_at: None,
            load_ms: 0,
        });
    }

    fn audio(&mut self, epoch: u64, chunk: AudioResult) {
        let Some(t) = self.turn.as_mut() else { return };
        if t.epoch != epoch || t.phase != Phase::Listening {
            return;
        }
        let chunk = match chunk {
            Ok(c) if c.rate > 0 => c,
            Ok(_) => return,
            Err((code, message)) => {
                let id = t.id;
                self.source.stop();
                self.turn = None;
                self.error(id, code, &message);
                return;
            }
        };
        t.rate = chunk.rate;
        t.mono
            .extend(downmix_to_mono(&chunk.samples, usize::from(chunk.channels)));
        let due = t
            .level_at
            .is_none_or(|at| t.mono.len() - at >= (t.rate / MAX_LEVELS_PER_SEC) as usize);
        if due {
            let win = samples_for(LEVEL_WINDOW, t.rate).max(1);
            let from = t.mono.len().saturating_sub(win);
            let v = level(&t.mono[from..]);
            t.level_at = Some(t.mono.len());
            let id = t.id;
            self.emit(Event::Level { turn: id, v });
        }
        self.maybe_partial();
    }

    fn maybe_partial(&mut self) {
        let Model::Ready(rec) = &self.model else {
            return;
        };
        let Some(t) = self.turn.as_mut() else { return };
        if t.phase != Phase::Listening || self.job.is_some() || t.rate == 0 {
            return;
        }
        if t.mono.len() - t.partial_at < samples_for(PARTIAL_INTERVAL, t.rate) {
            return;
        }
        t.partial_at = t.mono.len();
        let from = t
            .mono
            .len()
            .saturating_sub(samples_for(PARTIAL_WINDOW, t.rate));
        let (rec, window, rate, epoch) = (rec.clone(), t.mono[from..].to_vec(), t.rate, t.epoch);
        self.spawn_decode(rec, window, rate, epoch, Kind::Partial);
    }

    fn spawn_decode(
        &mut self,
        rec: Arc<dyn Recognizer>,
        samples: Vec<f32>,
        rate: u32,
        epoch: u64,
        kind: Kind,
    ) {
        self.next_job += 1;
        let id = self.next_job;
        self.job = Some(Job { id, epoch, kind });
        let tx = self.tx.clone();
        std::thread::spawn(move || {
            let t0 = Instant::now();
            let result = catch_unwind(AssertUnwindSafe(|| rec.decode(&samples, rate)))
                .unwrap_or_else(|_| Err("decoder panicked".into()));
            let _ = tx.send(Msg::Decoded {
                job: id,
                result,
                took: t0.elapsed(),
            });
        });
    }

    fn loaded(&mut self, r: Result<Arc<dyn Recognizer>, String>) {
        match r {
            Ok(rec) => {
                self.model = Model::Ready(rec);
                (self.log)("model ready");
                let now = self.clock.now();
                if let Some(t) = self.turn.as_mut() {
                    t.load_ms = now.saturating_sub(t.started).as_millis() as u64;
                }
                self.try_final();
                self.maybe_partial();
            }
            Err(e) => {
                self.model = Model::Failed;
                (self.log)(&format!("model load failed: {e}"));
                if let Some(t) = self.turn.take() {
                    self.source.stop();
                    self.error(t.id, ErrorCode::ModelLoad, "the model failed to load");
                }
            }
        }
    }

    fn decoded(&mut self, job: u64, result: Result<String, String>, took: Duration) {
        let Some(j) = self.job.take().filter(|j| j.id == job) else {
            return;
        };
        if let Some(t) = self.turn.as_ref().filter(|t| t.epoch == j.epoch) {
            let id = t.id;
            match (j.kind, result) {
                (Kind::Partial, Ok(text)) => {
                    let text = text.trim().to_string();
                    if !text.is_empty() && t.phase == Phase::Listening {
                        self.emit(Event::Partial { turn: id, text });
                    }
                }
                (Kind::Partial, Err(_)) => (self.log)("partial decode failed"),
                (Kind::Final, Ok(text)) => {
                    let ms = self.timings(took.as_millis() as u64);
                    (self.log)(&format!(
                        "final turn={id} load={} decode={} audio={}",
                        ms.load, ms.decode, ms.audio
                    ));
                    self.turn = None;
                    self.emit(Event::Final {
                        turn: id,
                        text: text.trim().to_string(),
                        ms,
                    });
                }
                (Kind::Final, Err(_)) => {
                    self.turn = None;
                    self.error(id, ErrorCode::Audio, "decoding failed");
                }
            }
        }
        self.try_final();
        self.maybe_partial();
    }

    fn timings(&self, decode: u64) -> Timings {
        let t = self.turn.as_ref().expect("a turn is running");
        let audio = if t.rate == 0 {
            0
        } else {
            (t.mono.len() as u64 * 1000) / u64::from(t.rate)
        };
        Timings {
            load: t.load_ms,
            decode,
            audio,
        }
    }

    /// `stop` or the cap: stop capturing, then give the final once the model is free.
    fn finish(&mut self) {
        self.source.stop();
        if let Some(t) = &self.turn {
            (self.log)(&format!("finishing turn={}", t.id));
        }
        let Some(t) = self.turn.as_mut() else { return };
        t.phase = Phase::Finishing { started: false };
        if t.rate == 0 || t.mono.len() < samples_for(MIN_DECODE, t.rate).max(1) {
            // Too short to decode (0 samples aborts onnxruntime): empty final, no model wait.
            let (id, ms) = (t.id, self.timings(0));
            (self.log)(&format!("final turn={id} audio={} empty", ms.audio));
            self.turn = None;
            self.emit(Event::Final {
                turn: id,
                text: String::new(),
                ms,
            });
            return;
        }
        self.try_final();
    }

    fn try_final(&mut self) {
        let Model::Ready(rec) = &self.model else {
            return;
        };
        let Some(t) = self.turn.as_mut() else { return };
        if t.phase != (Phase::Finishing { started: false }) || self.job.is_some() {
            return;
        }
        t.phase = Phase::Finishing { started: true };
        let (rec, all, rate, epoch) = (rec.clone(), t.mono.clone(), t.rate, t.epoch);
        self.spawn_decode(rec, all, rate, epoch, Kind::Final);
    }

    fn check_cap(&mut self) {
        let over = self.turn.as_ref().is_some_and(|t| {
            t.phase == Phase::Listening && self.clock.now() - t.started >= MAX_TURN
        });
        if over {
            (self.log)("turn cap reached");
            self.finish();
        }
    }
}
