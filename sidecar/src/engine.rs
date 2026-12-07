//! The real [`Recognizer`]: sherpa-onnx's offline transducer (Parakeet TDT 0.6B v3 int8).

use crate::session::{Loader, Recognizer};
use pancracio_voice_core::model::manifest;
use pancracio_voice_core::protocol::MIN_DECODE;
use sherpa_onnx::{OfflineRecognizer, OfflineRecognizerConfig, OfflineTransducerModelConfig};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Measured in the spike: more threads did not help this model on a laptop.
const THREADS: i32 = 4;

/// True when all four files of the manifest are in `dir`.
pub fn model_present(dir: &Path) -> bool {
    manifest().files.iter().all(|f| dir.join(&f.name).is_file())
}

pub struct Parakeet(OfflineRecognizer);

impl Parakeet {
    /// `dir` holds the four model files directly (what `Manifest::model_dir` returns).
    pub fn load(dir: &Path) -> Result<Self, String> {
        if !model_present(dir) {
            return Err("model files are missing".into());
        }
        let p = |n: &str| Some(dir.join(n).to_string_lossy().into_owned());
        let mut c = OfflineRecognizerConfig::default();
        c.model_config.transducer = OfflineTransducerModelConfig {
            encoder: p("encoder.int8.onnx"),
            decoder: p("decoder.int8.onnx"),
            joiner: p("joiner.int8.onnx"),
        };
        c.model_config.tokens = p("tokens.txt");
        c.model_config.model_type = Some("nemo_transducer".into());
        c.model_config.num_threads = THREADS;
        c.decoding_method = Some("greedy_search".into());
        OfflineRecognizer::create(&c)
            .map(Self)
            .ok_or_else(|| "sherpa-onnx could not create the recognizer".into())
    }
}

impl Recognizer for Parakeet {
    fn decode(&self, samples: &[f32], rate: u32) -> Result<String, String> {
        // An empty buffer aborts onnxruntime (and the process): never reach it.
        if rate == 0 || (samples.len() as f64) < MIN_DECODE.as_secs_f64() * f64::from(rate) {
            return Ok(String::new());
        }
        let stream = self.0.create_stream();
        stream.accept_waveform(rate as i32, samples);
        self.0.decode(&stream);
        let r = stream.get_result().ok_or("no result from the decoder")?;
        Ok(r.text.trim().to_string())
    }
}

/// A [`Loader`] for `dir`.
pub fn loader(dir: PathBuf) -> Loader {
    Box::new(move || Ok(Arc::new(Parakeet::load(&dir)?) as Arc<dyn Recognizer>))
}
