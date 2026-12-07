//! Download manager against a local server (no network): Range, dropped connections, corrupt bytes.

use axum::{
    body::Body,
    extract::State,
    http::{header, HeaderMap, StatusCode, Uri},
    response::Response,
    Router,
};
use pancracio_voice_core::model::{
    delete, download, status, Manifest, ManifestFile, ModelError, ModelErrorCode, ModelStatus,
    Progress,
};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{
    atomic::{AtomicBool, AtomicUsize, Ordering},
    Arc, Mutex,
};
use tokio_util::sync::CancellationToken;

#[derive(Default)]
struct Server {
    files: HashMap<String, Vec<u8>>,
    honor_range: bool,
    /// Serve this many bytes of the first request for `drop_file`, then break the connection.
    drop_after: Option<(String, usize)>,
    dropped: AtomicBool,
    corrupt: Option<String>,
    /// Append 10 extra bytes to `a.bin`.
    extra: bool,
    always_416: bool,
    /// Answer a Range request with a Content-Range starting elsewhere.
    bad_content_range: bool,
    /// Answer every request for `a.bin` with a redirect to this URL.
    redirect_to: Option<String>,
    ranges: Mutex<Vec<(String, Option<String>)>>,
    requests: AtomicUsize,
}

async fn handler(State(s): State<Arc<Server>>, uri: Uri, headers: HeaderMap) -> Response {
    let name = uri.path().rsplit('/').next().unwrap().to_string();
    let Some(data) = s.files.get(&name) else {
        return Response::builder().status(404).body(Body::empty()).unwrap();
    };
    s.requests.fetch_add(1, Ordering::SeqCst);
    let range = headers
        .get(header::RANGE)
        .map(|v| v.to_str().unwrap().to_string());
    s.ranges.lock().unwrap().push((name.clone(), range.clone()));
    if let (Some(to), "a.bin") = (&s.redirect_to, name.as_str()) {
        return Response::builder()
            .status(302)
            .header(header::LOCATION, to)
            .body(Body::empty())
            .unwrap();
    }
    if s.always_416 && range.is_some() {
        return Response::builder().status(416).body(Body::empty()).unwrap();
    }
    let mut data = data.clone();
    if s.extra && name == "a.bin" {
        data.extend_from_slice(&[7u8; 10]);
    }
    if s.corrupt.as_deref() == Some(name.as_str()) {
        data[0] ^= 0xff;
    }
    let mut status = StatusCode::OK;
    let mut start = 0;
    let mut content_range = None;
    if let (true, Some(r)) = (s.honor_range, &range) {
        start = r
            .strip_prefix("bytes=")
            .unwrap()
            .trim_end_matches('-')
            .parse()
            .unwrap();
        status = StatusCode::PARTIAL_CONTENT;
        let shown = if s.bad_content_range {
            start + 1
        } else {
            start
        };
        content_range = Some(format!("bytes {shown}-{}/{}", data.len() - 1, data.len()));
    }
    let body = data[start..].to_vec();
    let len = body.len();
    let body = match &s.drop_after {
        Some((f, n)) if *f == name && !s.dropped.swap(true, Ordering::SeqCst) => {
            let head = body[..*n].to_vec();
            use futures_util::StreamExt;
            // The pause lets the head reach the client before the connection breaks.
            let stream = futures_util::stream::iter(vec![Ok(head)]).chain(
                futures_util::stream::once(async {
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                    Err(std::io::Error::new(
                        std::io::ErrorKind::ConnectionReset,
                        "drop",
                    ))
                }),
            );
            Body::from_stream(stream)
        }
        _ => Body::from(body),
    };
    let mut resp = Response::builder()
        .status(status)
        .header(header::CONTENT_LENGTH, len);
    if let Some(cr) = content_range {
        resp = resp.header(header::CONTENT_RANGE, cr);
    }
    resp.body(body).unwrap()
}

fn hex(b: &[u8]) -> String {
    format!("{:x}", Sha256::digest(b))
}

fn payload(seed: u8, n: usize) -> Vec<u8> {
    (0..n)
        .map(|i| (i as u8).wrapping_mul(7).wrapping_add(seed))
        .collect()
}

/// Two fake files (3000 and 50 bytes) and a server for them.
async fn setup(mut s: Server) -> (Manifest, Arc<Server>, tempdir::Dir) {
    let a = payload(1, 3000);
    let b = payload(9, 50);
    s.files.insert("a.bin".into(), a.clone());
    s.files.insert("b.txt".into(), b.clone());
    let s = Arc::new(s);
    let app = Router::new().fallback(handler).with_state(s.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let m = Manifest {
        model: "fake-model".into(),
        release_tag: "t".into(),
        base_url: format!("http://127.0.0.1:{port}/t"),
        source: String::new(),
        license: String::new(),
        attribution: String::new(),
        files: vec![
            ManifestFile {
                name: "a.bin".into(),
                bytes: 3000,
                sha256: hex(&a),
            },
            ManifestFile {
                name: "b.txt".into(),
                bytes: 50,
                sha256: hex(&b),
            },
        ],
    };
    (m, s, tempdir::Dir::new())
}

mod tempdir {
    pub struct Dir(pub std::path::PathBuf);
    impl Dir {
        pub fn new() -> Self {
            let p = std::env::temp_dir()
                .join(format!(
                    "pv-test-{}-{:?}",
                    std::process::id(),
                    std::thread::current().id()
                ))
                .join(format!(
                    "{}",
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap()
                        .as_nanos()
                ));
            std::fs::create_dir_all(&p).unwrap();
            Self(p)
        }
    }
    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

fn server(honor_range: bool) -> Server {
    Server {
        honor_range,
        ..Server::default()
    }
}

fn read(root: &Path, m: &Manifest, name: &str) -> Vec<u8> {
    std::fs::read(m.model_dir(root).join(name)).unwrap()
}

async fn run(m: &Manifest, root: &Path) -> Result<(), ModelError> {
    download(m, root, |_| {}, &CancellationToken::new()).await
}

#[tokio::test]
async fn full_download_becomes_ready() {
    let (m, s, dir) = setup(server(true)).await;
    assert_eq!(status(&m, &dir.0), ModelStatus::Missing);
    let mut events: Vec<Progress> = vec![];
    download(&m, &dir.0, |p| events.push(p), &CancellationToken::new())
        .await
        .unwrap();
    assert_eq!(status(&m, &dir.0), ModelStatus::Ready { bytes: 3050 });
    assert_eq!(read(&dir.0, &m, "a.bin"), payload(1, 3000));
    assert!(!m.model_dir(&dir.0).join("a.bin.part").exists());
    assert_eq!(
        events.last(),
        Some(&Progress {
            bytes: 3050,
            total: 3050
        })
    );
    assert!(events.windows(2).all(|w| w[0].bytes <= w[1].bytes));
    assert_eq!(s.requests.load(Ordering::SeqCst), 2);
    // A second run has nothing left to fetch.
    run(&m, &dir.0).await.unwrap();
    assert_eq!(s.requests.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn dropped_connection_keeps_part_and_retry_sends_range() {
    let (m, s, dir) = setup(Server {
        drop_after: Some(("a.bin".into(), 1200)),
        ..server(true)
    })
    .await;
    assert_eq!(
        run(&m, &dir.0).await,
        Err(ModelError::Failed(ModelErrorCode::Network))
    );
    let part = m.model_dir(&dir.0).join("a.bin.part");
    // How much of the head arrived before the break is timing dependent: only require some, not all.
    let got = std::fs::metadata(&part).unwrap().len();
    assert!(got > 0 && got <= 1200, "part has {got} bytes");
    assert_eq!(status(&m, &dir.0), ModelStatus::Partial { bytes: got });

    run(&m, &dir.0).await.unwrap();
    let ranges = s.ranges.lock().unwrap().clone();
    assert_eq!(ranges.last().unwrap(), &("b.txt".to_string(), None));
    assert!(ranges.contains(&("a.bin".to_string(), Some(format!("bytes={got}-")))));
    assert_eq!(read(&dir.0, &m, "a.bin"), payload(1, 3000));
    assert_eq!(status(&m, &dir.0), ModelStatus::Ready { bytes: 3050 });
}

#[tokio::test]
async fn server_ignoring_range_restarts_the_file() {
    let (m, s, dir) = setup(server(false)).await;
    let md = m.model_dir(&dir.0);
    std::fs::create_dir_all(&md).unwrap();
    std::fs::write(md.join("a.bin.part"), &payload(1, 3000)[..700]).unwrap();
    run(&m, &dir.0).await.unwrap();
    assert!(s
        .ranges
        .lock()
        .unwrap()
        .contains(&("a.bin".to_string(), Some("bytes=700-".to_string()))));
    assert_eq!(read(&dir.0, &m, "a.bin"), payload(1, 3000));
}

#[tokio::test]
async fn oversize_part_is_deleted_and_refetched() {
    let (m, s, dir) = setup(server(true)).await;
    let md = m.model_dir(&dir.0);
    std::fs::create_dir_all(&md).unwrap();
    std::fs::write(md.join("a.bin.part"), vec![0u8; 5000]).unwrap();
    run(&m, &dir.0).await.unwrap();
    assert!(s
        .ranges
        .lock()
        .unwrap()
        .contains(&("a.bin".to_string(), None)));
    assert_eq!(read(&dir.0, &m, "a.bin"), payload(1, 3000));
}

#[tokio::test]
async fn complete_part_is_verified_without_a_request() {
    let (m, s, dir) = setup(server(true)).await;
    let md = m.model_dir(&dir.0);
    std::fs::create_dir_all(&md).unwrap();
    std::fs::write(md.join("a.bin.part"), payload(1, 3000)).unwrap();
    run(&m, &dir.0).await.unwrap();
    assert!(!s.ranges.lock().unwrap().iter().any(|(n, _)| n == "a.bin"));
    assert_eq!(read(&dir.0, &m, "a.bin"), payload(1, 3000));
}

#[tokio::test]
async fn corrupt_bytes_fail_with_checksum_and_leave_no_final_file() {
    let (m, _s, dir) = setup(Server {
        corrupt: Some("a.bin".into()),
        ..server(true)
    })
    .await;
    assert_eq!(
        run(&m, &dir.0).await,
        Err(ModelError::Failed(ModelErrorCode::Checksum))
    );
    let md = m.model_dir(&dir.0);
    assert!(!md.join("a.bin").exists());
    assert!(!md.join("a.bin.part").exists());
    assert_eq!(status(&m, &dir.0), ModelStatus::Missing);
}

#[tokio::test]
async fn http_error_is_a_network_error() {
    let (mut m, _s, dir) = setup(server(true)).await;
    m.files[0].name = "missing.bin".into();
    assert_eq!(
        run(&m, &dir.0).await,
        Err(ModelError::Failed(ModelErrorCode::Network))
    );
}

#[tokio::test]
async fn cancel_keeps_the_part() {
    let (m, s, dir) = setup(server(true)).await;
    let md = m.model_dir(&dir.0);
    std::fs::create_dir_all(&md).unwrap();
    std::fs::write(md.join("a.bin.part"), &payload(1, 3000)[..700]).unwrap();
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert_eq!(
        download(&m, &dir.0, |_| {}, &cancel).await,
        Err(ModelError::Cancelled)
    );
    assert_eq!(s.requests.load(Ordering::SeqCst), 0);
    assert_eq!(status(&m, &dir.0), ModelStatus::Partial { bytes: 700 });
    // Resuming afterwards completes.
    run(&m, &dir.0).await.unwrap();
    assert_eq!(status(&m, &dir.0), ModelStatus::Ready { bytes: 3050 });
}

#[tokio::test]
async fn cancel_from_a_progress_event_stops_the_download() {
    let (m, _s, dir) = setup(server(true)).await;
    let cancel = CancellationToken::new();
    let c = cancel.clone();
    let r = download(&m, &dir.0, move |_| c.cancel(), &cancel).await;
    assert_eq!(r, Err(ModelError::Cancelled));
    assert!(matches!(status(&m, &dir.0), ModelStatus::Partial { .. }));
}

#[tokio::test]
async fn status_reports_partial_bytes_across_files() {
    let (m, _s, dir) = setup(server(true)).await;
    let md = m.model_dir(&dir.0);
    std::fs::create_dir_all(&md).unwrap();
    std::fs::write(md.join("a.bin"), payload(1, 3000)).unwrap();
    std::fs::write(md.join("b.txt.part"), vec![0u8; 20]).unwrap();
    assert_eq!(status(&m, &dir.0), ModelStatus::Partial { bytes: 3020 });
    // A final file of the wrong size does not count.
    std::fs::write(md.join("a.bin"), vec![0u8; 10]).unwrap();
    assert_eq!(status(&m, &dir.0), ModelStatus::Partial { bytes: 20 });
}

#[tokio::test]
async fn delete_removes_the_folder_and_is_idempotent() {
    let (m, _s, dir) = setup(server(true)).await;
    run(&m, &dir.0).await.unwrap();
    delete(&m, &dir.0).unwrap();
    assert!(!m.model_dir(&dir.0).exists());
    assert_eq!(status(&m, &dir.0), ModelStatus::Missing);
    delete(&m, &dir.0).unwrap();
}

#[tokio::test]
async fn more_bytes_than_expected_fail_with_checksum() {
    let (m, _s, dir) = setup(Server {
        extra: true,
        ..server(true)
    })
    .await;
    assert_eq!(
        run(&m, &dir.0).await,
        Err(ModelError::Failed(ModelErrorCode::Checksum))
    );
    let md = m.model_dir(&dir.0);
    assert!(!md.join("a.bin").exists());
    assert!(!md.join("a.bin.part").exists());
}

#[tokio::test]
async fn a_416_drops_the_part_and_the_next_run_restarts() {
    let (m, _s, dir) = setup(Server {
        always_416: true,
        ..server(true)
    })
    .await;
    let md = m.model_dir(&dir.0);
    std::fs::create_dir_all(&md).unwrap();
    std::fs::write(md.join("a.bin.part"), &payload(1, 3000)[..700]).unwrap();
    assert_eq!(
        run(&m, &dir.0).await,
        Err(ModelError::Failed(ModelErrorCode::Network))
    );
    assert!(!md.join("a.bin.part").exists());
    run(&m, &dir.0).await.unwrap();
    assert_eq!(read(&dir.0, &m, "a.bin"), payload(1, 3000));
}

#[tokio::test]
async fn wrong_content_range_restarts_the_file_without_a_checksum_error() {
    let (m, s, dir) = setup(Server {
        bad_content_range: true,
        ..server(true)
    })
    .await;
    let md = m.model_dir(&dir.0);
    std::fs::create_dir_all(&md).unwrap();
    std::fs::write(md.join("a.bin.part"), &payload(1, 3000)[..700]).unwrap();
    run(&m, &dir.0).await.unwrap();
    let a: Vec<_> = s
        .ranges
        .lock()
        .unwrap()
        .iter()
        .filter(|(n, _)| n == "a.bin")
        .cloned()
        .collect();
    assert_eq!(a[0].1.as_deref(), Some("bytes=700-"));
    assert_eq!(a[1].1, None);
    assert_eq!(read(&dir.0, &m, "a.bin"), payload(1, 3000));
}

#[tokio::test]
async fn redirect_to_plain_http_elsewhere_is_refused() {
    let (m, _s, dir) = setup(Server {
        redirect_to: Some("http://example.invalid/a.bin".into()),
        ..server(true)
    })
    .await;
    assert_eq!(
        run(&m, &dir.0).await,
        Err(ModelError::Failed(ModelErrorCode::Network))
    );
    assert!(!m.model_dir(&dir.0).join("a.bin").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn a_symlink_at_the_part_path_is_not_followed() {
    let (m, _s, dir) = setup(server(true)).await;
    let md = m.model_dir(&dir.0);
    std::fs::create_dir_all(&md).unwrap();
    let victim = dir.0.join("victim");
    std::fs::write(&victim, b"keep").unwrap();
    std::os::unix::fs::symlink(&victim, md.join("a.bin.part")).unwrap();
    run(&m, &dir.0).await.unwrap();
    assert_eq!(std::fs::read(&victim).unwrap(), b"keep");
    assert_eq!(read(&dir.0, &m, "a.bin"), payload(1, 3000));
}
