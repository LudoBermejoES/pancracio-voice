//! `pancracio-voice --model-dir <dir>`: requests on stdin, events on stdout, log on stderr.

use pancracio_voice::fakes::FailingSource;
use pancracio_voice::{serve, Deps, SystemClock};
use pancracio_voice_core::protocol::ErrorCode;
use std::io::{stdin, stdout, BufReader};
use std::sync::Arc;

fn main() {
    let mut args = std::env::args().skip(1);
    let model_dir = match (args.next().as_deref(), args.next()) {
        (Some("--model-dir"), Some(dir)) => dir,
        _ => {
            eprintln!("usage: pancracio-voice --model-dir <dir>");
            std::process::exit(2);
        }
    };
    eprintln!("start model_dir_set={}", !model_dir.is_empty());
    // ca-50u.5 replaces these two with cpal and sherpa-onnx, using `model_dir`.
    let deps = Deps {
        source: Box::new(FailingSource(ErrorCode::NoDevice)),
        loader: Box::new(|| Err("engine not built in yet".into())),
        clock: Arc::new(SystemClock::new()),
        log: Arc::new(|l| eprintln!("{l}")),
    };
    if let Err(e) = serve(BufReader::new(stdin()), stdout(), deps) {
        eprintln!("io error: {e}");
        std::process::exit(1);
    }
}
