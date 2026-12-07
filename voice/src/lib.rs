//! Library half of Pancracio voice input: protocol, level maths and the model download manager.
//! No audio or engine dependencies; the sidecar and the app both use these types.
//!
//! Callers must cap line length when they read sidecar output: `parse_line` has no limit.

pub mod model;
pub mod protocol;
