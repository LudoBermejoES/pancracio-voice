use pancracio_voice::fakes::{fake_loader, FakeClock, FakeRecognizer, ScriptedSource, Step, RATE};
use pancracio_voice::{serve, Deps, Msg, Session};
use pancracio_voice_core::protocol::{parse_line, ErrorCode, Event, Request};
use std::io::{Cursor, Write};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const SECS: usize = RATE as usize;

struct H {
    tx: Sender<Msg>,
    events: Receiver<Event>,
    logs: Arc<Mutex<Vec<String>>>,
    clock: Arc<FakeClock>,
    rec: Arc<FakeRecognizer>,
}

/// A session with a scripted source and a cold model.
fn harness(steps: Vec<Step>, chunk_ms: u32, load: u64, decode: u64) -> H {
    let rec = FakeRecognizer::new(Duration::from_millis(decode), " hola mundo ");
    let clock = Arc::new(FakeClock::default());
    let logs: Arc<Mutex<Vec<String>>> = Arc::default();
    let log = logs.clone();
    let mut source = ScriptedSource::new(steps);
    source.chunk_ms = chunk_ms;
    let (tx, rx) = channel();
    let (out, events) = channel();
    let deps = Deps {
        source: Box::new(source),
        loader: fake_loader(Duration::from_millis(load), rec.clone()),
        clock: clock.clone(),
        log: Arc::new(move |l| log.lock().unwrap().push(l.to_string())),
    };
    let session = Session::new(deps, tx.clone(), out);
    std::thread::spawn(move || session.run(&rx));
    H {
        tx,
        events,
        logs,
        clock,
        rec,
    }
}

impl H {
    fn send(&self, r: Request) {
        self.tx.send(Msg::Request(r)).unwrap();
    }
    fn listen(&self, turn: u64) {
        self.send(Request::Listen {
            turn,
            lang: Some("es".into()),
        });
    }
    fn stop(&self, turn: u64) {
        self.send(Request::Stop { turn });
    }
    fn next(&self) -> Event {
        self.events
            .recv_timeout(Duration::from_secs(5))
            .expect("an event within 5 s")
    }
    fn until(&self, f: impl Fn(&Event) -> bool) -> Vec<Event> {
        let mut seen = vec![];
        loop {
            let e = self.next();
            let hit = f(&e);
            seen.push(e);
            if hit {
                return seen;
            }
        }
    }
    fn nothing_for(&self, ms: u64) {
        if let Ok(e) = self.events.recv_timeout(Duration::from_millis(ms)) {
            panic!("unexpected event {e:?}");
        }
    }
    fn calls(&self) -> Vec<usize> {
        self.rec.calls.lock().unwrap().iter().map(|c| c.0).collect()
    }
}

fn is_final(e: &Event) -> bool {
    matches!(e, Event::Final { .. })
}

/// Like `harness` but the model is already loaded (a 200 ms warm-up turn ran) and the recogniser
/// call log is empty.
fn warm_then(steps: Vec<Step>, chunk_ms: u32, decode: u64) -> H {
    let rec = FakeRecognizer::new(Duration::from_millis(decode), " hola mundo ");
    let clock = Arc::new(FakeClock::default());
    let logs: Arc<Mutex<Vec<String>>> = Arc::default();
    let log = logs.clone();
    let source = SwitchSource::new(steps, chunk_ms);
    let (tx, rx) = channel();
    let (out, events) = channel();
    let deps = Deps {
        source: Box::new(source),
        loader: fake_loader(Duration::ZERO, rec.clone()),
        clock: clock.clone(),
        log: Arc::new(move |l| log.lock().unwrap().push(l.to_string())),
    };
    let session = Session::new(deps, tx.clone(), out);
    std::thread::spawn(move || session.run(&rx));
    let h = H {
        tx,
        events,
        logs,
        clock,
        rec,
    };
    h.listen(100);
    h.stop(100);
    h.until(is_final);
    h.rec.calls.lock().unwrap().clear();
    h
}

/// First `start` plays 200 ms (warm-up), later ones play the real script.
struct SwitchSource {
    first: bool,
    real: ScriptedSource,
    warm: ScriptedSource,
}

impl SwitchSource {
    fn new(steps: Vec<Step>, chunk_ms: u32) -> Self {
        let mut real = ScriptedSource::new(steps);
        real.chunk_ms = chunk_ms;
        Self {
            first: true,
            real,
            warm: ScriptedSource::new(vec![Step::Burst(200)]),
        }
    }
}

impl pancracio_voice::AudioSource for SwitchSource {
    fn start(&mut self, sink: pancracio_voice::AudioSink) -> Result<(), (ErrorCode, String)> {
        if std::mem::take(&mut self.first) {
            self.warm.start(sink)
        } else {
            self.real.start(sink)
        }
    }
    fn stop(&mut self) {}
}

#[test]
fn listen_level_partial_final_in_order_with_turn() {
    let h = warm_then(vec![Step::Burst(1500)], 20, 0);
    h.listen(7);
    // Stop only after the partial: the audio is all queued, but a stop sent before the partial's
    // decode returns would (correctly) drop it.
    let mut evs = h.until(|e| matches!(e, Event::Partial { .. }));
    h.stop(7);
    evs.extend(h.until(is_final));
    assert!(
        matches!(evs[0], Event::Level { turn: 7, v } if v > 0.0),
        "{evs:?}"
    );
    let kind = |f: fn(&Event) -> bool| evs.iter().position(f);
    let level = kind(|e| matches!(e, Event::Level { .. })).unwrap();
    let partial = kind(|e| matches!(e, Event::Partial { .. })).expect("a partial");
    let fin = kind(is_final).unwrap();
    assert!(level < partial && partial < fin);
    assert!(evs.iter().all(|e| match e {
        Event::Level { turn, .. } | Event::Partial { turn, .. } | Event::Final { turn, .. } =>
            *turn == 7,
        Event::Error { .. } => false,
    }));
    let Event::Final { text, ms, .. } = &evs[fin] else {
        unreachable!()
    };
    assert_eq!(text, "hola mundo"); // trimmed
    assert_eq!(ms.audio, 1500);
}

#[test]
fn cancel_emits_nothing_afterwards() {
    let h = warm_then(vec![Step::Burst(1500)], 20, 300);
    h.listen(2);
    h.until(|e| matches!(e, Event::Level { .. }));
    h.send(Request::Cancel { turn: 2 });
    h.stop(2);
    std::thread::sleep(Duration::from_millis(700)); // longer than the in-flight partial
    while let Ok(e) = h.events.try_recv() {
        assert!(
            matches!(e, Event::Level { turn: 2, .. }),
            "after cancel: {e:?}"
        );
    }
    h.nothing_for(200);
}

#[test]
fn stop_during_slow_model_load_keeps_all_audio() {
    let h = harness(vec![Step::Burst(1000)], 20, 400, 0);
    h.listen(3);
    h.until(|e| matches!(e, Event::Level { .. }));
    h.stop(3);
    let evs = h.until(is_final);
    assert!(evs.iter().all(|e| !matches!(e, Event::Partial { .. })));
    let Some(Event::Final { text, ms, .. }) = evs.last() else {
        panic!()
    };
    assert_eq!(text, "hola mundo");
    assert_eq!(ms.audio, 1000);
    assert_eq!(
        h.calls(),
        vec![SECS],
        "one decode, of all 1 s of mono samples"
    );
}

#[test]
fn second_listen_is_busy() {
    let h = harness(vec![Step::Burst(300)], 20, 0, 0);
    h.listen(1);
    h.listen(2);
    let evs = h.until(|e| matches!(e, Event::Error { .. }));
    assert!(matches!(
        evs.last().unwrap(),
        Event::Error {
            turn: 2,
            code: ErrorCode::Busy,
            ..
        }
    ));
    h.stop(1); // the first turn is unharmed
    let evs = h.until(is_final);
    assert!(matches!(evs.last().unwrap(), Event::Final { turn: 1, .. }));
}

#[test]
fn the_30_s_cap_finishes_the_turn() {
    let h = warm_then(vec![Step::Burst(1000)], 20, 0);
    h.listen(4);
    h.until(|e| matches!(e, Event::Level { .. }));
    h.clock.advance(Duration::from_secs(29));
    h.until(|e| matches!(e, Event::Partial { .. }));
    h.nothing_for(300); // 29 s: still listening
    h.clock.advance(Duration::from_secs(1));
    let evs = h.until(is_final);
    assert!(matches!(evs.last().unwrap(), Event::Final { turn: 4, .. }));
    assert!(h.logs.lock().unwrap().iter().any(|l| l.contains("cap")));
}

#[test]
fn a_buffer_under_100_ms_gives_an_empty_final_without_decoding() {
    let h = warm_then(vec![Step::Burst(50)], 50, 0);
    h.listen(5);
    h.until(|e| matches!(e, Event::Level { .. }));
    h.stop(5);
    let evs = h.until(is_final);
    let Some(Event::Final { turn: 5, text, ms }) = evs.last() else {
        panic!("{evs:?}")
    };
    assert_eq!(text, "");
    assert_eq!(ms.audio, 50);
    assert!(h.calls().is_empty());
}

#[test]
fn partials_only_see_the_last_4_s() {
    let h = warm_then(vec![Step::Burst(6000)], 6000, 0); // one 6 s chunk
    h.listen(6);
    h.until(|e| matches!(e, Event::Partial { .. }));
    h.stop(6);
    h.until(is_final);
    assert_eq!(h.calls(), vec![4 * SECS, 6 * SECS]);
}

#[derive(Clone)]
struct Shared(Arc<Mutex<Vec<u8>>>);

impl Write for Shared {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(b);
        Ok(b.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn serve_deps(rec: Arc<FakeRecognizer>, logs: Arc<Mutex<Vec<String>>>) -> Deps {
    Deps {
        source: Box::new(ScriptedSource::new(vec![Step::Burst(1000)])),
        loader: fake_loader(Duration::ZERO, rec),
        clock: Arc::new(FakeClock::default()),
        log: Arc::new(move |l| logs.lock().unwrap().push(l.to_string())),
    }
}

#[test]
fn eof_exits_ok_and_bad_lines_give_bad_request() {
    let mut input = b"SECRETJUNK\n".to_vec();
    input.extend(vec![b'x'; 70_000]); // over the line cap
    input.extend(b"\n{\"type\":\"cancel\",\"turn\":1}\n"); // valid, still read after the long line
    let out = Shared(Arc::default());
    let logs: Arc<Mutex<Vec<String>>> = Arc::default();
    let rec = FakeRecognizer::new(Duration::ZERO, "x");
    serve(
        Cursor::new(input),
        out.clone(),
        serve_deps(rec, logs.clone()),
    )
    .unwrap();
    let text = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
    let evs: Vec<Event> = text.lines().map(|l| parse_line(l).unwrap()).collect();
    assert_eq!(evs.len(), 2);
    assert!(evs.iter().all(|e| matches!(
        e,
        Event::Error {
            code: ErrorCode::BadRequest,
            ..
        }
    )));
    assert!(!logs.lock().unwrap().join("\n").contains("SECRETJUNK"));
}

#[test]
fn stderr_never_carries_transcript_text() {
    let h = warm_then(vec![Step::Burst(1500)], 20, 0);
    h.listen(8);
    h.until(|e| matches!(e, Event::Partial { .. }));
    h.stop(8);
    h.until(is_final);
    let log = h.logs.lock().unwrap().join("\n");
    assert!(log.contains("final turn=8"));
    assert!(!log.contains("hola") && !log.contains("mundo"), "{log}");
}

#[test]
fn the_binary_exits_0_on_eof_and_rejects_missing_args() {
    use std::process::{Command, Stdio};
    let bin = env!("CARGO_BIN_EXE_pancracio-voice");
    let st = Command::new(bin)
        .args(["--model-dir", "/nonexistent"])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(st.success());
    assert_eq!(
        Command::new(bin)
            .stderr(Stdio::null())
            .status()
            .unwrap()
            .code(),
        Some(2)
    );
}
