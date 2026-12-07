use pancracio_voice::fakes::{
    fake_loader, FakeClock, FakeRecognizer, Gate, ScriptedSource, Step, RATE,
};
use pancracio_voice::{serve, AudioSink, AudioSource, Deps, Loader, Msg, Session};
use pancracio_voice_core::protocol::{parse_line, ErrorCode, Event, Request};
use std::io::{Cursor, Write};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SECS: usize = RATE as usize;

struct H {
    tx: Sender<Msg>,
    events: Receiver<Event>,
    logs: Arc<Mutex<Vec<String>>>,
    clock: Arc<FakeClock>,
    rec: Arc<FakeRecognizer>,
}

/// Runs a session on its own thread (the source is not `Send`, so it is built there).
fn spawn(
    make_source: impl FnOnce() -> Box<dyn AudioSource> + Send + 'static,
    loader: Loader,
    rec: Arc<FakeRecognizer>,
) -> H {
    let clock = Arc::new(FakeClock::default());
    let logs: Arc<Mutex<Vec<String>>> = Arc::default();
    let (log, c) = (logs.clone(), clock.clone());
    let (tx, rx) = channel();
    let (out, events) = channel();
    let session_tx = tx.clone();
    std::thread::spawn(move || {
        let deps = Deps {
            source: make_source(),
            loader,
            clock: c,
            log: Arc::new(move |l| log.lock().unwrap().push(l.to_string())),
        };
        Session::new(deps, session_tx, out).run(&rx);
    });
    H {
        tx,
        events,
        logs,
        clock,
        rec,
    }
}

fn scripted(steps: Vec<Step>, chunk_ms: u32) -> impl FnOnce() -> Box<dyn AudioSource> + Send {
    move || {
        let mut s = ScriptedSource::new(steps);
        s.chunk_ms = chunk_ms;
        Box::new(s)
    }
}

fn rec() -> Arc<FakeRecognizer> {
    FakeRecognizer::new(" hola mundo ", None)
}

/// A cold model: it loads when `gate` opens (at once without one).
fn cold(steps: Vec<Step>, chunk_ms: u32, gate: Option<Arc<Gate>>, rec: Arc<FakeRecognizer>) -> H {
    spawn(
        scripted(steps, chunk_ms),
        fake_loader(gate, rec.clone()),
        rec,
    )
}

/// First `start` plays 200 ms (warm-up), later ones play the real script.
struct SwitchSource {
    first: bool,
    real: ScriptedSource,
    warm: ScriptedSource,
}

impl AudioSource for SwitchSource {
    fn start(&mut self, sink: AudioSink) -> Result<(), (ErrorCode, String)> {
        if std::mem::take(&mut self.first) {
            self.warm.start(sink)
        } else {
            self.real.start(sink)
        }
    }
    fn stop(&mut self) {}
}

/// The model is loaded (a 200 ms warm-up turn ran) and the recogniser call log is empty.
fn warm_then(steps: Vec<Step>, chunk_ms: u32, rec: Arc<FakeRecognizer>) -> H {
    let h = spawn(
        move || {
            let mut real = ScriptedSource::new(steps);
            real.chunk_ms = chunk_ms;
            Box::new(SwitchSource {
                first: true,
                real,
                warm: ScriptedSource::new(vec![Step::Burst(200)]),
            })
        },
        fake_loader(None, rec.clone()),
        rec,
    );
    h.listen(100);
    h.stop(100);
    h.until(is_final);
    h.wait_for(|| h.logged("model ready"));
    h.rec.calls.lock().unwrap().clear();
    h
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
    fn logged(&self, needle: &str) -> bool {
        self.logs.lock().unwrap().iter().any(|l| l.contains(needle))
    }
    fn wait_for(&self, cond: impl Fn() -> bool) {
        let t0 = Instant::now();
        while !cond() {
            assert!(t0.elapsed() < Duration::from_secs(5), "timed out");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    fn calls(&self) -> Vec<usize> {
        self.rec.calls.lock().unwrap().iter().map(|c| c.0).collect()
    }
}

fn is_final(e: &Event) -> bool {
    matches!(e, Event::Final { .. })
}
fn is_level(e: &Event) -> bool {
    matches!(e, Event::Level { .. })
}
fn is_partial(e: &Event) -> bool {
    matches!(e, Event::Partial { .. })
}
fn is_error(e: &Event) -> bool {
    matches!(e, Event::Error { .. })
}

#[test]
fn listen_level_partial_final_in_order_with_turn() {
    let h = warm_then(vec![Step::Burst(1500)], 20, rec());
    h.listen(7);
    // Stop only after the partial: the audio is all queued, but a stop sent before the partial's
    // decode returns would (correctly) drop it.
    let mut evs = h.until(is_partial);
    h.stop(7);
    evs.extend(h.until(is_final));
    assert!(
        matches!(evs[0], Event::Level { turn: 7, v } if v > 0.0),
        "{evs:?}"
    );
    let level = evs.iter().position(is_level).unwrap();
    let partial = evs.iter().position(is_partial).expect("a partial");
    let fin = evs.iter().position(is_final).unwrap();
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
    let gate = Arc::new(Gate::default());
    let h = cold(
        vec![Step::Burst(1500)],
        20,
        None,
        FakeRecognizer::new(" hola mundo ", Some(gate.clone())),
    );
    h.listen(2);
    // A partial decode is now running (and blocked on the gate).
    h.wait_for(|| !h.calls().is_empty());
    h.send(Request::Cancel { turn: 2 });
    gate.open(); // the cancelled turn's decode returns late
    h.listen(9);
    let mut evs = h.until(is_level);
    h.stop(9);
    evs.extend(h.until(is_final));
    assert!(matches!(evs.last().unwrap(), Event::Final { turn: 9, .. }));
    // The late decode is processed before turn 9's own decodes, so it has been dropped by now.
    for e in evs.iter().filter(|e| !is_level(e)) {
        assert!(
            matches!(
                e,
                Event::Partial { turn: 9, .. } | Event::Final { turn: 9, .. }
            ),
            "{e:?}"
        );
    }
}

#[test]
fn stop_during_slow_model_load_keeps_all_audio() {
    let gate = Arc::new(Gate::default());
    let h = cold(vec![Step::Burst(1000)], 20, Some(gate.clone()), rec());
    h.listen(3);
    h.until(is_level);
    h.stop(3);
    h.wait_for(|| h.logged("finishing turn=3")); // the stop is in, the model is still loading
    gate.open();
    let evs = h.until(is_final);
    assert!(evs.iter().all(|e| !is_partial(e)));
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
fn second_listen_is_busy_but_the_same_id_is_a_no_op() {
    let h = cold(vec![Step::Burst(300)], 20, None, rec());
    h.listen(1);
    h.listen(1); // a retry of the running turn: ignored
    h.listen(2);
    let evs = h.until(is_error);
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
    let h = warm_then(vec![Step::Burst(1000)], 20, rec());
    h.listen(4);
    h.until(is_partial);
    h.clock.advance(Duration::from_secs(29));
    h.nothing_for(300); // 29 s: still listening
    h.clock.advance(Duration::from_secs(1));
    let evs = h.until(is_final);
    assert!(matches!(evs.last().unwrap(), Event::Final { turn: 4, .. }));
    assert!(h.logged("cap"));
}

#[test]
fn a_buffer_under_100_ms_gives_an_empty_final_without_decoding() {
    let h = warm_then(vec![Step::Burst(50)], 50, rec());
    h.listen(5);
    h.until(is_level);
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
    let h = warm_then(vec![Step::Burst(6000)], 6000, rec()); // one 6 s chunk
    h.listen(6);
    h.until(is_partial);
    h.stop(6);
    h.until(is_final);
    assert_eq!(h.calls(), vec![4 * SECS, 6 * SECS]);
}

#[test]
fn a_panicking_loader_becomes_model_load_and_never_wedges() {
    let h = spawn(
        scripted(vec![Step::Burst(150)], 20),
        Box::new(|| panic!("scripted loader panic")),
        rec(),
    );
    for turn in [1, 2] {
        h.listen(turn);
        let evs = h.until(is_error);
        assert!(
            matches!(evs.last().unwrap(), Event::Error { code: ErrorCode::ModelLoad, turn: t, .. } if *t == turn),
            "{evs:?}"
        );
    }
}

#[test]
fn a_panicking_decode_becomes_audio_and_the_session_recovers() {
    let rec = rec();
    rec.panics.store(1, std::sync::atomic::Ordering::SeqCst);
    let h = cold(vec![Step::Burst(150)], 20, None, rec); // under 700 ms: no partial
    h.listen(1);
    h.until(is_level);
    h.stop(1);
    let evs = h.until(is_error);
    assert!(matches!(
        evs.last().unwrap(),
        Event::Error {
            turn: 1,
            code: ErrorCode::Audio,
            ..
        }
    ));
    h.listen(2); // not busy: the turn was released
    h.until(is_level);
    h.stop(2);
    let evs = h.until(|e| is_final(e) || is_error(e));
    assert!(matches!(evs.last().unwrap(), Event::Final { turn: 2, .. }));
}

#[test]
fn a_capture_error_mid_turn_ends_the_turn_at_once() {
    let h = cold(
        vec![Step::Burst(100), Step::Fail(ErrorCode::NoDevice)],
        20,
        None,
        rec(),
    );
    h.listen(1);
    let evs = h.until(is_error);
    assert!(is_level(&evs[0]));
    assert!(matches!(
        evs.last().unwrap(),
        Event::Error {
            turn: 1,
            code: ErrorCode::NoDevice,
            ..
        }
    ));
    h.listen(2); // the turn is over: a new listen is not busy
    let evs = h.until(is_error);
    assert!(matches!(
        evs.last().unwrap(),
        Event::Error {
            turn: 2,
            code: ErrorCode::NoDevice,
            ..
        }
    ));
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

#[test]
fn eof_exits_ok_and_bad_lines_give_bad_request() {
    let mut input = b"SECRETJUNK\n".to_vec();
    input.extend(vec![b'x'; 70_000]); // over the line cap
    input.extend(b"\n{\"type\":\"cancel\",\"turn\":1}\r\n"); // valid, CRLF, still read after the long line
    let out = Shared(Arc::default());
    let logs: Arc<Mutex<Vec<String>>> = Arc::default();
    let log = logs.clone();
    let deps = Deps {
        source: Box::new(ScriptedSource::new(vec![Step::Burst(1000)])),
        loader: fake_loader(None, rec()),
        clock: Arc::new(FakeClock::default()),
        log: Arc::new(move |l| log.lock().unwrap().push(l.to_string())),
    };
    serve(Cursor::new(input), out.clone(), deps).unwrap();
    let text = String::from_utf8(out.0.lock().unwrap().clone()).unwrap();
    let evs: Vec<Event> = text.lines().map(|l| parse_line(l).unwrap()).collect();
    assert_eq!(
        evs.len(),
        2,
        "the CRLF cancel parsed; only the two bad lines errored"
    );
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
    let h = warm_then(vec![Step::Burst(1500)], 20, rec());
    h.listen(8);
    h.until(is_partial);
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
