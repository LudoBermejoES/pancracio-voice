//! The real engine and the real binary. The model test needs the model on disk:
//! `PANCRACIO_VOICE_MODEL_DIR=<dir with the four files> cargo test -p pancracio-voice -- --ignored`.

use pancracio_voice::engine::Parakeet;
use pancracio_voice::Recognizer;
use sherpa_onnx::Wave;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// `<wav dir>/<id>.16k.wav` from `PANCRACIO_VOICE_WAV_DIR` (default: the spike's cache), else
/// synthesized with `say` and ffmpeg into a temp dir.
fn wav(id: &str, voice: &str, text: &str) -> PathBuf {
    let dir = std::env::var_os("PANCRACIO_VOICE_WAV_DIR")
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME")
                .map(|h| Path::new(&h).join("Library/Caches/pancracio-voice-spike/wav"))
        })
        .unwrap();
    let p = dir.join(format!("{id}.16k.wav"));
    if p.exists() {
        return p;
    }
    let tmp = std::env::temp_dir().join("pancracio-voice-test");
    std::fs::create_dir_all(&tmp).unwrap();
    let (aiff, out) = (
        tmp.join(format!("{id}.aiff")),
        tmp.join(format!("{id}.16k.wav")),
    );
    let say = Command::new("say")
        .args(["-v", voice, "-o"])
        .arg(&aiff)
        .arg(text)
        .status()
        .unwrap();
    assert!(say.success());
    let ffmpeg = Command::new("ffmpeg")
        .args(["-y", "-loglevel", "error", "-i"])
        .arg(&aiff)
        .args(["-ar", "16000", "-ac", "1"])
        .arg(&out)
        .status()
        .unwrap();
    assert!(ffmpeg.success());
    out
}

fn decode(rec: &Parakeet, path: &Path) -> String {
    let w = Wave::read(path.to_str().unwrap()).expect("wav");
    rec.decode(w.samples(), w.sample_rate() as u32)
        .unwrap()
        .to_lowercase()
}

#[test]
#[ignore = "needs the model: set PANCRACIO_VOICE_MODEL_DIR"]
fn recognises_spanish_and_english() {
    let dir = std::env::var("PANCRACIO_VOICE_MODEL_DIR").expect("PANCRACIO_VOICE_MODEL_DIR");
    let rec = Parakeet::load(Path::new(&dir)).expect("model loads");
    let es = decode(
        &rec,
        &wav("es01", "Mónica", "crea una tarea para revisar el PR de Ana mañana"),
    );
    let en = decode(
        &rec,
        &wav("en01", "Samantha", "what's blocking the release goal"),
    );
    assert!(es.contains("tarea") && es.contains("ana"), "es: {es}");
    assert!(en.contains("blocking") && en.contains("release"), "en: {en}");
    // Under the minimum buffer nothing is decoded and nothing aborts.
    assert_eq!(rec.decode(&[], 16000).unwrap(), "");
    assert_eq!(rec.decode(&[0.0; 800], 16000).unwrap(), "");
}

#[test]
fn without_the_model_listen_answers_no_model() {
    let dir = std::env::temp_dir().join("pancracio-voice-empty-model");
    std::fs::create_dir_all(&dir).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_pancracio-voice"))
        .arg("--model-dir")
        .arg(&dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    writeln!(stdin, r#"{{"type":"listen","turn":1}}"#).unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap());
    // Twice: the first listen must not poison the second (a failed load would give model_load).
    for turn in 1..=2 {
        if turn == 2 {
            writeln!(stdin, r#"{{"type":"listen","turn":2}}"#).unwrap();
        }
        let mut line = String::new();
        out.read_line(&mut line).unwrap();
        assert!(
            line.contains(r#""code":"no_model""#) && line.contains(&format!(r#""turn":{turn}"#)),
            "{line}"
        );
        std::thread::sleep(std::time::Duration::from_millis(300));
    }
    drop(stdin);
    child.wait().unwrap();
}
