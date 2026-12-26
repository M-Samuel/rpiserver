//! Records an IP camera's RTSP stream (video + audio, no transcoding) into
//! fixed-length Matroska segments held in RAM, then stores each finished
//! segment either in a local folder or in an S3-compatible bucket.

mod detect;
mod mkv;
mod person;

use std::collections::VecDeque;
use std::env;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use futures::StreamExt;
use retina::client::{Credentials, InitialTimestampPolicy, PlayOptions, Session, SessionOptions, SetupOptions};
use retina::codec::{CodecItem, ParametersRef};
use rusty_s3::actions::{ListObjectsV2, S3Action};
use rusty_s3::{Bucket, UrlStyle};
use time::OffsetDateTime;
use tokio::signal::unix::{signal, Signal, SignalKind};
use tokio::sync::Notify;

type Res<T> = Result<T, Box<dyn std::error::Error + Send + Sync>>;

const SIGN_TTL: Duration = Duration::from_secs(3600);

/// What the recorder knows about its own health: used for the "recording
/// stopped / is back" messages and for the periodic report.
struct Health {
    streaming_since: Option<std::time::Instant>, // start of the running stream
    trouble: Option<(std::time::Instant, String)>, // first drop not yet followed by steady video
    told: bool,          // the "recording stopped" message was sent for this trouble
    last_error: String,
    gap_from: Option<std::time::Instant>, // video missing since
    // Counters since the last report.
    clips: u64,
    bytes: u64,
    drops: u64,
    missing: Duration,
    alerts: u64,
}

static HEALTH: Mutex<Health> = Mutex::new(Health {
    streaming_since: None,
    trouble: None,
    told: false,
    last_error: String::new(),
    gap_from: None,
    clips: 0,
    bytes: 0,
    drops: 0,
    missing: Duration::ZERO,
    alerts: 0,
});

pub fn count_alert() {
    HEALTH.lock().unwrap().alerts += 1;
}

fn span(d: Duration) -> String {
    let s = d.as_secs();
    match s {
        0..=59 => format!("{s} s"),
        60..=3599 => format!("{} min {} s", s / 60, s % 60),
        _ => format!("{} h {} min", s / 3600, s % 3600 / 60),
    }
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// Sends one message when recording has really stopped and one when it is
/// back. A drop that heals by itself stays silent: the message goes out only
/// after `down_after` without steady video, and "back" only after `steady`
/// of uninterrupted stream, so a camera that flaps gives two messages in all.
async fn watchdog(tg: Arc<detect::Telegram>, http: reqwest::Client, down_after: Duration, steady: Duration) {
    let mut complained = false;
    loop {
        tokio::time::sleep(Duration::from_secs(5)).await;
        let (text, back) = {
            let h = HEALTH.lock().unwrap();
            let Some((since, stamp)) = &h.trouble else { continue };
            let age = h.streaming_since.map(|t| t.elapsed());
            if age.is_some_and(|a| a >= steady) {
                if !h.told {
                    drop(h);
                    HEALTH.lock().unwrap().trouble = None;
                    continue;
                }
                let lasted = h.streaming_since.map_or(Duration::ZERO, |t| t.duration_since(*since));
                (
                    format!(
                        "✅ <b>Recording is back</b>\nSteady video again for {}. It was down or unstable for {} (since {stamp}).\n{}",
                        span(steady),
                        span(lasted),
                        tg.stamp()
                    ),
                    true,
                )
            } else if !h.told && since.elapsed() >= down_after && age.map_or(true, |a| a < Duration::from_secs(60)) {
                (
                    format!(
                        "⚠️ <b>Recording stopped</b>\nNo steady video from the camera since {stamp}.\nLast error: {}\nOne more message will follow when it is back.\n{}",
                        escape(&h.last_error),
                        tg.stamp()
                    ),
                    false,
                )
            } else {
                continue;
            }
        };
        match tg.message(&http, &text).await {
            Ok(()) => {
                complained = false;
                let mut h = HEALTH.lock().unwrap();
                if back {
                    h.trouble = None;
                    h.told = false;
                    log("recording is steady again, message sent");
                } else {
                    h.told = true;
                    log("recording stopped for too long, message sent");
                }
            }
            Err(e) if !complained => {
                complained = true;
                log(format!("could not send the recording status message, will keep trying: {e}"));
            }
            Err(_) => {}
        }
    }
}

/// Sends a short health report at the given local hours.
async fn reporter(tg: Arc<detect::Telegram>, http: reqwest::Client, queue: Arc<Queue>, hours: Vec<u8>, now: bool) {
    let clock = |t: OffsetDateTime| format!("{:02}:{:02}", t.hour(), t.minute());
    let local = |tg: &detect::Telegram| OffsetDateTime::now_utc() + time::Duration::seconds((tg.utc_offset_hours * 3600.0) as i64);
    let mut from = clock(local(&tg));
    let mut first = now;
    loop {
        if first {
            first = false;
            tokio::time::sleep(Duration::from_secs(45)).await;
        } else {
            let t = local(&tg);
            let day = (t.hour() as u64) * 3600 + (t.minute() as u64) * 60 + t.second() as u64;
            let wait = hours
                .iter()
                .map(|h| *h as u64 * 3600)
                .find(|s| *s > day)
                .unwrap_or(hours[0] as u64 * 3600 + 86400)
                - day;
            tokio::time::sleep(Duration::from_secs(wait + 1)).await;
        }
        let to = clock(local(&tg));
        let text = {
            let mut h = HEALTH.lock().unwrap();
            let missing = h.missing + h.gap_from.map_or(Duration::ZERO, |t| t.elapsed());
            let state = match (&h.trouble, h.streaming_since) {
                (None, Some(_)) => "OK ✅".to_owned(),
                (Some((_, stamp)), _) if h.told => format!("NOT recording ⚠️ since {stamp}"),
                (Some((_, stamp)), _) => format!("unsteady since {stamp}"),
                (None, None) => "reconnecting".to_owned(),
            };
            let waiting = queue.len() + queue.spool.as_deref().map_or(0, |d| spooled(d).len());
            let text = format!(
                "📊 <b>Camera report</b> · {from} → {to}\nRecording: {state}\nClips saved: {} ({:.1} GB)\nStream drops: {} · video missing {}\nAlerts sent: {}\nWaiting to upload: {waiting}\nCamera address: {}\n{}",
                h.clips,
                h.bytes as f64 / 1e9,
                h.drops,
                span(missing),
                h.alerts,
                camera_host(),
                tg.stamp()
            );
            (h.clips, h.bytes, h.drops, h.alerts, h.missing) = (0, 0, 0, 0, Duration::ZERO);
            if h.gap_from.is_some() {
                h.gap_from = Some(std::time::Instant::now());
            }
            text
        };
        for attempt in 0..3 {
            match tg.message(&http, &text).await {
                Ok(()) => {
                    log("report sent");
                    break;
                }
                Err(e) if attempt == 2 => log(format!("report not sent: {e}")),
                Err(_) => tokio::time::sleep(Duration::from_secs(60)).await,
            }
        }
        from = to;
    }
}

/// Address the camera answers at right now. Starts as the host of RTSP_URL
/// and changes when a scan finds the camera elsewhere on the network.
static CAMERA_HOST: Mutex<String> = Mutex::new(String::new());
/// Wakes the event listener when the camera's address has changed.
pub static CAMERA_MOVED: Notify = Notify::const_new();

pub fn camera_host() -> String {
    CAMERA_HOST.lock().unwrap().clone()
}

/// RTSP_URL with the camera's current address in place of the configured one.
fn rtsp_url_at(cfg: &Cfg, host: &str) -> url::Url {
    let mut u = cfg.rtsp_url.clone();
    let _ = u.set_host(Some(host));
    u
}

/// Looks for the camera on the /24 network of its last known address: every
/// host with the RTSP port open is asked for the stream with the camera's
/// own user name and password, and the first one that accepts them is it.
async fn find_camera(cfg: &Cfg, skip: Option<std::net::Ipv4Addr>) -> Option<String> {
    let last: std::net::Ipv4Addr = camera_host().parse().ok()?;
    let port = cfg.rtsp_url.port().unwrap_or(554);
    let net = last.octets();
    let probes = (1..=254u8)
        .map(|n| std::net::Ipv4Addr::new(net[0], net[1], net[2], n))
        .filter(|ip| Some(*ip) != skip)
        .map(|ip| async move {
            let open = tokio::time::timeout(Duration::from_millis(700), tokio::net::TcpStream::connect((ip, port)));
            matches!(open.await, Ok(Ok(_))).then_some(ip)
        });
    let open: Vec<_> = futures::future::join_all(probes).await.into_iter().flatten().collect();
    for ip in open {
        let options = SessionOptions::default()
            .creds(cfg.creds.clone())
            .user_agent("camera-recorder".to_owned());
        let url = rtsp_url_at(cfg, &ip.to_string());
        if let Ok(Ok(_)) = tokio::time::timeout(Duration::from_secs(5), Session::describe(url, options)).await {
            return Some(ip.to_string());
        }
    }
    None
}

/// Log file on disk (LOG_FILE), kept within LOG_MAX_MB by rotating once:
/// the full file becomes `<name>.1` and a new one is started.
struct LogFile {
    path: PathBuf,
    file: std::fs::File,
    size: u64,
    half: u64, // rotate at half the limit: current file + one old file
}

static LOG_FILE: Mutex<Option<LogFile>> = Mutex::new(None);

fn open_log(path: &Path) -> std::io::Result<(std::fs::File, u64)> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = std::fs::OpenOptions::new().create(true).append(true).open(path)?;
    let size = file.metadata()?.len();
    Ok((file, size))
}

fn log(msg: impl AsRef<str>) {
    use std::io::Write;
    let t = OffsetDateTime::now_utc();
    let line = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z {}\n",
        t.year(),
        t.month() as u8,
        t.day(),
        t.hour(),
        t.minute(),
        t.second(),
        msg.as_ref()
    );
    print!("{line}");
    if let Some(log) = LOG_FILE.lock().unwrap().as_mut() {
        if log.size + line.len() as u64 > log.half {
            let mut old = log.path.clone().into_os_string();
            old.push(".1");
            let _ = std::fs::rename(&log.path, old);
            if let Ok((file, size)) = open_log(&log.path) {
                log.file = file;
                log.size = size;
            }
        }
        if log.file.write_all(line.as_bytes()).is_ok() {
            log.size += line.len() as u64;
        }
    }
}

fn var(name: &str) -> Option<String> {
    env::var(name).ok().filter(|v| !v.is_empty())
}

fn required(name: &str) -> Res<String> {
    var(name).ok_or_else(|| format!("{name} is not set").into())
}

fn number(name: &str, default: f64) -> Res<f64> {
    match var(name) {
        None => Ok(default),
        Some(v) => v.parse().map_err(|_| format!("{name} must be a number, got {v:?}").into()),
    }
}

struct Cfg {
    rtsp_url: url::Url,
    creds: Option<Credentials>,
    segment_secs: f64,
    prefix: String,
    retention_days: f64,
    utc_offset_hours: f64,
    store: Store,
    telegram: Option<Arc<detect::Telegram>>,
}

enum Store {
    Local(PathBuf),
    S3 { bucket: Bucket, creds: rusty_s3::Credentials },
}

impl Store {
    fn from_env() -> Res<Self> {
        match var("STORAGE").as_deref().unwrap_or("local") {
            "local" => Ok(Store::Local(var("LOCAL_DIR").unwrap_or_else(|| "/recordings".into()).into())),
            "s3" => {
                let region = var("S3_REGION").unwrap_or_else(|| "us-east-1".into());
                let endpoint = var("S3_ENDPOINT")
                    .unwrap_or_else(|| format!("https://s3.{region}.amazonaws.com"));
                let style = match var("S3_PATH_STYLE").as_deref() {
                    Some("1") | Some("true") => UrlStyle::Path,
                    _ => UrlStyle::VirtualHost,
                };
                Ok(Store::S3 {
                    bucket: Bucket::new(endpoint.parse()?, style, required("S3_BUCKET")?, region)?,
                    creds: rusty_s3::Credentials::new(
                        required("S3_ACCESS_KEY")?,
                        required("S3_SECRET_KEY")?,
                    ),
                })
            }
            other => Err(format!("STORAGE must be \"local\" or \"s3\", got {other:?}").into()),
        }
    }

    /// Time-limited download link for a stored segment (S3 only). The link can
    /// be made before the segment is uploaded.
    fn link(&self, key: &str, valid: Duration) -> Option<String> {
        match self {
            Store::Local(_) => None,
            Store::S3 { bucket, creds } => {
                Some(bucket.get_object(Some(creds), key).sign(valid).to_string())
            }
        }
    }

    fn describe(&self, prefix: &str) -> String {
        match self {
            Store::Local(dir) => format!("{}/{prefix}/", dir.display()),
            Store::S3 { bucket, .. } => format!("s3://{}/{prefix}/", bucket.name()),
        }
    }

    async fn save(&self, http: &reqwest::Client, key: &str, data: &Bytes) -> Res<()> {
        match self {
            Store::Local(dir) => {
                write_file(&dir.join(key), data)?;
            }
            Store::S3 { bucket, creds } => {
                let url = bucket.put_object(Some(creds), key).sign(SIGN_TTL);
                http.put(url)
                    .header("content-type", "video/x-matroska")
                    .body(data.clone())
                    .send()
                    .await
                    .and_then(|r| r.error_for_status())
                    .map_err(|e| e.without_url())?;
            }
        }
        Ok(())
    }
}

impl Cfg {
    fn from_env() -> Res<Self> {
        let creds = match (var("CAMERA_USER"), var("CAMERA_PASSWORD")) {
            (Some(username), Some(password)) => Some(Credentials { username, password }),
            _ => None,
        };
        let segment_minutes = number("SEGMENT_MINUTES", 1.0)?;
        if segment_minutes <= 0.0 {
            return Err("SEGMENT_MINUTES must be greater than 0".into());
        }
        Ok(Cfg {
            rtsp_url: required("RTSP_URL")?.parse()?,
            creds,
            segment_secs: segment_minutes * 60.0,
            prefix: var("S3_PREFIX").unwrap_or_else(|| "camera".into()).trim_matches('/').to_owned(),
            retention_days: number("RETENTION_DAYS", 7.0)?,
            utc_offset_hours: number("UTC_OFFSET_HOURS", 0.0)?,
            store: Store::from_env()?,
            telegram: match (var("TELEGRAM_BOT_TOKEN"), var("TELEGRAM_CHAT_ID")) {
                (Some(token), Some(chat)) => Some(Arc::new(detect::Telegram {
                    token,
                    chat,
                    utc_offset_hours: number("UTC_OFFSET_HOURS", 0.0)?,
                })),
                _ => None,
            },
        })
    }
}

/// Finished segments waiting to be stored. They wait in memory; when the
/// total exceeds `cap` bytes (storage unreachable), the oldest are moved to
/// the `spool` folder on disk and uploaded once storage is reachable again.
/// Without a spool folder the oldest are dropped instead.
struct Queue {
    items: Mutex<VecDeque<(String, Bytes)>>,
    notify: Notify,
    cap: usize,
    spool: Option<PathBuf>,
    spool_cap: u64,
}

/// Segment files under `dir`, oldest first (names sort by time), with sizes.
fn spooled(dir: &Path) -> Vec<(PathBuf, u64)> {
    fn walk(dir: &Path, out: &mut Vec<(PathBuf, u64)>) {
        for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            match entry.metadata() {
                Ok(m) if m.is_dir() => walk(&path, out),
                Ok(m) if path.extension().is_some_and(|e| e == "mkv") => out.push((path, m.len())),
                _ => {}
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, &mut out);
    out.sort();
    out
}

fn write_file(path: &Path, data: &[u8]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    // Write under a temporary name so a half-written file is never seen as a segment.
    let tmp = path.with_extension("part");
    std::fs::write(&tmp, data)?;
    std::fs::rename(&tmp, path)
}

impl Queue {
    fn put(&self, key: String, data: Bytes) {
        let mut q = self.items.lock().unwrap();
        q.push_back((key, data));
        let mut overflow = Vec::new();
        while q.len() > 1 && q.iter().map(|(_, d)| d.len()).sum::<usize>() > self.cap {
            overflow.extend(q.pop_front());
        }
        drop(q);
        for (key, data) in overflow {
            self.spill(&key, &data);
        }
        self.notify.notify_one();
    }

    /// Moves a segment out of memory: to the spool folder, or nowhere.
    fn spill(&self, key: &str, data: &[u8]) {
        let Some(dir) = &self.spool else {
            log(format!("backlog full, dropped {key} ({} KB)", data.len() / 1024));
            return;
        };
        // Keep the spool within its limit by giving up the oldest footage.
        let files = spooled(dir);
        let mut total: u64 = files.iter().map(|(_, s)| s).sum::<u64>() + data.len() as u64;
        for (path, size) in &files {
            if total <= self.spool_cap {
                break;
            }
            if std::fs::remove_file(path).is_ok() {
                total -= size;
                log(format!("disk backlog full, dropped {}", path.display()));
            }
        }
        match write_file(&dir.join(key), data) {
            Ok(()) => log(format!("storage unreachable, kept {key} on disk")),
            Err(e) => log(format!("dropped {key}: cannot write to {}: {e}", dir.display())),
        }
    }

    fn front(&self) -> Option<(String, Bytes)> {
        self.items.lock().unwrap().front().cloned()
    }

    fn remove(&self, key: &str) {
        self.items.lock().unwrap().retain(|(k, _)| k != key);
    }

    fn len(&self) -> usize {
        self.items.lock().unwrap().len()
    }

    /// On shutdown: whatever could not be stored in time goes to disk.
    fn spill_all(&self) {
        let items: Vec<_> = self.items.lock().unwrap().drain(..).collect();
        for (key, data) in items {
            self.spill(&key, &data);
        }
    }
}

/// Stores segments: those in memory first, then any left on disk by an outage.
async fn uploader(cfg: Arc<Cfg>, queue: Arc<Queue>, http: reqwest::Client) {
    let mut failing = false;
    loop {
        let (key, data, file) = match queue.front() {
            Some((key, data)) => (key, data, None),
            None => {
                let next = queue.spool.as_ref().and_then(|dir| {
                    let (path, _) = spooled(dir).into_iter().next()?;
                    let key = path.strip_prefix(dir).ok()?.to_str()?.to_owned();
                    Some((key, path))
                });
                let Some((key, path)) = next else {
                    queue.notify.notified().await;
                    continue;
                };
                match std::fs::read(&path) {
                    Ok(data) => (key, Bytes::from(data), Some(path)),
                    Err(e) => {
                        log(format!("cannot read {}: {e}", path.display()));
                        tokio::time::sleep(Duration::from_secs(10)).await;
                        continue;
                    }
                }
            }
        };
        match cfg.store.save(&http, &key, &data).await {
            Ok(()) => {
                if failing {
                    failing = false;
                    log("storage reachable again");
                }
                match &file {
                    Some(path) => {
                        let _ = std::fs::remove_file(path);
                        if let Some(day) = path.parent() {
                            let _ = std::fs::remove_dir(day); // only succeeds once empty
                        }
                        log(format!("saved {key} from disk ({} KB)", data.len() / 1024));
                        let mut h = HEALTH.lock().unwrap();
                        (h.clips, h.bytes) = (h.clips + 1, h.bytes + data.len() as u64);
                    }
                    None => {
                        queue.remove(&key);
                        // The buffer may have filled during this upload and
                        // written the same clip to disk: it is stored now, so
                        // that copy must not be uploaded a second time.
                        if let Some(copy) = queue.spool.as_ref().map(|dir| dir.join(&key)) {
                            if std::fs::remove_file(&copy).is_ok() {
                                if let Some(day) = copy.parent() {
                                    let _ = std::fs::remove_dir(day); // only succeeds once empty
                                }
                            }
                        }
                        log(format!("saved {key} ({} KB)", data.len() / 1024));
                        let mut h = HEALTH.lock().unwrap();
                        (h.clips, h.bytes) = (h.clips + 1, h.bytes + data.len() as u64);
                    }
                }
            }
            Err(e) => {
                if !failing {
                    failing = true;
                    log(format!("saving {key} failed, retrying every 10 s: {e}"));
                }
                tokio::time::sleep(Duration::from_secs(10)).await;
            }
        }
    }
}

/// Deletes segments older than RETENTION_DAYS under the prefix.
async fn prune(cfg: &Cfg, http: &reqwest::Client) -> Res<usize> {
    let age = Duration::from_secs_f64(cfg.retention_days * 86400.0);
    match &cfg.store {
        Store::Local(dir) => prune_local(&dir.join(&cfg.prefix), age),
        Store::S3 { bucket, creds } => prune_s3(cfg, bucket, creds, http, age).await,
    }
}

fn prune_local(root: &Path, age: Duration) -> Res<usize> {
    let mut deleted = 0;
    let Ok(days) = std::fs::read_dir(root) else {
        return Ok(0); // nothing recorded yet
    };
    for day in days {
        let day = day?.path();
        if !day.is_dir() {
            continue;
        }
        for file in std::fs::read_dir(&day)? {
            let file = file?;
            let path = file.path();
            let old = file.metadata()?.modified()?.elapsed().map_or(false, |e| e > age);
            if old && path.extension().map_or(false, |x| x == "mkv" || x == "part") {
                std::fs::remove_file(&path)?;
                deleted += 1;
            }
        }
        let _ = std::fs::remove_dir(&day); // only succeeds once the day is empty
    }
    Ok(deleted)
}

async fn prune_s3(
    cfg: &Cfg,
    bucket: &Bucket,
    creds: &rusty_s3::Credentials,
    http: &reqwest::Client,
    age: Duration,
) -> Res<usize> {
    let cutoff = OffsetDateTime::now_utc() - age;
    // Same shape as S3's LastModified, so a string comparison orders correctly.
    let cutoff = format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        cutoff.year(),
        cutoff.month() as u8,
        cutoff.day(),
        cutoff.hour(),
        cutoff.minute(),
        cutoff.second()
    );
    let prefix = format!("{}/", cfg.prefix);
    let mut token: Option<String> = None;
    let mut deleted = 0;
    loop {
        let mut list = bucket.list_objects_v2(Some(creds));
        list.with_prefix(prefix.as_str());
        if let Some(t) = &token {
            list.with_continuation_token(t.as_str());
        }
        let body = http.get(list.sign(SIGN_TTL)).send().await?.error_for_status()?.text().await?;
        let page = ListObjectsV2::parse_response(&body)?;
        for obj in &page.contents {
            if obj.key.ends_with(".mkv") && obj.last_modified.as_str() < cutoff.as_str() {
                let url = bucket.delete_object(Some(creds), &obj.key).sign(SIGN_TTL);
                http.delete(url).send().await?.error_for_status()?;
                deleted += 1;
            }
        }
        token = page.next_continuation_token;
        if token.is_none() {
            return Ok(deleted);
        }
    }
}

async fn retention(cfg: Arc<Cfg>, http: reqwest::Client) {
    loop {
        match prune(&cfg, &http).await {
            Ok(0) => {}
            Ok(n) => log(format!("retention: deleted {n} segments older than {} days", cfg.retention_days)),
            Err(e) => log(format!("retention pass failed: {e}")),
        }
        tokio::time::sleep(Duration::from_secs(3600)).await;
    }
}

struct Segment {
    key: String,
    mkv: mkv::Mkv,
    t0: f64,
    next_video_ms: u64,
}

fn audio_track(stream: &retina::client::Stream) -> Option<mkv::Track> {
    let rate = stream.clock_rate_hz();
    let channels = stream.channels().map(|c| c.get()).unwrap_or(1);
    let g711 = |tag: u16| {
        // WAVEFORMATEX
        let mut p = Vec::with_capacity(18);
        p.extend_from_slice(&tag.to_le_bytes());
        p.extend_from_slice(&channels.to_le_bytes());
        p.extend_from_slice(&rate.to_le_bytes());
        p.extend_from_slice(&(rate * channels as u32).to_le_bytes());
        p.extend_from_slice(&channels.to_le_bytes()); // block align
        p.extend_from_slice(&8u16.to_le_bytes());
        p.extend_from_slice(&0u16.to_le_bytes());
        mkv::Track {
            codec_id: "A_MS/ACM",
            private: p,
            kind: mkv::Kind::Audio { rate, channels, bits: 8 },
        }
    };
    match stream.encoding_name() {
        "pcma" => Some(g711(6)),
        "pcmu" => Some(g711(7)),
        "mpeg4-generic" => match stream.parameters() {
            Some(ParametersRef::Audio(a)) => Some(mkv::Track {
                codec_id: "A_AAC",
                private: a.extra_data().to_vec(),
                kind: mkv::Kind::Audio { rate, channels, bits: 0 },
            }),
            _ => None,
        },
        _ => None,
    }
}

impl Segment {
    fn start(
        cfg: &Cfg,
        streams: &[retina::client::Stream],
        video: usize,
        audio: Option<usize>,
        t0: f64,
        capacity: usize,
    ) -> Res<Self> {
        let v = &streams[video];
        let Some(ParametersRef::Video(p)) = v.parameters() else {
            return Err("camera sent no video parameters".into());
        };
        let (width, height) = p.pixel_dimensions();
        let mut tracks = vec![mkv::Track {
            codec_id: if v.encoding_name() == "h265" { "V_MPEGH/ISO/HEVC" } else { "V_MPEG4/ISO/AVC" },
            private: p.extra_data().to_vec(),
            kind: mkv::Kind::Video { width, height },
        }];
        tracks.extend(audio.and_then(|a| audio_track(&streams[a])));
        // File names use local time (UTC shifted by UTC_OFFSET_HOURS).
        let t = OffsetDateTime::now_utc() + time::Duration::seconds_f64(cfg.utc_offset_hours * 3600.0);
        let key = format!(
            "{0}/{1:04}-{2:02}-{3:02}/{1:04}-{2:02}-{3:02}-{4:02}-{5:02}-{6:02}.mkv",
            cfg.prefix,
            t.year(),
            t.month() as u8,
            t.day(),
            t.hour(),
            t.minute(),
            t.second()
        );
        Ok(Segment { key, mkv: mkv::Mkv::new(&tracks, capacity), t0, next_video_ms: 0 })
    }
}

fn ms(secs: f64) -> u64 {
    (secs.max(0.0) * 1000.0).round() as u64
}

/// Runs one RTSP session. Returns Ok(()) on a shutdown signal, Err on any
/// stream failure (the caller reconnects). The segment in progress is always
/// queued for upload before returning.
async fn record(
    cfg: &Cfg,
    queue: &Queue,
    alerter: Option<&Arc<detect::Alerter>>,
    term: &mut Signal,
    int: &mut Signal,
    connected: &mut bool,
) -> Res<()> {
    let host = camera_host();
    let options = SessionOptions::default()
        .creds(cfg.creds.clone())
        .user_agent("camera-recorder".to_owned());
    let mut session = Session::describe(rtsp_url_at(cfg, &host), options).await?;
    let mut video = None;
    let mut audio = None;
    for (i, s) in session.streams().iter().enumerate() {
        match (s.media(), s.encoding_name()) {
            ("video", "h264" | "h265") if video.is_none() => video = Some(i),
            ("audio", "pcma" | "pcmu" | "mpeg4-generic") if audio.is_none() => audio = Some(i),
            (media, enc) => log(format!("ignoring {media} stream {i} ({enc})")),
        }
    }
    let video = video.ok_or("camera offers no H.264/H.265 video stream")?;
    session.setup(video, SetupOptions::default()).await?;
    if let Some(a) = audio {
        session.setup(a, SetupOptions::default()).await?;
    } else {
        log("no supported audio stream, recording video only");
    }
    let mut session = session
        .play(PlayOptions::default().initial_timestamp(InitialTimestampPolicy::Permissive)).await?.demuxed()?;
    *connected = true;
    {
        let mut h = HEALTH.lock().unwrap();
        h.streaming_since = Some(std::time::Instant::now());
        if let Some(t) = h.gap_from.take() {
            h.missing += t.elapsed();
        }
    }
    log(format!(
        "recording {} ({}{})",
        host,
        session.streams()[video].encoding_name(),
        audio.map(|a| format!(" + {}", session.streams()[a].encoding_name())).unwrap_or_default()
    ));

    let mut seg: Option<Segment> = None;
    let mut capacity = 1 << 20;
    let result: Res<()> = loop {
        let item = tokio::select! {
            _ = term.recv() => break Ok(()),
            _ = int.recv() => break Ok(()),
            r = tokio::time::timeout(Duration::from_secs(15), session.next()) => match r {
                Err(_) => break Err("no data from camera for 15 s".into()),
                Ok(None) => break Err("camera closed the stream".into()),
                Ok(Some(Err(e))) => break Err(e.into()),
                Ok(Some(Ok(item))) => item,
            },
        };
        match item {
            CodecItem::VideoFrame(f) if f.stream_id() == video => {
                let t = f.timestamp().elapsed_secs();
                let key = f.is_random_access_point();
                let rotate = match &seg {
                    None => true,
                    Some(s) => f.has_new_parameters() || t - s.t0 >= cfg.segment_secs,
                };
                if key && rotate {
                    if let Some(s) = seg.take() {
                        // Size the next buffer from this one to avoid regrowth copies.
                        capacity = s.mkv.len() + s.mkv.len() / 8;
                        queue.put(s.key, Bytes::from(s.mkv.finish()));
                    }
                    seg = Some(Segment::start(cfg, session.streams(), video, audio, t, capacity)?);
                }
                if key {
                    if let Some((alerter, req)) =
                        alerter.and_then(|a| a.detect.take_request().map(|r| (a, r)))
                    {
                        let v = &session.streams()[video];
                        let h264 = match (v.encoding_name(), v.parameters()) {
                            ("h264", Some(ParametersRef::Video(p))) => {
                                detect::annexb(p.extra_data(), f.data())
                            }
                            _ => None,
                        };
                        // S3 links are valid for at most 7 days.
                        let days = if cfg.retention_days > 0.0 { cfg.retention_days.min(7.0) } else { 7.0 };
                        let footage = seg.as_ref().and_then(|s| {
                            cfg.store.link(&s.key, Duration::from_secs_f64(days * 86400.0))
                        });
                        tokio::spawn(detect::send_alert(alerter.clone(), req, h264, footage));
                    }
                }
                if let Some(s) = &mut seg {
                    // Cameras occasionally repeat a timestamp; keep video strictly increasing.
                    let at = ms(t - s.t0).max(s.next_video_ms);
                    s.next_video_ms = at + 1;
                    s.mkv.write(1, at, key, key, f.data());
                }
            }
            CodecItem::AudioFrame(f) if Some(f.stream_id()) == audio => {
                if let Some(s) = &mut seg {
                    let t = f.timestamp().elapsed_secs();
                    s.mkv.write(2, ms(t - s.t0), true, false, f.data());
                }
            }
            _ => {}
        }
    };
    if let Some(s) = seg.take() {
        queue.put(s.key, Bytes::from(s.mkv.finish()));
    }
    result
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    // Test mode: camera-recorder detect <model.onnx> <size> <width> <height> <raw rgb24 files...>
    let args: Vec<String> = env::args().collect();
    if args.get(1).map(String::as_str) == Some("detect") {
        let size = args[3].parse().expect("size");
        let (w, h): (usize, usize) = (args[4].parse().expect("width"), args[5].parse().expect("height"));
        let t = std::time::Instant::now();
        let detector = person::Detector::load(&args[2], size).expect("load model");
        println!("model loaded in {:.2} s", t.elapsed().as_secs_f32());
        for file in &args[6..] {
            let rgb = std::fs::read(file).expect("read picture");
            let t = std::time::Instant::now();
            let mut rgb = rgb;
            let (score, people) = detector.people(&rgb, w, h, 0.25).expect("detect");
            println!("{file} person={score:.2} in {:.2} s", t.elapsed().as_secs_f32());
            for found in &people {
                println!("  {found:?}");
                found.draw(&mut rgb, w, h);
            }
            // With OUTLINE_DIR set, write the picture with its outlines there.
            if let (Some(dir), Some(name)) = (var("OUTLINE_DIR"), Path::new(file).file_name()) {
                let _ = std::fs::write(Path::new(&dir).join(name), &rgb);
            }
        }
        return;
    }
    if let Some(path) = var("LOG_FILE").map(PathBuf::from) {
        match open_log(&path) {
            Ok((file, size)) => {
                let half = (number("LOG_MAX_MB", 50.0).unwrap_or(50.0) * 1048576.0 / 2.0) as u64;
                *LOG_FILE.lock().unwrap() = Some(LogFile { path, file, size, half });
            }
            Err(e) => eprintln!("cannot open log file {}: {e}", path.display()),
        }
    }
    let cfg = match Cfg::from_env() {
        Ok(c) => Arc::new(c),
        Err(e) => {
            log(format!("configuration error: {e}"));
            std::process::exit(2);
        }
    };
    // Start from the address found by the last scan, if any, else from RTSP_URL.
    let address_file = PathBuf::from(var("ADDRESS_FILE").unwrap_or_else(|| "/recordings/.camera-address".into()));
    let configured = cfg.rtsp_url.host_str().unwrap_or_default().to_owned();
    let remembered = std::fs::read_to_string(&address_file)
        .ok()
        .and_then(|t| t.trim().parse::<std::net::Ipv4Addr>().ok())
        .map(|ip| ip.to_string());
    *CAMERA_HOST.lock().unwrap() = remembered.unwrap_or(configured);
    // With S3 storage, segments that cannot be uploaded overflow from memory
    // to a folder on disk and are uploaded later.
    let spool = match &cfg.store {
        Store::S3 { .. } => {
            Some(PathBuf::from(var("SPOOL_DIR").unwrap_or_else(|| "/recordings/.pending".into())))
        }
        Store::Local(_) => None,
    };
    let queue = Arc::new(Queue {
        items: Mutex::new(VecDeque::new()),
        notify: Notify::new(),
        cap: (number("MAX_BUFFER_MB", 32.0).unwrap_or(32.0) * 1048576.0) as usize,
        spool,
        spool_cap: (number("MAX_SPOOL_GB", 50.0).unwrap_or(50.0) * 1073741824.0) as u64,
    });
    let http = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(600))
        .build()
        .expect("http client");

    tokio::spawn(uploader(cfg.clone(), queue.clone(), http.clone()));
    if cfg.retention_days > 0.0 {
        tokio::spawn(retention(cfg.clone(), http.clone()));
    }

    let mut alerter = None;
    let mut events = None;
    if let (Some(tg), Some(creds), Some(callback)) =
        (&cfg.telegram, &cfg.creds, var("NOTIFY_CALLBACK_URL"))
    {
        // Person detection: on when the model file is present, unless PERSON_DETECTION=0.
        let model = var("PERSON_MODEL").unwrap_or_else(|| "/yolox_nano.onnx".into());
        let person = if var("PERSON_DETECTION").as_deref() != Some("0") && Path::new(&model).exists() {
            let size = number("PERSON_MODEL_SIZE", 416.0).unwrap_or(416.0) as usize;
            match person::Detector::load(&model, size) {
                Ok(detector) => {
                    log("person detection on");
                    Some(Arc::new(detect::Person {
                        detector,
                        threshold: number("PERSON_THRESHOLD", 0.25).unwrap_or(0.25) as f32,
                        only: matches!(var("PERSON_ONLY").as_deref(), Some("1") | Some("true")),
                    }))
                }
                Err(e) => {
                    log(format!("person detection off: cannot load {model}: {e}"));
                    None
                }
            }
        } else {
            None
        };
        let detect = Arc::new(detect::Detect::default());
        let listener = Arc::new(detect::Listener {
            listen: var("NOTIFY_LISTEN").unwrap_or_else(|| "0.0.0.0:18999".into()),
            callback,
            url: var("ONVIF_URL"),
            user: creds.username.clone(),
            password: creds.password.clone(),
            events: var("NOTIFY_EVENTS")
                .unwrap_or_else(|| "IsPeople".into())
                .split(',')
                .map(|e| e.trim().to_owned())
                .filter(|e| !e.is_empty())
                .collect(),
            cooldown: Duration::from_secs_f64(
                number("NOTIFY_COOLDOWN_SECONDS", 5.0).unwrap_or(5.0).max(0.0),
            ),
            triggers: if person.is_some() {
                var("PERSON_TRIGGER_EVENTS")
                    .unwrap_or_else(|| "IsMotion".into())
                    .split(',')
                    .map(|e| e.trim().to_owned())
                    .filter(|e| !e.is_empty())
                    .collect()
            } else {
                Vec::new()
            },
            recheck: person.is_some(),
            recheck_every: Duration::from_secs_f64(
                number("PERSON_RECHECK_SECONDS", 2.0).unwrap_or(2.0).max(0.5),
            ),
            debug: var("NOTIFY_DEBUG").is_some(),
            current: Mutex::new(None),
        });
        if var("NOTIFY_TEST").is_some() {
            detect.request(detect::Request {
                caption: "Camera recorder started (test alert)".into(),
                person_caption: "Camera recorder started (test alert), person in view".into(),
                recheck: false,
                id: 0,
            });
        }
        tokio::spawn(listener.clone().run(http.clone(), tg.clone(), detect.clone()));
        events = Some(listener);
        alerter = Some(Arc::new(detect::Alerter {
            telegram: tg.clone(),
            http: http.clone(),
            detect,
            person,
        }));
    } else if cfg.telegram.is_some() {
        log("alerts off: set CAMERA_USER, CAMERA_PASSWORD and NOTIFY_CALLBACK_URL");
    }

    let mut term = signal(SignalKind::terminate()).expect("signal handler");
    let mut int = signal(SignalKind::interrupt()).expect("signal handler");
    log(format!(
        "segments of {} s to {}, retention {} days",
        cfg.segment_secs,
        cfg.store.describe(&cfg.prefix),
        cfg.retention_days
    ));
    if let Some(tg) = &cfg.telegram {
        // The camera not answering at start-up is trouble from the first second.
        {
            let mut h = HEALTH.lock().unwrap();
            h.trouble = Some((std::time::Instant::now(), tg.stamp()));
            h.gap_from = Some(std::time::Instant::now());
            h.last_error = "no connection to the camera yet".into();
        }
        let down_after = number("DOWN_ALERT_SECONDS", 120.0).unwrap_or(120.0);
        if down_after > 0.0 {
            let steady = number("STEADY_SECONDS", 300.0).unwrap_or(300.0).max(1.0);
            tokio::spawn(watchdog(
                tg.clone(),
                http.clone(),
                Duration::from_secs_f64(down_after),
                Duration::from_secs_f64(steady),
            ));
        }
        let mut hours: Vec<u8> = var("REPORT_HOURS")
            .unwrap_or_else(|| "0,6,12,18".into())
            .split(',')
            .filter_map(|h| h.trim().parse().ok())
            .filter(|h| *h < 24)
            .collect();
        hours.sort();
        hours.dedup();
        if !hours.is_empty() {
            tokio::spawn(reporter(tg.clone(), http.clone(), queue.clone(), hours, var("REPORT_TEST").is_some()));
        }
    }
    // After three failed connections or early drops in a row the camera may
    // have been given another address: look for it on the network, at most every two minutes.
    let scan = var("FIND_CAMERA").map_or(true, |v| v != "0");
    let mut failed = 0;
    let mut last_scan: Option<std::time::Instant> = None;
    let mut quick = 2u32; // retries since a running stream dropped: 0 and 1 are fast
    loop {
        let mut connected = false;
        let wait;
        let began = std::time::Instant::now();
        match record(&cfg, &queue, alerter.as_ref(), &mut term, &mut int, &mut connected).await {
            Ok(()) => break,
            Err(e) => {
                // A stream that was running is reconnected at once: most drops
                // are one-off glitches and every second of waiting is lost
                // video. Anything else (camera unreachable, or a stream that
                // died within seconds) waits 5 s so a dead camera is not hammered.
                // If that immediate try fails, one more follows after 1 s.
                quick = match (connected, began.elapsed() >= Duration::from_secs(10)) {
                    (true, true) => 0,
                    (true, false) => 2,
                    (false, _) => quick + 1,
                };
                wait = match quick {
                    0 => 0,
                    1 => 1,
                    _ => 5,
                };
                log(format!(
                    "stream error, reconnecting {}: {e}",
                    if wait == 0 { "now".to_owned() } else { format!("in {wait} s") }
                ));
                let mut h = HEALTH.lock().unwrap();
                if h.streaming_since.take().is_some() {
                    h.drops += 1;
                }
                h.gap_from.get_or_insert_with(std::time::Instant::now);
                h.last_error = e.to_string().lines().next().unwrap_or_default().chars().take(140).collect();
                if h.trouble.is_none() {
                    let stamp = cfg.telegram.as_ref().map(|t| t.stamp()).unwrap_or_default();
                    h.trouble = Some((std::time::Instant::now(), stamp));
                }
            }
        }
        // A stream that drops within a minute counts as a failure too, so a
        // camera that keeps cutting out is also looked for elsewhere.
        failed = if connected && began.elapsed() >= Duration::from_secs(60) { 0 } else { failed + 1 };
        if scan && failed >= 3 && last_scan.map_or(true, |t| t.elapsed() >= Duration::from_secs(120)) {
            last_scan = Some(std::time::Instant::now());
            let old = camera_host();
            if let Ok(ip) = old.parse::<std::net::Ipv4Addr>() {
                let o = ip.octets();
                log(format!("camera not answering at {old}, looking for it on {}.{}.{}.0/24", o[0], o[1], o[2]));
                match find_camera(&cfg, Some(ip)).await {
                    Some(new) => {
                        log(format!("camera found at {new} (was {old}), recording from there"));
                        let _ = std::fs::write(&address_file, &new);
                        *CAMERA_HOST.lock().unwrap() = new;
                        CAMERA_MOVED.notify_one();
                        failed = 0;
                        continue;
                    }
                    None => log("camera not found at another address, still trying the known one"),
                }
            }
        }
        tokio::select! {
            _ = term.recv() => break,
            _ = int.recv() => break,
            _ = tokio::time::sleep(Duration::from_secs(wait)) => {}
        }
    }
    // Give the last segment a chance to be stored before the container is killed.
    log("stopping, flushing last segment");
    if let Some(listener) = &events {
        listener.unsubscribe(&http).await;
    }
    for _ in 0..80 {
        if queue.len() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    queue.spill_all();
}
