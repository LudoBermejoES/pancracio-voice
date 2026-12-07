//! Line-delimited JSON protocol between the app and the `pancracio-voice` sidecar
//! (design.md decision 5), the level maths (decision 6) and the turn limits (decision 2).

use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::time::Duration;

/// Partials decode only the last 4 s of audio (the final decodes the whole turn).
pub const PARTIAL_WINDOW: Duration = Duration::from_secs(4);
/// A partial decode is attempted every 700 ms, one at a time.
pub const PARTIAL_INTERVAL: Duration = Duration::from_millis(700);
/// A turn ends by itself after 30 s, as if `stop` had arrived.
pub const MAX_TURN: Duration = Duration::from_secs(30);
/// A buffer shorter than this is never decoded (0 samples aborts onnxruntime); the final is empty.
pub const MIN_DECODE: Duration = Duration::from_millis(100);
/// `level` events carry the RMS over this window.
pub const LEVEL_WINDOW: Duration = Duration::from_millis(50);
/// At most this many `level` events per second.
pub const MAX_LEVELS_PER_SEC: u32 = 15;

const FLOOR_DBFS: f32 = -60.0;
const CEIL_DBFS: f32 = -10.0;

/// App to sidecar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Request {
    Listen {
        turn: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        lang: Option<String>,
    },
    Stop {
        turn: u64,
    },
    Cancel {
        turn: u64,
    },
}

/// Milliseconds spent in the `final` turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Timings {
    pub load: u64,
    pub decode: u64,
    pub audio: u64,
}

/// Sidecar to app.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum Event {
    Level {
        turn: u64,
        v: f32,
    },
    Partial {
        turn: u64,
        text: String,
    },
    Final {
        turn: u64,
        text: String,
        ms: Timings,
    },
    Error {
        turn: u64,
        code: ErrorCode,
        message: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    NoModel,
    MicDenied,
    NoDevice,
    ModelLoad,
    Audio,
    /// A `listen` while a turn runs.
    Busy,
    BadRequest,
}

/// Parse one line (a trailing newline is fine). Malformed JSON, an unknown `type` or a missing
/// field all give `ErrorCode::BadRequest`.
pub fn parse_line<T: DeserializeOwned>(line: &str) -> Result<T, ErrorCode> {
    serde_json::from_str(line.trim()).map_err(|_| ErrorCode::BadRequest)
}

/// One JSON object followed by `\n`.
pub fn to_line<T: Serialize>(msg: &T) -> String {
    // Our types hold only strings and numbers, so serialization cannot fail.
    let mut s = serde_json::to_string(msg).expect("protocol types always serialize");
    s.push('\n');
    s
}

/// RMS of a block mapped from -60 dBFS (0) to -10 dBFS (1), clamped. Silence and empty blocks give 0.
pub fn level(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let mean_sq = samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32;
    let db = 10.0 * mean_sq.log10(); // 20 * log10(rms); -inf for silence
    let v = (db - FLOOR_DBFS) / (CEIL_DBFS - FLOOR_DBFS);
    if v.is_nan() {
        0.0 // a NaN sample must not leak through clamp
    } else {
        v.clamp(0.0, 1.0)
    }
}

/// Average interleaved frames into mono. A trailing incomplete frame is dropped.
pub fn downmix_to_mono(interleaved: &[f32], channels: usize) -> Vec<f32> {
    if channels <= 1 {
        return interleaved.to_vec();
    }
    interleaved
        .chunks_exact(channels)
        .map(|f| f.iter().sum::<f32>() / channels as f32)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rt_req(line: &str, req: &Request) {
        assert_eq!(parse_line::<Request>(line).unwrap(), *req);
        assert_eq!(to_line(req), format!("{line}\n"));
    }

    #[test]
    fn requests_round_trip_with_design_json() {
        rt_req(
            r#"{"type":"listen","turn":7,"lang":"es"}"#,
            &Request::Listen {
                turn: 7,
                lang: Some("es".into()),
            },
        );
        rt_req(
            r#"{"type":"listen","turn":7}"#,
            &Request::Listen {
                turn: 7,
                lang: None,
            },
        );
        rt_req(r#"{"type":"stop","turn":7}"#, &Request::Stop { turn: 7 });
        rt_req(
            r#"{"type":"cancel","turn":7}"#,
            &Request::Cancel { turn: 7 },
        );
    }

    #[test]
    fn events_round_trip_with_design_json() {
        let cases = [
            (
                r#"{"type":"level","turn":7,"v":0.42}"#,
                Event::Level { turn: 7, v: 0.42 },
            ),
            (
                r#"{"type":"partial","turn":7,"text":"crea una tarea para"}"#,
                Event::Partial {
                    turn: 7,
                    text: "crea una tarea para".into(),
                },
            ),
            (
                r#"{"type":"final","turn":7,"text":"Crea una tarea para llamar a Ana.","ms":{"load":0,"decode":180,"audio":2400}}"#,
                Event::Final {
                    turn: 7,
                    text: "Crea una tarea para llamar a Ana.".into(),
                    ms: Timings {
                        load: 0,
                        decode: 180,
                        audio: 2400,
                    },
                },
            ),
            (
                r#"{"type":"error","turn":7,"code":"mic_denied","message":"..."}"#,
                Event::Error {
                    turn: 7,
                    code: ErrorCode::MicDenied,
                    message: "...".into(),
                },
            ),
        ];
        for (line, ev) in cases {
            assert_eq!(parse_line::<Event>(line).unwrap(), ev);
            assert_eq!(to_line(&ev), format!("{line}\n"));
        }
    }

    #[test]
    fn every_error_code_uses_its_snake_case_name() {
        use ErrorCode::*;
        for (c, s) in [
            (NoModel, "no_model"),
            (MicDenied, "mic_denied"),
            (NoDevice, "no_device"),
            (ModelLoad, "model_load"),
            (Audio, "audio"),
            (Busy, "busy"),
            (BadRequest, "bad_request"),
        ] {
            assert_eq!(serde_json::to_string(&c).unwrap(), format!("\"{s}\""));
        }
    }

    #[test]
    fn bad_input_is_bad_request() {
        for line in [
            "",
            "not json",
            r#"{"type":"dance","turn":1}"#,
            r#"{"type":"stop"}"#,
            r#"{"turn":1}"#,
        ] {
            assert_eq!(
                parse_line::<Request>(line),
                Err(ErrorCode::BadRequest),
                "{line}"
            );
        }
        assert_eq!(parse_line::<Event>("{"), Err(ErrorCode::BadRequest));
    }

    #[test]
    fn parse_accepts_trailing_newline() {
        assert_eq!(
            parse_line::<Request>("{\"type\":\"stop\",\"turn\":1}\r\n").unwrap(),
            Request::Stop { turn: 1 }
        );
    }

    /// A sine whose RMS is `dbfs`.
    fn sine(dbfs: f32, n: usize) -> Vec<f32> {
        let amp = 10f32.powf(dbfs / 20.0) * std::f32::consts::SQRT_2;
        (0..n)
            .map(|i| amp * (2.0 * std::f32::consts::PI * 440.0 * i as f32 / 48_000.0).sin())
            .collect()
    }

    #[test]
    fn level_maps_dbfs() {
        assert_eq!(level(&[]), 0.0);
        assert_eq!(level(&[0.0; 2400]), 0.0);
        assert_eq!(level(&[f32::NAN]), 0.0);
        assert_eq!(level(&[0.1, f32::NAN]), 0.0);
        assert!((level(&sine(-10.0, 4800)) - 1.0).abs() < 0.01);
        assert!((level(&sine(-35.0, 4800)) - 0.5).abs() < 0.01);
        assert_eq!(level(&sine(-70.0, 4800)), 0.0);
        assert_eq!(level(&[1.0; 100]), 1.0); // full scale clamps
    }

    #[test]
    fn downmix_averages_channels() {
        assert_eq!(downmix_to_mono(&[1.0, 3.0, -1.0, 1.0], 2), vec![2.0, 0.0]);
        assert_eq!(
            downmix_to_mono(&[0.5, 0.5, 0.5, 1.0, 1.0, 1.0], 3),
            vec![0.5, 1.0]
        );
        assert_eq!(downmix_to_mono(&[0.1, 0.2], 1), vec![0.1, 0.2]);
        assert_eq!(downmix_to_mono(&[1.0, 1.0, 5.0], 2), vec![1.0]); // partial frame dropped
    }

    #[test]
    fn turn_limits_match_the_design() {
        assert_eq!(PARTIAL_WINDOW.as_secs(), 4);
        assert_eq!(MAX_TURN.as_secs(), 30);
        assert_eq!(MIN_DECODE.as_millis(), 100);
        assert_eq!(PARTIAL_INTERVAL.as_millis(), 700);
    }
}
