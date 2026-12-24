//! Person-detection alerts: listens to the camera's own ONVIF events and
//! sends a Telegram message, followed by the recorded clip(s).

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use bytes::Bytes;
use sha1::{Digest, Sha1};
use time::OffsetDateTime;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

use crate::{log, Res};

pub struct Telegram {
    pub token: String,
    pub chat: String,
}

impl Telegram {
    // Errors are stripped of their URL because it contains the bot token.
    pub async fn message(&self, http: &reqwest::Client, text: &str) -> Res<()> {
        http.post(format!("https://api.telegram.org/bot{}/sendMessage", self.token))
            .form(&[("chat_id", self.chat.as_str()), ("text", text)])
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| e.without_url())?;
        Ok(())
    }

    pub async fn photo(&self, http: &reqwest::Client, caption: &str, jpeg: Vec<u8>) -> Res<()> {
        let part = reqwest::multipart::Part::bytes(jpeg).file_name("snapshot.jpg").mime_str("image/jpeg")?;
        let form = reqwest::multipart::Form::new()
            .text("chat_id", self.chat.clone())
            .text("caption", caption.to_owned())
            .part("photo", part);
        http.post(format!("https://api.telegram.org/bot{}/sendPhoto", self.token))
            .multipart(form)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| e.without_url())?;
        Ok(())
    }

    pub async fn document(&self, http: &reqwest::Client, name: &str, data: &Bytes) -> Res<()> {
        let part = reqwest::multipart::Part::bytes(data.to_vec())
            .file_name(name.rsplit('/').next().unwrap_or(name).to_owned())
            .mime_str("video/x-matroska")?;
        let form = reqwest::multipart::Form::new()
            .text("chat_id", self.chat.clone())
            .text("caption", format!("Camera clip {}", name.rsplit('/').next().unwrap_or(name)))
            .part("document", part);
        http.post(format!("https://api.telegram.org/bot{}/sendDocument", self.token))
            .multipart(form)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| e.without_url())?;
        Ok(())
    }
}

/// Shared between the event listener and the recorder.
#[derive(Default)]
pub struct Detect {
    active: AtomicBool,      // a person is in view right now
    seen: AtomicBool,        // a person was in view during the current segment
    clips_left: AtomicUsize, // clips still allowed for the current alert
    snapshot: Mutex<Option<String>>, // caption of an alert waiting for its picture
}

impl Detect {
    /// Called by the recorder on each keyframe: is an alert waiting for a picture?
    pub fn take_snapshot(&self) -> Option<String> {
        self.snapshot.lock().unwrap().take()
    }

    /// Asks the recorder to send `caption` with a picture of the next keyframe.
    /// If no keyframe arrives in time (stream down), the caller's fallback sends text.
    pub fn request_snapshot(&self, caption: String) {
        *self.snapshot.lock().unwrap() = Some(caption);
    }

    /// Called by the recorder when a segment ends: should it be sent as a clip?
    pub fn take_clip(&self) -> bool {
        let seen = self.seen.swap(self.active.load(Ordering::SeqCst), Ordering::SeqCst);
        if !seen {
            return false;
        }
        #[allow(deprecated)] // fetch_update is still the name on older toolchains
        self.clips_left
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
            .is_ok()
    }
}

pub struct Listener {
    pub url: String,
    pub listen: String,   // address our notification endpoint binds to
    pub callback: String, // URL of that endpoint as the camera reaches it
    pub user: String,
    pub password: String,
    pub events: Vec<String>, // names of the boolean event items to alert on, e.g. IsPeople
    pub cooldown: Duration,
    pub clips: usize,
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

impl Listener {
    async fn soap(&self, http: &reqwest::Client, url: &str, to: bool, body: &str) -> Res<String> {
        let t = OffsetDateTime::now_utc();
        let created = format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.000Z",
            t.year(), t.month() as u8, t.day(), t.hour(), t.minute(), t.second()
        );
        let nonce = t.unix_timestamp_nanos().to_be_bytes();
        let mut h = Sha1::new();
        h.update(nonce);
        h.update(created.as_bytes());
        h.update(self.password.as_bytes());
        let b64 = base64::engine::general_purpose::STANDARD;
        let header_to = if to { format!("<wsa:To>{}</wsa:To>", escape(url)) } else { String::new() };
        let xml = format!(
            concat!(
                r#"<?xml version="1.0" encoding="UTF-8"?>"#,
                r#"<s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope" xmlns:wsa="http://www.w3.org/2005/08/addressing">"#,
                r#"<s:Header>{}<wsse:Security xmlns:wsse="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-secext-1.0.xsd" xmlns:wsu="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-wssecurity-utility-1.0.xsd">"#,
                r#"<wsse:UsernameToken><wsse:Username>{}</wsse:Username>"#,
                r#"<wsse:Password Type="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-username-token-profile-1.0#PasswordDigest">{}</wsse:Password>"#,
                r#"<wsse:Nonce EncodingType="http://docs.oasis-open.org/wss/2004/01/oasis-200401-wss-soap-message-security-1.0#Base64Binary">{}</wsse:Nonce>"#,
                r#"<wsu:Created>{}</wsu:Created></wsse:UsernameToken></wsse:Security></s:Header><s:Body>{}</s:Body></s:Envelope>"#
            ),
            header_to,
            escape(&self.user),
            b64.encode(h.finalize()),
            b64.encode(nonce),
            created,
            body
        );
        let text = http
            .post(url)
            .header("content-type", "application/soap+xml; charset=utf-8")
            .timeout(Duration::from_secs(45))
            .body(xml)
            .send()
            .await?
            .error_for_status()?
            .text()
            .await?;
        Ok(text)
    }

    /// Returns `(name, value)` for every watched `<SimpleItem Name=".." Value=".."/>`
    /// in the notification, in order. Attribute order varies between cameras.
    fn values<'a>(&'a self, xml: &str) -> Vec<(&'a str, bool)> {
        let mut out = Vec::new();
        for tag in xml.split('<').filter(|t| t.contains("SimpleItem")) {
            let tag = tag.split('>').next().unwrap_or(tag);
            let attr = |key: &str| {
                tag.split(&format!("{key}=\"")).nth(1).and_then(|v| v.split('"').next())
            };
            if let (Some(name), Some(value)) = (attr("Name"), attr("Value")) {
                if let Some(watched) = self.events.iter().find(|e| e.as_str() == name) {
                    out.push((watched.as_str(), value == "true" || value == "1"));
                }
            }
        }
        out
    }

    async fn subscribe(&self, http: &reqwest::Client) -> Res<String> {
        let body = format!(
            concat!(
                r#"<Subscribe xmlns="http://docs.oasis-open.org/wsn/b-2"><ConsumerReference>"#,
                r#"<wsa:Address>{}</wsa:Address></ConsumerReference>"#,
                r#"<InitialTerminationTime>PT600S</InitialTerminationTime></Subscribe>"#
            ),
            escape(&self.callback)
        );
        let r = self.soap(http, &self.url, false, &body).await?;
        r.split("Address>")
            .nth(1)
            .and_then(|s| s.split('<').next())
            .map(str::to_owned)
            .ok_or_else(|| "camera returned no event subscription address".into())
    }

    async fn on_event(
        &self,
        http: &reqwest::Client,
        telegram: &Arc<Telegram>,
        detect: &Arc<Detect>,
        last_alert: &mut Option<Instant>,
        active: &mut HashSet<String>,
        xml: &str,
    ) {
        // Log each kind of detection the camera sends the first time it is seen,
        // including ones we do not alert on, to show what is available.
        for part in xml.split("Name=\"Is").skip(1) {
            let name = format!("Is{}", part.split('"').next().unwrap_or(""));
            if !self.events.contains(&name) && active.insert(format!("seen:{name}")) {
                log(format!("camera also sends {name} events (not in NOTIFY_EVENTS)"));
            }
        }
        for (name, on) in self.values(xml) {
            let was = if on { !active.insert(name.to_owned()) } else { active.remove(name) };
            detect.active.store(active.iter().any(|n| !n.starts_with("seen:")), Ordering::SeqCst);
            if !on || was {
                continue;
            }
            detect.seen.store(true, Ordering::SeqCst);
            let what = match name {
                "IsPeople" => "Person detected",
                "IsLineCross" => "Line crossing detected",
                "IsIntrusion" => "Intrusion detected",
                "IsMotion" => "Motion detected",
                "IsTamper" => "Tampering detected",
                "IsTPSmartEvent" => "Smart event detected",
                other => other,
            };
            if last_alert.map_or(true, |t| t.elapsed() >= self.cooldown) {
                *last_alert = Some(Instant::now());
                detect.clips_left.store(self.clips, Ordering::SeqCst);
                log(format!("{what}, sending alert"));
                // The recorder attaches a picture from the next keyframe; if the
                // stream is down and none comes, send the alert as plain text.
                detect.request_snapshot(format!("{what} on the camera"));
                let (detect, telegram, http) = (detect.clone(), telegram.clone(), http.clone());
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    if let Some(caption) = detect.take_snapshot() {
                        if let Err(e) = telegram.message(&http, &caption).await {
                            log(format!("telegram alert failed: {e}"));
                        }
                    }
                });
            } else {
                log(format!("{what} (within cooldown, no alert)"));
            }
        }
    }

    /// The camera only delivers events by pushing them to us (it returns
    /// nothing when polled), so we listen on `listen` and ask the camera to
    /// POST notifications to `callback`.
    pub async fn run(self, http: reqwest::Client, telegram: Arc<Telegram>, detect: Arc<Detect>) {
        let listener = match TcpListener::bind(&self.listen).await {
            Ok(l) => l,
            Err(e) => {
                log(format!("person alerts off: cannot listen on {}: {e}", self.listen));
                return;
            }
        };
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        tokio::spawn(serve(listener, tx));
        log(format!("person alerts on, camera will push events to {}", self.callback));
        let mut last_alert = None;
        let mut active: HashSet<String> = HashSet::new();
        loop {
            let addr = match self.subscribe(&http).await {
                Ok(a) => a,
                Err(e) => {
                    active.retain(|n| n.starts_with("seen:"));
                    detect.active.store(false, Ordering::SeqCst);
                    log(format!("event subscription failed, retrying in 30 s: {e}"));
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    continue;
                }
            };
            // Subscriptions expire on the camera after 10 minutes; replace ours every 5.
            let until = tokio::time::Instant::now() + Duration::from_secs(300);
            while let Ok(Some(xml)) = tokio::time::timeout_at(until, rx.recv()).await {
                self.on_event(&http, &telegram, &detect, &mut last_alert, &mut active, &xml).await;
            }
            // The camera allows very few subscriptions, so always release the old one.
            let _ = self
                .soap(&http, &addr, true, r#"<Unsubscribe xmlns="http://docs.oasis-open.org/wsn/b-2"/>"#)
                .await;
        }
    }
}

/// Minimal HTTP endpoint for the camera's notifications: reads one POST,
/// answers 200 and hands the body to the listener.
async fn serve(listener: TcpListener, tx: mpsc::UnboundedSender<String>) {
    loop {
        let Ok((mut sock, _)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        };
        let tx = tx.clone();
        tokio::spawn(async move {
            let read = async {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = sock.read(&mut chunk).await.ok()?;
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&chunk[..n]);
                    if buf.len() > 256 * 1024 {
                        return None;
                    }
                    if let Some(h) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        let head = String::from_utf8_lossy(&buf[..h]).to_ascii_lowercase();
                        let len = head
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if buf.len() >= h + 4 + len {
                            break;
                        }
                    }
                }
                sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .await
                    .ok()?;
                Some(buf)
            };
            if let Ok(Some(buf)) = tokio::time::timeout(Duration::from_secs(10), read).await {
                let _ = tx.send(String::from_utf8_lossy(&buf).into_owned());
            }
        });
    }
}

/// Builds an Annex B H.264 stream (SPS, PPS, then the frame) from the
/// `avcC` configuration record and a length-prefixed keyframe.
pub fn annexb(avcc: &[u8], frame: &[u8]) -> Option<Vec<u8>> {
    const START: [u8; 4] = [0, 0, 0, 1];
    let mut out = Vec::with_capacity(frame.len() + 128);
    let mut at = 5;
    for round in 0..2 {
        let mask = if round == 0 { 0x1f } else { 0xff };
        let count = *avcc.get(at)? & mask;
        at += 1;
        for _ in 0..count {
            let len = u16::from_be_bytes([*avcc.get(at)?, *avcc.get(at + 1)?]) as usize;
            out.extend_from_slice(&START);
            out.extend_from_slice(avcc.get(at + 2..at + 2 + len)?);
            at += 2 + len;
        }
    }
    let mut rest = frame;
    while rest.len() >= 4 {
        let len = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
        out.extend_from_slice(&START);
        out.extend_from_slice(rest.get(4..4 + len)?);
        rest = &rest[4 + len..];
    }
    Some(out)
}

fn jpeg(h264: &[u8]) -> Res<Vec<u8>> {
    use openh264::formats::YUVSource;
    let mut decoder = openh264::decoder::Decoder::new()?;
    let mut picture = None;
    for nal in openh264::nal_units(h264) {
        if let Some(yuv) = decoder.decode(nal)? {
            let (w, h) = yuv.dimensions();
            let mut rgb = vec![0u8; w * h * 3];
            yuv.write_rgb8(&mut rgb);
            picture = Some((w, h, rgb));
        }
    }
    if picture.is_none() {
        if let Some(yuv) = decoder.flush_remaining()?.into_iter().last() {
            let (w, h) = yuv.dimensions();
            let mut rgb = vec![0u8; w * h * 3];
            yuv.write_rgb8(&mut rgb);
            picture = Some((w, h, rgb));
        }
    }
    let (w, h, rgb) = picture.ok_or("decoder produced no picture")?;
    let mut out = Vec::new();
    jpeg_encoder::Encoder::new(&mut out, 80).encode(&rgb, w as u16, h as u16, jpeg_encoder::ColorType::Rgb)?;
    Ok(out)
}

/// Sends an alert with a picture decoded from `h264` (one keyframe); falls
/// back to a text-only alert if the frame cannot be decoded.
pub async fn send_snapshot(telegram: Arc<Telegram>, http: reqwest::Client, caption: String, h264: Option<Vec<u8>>) {
    let sent = match h264.as_deref().map(jpeg) {
        Some(Ok(picture)) => telegram.photo(&http, &caption, picture).await,
        Some(Err(e)) => {
            log(format!("snapshot failed, sending text only: {e}"));
            telegram.message(&http, &caption).await
        }
        None => telegram.message(&http, &caption).await,
    };
    match sent {
        Ok(()) => log("alert sent"),
        Err(e) => log(format!("telegram alert failed: {e}")),
    }
}
