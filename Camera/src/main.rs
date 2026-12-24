//! Records an IP camera's RTSP stream (video + audio, no transcoding) into
//! fixed-length Matroska segments held in RAM, then stores each finished
//! segment either in a local folder or in an S3-compatible bucket.

mod detect;
mod mkv;
mod person;

use std::collections::VecDeque;
use std::env;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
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

fn log(msg: impl AsRef<str>) {
    let t = OffsetDateTime::now_utc();
    println!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}Z {}",
        t.year(),
        t.month() as u8,
        t.day(),
        t.hour(),
        t.minute(),
        t.second(),
        msg.as_ref()
    );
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
                let path = dir.join(key);
                if let Some(parent) = path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                // Write under a temporary name so a half-written file is never seen as a segment.
                let tmp = path.with_extension("part");
                std::fs::write(&tmp, data)?;
                std::fs::rename(&tmp, &path)?;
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
                (Some(token), Some(chat)) => Some(Arc::new(detect::Telegram { token, chat })),
                _ => None,
            },
        })
    }
}

/// Finished segments waiting to be stored. Bounded: when the total exceeds
/// `cap` bytes (storage unreachable), the oldest segments are dropped.
struct Queue {
    items: Mutex<VecDeque<(String, Bytes)>>,
    notify: Notify,
    cap: usize,
    pending: AtomicUsize, // queued + in flight
}

impl Queue {
    fn put(&self, key: String, data: Bytes, front: bool) {
        let mut q = self.items.lock().unwrap();
        if front {
            q.push_front((key, data));
        } else {
            q.push_back((key, data));
            self.pending.fetch_add(1, Ordering::SeqCst);
        }
        while q.len() > 1 && q.iter().map(|(_, d)| d.len()).sum::<usize>() > self.cap {
            if let Some((k, d)) = q.pop_front() {
                self.pending.fetch_sub(1, Ordering::SeqCst);
                log(format!("backlog full, dropped {k} ({} KB)", d.len() / 1024));
            }
        }
        drop(q);
        self.notify.notify_one();
    }

    fn take(&self) -> Option<(String, Bytes)> {
        self.items.lock().unwrap().pop_front()
    }
}

async fn uploader(cfg: Arc<Cfg>, queue: Arc<Queue>, http: reqwest::Client) {
    loop {
        let Some((key, data)) = queue.take() else {
            queue.notify.notified().await;
            continue;
        };
        match cfg.store.save(&http, &key, &data).await {
            Ok(()) => {
                queue.pending.fetch_sub(1, Ordering::SeqCst);
                log(format!("saved {key} ({} KB)", data.len() / 1024));
            }
            Err(e) => {
                log(format!("saving {key} failed, will retry: {e}"));
                queue.put(key, data, true);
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
) -> Res<()> {
    let options = SessionOptions::default()
        .creds(cfg.creds.clone())
        .user_agent("camera-recorder".to_owned());
    let mut session = Session::describe(cfg.rtsp_url.clone(), options).await?;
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
    log(format!(
        "recording {} ({}{})",
        cfg.rtsp_url.host_str().unwrap_or("camera"),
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
                        queue.put(s.key, Bytes::from(s.mkv.finish()), false);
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
        queue.put(s.key, Bytes::from(s.mkv.finish()), false);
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
            let score = detector.person_score(&rgb, w, h).expect("detect");
            println!("{file} person={score:.2} in {:.2} s", t.elapsed().as_secs_f32());
        }
        return;
    }
    let cfg = match Cfg::from_env() {
        Ok(c) => Arc::new(c),
        Err(e) => {
            eprintln!("configuration error: {e}");
            std::process::exit(2);
        }
    };
    let cap_mb = number("MAX_BUFFER_MB", 100.0).unwrap_or(100.0);
    let queue = Arc::new(Queue {
        items: Mutex::new(VecDeque::new()),
        notify: Notify::new(),
        cap: (cap_mb * 1048576.0) as usize,
        pending: AtomicUsize::new(0),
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
                        threshold: number("PERSON_THRESHOLD", 0.35).unwrap_or(0.35) as f32,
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
            url: var("ONVIF_URL").unwrap_or_else(|| {
                format!("http://{}:2020/onvif/service", cfg.rtsp_url.host_str().unwrap_or_default())
            }),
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
            debug: var("NOTIFY_DEBUG").is_some(),
            current: Mutex::new(None),
        });
        if var("NOTIFY_TEST").is_some() {
            detect.request(detect::Request {
                caption: "Camera recorder started (test alert)".into(),
                person_caption: "Camera recorder started (test alert), person in view".into(),
                recheck: false,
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
    loop {
        match record(&cfg, &queue, alerter.as_ref(), &mut term, &mut int).await {
            Ok(()) => break,
            Err(e) => log(format!("stream error, reconnecting in 5 s: {e}")),
        }
        tokio::select! {
            _ = term.recv() => break,
            _ = int.recv() => break,
            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
        }
    }
    // Give the last segment a chance to be stored before the container is killed.
    log("stopping, flushing last segment");
    if let Some(listener) = &events {
        listener.unsubscribe(&http).await;
    }
    for _ in 0..80 {
        if queue.pending.load(Ordering::SeqCst) == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}
