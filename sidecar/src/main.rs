//! `pancracio-voice --model-dir <dir>`: requests on stdin, events on stdout, log on stderr.
//! `<dir>` holds the four model files directly. It is checked once at start: without them every
//! `listen` answers `no_model`, so the app starts this process after the download finishes.

use pancracio_voice::audio::CpalSource;
use pancracio_voice::engine::{loader, model_present};
use pancracio_voice::fakes::FailingSource;
use pancracio_voice::{serve, AudioSource, Deps, SystemClock};
use pancracio_voice_core::protocol::ErrorCode;
use std::io::{stdin, stdout, BufReader};
use std::path::PathBuf;
use std::sync::Arc;

fn main() {
    let mut args = std::env::args().skip(1);
    let model_dir = match (args.next().as_deref(), args.next()) {
        (Some("--model-dir"), Some(dir)) => PathBuf::from(dir),
        _ => {
            eprintln!("usage: pancracio-voice --model-dir <dir>");
            std::process::exit(2);
        }
    };
    let present = model_present(&model_dir);
    eprintln!("start model_present={present}");
    let source: Box<dyn AudioSource> = if present {
        Box::new(CpalSource::new())
    } else {
        Box::new(FailingSource(ErrorCode::NoModel))
    };
    // shortcut: without the model the loader parks forever, so the session stays `Loading` and
    // the source answers `no_model` on every listen (a failed load would turn into `model_load`).
    // Upgrade when the session can tell the two apart.
    let loader = if present {
        loader(model_dir)
    } else {
        Box::new(|| loop {
            std::thread::park();
        })
    };
    let deps = Deps {
        source,
        loader,
        clock: Arc::new(SystemClock::new()),
        log: Arc::new(|l| eprintln!("{l}")),
    };
    if let Err(e) = serve(BufReader::new(stdin()), stdout(), deps) {
        eprintln!("io error: {e}");
        std::process::exit(1);
    }
}
