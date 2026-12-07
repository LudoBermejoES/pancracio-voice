//! The `pancracio-voice` sidecar: a turn state machine ([`session`]) over two traits,
//! [`AudioSource`] and [`Recognizer`], plus the stdin/stdout plumbing ([`serve`]).
//! Real audio (cpal) and the real engine (sherpa-onnx) implement the traits elsewhere;
//! [`fakes`] holds the scripted ones used by the tests.

pub mod fakes;
pub mod io;
pub mod session;

pub use io::{read_line_capped, serve, Line, MAX_LINE};
pub use session::{
    AudioChunk, AudioSink, AudioSource, Clock, Deps, Loader, Log, Msg, Recognizer, Session,
    SystemClock,
};
