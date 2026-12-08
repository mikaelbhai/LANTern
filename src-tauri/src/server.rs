//! Server mode: a machine that other LANTern machines back their Theatre up to.
//!
//! Dormant in every build until it is switched on, on that machine, by a file
//! named `server-mode.enabled` in the data folder - made by `tools/servermode`
//! (a shell command), never by anything inside LANTern, local or remote. Until
//! the file exists every route below answers 404, so a stranger learns nothing,
//! not even that the code is there. Deleting the file switches it off at once.
//!
//! What it does: a trusted device `PUT`s a film (and its subtitles) here; the
//! server writes it under `server-store/<device>/` and publishes that folder as
//! an ordinary media share, so it appears in this machine's Theatre and in every
//! peer's, and this machine serves it from then on - the backup is also a host.
//!
//! The file's lines are `key=value`, all optional:
//!
//! - `quota=500G`   all devices together (default 500G; 0 = unlimited)
//! - `device=100G`  one device (default: no per-device limit)
//! - `allow=trusted` (default) or `allow=anyone`: which identified devices may push
//!
//! Free disk space is not read (there is no portable call for it in this crate),
//! so the quota is the only brake: set it below what the disk holds.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use axum::body::Body;
use axum::extract::{ConnectInfo, Path as AxumPath, Query, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, put};
use axum::Router;
use futures_util::StreamExt;
use tokio::io::AsyncWriteExt;

use crate::model::{now_ms, Share, ShareMode};
use crate::state::AppState;

pub const MARKER: &str = "server-mode.enabled";
pub const SLUG: &str = "lantern-server";
const STORE: &str = "server-store";
const PART: &str = ".lantern-part";
const DEFAULT_QUOTA: u64 = 500 * 1024 * 1024 * 1024;

/// What may be backed up: video and what sits beside it. Anything else is not a
/// Theatre title and is not stored, so this cannot become a general file drop.
const KINDS: &[&str] = &[
    "mp4", "mkv", "avi", "mov", "webm", "m4v", "wmv", "flv", "ts", "m2ts", "mpg", "mpeg", "srt", "vtt",
    "ass", "ssa", "sub", "idx", "jpg", "jpeg", "png", "nfo",
];

static DIR: OnceLock<PathBuf> = OnceLock::new();
static STARTED: OnceLock<Instant> = OnceLock::new();
static BYTES_IN: AtomicU64 = AtomicU64::new(0);
static PUSHES_OPEN: AtomicU64 = AtomicU64::new(0);
static FILES_IN: AtomicU64 = AtomicU64::new(0);

#[derive(Default, Clone)]
struct Seen {
    bytes: u64,
    files: u64,
    last_ms: u64,
}

fn seen() -> &'static Mutex<HashMap<String, Seen>> {
    static M: OnceLock<Mutex<HashMap<String, Seen>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(HashMap::new()))
}

fn busy() -> &'static Mutex<HashSet<PathBuf>> {
    static M: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(HashSet::new()))
}

/// Samples of (when, bytes in, bytes out), for a rate that is an average over a
/// few seconds rather than whatever happened between two polls a moment apart.
fn samples() -> &'static Mutex<VecDeque<(Instant, u64, u64)>> {
    static M: OnceLock<Mutex<VecDeque<(Instant, u64, u64)>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(VecDeque::new()))
}

/// Remembers the data folder, where the marker is looked for.
pub fn init(dir: &Path) {
    let _ = DIR.set(dir.to_path_buf());
    let _ = STARTED.set(Instant::now());
}

pub struct Settings {
    pub quota: u64,
    pub per_device: u64,
    pub anyone: bool,
}

pub fn parse_size(text: &str) -> Option<u64> {
    let t = text.trim().to_ascii_lowercase();
    let t = t.trim_end_matches('b');
    let (num, mult) = match t.chars().last()? {
        'k' => (&t[..t.len() - 1], 1u64 << 10),
        'm' => (&t[..t.len() - 1], 1 << 20),
        'g' => (&t[..t.len() - 1], 1 << 30),
        't' => (&t[..t.len() - 1], 1 << 40),
        _ => (t, 1),
    };
    let n: f64 = num.trim().parse().ok()?;
    if n < 0.0 {
        return None;
    }
    Some((n * mult as f64) as u64)
}

/// The settings, or `None` while server mode is off. Read each time, so deleting
/// the file is all it takes to stop accepting.
pub fn settings() -> Option<Settings> {
    let text = std::fs::read_to_string(DIR.get()?.join(MARKER)).ok()?;
    let mut out = Settings { quota: DEFAULT_QUOTA, per_device: 0, anyone: false };
    for line in text.lines() {
        let Some((k, v)) = line.split_once('=') else { continue };
        match k.trim() {
            "quota" => out.quota = parse_size(v).unwrap_or(out.quota),
            "device" => out.per_device = parse_size(v).unwrap_or(0),
            "allow" => out.anyone = v.trim() == "anyone",
            _ => {}
        }
    }
    Some(out)
}

pub fn enabled() -> bool {
    settings().is_some()
}

fn store_root() -> Option<PathBuf> {
    Some(DIR.get()?.join(STORE))
}

pub fn routes(router: Router<Arc<AppState>>) -> Router<Arc<AppState>> {
    router
        .route("/server/push/*path", put(push))
        .route("/server/have/*path", get(have))
        .route("/server/stats", get(stats))
}

fn not_found() -> Response {
    StatusCode::NOT_FOUND.into_response()
}

fn json(code: StatusCode, v: serde_json::Value) -> Response {
    (
        code,
        [(header::CONTENT_TYPE, HeaderValue::from_static("application/json; charset=utf-8"))],
        v.to_string(),
    )
        .into_response()
}

/// A relative path that stays a relative path, and names only what is stored.
fn clean_rel(rel: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for part in rel.split(['/', '\\']) {
        if part.is_empty() || part == "." {
            continue;
        }
        // `..`, a drive (`C:`), a hidden name, or a name Windows would read as a
        // device or an alternate stream.
        if part == ".." || part.starts_with('.') || part.contains(':') || part.chars().any(|c| c.is_control()) {
            return None;
        }
        out.push(part);
    }
    let ext = out.extension()?.to_string_lossy().to_ascii_lowercase();
    if out.components().count() < 1 || !KINDS.contains(&ext.as_str()) {
        return None;
    }
    Some(out)
}

/// Which device this is, if it may push. `None` is a refusal.
fn pusher(state: &AppState, key: Option<&str>, cfg: &Settings) -> Option<String> {
    let device = crate::rating::requester(state, key)?;
    let ok = cfg.anyone || state.with(|s| s.trusted.contains(&device) || s.companions.contains(&device));
    ok.then_some(device)
}

fn dir_size(root: &Path) -> u64 {
    let mut total = 0;
    let mut stack = vec![root.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.flatten() {
            match e.metadata() {
                Ok(m) if m.is_dir() => stack.push(e.path()),
                Ok(m) => total += m.len(),
                Err(_) => {}
            }
        }
    }
    total
}

fn device_dir(root: &Path, device: &str) -> PathBuf {
    let safe: String = device.chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_').collect();
    root.join(safe)
}

/// Publishes the store as a media share, once. It is a normal share: Theatre
/// scans it like any other, and peers are offered what is in it.
fn ensure_share(state: &AppState, root: &Path) {
    if state.with(|s| s.shares.iter().any(|sh| sh.slug == SLUG)) {
        return;
    }
    let share = Share {
        id: uuid::Uuid::new_v4().to_string(),
        name: "Server backup".into(),
        path: root.to_string_lossy().to_string(),
        slug: SLUG.into(),
        mode: ShareMode::Media,
        running: true,
        require_phrase: false,
        phrase: None,
        allow_upload: false,
        unlisted: false,
        audience: Vec::new(),
        file_count: 0,
        total_bytes: 0,
        created_at: now_ms(),
        requests: 0,
        bytes_served: 0,
        active_viewers: 0,
        last_request_at: None,
    };
    crate::shares::save(state, &share);
    state.with(|s| s.shares.push(share));
}

/// At start-up, when server mode is on: make the store and publish it, so a
/// headless server has something to serve before the first push arrives.
pub fn prepare(state: &AppState) -> bool {
    if !enabled() {
        return false;
    }
    let Some(root) = store_root() else { return false };
    if std::fs::create_dir_all(&root).is_err() {
        return false;
    }
    ensure_share(state, &root);
    true
}

struct Open(PathBuf);
impl Drop for Open {
    fn drop(&mut self) {
        PUSHES_OPEN.fetch_sub(1, Ordering::Relaxed);
        busy().lock().expect("busy poisoned").remove(&self.0);
    }
}

/// `PUT /server/push/<share>/<path>?k=<key>&total=<bytes>[&offset=<bytes>]`
///
/// The body is the rest of the file from `offset` (0 when absent). It is written
/// to a part file that no scan lists, and renamed into place when it is whole -
/// a half film never shows up as a title. `409 {"have":N}` says where to resume.
async fn push(
    State(state): State<Arc<AppState>>,
    AxumPath(rel): AxumPath<String>,
    Query(q): Query<HashMap<String, String>>,
    body: Body,
) -> Response {
    let Some(cfg) = settings() else { return not_found() };
    let Some(root) = store_root() else { return not_found() };
    let Some(device) = pusher(&state, q.get("k").map(String::as_str), &cfg) else {
        return json(StatusCode::FORBIDDEN, serde_json::json!({ "error": "not a trusted device" }));
    };
    let Some(rel) = clean_rel(&rel) else {
        return json(StatusCode::BAD_REQUEST, serde_json::json!({ "error": "not a title this server keeps" }));
    };
    let Some(total) = q.get("total").and_then(|v| v.parse::<u64>().ok()) else {
        return json(StatusCode::BAD_REQUEST, serde_json::json!({ "error": "total is required" }));
    };
    let offset = q.get("offset").and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);

    let base = device_dir(&root, &device);
    let target = base.join(&rel);
    let mut part_name = target.file_name().unwrap_or_default().to_os_string();
    part_name.push(PART);
    let part = target.with_file_name(part_name);

    // Already whole: nothing to do, and say so rather than rewrite it.
    if std::fs::metadata(&target).map(|m| m.len() == total).unwrap_or(false) && offset == 0 {
        return json(StatusCode::OK, serde_json::json!({ "have": total, "done": true }));
    }

    let have = std::fs::metadata(&part).map(|m| m.len()).unwrap_or(0);
    if offset != 0 && offset != have {
        return json(StatusCode::CONFLICT, serde_json::json!({ "have": have }));
    }

    // Refused before a byte is stored, on what the rest of the file would add.
    let incoming = total.saturating_sub(if offset == 0 { 0 } else { have });
    let all = dir_size(&root);
    let mine = dir_size(&base);
    let already = if offset == 0 { have } else { 0 };
    if cfg.quota > 0 && all.saturating_sub(already) + incoming > cfg.quota {
        return json(StatusCode::INSUFFICIENT_STORAGE, serde_json::json!({ "error": "the server is full" }));
    }
    if cfg.per_device > 0 && mine.saturating_sub(already) + incoming > cfg.per_device {
        return json(StatusCode::INSUFFICIENT_STORAGE, serde_json::json!({ "error": "over this device's allowance" }));
    }

    if !busy().lock().expect("busy poisoned").insert(part.clone()) {
        return json(StatusCode::LOCKED, serde_json::json!({ "error": "already arriving" }));
    }
    PUSHES_OPEN.fetch_add(1, Ordering::Relaxed);
    let _open = Open(part.clone());

    if let Some(parent) = part.parent() {
        if tokio::fs::create_dir_all(parent).await.is_err() {
            return json(StatusCode::INTERNAL_SERVER_ERROR, serde_json::json!({ "error": "cannot write" }));
        }
    }
    let mut file = match if offset == 0 {
        tokio::fs::File::create(&part).await
    } else {
        tokio::fs::OpenOptions::new().append(true).open(&part).await
    } {
        Ok(f) => f,
        Err(_) => return json(StatusCode::INTERNAL_SERVER_ERROR, serde_json::json!({ "error": "cannot write" })),
    };

    ensure_share(&state, &root);

    let mut written = if offset == 0 { 0 } else { have };
    let mut stream = body.into_data_stream();
    let mut cut = false;
    while let Some(chunk) = stream.next().await {
        let Ok(chunk) = chunk else {
            cut = true;
            break;
        };
        // One file never grows past what it said it was.
        if written + chunk.len() as u64 > total {
            drop(file);
            let _ = tokio::fs::remove_file(&part).await;
            return json(StatusCode::BAD_REQUEST, serde_json::json!({ "error": "more than total" }));
        }
        if file.write_all(&chunk).await.is_err() {
            return json(StatusCode::INTERNAL_SERVER_ERROR, serde_json::json!({ "error": "cannot write" }));
        }
        written += chunk.len() as u64;
        BYTES_IN.fetch_add(chunk.len() as u64, Ordering::Relaxed);
        let mut m = seen().lock().expect("seen poisoned");
        let e = m.entry(device.clone()).or_default();
        e.bytes += chunk.len() as u64;
        e.last_ms = now_ms();
    }
    let _ = file.flush().await;
    drop(file);

    if cut || written < total {
        // Kept, so the next try carries on from here.
        return json(StatusCode::ACCEPTED, serde_json::json!({ "have": written }));
    }
    if tokio::fs::rename(&part, &target).await.is_err() {
        return json(StatusCode::INTERNAL_SERVER_ERROR, serde_json::json!({ "error": "cannot finish" }));
    }
    FILES_IN.fetch_add(1, Ordering::Relaxed);
    if let Some(e) = seen().lock().expect("seen poisoned").get_mut(&device) {
        e.files += 1;
    }
    json(StatusCode::OK, serde_json::json!({ "have": total, "done": true }))
}

/// `GET /server/have/<share>/<path>?k=` - how much of a file the server holds, so
/// a client can skip what is there and resume what is half there.
async fn have(
    State(state): State<Arc<AppState>>,
    AxumPath(rel): AxumPath<String>,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Some(cfg) = settings() else { return not_found() };
    let Some(root) = store_root() else { return not_found() };
    let Some(device) = pusher(&state, q.get("k").map(String::as_str), &cfg) else {
        return json(StatusCode::FORBIDDEN, serde_json::json!({ "error": "not a trusted device" }));
    };
    let Some(rel) = clean_rel(&rel) else {
        return json(StatusCode::BAD_REQUEST, serde_json::json!({ "error": "not a title this server keeps" }));
    };
    let target = device_dir(&root, &device).join(&rel);
    if let Ok(m) = std::fs::metadata(&target) {
        return json(StatusCode::OK, serde_json::json!({ "size": m.len(), "done": true }));
    }
    let mut part_name = target.file_name().unwrap_or_default().to_os_string();
    part_name.push(PART);
    let have = std::fs::metadata(target.with_file_name(part_name)).map(|m| m.len()).unwrap_or(0);
    json(StatusCode::OK, serde_json::json!({ "size": have, "done": false }))
}

/// `GET /server/stats` - this machine only. What the watching script reads.
async fn stats(State(state): State<Arc<AppState>>, ConnectInfo(from): ConnectInfo<SocketAddr>) -> Response {
    let Some(cfg) = settings() else { return not_found() };
    if !from.ip().to_canonical().is_loopback() {
        return not_found();
    }
    json(StatusCode::OK, snapshot(&state, &cfg))
}

pub fn snapshot(state: &AppState, cfg: &Settings) -> serde_json::Value {
    let out_total: u64 = state.with(|s| s.shares.iter().map(|sh| sh.bytes_served).sum());
    let in_total = BYTES_IN.load(Ordering::Relaxed);

    let now = Instant::now();
    let (in_rate, out_rate) = {
        let mut q = samples().lock().expect("samples poisoned");
        q.push_back((now, in_total, out_total));
        while q.len() > 1 && now.duration_since(q[0].0).as_secs() > 10 {
            q.pop_front();
        }
        let (t0, i0, o0) = q[0];
        let dt = now.duration_since(t0).as_secs_f64();
        if dt < 0.5 {
            (0.0, 0.0)
        } else {
            (
                in_total.saturating_sub(i0) as f64 / dt,
                out_total.saturating_sub(o0) as f64 / dt,
            )
        }
    };

    let (linked, viewers, shares, name) = state.with(|s| {
        (
            s.links.connected(),
            s.shares.iter().map(|sh| sh.active_viewers as u64).sum::<u64>(),
            s.shares.iter().filter(|sh| sh.running).count(),
            s.instance.clone(),
        )
    });
    let names: Vec<String> = state.with(|s| {
        linked.iter().map(|id| s.peers.get(id).map(|p| p.name.clone()).unwrap_or_else(|| id.clone())).collect()
    });

    let root = store_root();
    let stored = root.as_ref().map(|r| dir_size(r)).unwrap_or(0);
    let devices: Vec<serde_json::Value> = {
        let m = seen().lock().expect("seen poisoned");
        let mut rows: Vec<_> = m.iter().collect();
        rows.sort_by(|a, b| b.1.last_ms.cmp(&a.1.last_ms));
        let dev_names = state.with(|s| s.peers.iter().map(|(k, p)| (k.clone(), p.name.clone())).collect::<HashMap<_, _>>());
        rows.into_iter()
            .map(|(id, v)| {
                serde_json::json!({
                    "id": id,
                    "name": dev_names.get(id).cloned().unwrap_or_default(),
                    "pushedBytes": v.bytes,
                    "files": v.files,
                    "lastMs": v.last_ms,
                })
            })
            .collect()
    };

    serde_json::json!({
        "server": true,
        "name": name,
        "uptimeSecs": STARTED.get().map(|t| t.elapsed().as_secs()).unwrap_or(0),
        "clientsConnected": linked.len(),
        "clients": names,
        "viewersNow": viewers,
        "sharesRunning": shares,
        "pushesOpen": PUSHES_OPEN.load(Ordering::Relaxed),
        "filesReceived": FILES_IN.load(Ordering::Relaxed),
        "bytesIn": in_total,
        "bytesOut": out_total,
        "inPerSec": in_rate,
        "outPerSec": out_rate,
        "storedBytes": stored,
        "quotaBytes": cfg.quota,
        "perDeviceBytes": cfg.per_device,
        "allow": if cfg.anyone { "anyone" } else { "trusted" },
        "devices": devices,
        "note": "bytesOut counts what published folders served since they were last restored; guest relay traffic is not in it",
    })
}

/* ------------------------------------------------------------- the client */

static BACKING_UP: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
static CANCEL: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

pub fn cancel_backup() {
    CANCEL.store(true, Ordering::Relaxed);
}

/// One plain HTTP exchange. The body, when there is one, is a file from `from`.
async fn exchange(
    host: &str,
    port: u16,
    head: String,
    body: Option<(&Path, u64, u64, &mut u64)>,
) -> std::io::Result<(u16, String)> {
    use tokio::io::{AsyncReadExt, AsyncSeekExt};
    let mut stream = tokio::net::TcpStream::connect((host, port)).await?;
    stream.write_all(head.as_bytes()).await?;
    if let Some((path, from, len, sent)) = body {
        let mut f = tokio::fs::File::open(path).await?;
        f.seek(std::io::SeekFrom::Start(from)).await?;
        let mut left = len - from;
        let mut buf = vec![0u8; 256 * 1024];
        while left > 0 {
            if CANCEL.load(Ordering::Relaxed) {
                return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "stopped"));
            }
            let take = left.min(buf.len() as u64) as usize;
            let n = f.read(&mut buf[..take]).await?;
            if n == 0 {
                return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "file shrank"));
            }
            stream.write_all(&buf[..n]).await?;
            left -= n as u64;
            *sent += n as u64;
        }
    }
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await?;
    let text = String::from_utf8_lossy(&raw).to_string();
    let code = text.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    let body = text.split_once("\r\n\r\n").map(|(_, b)| b.to_string()).unwrap_or_default();
    Ok((code, body))
}

fn encode(path: &str) -> String {
    path.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'/' | b'~' => (b as char).to_string(),
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Whether the device at the other end is running server mode.
pub async fn probe(state: &AppState, peer_id: &str) -> bool {
    let Some((host, port)) = crate::library::reachable_address(state, peer_id).await else { return false };
    let key = state.with(|s| s.held_keys.get(peer_id).cloned()).unwrap_or_default();
    let head = format!(
        "GET /server/have/probe.mkv?k={key} HTTP/1.0\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n"
    );
    matches!(exchange(&host, port, head, None).await, Ok((code, _)) if code != 404 && code != 0)
}

fn media_files(root: &Path, prefix: &str, out: &mut Vec<(PathBuf, String, u64)>) {
    let mut stack = vec![(root.to_path_buf(), prefix.to_string())];
    while let Some((dir, rel)) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.starts_with('.') {
                continue;
            }
            let Ok(meta) = e.metadata() else { continue };
            let child = format!("{rel}/{name}");
            if meta.is_dir() {
                stack.push((e.path(), child));
            } else {
                let ext = e.path().extension().map(|x| x.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
                if KINDS.contains(&ext.as_str()) && clean_rel(&child).is_some() {
                    out.push((e.path(), child, meta.len()));
                }
            }
        }
    }
}

/// Pushes this device's own published media to a server, skipping what it
/// already holds and resuming what is part there. One run at a time.
pub async fn backup(app: tauri::AppHandle, state: AppState, peer_id: String) -> Result<(), String> {
    use tauri::Emitter;
    if BACKING_UP.swap(true, Ordering::SeqCst) {
        return Err("a backup is already running".into());
    }
    CANCEL.store(false, Ordering::SeqCst);
    let result = backup_inner(&app, &state, &peer_id).await;
    BACKING_UP.store(false, Ordering::SeqCst);
    let (stage, error) = match &result {
        Ok(()) => ("done", String::new()),
        Err(e) if CANCEL.load(Ordering::Relaxed) => ("stopped", e.clone()),
        Err(e) => ("error", e.clone()),
    };
    let _ = app.emit("server:backup", serde_json::json!({ "peer": peer_id, "stage": stage, "error": error }));
    result
}

async fn backup_inner(app: &tauri::AppHandle, state: &AppState, peer_id: &str) -> Result<(), String> {
    use tauri::Emitter;
    let (host, port) = crate::library::reachable_address(state, peer_id)
        .await
        .ok_or("that device cannot be reached")?;
    let key = state
        .with(|s| s.held_keys.get(peer_id).cloned())
        .ok_or("that device has not given this one a key yet - wait for the link")?;

    let mut files = Vec::new();
    let roots: Vec<(PathBuf, String)> = state.with(|s| {
        s.shares
            .iter()
            .filter(|sh| sh.mode == ShareMode::Media && sh.running)
            .filter(|sh| sh.slug != SLUG && sh.slug != crate::transfers::SYNCED_SLUG)
            .map(|sh| (PathBuf::from(&sh.path), sh.name.clone()))
            .collect()
    });
    for (root, name) in roots {
        media_files(&root, &name, &mut files);
    }
    let files_total = files.len();
    let bytes_total: u64 = files.iter().map(|f| f.2).sum();
    let mut bytes_done = 0u64;
    let mut files_done = 0usize;
    let mut sent_files = 0usize;

    for (path, rel, len) in files {
        if CANCEL.load(Ordering::Relaxed) {
            return Err("stopped".into());
        }
        let _ = app.emit(
            "server:backup",
            serde_json::json!({
                "peer": peer_id, "stage": "running", "file": rel,
                "filesDone": files_done, "filesTotal": files_total,
                "bytesDone": bytes_done, "bytesTotal": bytes_total,
            }),
        );
        let url = encode(&rel);
        let head = format!(
            "GET /server/have/{url}?k={key} HTTP/1.0\r\nHost: {host}:{port}\r\nConnection: close\r\n\r\n"
        );
        let (code, body) = exchange(&host, port, head, None).await.map_err(|e| e.to_string())?;
        if code == 404 {
            return Err("that device is not running server mode".into());
        }
        if code == 403 {
            return Err("that server does not trust this device".into());
        }
        let info: serde_json::Value = serde_json::from_str(body.trim()).unwrap_or_default();
        let held = info["size"].as_u64().unwrap_or(0);
        let done = info["done"].as_bool().unwrap_or(false);
        if done && held == len {
            files_done += 1;
            bytes_done += len;
            continue;
        }
        let from = if !done && held < len { held } else { 0 };
        let head = format!(
            "PUT /server/push/{url}?k={key}&total={len}&offset={from} HTTP/1.0\r\nHost: {host}:{port}\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n",
            len - from
        );
        let mut sent = 0u64;
        let (code, body) = exchange(&host, port, head, Some((&path, from, len, &mut sent)))
            .await
            .map_err(|e| format!("{rel}: {e}"))?;
        if code != 200 {
            return Err(format!("{rel}: the server answered {code} {}", body.trim()));
        }
        files_done += 1;
        sent_files += 1;
        bytes_done += len;
    }
    let _ = sent_files;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn http(addr: SocketAddr, head: &str, body: &[u8]) -> (u16, String) {
        use tokio::io::AsyncReadExt;
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        s.write_all(head.as_bytes()).await.unwrap();
        s.write_all(body).await.unwrap();
        let mut out = Vec::new();
        s.read_to_end(&mut out).await.unwrap();
        let t = String::from_utf8_lossy(&out).to_string();
        let code = t.split_whitespace().nth(1).unwrap().parse().unwrap();
        (code, t.split_once("\r\n\r\n").map(|x| x.1.to_string()).unwrap_or_default())
    }

    fn put_head(path: &str, key: &str, total: usize, offset: usize, len: usize) -> String {
        format!(
            "PUT /server/push/{path}?k={key}&total={total}&offset={offset} HTTP/1.1\r\nHost: x\r\n\
             Content-Length: {len}\r\nConnection: close\r\n\r\n"
        )
    }

    /// The whole route, over a socket: off until its marker exists, trusted
    /// devices only, whole files only, resumable, and counted.
    #[tokio::test]
    async fn a_trusted_device_backs_a_film_up_and_nobody_else_can() {
        let dir = std::env::temp_dir().join(format!("lantern-server-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        init(&dir);

        let state = AppState::new();
        state.with(|s| {
            s.issued_keys.insert("friend".into(), "key-friend".into());
            s.issued_keys.insert("stranger".into(), "key-stranger".into());
            s.trusted.insert("friend".into());
        });
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = crate::hosting::router(state.clone());
        tokio::spawn(async move {
            let _ = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await;
        });

        let film = b"0123456789abcdefghij";
        // Off: 404, as though the route did not exist.
        let (code, _) = http(addr, &put_head("Films/a.mkv", "key-friend", 20, 0, 20), film).await;
        assert_eq!(code, 404);

        std::fs::write(dir.join(MARKER), "quota=1K\n").unwrap();
        let (code, _) = http(addr, &put_head("Films/a.mkv", "key-stranger", 20, 0, 20), film).await;
        assert_eq!(code, 403, "an identified but untrusted device is refused");
        let (code, _) = http(addr, &put_head("Films/a.mkv", "", 20, 0, 20), film).await;
        assert_eq!(code, 403, "an anonymous one too");
        let (code, _) = http(addr, &put_head("Films/run.exe", "key-friend", 20, 0, 20), film).await;
        assert_eq!(code, 400, "only titles are kept");

        // Half now, the rest after: the part is kept and resumes at its size.
        let (code, body) = http(addr, &put_head("Films/a.mkv", "key-friend", 20, 0, 10), &film[..10]).await;
        assert_eq!(code, 202, "{body}");
        let (code, body) = http(addr, &put_head("Films/a.mkv", "key-friend", 20, 3, 17), &film[3..]).await;
        assert_eq!(code, 409, "a wrong offset says where to resume: {body}");
        assert!(body.contains("\"have\":10"));
        let (code, _) = http(addr, &put_head("Films/a.mkv", "key-friend", 20, 10, 10), &film[10..]).await;
        assert_eq!(code, 200);
        assert_eq!(std::fs::read(dir.join(STORE).join("friend/Films/a.mkv")).unwrap(), film);

        // Quota 1K: a 2K file is refused before a byte is stored.
        let big = vec![7u8; 2048];
        let (code, _) = http(addr, &put_head("Films/b.mkv", "key-friend", 2048, 0, 2048), &big).await;
        assert_eq!(code, 507);
        assert!(!dir.join(STORE).join("friend/Films/b.mkv.lantern-part").exists());

        // What the stats say, from this machine.
        let (code, body) = http(addr, "GET /server/stats HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n", b"").await;
        assert_eq!(code, 200);
        let v: serde_json::Value = serde_json::from_str(body.trim()).unwrap();
        assert_eq!(v["filesReceived"], 1);
        assert_eq!(v["bytesIn"], 20);
        assert_eq!(v["devices"][0]["id"], "friend");

        // And the published share exists, so it is hosted.
        assert!(state.with(|s| s.shares.iter().any(|sh| sh.slug == SLUG)));

        // Off again: 404 at once.
        std::fs::remove_file(dir.join(MARKER)).unwrap();
        let (code, _) = http(addr, &put_head("Films/c.mkv", "key-friend", 20, 0, 20), film).await;
        assert_eq!(code, 404);
    }

    #[test]
    fn sizes_read_as_people_write_them() {
        assert_eq!(parse_size("500G"), Some(500 << 30));
        assert_eq!(parse_size("1.5g"), Some((1.5 * (1u64 << 30) as f64) as u64));
        assert_eq!(parse_size("200MB"), Some(200 << 20));
        assert_eq!(parse_size("0"), Some(0));
        assert_eq!(parse_size("lots"), None);
    }

    #[test]
    fn only_titles_stay_inside_the_store() {
        assert!(clean_rel("Films/Coraline (2009).mkv").is_some());
        assert!(clean_rel("Films/Coraline.en.srt").is_some());
        assert!(clean_rel("../../etc/passwd").is_none());
        assert!(clean_rel("Films/../../x.mkv").is_none());
        assert!(clean_rel("C:/Windows/x.mkv").is_none());
        assert!(clean_rel("Films/.hidden.mkv").is_none());
        assert!(clean_rel("Films/run.exe").is_none());
        assert!(clean_rel("Films/page.html").is_none());
        assert!(clean_rel("Films/x.mkv:stream").is_none());
    }

    #[test]
    fn a_device_gets_a_folder_of_its_own_and_cannot_name_another() {
        let root = Path::new("/store");
        assert_eq!(device_dir(root, "abc-123"), root.join("abc-123"));
        assert_eq!(device_dir(root, "../x"), root.join("x"));
    }
}
