//! Model download manager (design.md decision 7): pinned manifest, resumable download,
//! SHA-256 check, status and delete.
//!
//! Layout: `<root>/<manifest.model>/<file>`, downloading to `<file>.part`.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

const EMBEDDED_MANIFEST: &str = include_str!("../../MODEL_MANIFEST.json");
const PROGRESS_EVERY: Duration = Duration::from_millis(250);

#[derive(Debug, Clone, Deserialize)]
pub struct Manifest {
    pub model: String,
    pub release_tag: String,
    pub base_url: String,
    pub source: String,
    pub license: String,
    pub attribution: String,
    pub files: Vec<ManifestFile>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ManifestFile {
    pub name: String,
    pub bytes: u64,
    pub sha256: String,
}

impl Manifest {
    /// Parse and validate: `base_url` must be https and every name a single plain path component.
    pub fn parse(json: &str) -> Result<Self, serde_json::Error> {
        use serde::de::Error;
        let m: Self = serde_json::from_str(json)?;
        if !m.base_url.starts_with("https://") {
            return Err(serde_json::Error::custom(
                "base_url must start with https://",
            ));
        }
        m.validate().map_err(serde_json::Error::custom)?;
        Ok(m)
    }

    /// `model` and every file `name` must be exactly one normal path component (no empty, absolute,
    /// `..`, separators), so no path built from the manifest can leave the voice folder.
    pub fn validate(&self) -> Result<(), String> {
        for n in std::iter::once(&self.model).chain(self.files.iter().map(|f| &f.name)) {
            let mut c = Path::new(n).components();
            let ok = matches!(
                (c.next(), c.next()),
                (Some(std::path::Component::Normal(_)), None)
            ) && !n.contains(['/', '\\']);
            if !ok {
                return Err(format!("invalid manifest path component: {n:?}"));
            }
        }
        Ok(())
    }

    pub fn total_bytes(&self) -> u64 {
        self.files.iter().map(|f| f.bytes).sum()
    }

    /// `base_url/name`.
    pub fn url(&self, file: &ManifestFile) -> String {
        format!("{}/{}", self.base_url.trim_end_matches('/'), file.name)
    }

    /// Folder holding the model files; this is what the sidecar gets as `--model-dir`.
    pub fn model_dir(&self, root: &Path) -> PathBuf {
        root.join(&self.model)
    }
}

/// The manifest embedded at build time from `MODEL_MANIFEST.json`.
pub fn manifest() -> &'static Manifest {
    static M: OnceLock<Manifest> = OnceLock::new();
    M.get_or_init(|| Manifest::parse(EMBEDDED_MANIFEST).expect("MODEL_MANIFEST.json is valid"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelErrorCode {
    Network,
    Checksum,
    DiskFull,
    Io,
}

/// On-disk states come from [`status`]; `Downloading` and `Failed` are runtime states the app
/// keeps while a download runs or after it failed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ModelStatus {
    Missing,
    Partial { bytes: u64 },
    Downloading { bytes: u64, total: u64 },
    Ready { bytes: u64 },
    Failed { code: ModelErrorCode },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Progress {
    pub bytes: u64,
    pub total: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelError {
    /// Cancelled by the token; the parts are kept.
    Cancelled,
    Failed(ModelErrorCode),
}

impl std::fmt::Display for ModelError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cancelled => f.write_str("download cancelled"),
            Self::Failed(c) => write!(f, "model download failed: {c:?}"),
        }
    }
}

impl std::error::Error for ModelError {}

fn part_path(final_path: &Path) -> PathBuf {
    let mut s = final_path.as_os_str().to_owned();
    s.push(".part");
    PathBuf::from(s)
}

fn file_len(p: &Path) -> Option<u64> {
    std::fs::metadata(p).ok().map(|m| m.len())
}

/// By file sizes only, no hashing: files are hashed before their rename.
/// `Ready` = all final files with their expected size; `Partial` = some bytes on disk.
pub fn status(manifest: &Manifest, root: &Path) -> ModelStatus {
    let dir = manifest.model_dir(root);
    let mut bytes = 0;
    let mut all_final = true;
    for f in &manifest.files {
        let fin = dir.join(&f.name);
        if file_len(&fin) == Some(f.bytes) {
            bytes += f.bytes;
        } else {
            all_final = false;
            bytes += file_len(&part_path(&fin)).unwrap_or(0).min(f.bytes);
        }
    }
    match (all_final, bytes) {
        (true, _) => ModelStatus::Ready { bytes },
        (false, 0) => ModelStatus::Missing,
        (false, _) => ModelStatus::Partial { bytes },
    }
}

/// Remove the model folder, parts included. A missing folder is fine.
pub fn delete(manifest: &Manifest, root: &Path) -> std::io::Result<()> {
    manifest
        .validate()
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    match std::fs::remove_dir_all(manifest.model_dir(root)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// Decides when a progress event goes out: 250 ms since the last one, or 1 % of the total
/// advanced, whichever comes first.
struct Throttle {
    total: u64,
    last: Option<(Instant, u64)>,
}

impl Throttle {
    fn new(total: u64) -> Self {
        Self { total, last: None }
    }

    fn due(&mut self, now: Instant, bytes: u64) -> bool {
        let due = match self.last {
            None => true,
            Some((at, b)) => {
                now.duration_since(at) >= PROGRESS_EVERY
                    || bytes.saturating_sub(b).saturating_mul(100) >= self.total
            }
        };
        if due {
            self.last = Some((now, bytes));
        }
        due
    }
}

struct Reporter<F> {
    cb: F,
    throttle: Throttle,
    total: u64,
}

impl<F: FnMut(Progress)> Reporter<F> {
    fn report(&mut self, bytes: u64) {
        if self.throttle.due(Instant::now(), bytes) {
            (self.cb)(Progress {
                bytes,
                total: self.total,
            });
        }
    }
}

fn io_code(e: &std::io::Error) -> ModelErrorCode {
    // 28 = ENOSPC (unix), 112 = ERROR_DISK_FULL (windows)
    if e.kind() == std::io::ErrorKind::StorageFull || matches!(e.raw_os_error(), Some(28 | 112)) {
        ModelErrorCode::DiskFull
    } else {
        ModelErrorCode::Io
    }
}

fn io_err(e: &std::io::Error) -> ModelError {
    ModelError::Failed(io_code(e))
}

const NETWORK: ModelError = ModelError::Failed(ModelErrorCode::Network);

/// Download every file that is not final yet into `<root>/<model>/`, resuming `.part` files with
/// `Range`, verifying SHA-256 before the rename. `on_progress` gets cumulative bytes over the
/// whole model, throttled to 250 ms or 1 %, and one last event at the end.
///
/// Network errors keep the part (call again to resume); a checksum mismatch deletes the file's part.
pub async fn download(
    manifest: &Manifest,
    root: &Path,
    on_progress: impl FnMut(Progress),
    cancel: &CancellationToken,
) -> Result<(), ModelError> {
    manifest
        .validate()
        .map_err(|_| ModelError::Failed(ModelErrorCode::Io))?;
    let dir = manifest.model_dir(root);
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(|e| io_err(&e))?;
    let client = reqwest::Client::builder()
        .user_agent("pancracio-voice")
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::custom(|a| {
            if a.previous().len() >= 10 || !url_allowed(a.url()) {
                a.stop()
            } else {
                a.follow()
            }
        }))
        .build()
        .map_err(|_| NETWORK)?;
    if manifest
        .files
        .iter()
        .any(|f| reqwest::Url::parse(&manifest.url(f)).map_or(true, |u| !url_allowed(&u)))
    {
        return Err(NETWORK);
    }
    let total = manifest.total_bytes();
    let mut rep = Reporter {
        cb: on_progress,
        throttle: Throttle::new(total),
        total,
    };
    let mut done = 0;
    for f in &manifest.files {
        let fin = dir.join(&f.name);
        if file_len(&fin) != Some(f.bytes) {
            download_file(&client, &manifest.url(f), f, &fin, done, &mut rep, cancel).await?;
        }
        done += f.bytes;
        rep.report(done);
    }
    (rep.cb)(Progress {
        bytes: total,
        total,
    });
    Ok(())
}

/// https, or plain http to loopback only (local test servers).
fn url_allowed(u: &reqwest::Url) -> bool {
    u.scheme() == "https"
        || (u.scheme() == "http"
            && matches!(u.host_str(), Some("127.0.0.1" | "localhost" | "[::1]")))
}

/// A 206 must start where we asked and carry the expected total: `bytes {have}-*/{total}`.
fn content_range_ok(resp: &reqwest::Response, have: u64, total: u64) -> bool {
    resp.headers()
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.starts_with(&format!("bytes {have}-")) && v.ends_with(&format!("/{total}"))
        })
}

async fn send(
    client: &reqwest::Client,
    url: &str,
    have: u64,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, ModelError> {
    let mut req = client.get(url);
    if have > 0 {
        req = req.header("Range", format!("bytes={have}-"));
    }
    tokio::select! {
        biased;
        () = cancel.cancelled() => Err(ModelError::Cancelled),
        r = req.send() => r.map_err(|_| NETWORK),
    }
}

async fn download_file<F: FnMut(Progress)>(
    client: &reqwest::Client,
    url: &str,
    f: &ManifestFile,
    fin: &Path,
    done: u64,
    rep: &mut Reporter<F>,
    cancel: &CancellationToken,
) -> Result<(), ModelError> {
    let part = part_path(fin);
    // Never follow a symlink at the part path: only a regular file counts as a part.
    let mut have = match tokio::fs::symlink_metadata(&part).await {
        Ok(m) if m.is_file() => m.len(),
        Ok(_) => {
            let _ = tokio::fs::remove_file(&part).await;
            0
        }
        Err(_) => 0,
    };
    if have > f.bytes {
        let _ = tokio::fs::remove_file(&part).await;
        have = 0;
    }
    if have < f.bytes {
        let mut resp = send(client, url, have, cancel).await?;
        if resp.status().as_u16() == 206 && !content_range_ok(&resp, have, f.bytes) {
            // Not the bytes we asked for: start the file over.
            let _ = tokio::fs::remove_file(&part).await;
            have = 0;
            resp = send(client, url, 0, cancel).await?;
        }
        let mut out = match resp.status().as_u16() {
            206 if have > 0 => tokio::fs::OpenOptions::new().append(true).open(&part).await,
            200 => {
                have = 0; // the server ignored Range: start over
                let _ = tokio::fs::remove_file(&part).await;
                tokio::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&part)
                    .await
            }
            416 => {
                let _ = tokio::fs::remove_file(&part).await;
                return Err(NETWORK);
            }
            _ => return Err(NETWORK),
        }
        .map_err(|e| io_err(&e))?;
        loop {
            let chunk = tokio::select! {
                biased;
                () = cancel.cancelled() => { let _ = out.flush().await; return Err(ModelError::Cancelled) }
                c = resp.chunk() => c.map_err(|_| NETWORK),
            };
            // A network error keeps what was written so far.
            let Some(chunk) = (match chunk {
                Ok(c) => c,
                Err(e) => {
                    let _ = out.flush().await;
                    return Err(e);
                }
            }) else {
                break;
            };
            out.write_all(&chunk).await.map_err(|e| io_err(&e))?;
            have += chunk.len() as u64;
            rep.report(done + have.min(f.bytes));
            if have > f.bytes {
                break; // more than promised: the checksum step rejects it
            }
        }
        out.flush().await.map_err(|e| io_err(&e))?;
        out.sync_all().await.map_err(|e| io_err(&e))?;
        if have < f.bytes {
            return Err(NETWORK); // the stream ended early
        }
    }
    let p = part.clone();
    let hash = tokio::task::spawn_blocking(move || sha256_hex(&p))
        .await
        .map_err(|_| ModelError::Failed(ModelErrorCode::Io))?
        .map_err(|e| io_err(&e))?;
    if hash != f.sha256.to_ascii_lowercase() || file_len(&part) != Some(f.bytes) {
        let _ = tokio::fs::remove_file(&part).await;
        return Err(ModelError::Failed(ModelErrorCode::Checksum));
    }
    tokio::fs::rename(&part, fin).await.map_err(|e| io_err(&e))
}

fn sha256_hex(path: &Path) -> std::io::Result<String> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_manifest_is_the_pinned_one() {
        let m = manifest();
        assert_eq!(m.files.len(), 4);
        assert_eq!(m.total_bytes(), 670_576_784);
        assert_eq!(m.model, "parakeet-tdt-0.6b-v3-int8");
        let enc = &m.files[0];
        assert_eq!(
            m.url(enc),
            "https://github.com/LudoBermejoES/pancracio-voice/releases/download/parakeet-tdt-0.6b-v3-int8-r1/encoder.int8.onnx"
        );
        assert!(m.files.iter().all(|f| f.sha256.len() == 64));
    }

    #[test]
    fn throttle_emits_on_250ms_or_one_percent() {
        let t0 = Instant::now();
        let mut t = Throttle::new(1000);
        assert!(t.due(t0, 0)); // first one always goes out
        assert!(!t.due(t0 + Duration::from_millis(10), 5)); // <250 ms and <1 %
        assert!(t.due(t0 + Duration::from_millis(20), 10)); // 1 % advanced
        assert!(!t.due(t0 + Duration::from_millis(100), 11));
        assert!(t.due(t0 + Duration::from_millis(270), 11)); // 250 ms passed
    }

    #[test]
    fn manifest_validation_rejects_path_escapes_and_http() {
        let good = |model: &str, name: &str, url: &str| {
            format!(
                r#"{{"model":"{model}","release_tag":"t","base_url":"{url}","source":"","license":"","attribution":"","files":[{{"name":"{name}","bytes":1,"sha256":"00"}}]}}"#
            )
        };
        assert!(Manifest::parse(&good("m", "f.bin", "https://x/y")).is_ok());
        for bad in ["", ".", "..", "../x", "a/b", "/abs", "a\\\\b", "x/.."] {
            assert!(
                Manifest::parse(&good(bad, "f", "https://x")).is_err(),
                "model {bad:?}"
            );
            assert!(
                Manifest::parse(&good("m", bad, "https://x")).is_err(),
                "name {bad:?}"
            );
        }
        assert!(Manifest::parse(&good("m", "f", "http://x")).is_err());
        // delete() refuses a hand-built bad manifest instead of removing the root.
        let mut m = Manifest::parse(&good("m", "f", "https://x")).unwrap();
        m.model = "..".into();
        assert!(delete(&m, Path::new("/nonexistent-root")).is_err());
    }

    #[test]
    fn only_https_or_loopback_urls_are_allowed() {
        let ok = |u: &str| url_allowed(&reqwest::Url::parse(u).unwrap());
        assert!(ok("https://github.com/x"));
        assert!(ok("http://127.0.0.1:1/x"));
        assert!(ok("http://localhost/x"));
        assert!(!ok("http://example.com/x"));
        assert!(!ok("ftp://127.0.0.1/x"));
    }

    #[test]
    fn disk_full_is_recognised() {
        assert_eq!(
            io_code(&std::io::Error::from_raw_os_error(28)),
            ModelErrorCode::DiskFull
        );
        assert_eq!(
            io_code(&std::io::Error::from(std::io::ErrorKind::StorageFull)),
            ModelErrorCode::DiskFull
        );
        assert_eq!(
            io_code(&std::io::Error::from(std::io::ErrorKind::PermissionDenied)),
            ModelErrorCode::Io
        );
    }

    #[test]
    fn status_serializes_with_a_state_tag() {
        let j = serde_json::to_string(&ModelStatus::Failed {
            code: ModelErrorCode::DiskFull,
        })
        .unwrap();
        assert_eq!(j, r#"{"state":"failed","code":"disk_full"}"#);
        assert_eq!(
            serde_json::to_string(&ModelStatus::Missing).unwrap(),
            r#"{"state":"missing"}"#
        );
    }
}
