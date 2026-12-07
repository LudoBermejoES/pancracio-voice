//! The `pancracio-voice` sidecar: a turn state machine ([`session`]) over two traits,
//! [`AudioSource`] and [`Recognizer`], plus the stdin/stdout plumbing ([`serve`]).
//! Real audio ([`audio`], cpal) and the real engine ([`engine`], sherpa-onnx) implement them;
//! [`fakes`] holds the scripted ones used by the tests.
//!
//! # Contract with the app
//!
//! - One turn at a time. The app waits for the previous turn's `final` or `error` before it
//!   sends the next `listen`. A `listen` with a different id while a turn runs (including one
//!   still finishing) gets `error busy` on the new id; a repeated `listen` with the running
//!   turn's id is ignored.
//! - `AudioSource::start` may block (the macOS microphone permission prompt). The model load
//!   starts before it, so the two overlap.
//! - A capture error after `start` goes through the sink and ends the turn with that error code.
//! - A panic in the loader or in a decode becomes `model_load` or `audio`; the session recovers.
//! - Request lines end in `\n` or `\r\n`, are at most 64 KiB, and are trimmed before parsing.

pub mod audio;
pub mod engine;
pub mod fakes;
pub mod io;
#[cfg(target_os = "macos")]
pub mod permission;
pub mod session;

pub use io::{read_line_capped, serve, Line, MAX_LINE};
pub use session::{
    AudioChunk, AudioResult, AudioSink, AudioSource, Clock, Deps, Loader, Log, Msg, Recognizer,
    Session, SystemClock,
};
