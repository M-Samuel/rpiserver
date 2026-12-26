//! Person-detection alerts: listens to the camera's own ONVIF events and
//! sends a Telegram alert with a picture taken from the stream.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use sha1::{Digest, Sha1};
use time::OffsetDateTime;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

use crate::{log, Res};

pub struct Telegram {
    pub token: String,
    pub chat: String,
    pub utc_offset_hours: f64, // local time zone, for the date in messages
}

impl Telegram {
    /// Local date and time, as shown in alert messages.
    pub fn stamp(&self) -> String {
        let t = OffsetDateTime::now_utc() + time::Duration::seconds_f64(self.utc_offset_hours * 3600.0);
        format!(
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
            t.year(),
            t.month() as u8,
            t.day(),
            t.hour(),
            t.minute(),
            t.second()
        )
    }

    // Text and captions are Telegram HTML. Errors are stripped of their URL
    // because it contains the bot token.
    pub async fn message(&self, http: &reqwest::Client, text: &str) -> Res<()> {
        http.post(format!("https://api.telegram.org/bot{}/sendMessage", self.token))
            .form(&[("chat_id", self.chat.as_str()), ("text", text), ("parse_mode", "HTML")])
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
            .text("parse_mode", "HTML")
            .part("photo", part);
        http.post(format!("https://api.telegram.org/bot{}/sendPhoto", self.token))
            .multipart(form)
            .send()
            .await
            .and_then(|r| r.error_for_status())
            .map_err(|e| e.without_url())?;
        Ok(())
    }
}

/// An alert waiting for the recorder to attach a picture.
pub struct Request {
    pub caption: String,
    /// Caption to use instead when the picture shows a person.
    pub person_caption: String,
    /// A follow-up look while an event is still active: only worth an alert
    /// if a person has appeared since the last picture.
    pub recheck: bool,
    /// Tells requests apart, so that an alert's fallback timer only ever
    /// takes its own request.
    pub id: u64,
}

fn next_id() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// Shared between the event listener and the recorder.
#[derive(Default)]
pub struct Detect {
    request: Mutex<Option<Request>>,
    person_in_view: AtomicBool, // result of the last person check
}

impl Detect {
    /// Called by the recorder on each keyframe: is an alert waiting for a picture?
    pub fn take_request(&self) -> Option<Request> {
        self.request.lock().unwrap().take()
    }

    /// Takes the pending request only if it is still the one numbered `id`.
    pub fn take_own(&self, id: u64) -> Option<Request> {
        let mut slot = self.request.lock().unwrap();
        if slot.as_ref().is_some_and(|pending| pending.id == id) {
            slot.take()
        } else {
            None
        }
    }

    /// Asks the recorder to handle this request with a picture of the next
    /// keyframe. A silent follow-up look never displaces a pending alert.
    pub fn request(&self, req: Request) {
        let mut slot = self.request.lock().unwrap();
        if req.recheck && slot.as_ref().is_some_and(|pending| !pending.recheck) {
            return;
        }
        *slot = Some(req);
    }
}

pub struct Listener {
    pub url: Option<String>, // ONVIF_URL when set; otherwise built from the camera's current address
    pub listen: String,   // address our notification endpoint binds to
    pub callback: String, // URL of that endpoint as the camera reaches it
    pub user: String,
    pub password: String,
    pub events: Vec<String>, // names of the boolean event items to alert on, e.g. IsLineCross
    /// Events that never alert by themselves but trigger a person check of
    /// the picture (e.g. IsMotion): the alert goes out only if a person is seen.
    pub triggers: Vec<String>,
    pub cooldown: Duration,
    pub recheck: bool, // person detection is on: keep looking while an event stays active
    pub recheck_every: Duration, // time between those looks
    pub debug: bool, // log the raw content of every event
    pub current: Mutex<Option<String>>, // address of our live subscription on the camera
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

impl Listener {
    /// The camera's ONVIF address; follows the camera when its address changes.
    fn onvif(&self) -> String {
        self.url.clone().unwrap_or_else(|| format!("http://{}:2020/onvif/service", crate::camera_host()))
    }

    /// The only address allowed to post events, when it is a plain IP.
    fn camera_ip(&self) -> Option<std::net::IpAddr> {
        url::Url::parse(&self.onvif()).ok().and_then(|u| u.host_str().and_then(|h| h.parse().ok()))
    }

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
                if let Some(watched) =
                    self.events.iter().chain(&self.triggers).find(|e| e.as_str() == name)
                {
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
                r#"<InitialTerminationTime>PT300S</InitialTerminationTime></Subscribe>"#
            ),
            escape(&self.callback)
        );
        let r = self.soap(http, &self.onvif(), false, &body).await?;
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
        last_check: &mut Option<Instant>,
        active: &mut HashSet<String>,
        xml: &str,
    ) {
        if self.debug {
            let body = xml.split("Body>").nth(1).unwrap_or(xml);
            log(format!("event raw: {}", body.chars().take(1600).collect::<String>()));
        }
        // Log each kind of detection the camera sends the first time it is seen,
        // including ones we do not alert on, to show what is available.
        for part in xml.split("Name=\"Is").skip(1) {
            let name = format!("Is{}", part.split('"').next().unwrap_or(""));
            if !self.events.contains(&name)
                && !self.triggers.contains(&name)
                && active.insert(format!("seen:{name}"))
            {
                log(format!("camera also sends {name} events (not in NOTIFY_EVENTS)"));
            }
        }
        for (name, on) in self.values(xml) {
            let was = if on { !active.insert(name.to_owned()) } else { active.remove(name) };
            if !active.iter().any(|n| !n.starts_with("seen:")) {
                detect.person_in_view.store(false, Ordering::SeqCst);
            }
            if !on {
                continue;
            }
            let what = match name {
                "IsPeople" => "Person detected",
                "IsLineCross" => "Line crossing detected",
                "IsIntrusion" => "Intrusion detected",
                "IsMotion" => "Motion detected",
                "IsTamper" => "Tampering detected",
                "IsTPSmartEvent" => "Smart event detected",
                other => other,
            };
            let caption = format!("{what} on the camera");
            let person = "Person detected on the camera".to_owned();
            let alerting = self.events.iter().any(|e| e == name);
            if was || !alerting {
                // Silent look: for trigger-only events, and while any event
                // lasts (the camera repeats "true"), so that a person arriving
                // is noticed. Sends an alert only if a person has appeared.
                if self.recheck && !last_check.is_some_and(|t| t.elapsed() < self.recheck_every) {
                    *last_check = Some(Instant::now());
                    detect.request(Request { caption, person_caption: person, recheck: true, id: next_id() });
                }
                continue;
            }
            if last_alert.is_some_and(|t| t.elapsed() < self.cooldown) {
                continue;
            }
            *last_alert = Some(Instant::now());
            log(format!("{what}, preparing alert"));
            // Motion with a person in view is simply a person alert; other
            // events keep their name and note the person.
            let person_caption =
                if name == "IsMotion" { person } else { format!("{caption}, person in view") };
            // The recorder attaches a picture from the next keyframe; if the
            // stream is down and none comes, send the alert as plain text.
            let id = next_id();
            detect.request(Request { caption, person_caption, recheck: false, id });
            let (detect, telegram, http) = (detect.clone(), telegram.clone(), http.clone());
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(10)).await;
                // Only this alert's own request: a newer alert may be waiting
                // for its picture by now and must keep it.
                if let Some(req) = detect.take_own(id) {
                    let text = format!("{}\n{}", escape(&req.caption), telegram.stamp());
                    match telegram.message(&http, &text).await {
                        Ok(()) => {
                            crate::count_alert();
                            log(format!("alert sent without a picture (no video for 10 s): {}", req.caption))
                        }
                        Err(e) => log(format!("telegram alert failed: {e}")),
                    }
                }
            });
        }
    }

    /// The camera only delivers events by pushing them to us (it returns
    /// nothing when polled), so we listen on `listen` and ask the camera to
    /// POST notifications to `callback`.
    /// Releases our subscription on the camera. The camera allows only three,
    /// and each lives for minutes, so this must also run on shutdown.
    pub async fn unsubscribe(&self, http: &reqwest::Client) {
        let addr = self.current.lock().unwrap().take();
        if let Some(addr) = addr {
            let body = r#"<Unsubscribe xmlns="http://docs.oasis-open.org/wsn/b-2"/>"#;
            let _ = tokio::time::timeout(Duration::from_secs(4), self.soap(http, &addr, true, body)).await;
        }
    }

    pub async fn run(self: Arc<Self>, http: reqwest::Client, telegram: Arc<Telegram>, detect: Arc<Detect>) {
        let listener = match TcpListener::bind(&self.listen).await {
            Ok(l) => l,
            Err(e) => {
                log(format!("alerts off: cannot listen on {}: {e}", self.listen));
                return;
            }
        };
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        // Only the camera may post events: anything else on the LAN is refused.
        if self.camera_ip().is_none() {
            log("camera address is not an IP: the event endpoint accepts any sender");
        }
        tokio::spawn(serve(listener, tx, self.clone()));
        log(format!("alerts on, camera will push events to {}", self.callback));
        let mut last_alert = None;
        let mut last_check = None;
        let mut active: HashSet<String> = HashSet::new();
        loop {
            let addr = match self.subscribe(&http).await {
                Ok(a) => a,
                Err(e) => {
                    active.retain(|n| n.starts_with("seen:"));
                    log(format!("event subscription failed, retrying in 30 s: {e}"));
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(30)) => {}
                        _ = crate::CAMERA_MOVED.notified() => {}
                    }
                    continue;
                }
            };
            *self.current.lock().unwrap() = Some(addr);
            // Subscriptions expire on the camera after 5 minutes; replace ours every 2.
            let until = tokio::time::Instant::now() + Duration::from_secs(120);
            loop {
                let xml = tokio::select! {
                    r = tokio::time::timeout_at(until, rx.recv()) => match r {
                        Ok(Some(xml)) => xml,
                        _ => break,
                    },
                    // The camera has a new address: subscribe again there now.
                    _ = crate::CAMERA_MOVED.notified() => break,
                };
                self.on_event(&http, &telegram, &detect, &mut last_alert, &mut last_check, &mut active, &xml)
                    .await;
            }
            self.unsubscribe(&http).await;
        }
    }
}

/// Minimal HTTP endpoint for the camera's notifications: reads one POST,
/// answers 200 and hands the body to the listener.
async fn serve(
    listener: TcpListener,
    tx: mpsc::UnboundedSender<String>,
    owner: Arc<Listener>,
) {
    // A few connections at a time is plenty for one camera.
    let slots = Arc::new(tokio::sync::Semaphore::new(8));
    let mut refused = HashSet::new();
    loop {
        let Ok((mut sock, peer)) = listener.accept().await else {
            tokio::time::sleep(Duration::from_secs(1)).await;
            continue;
        };
        let from = peer.ip().to_canonical();
        if owner.camera_ip().is_some_and(|c| c != from) {
            if refused.len() < 32 && refused.insert(from) {
                log(format!("refused a connection to the event endpoint from {from}"));
            }
            continue;
        }
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            continue;
        };
        let tx = tx.clone();
        tokio::spawn(async move {
            let _slot = slot;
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

/// Decodes one H.264 keyframe to an RGB picture.
fn decode(h264: &[u8]) -> Res<(usize, usize, Vec<u8>)> {
    use openh264::formats::YUVSource;
    let mut decoder = openh264::decoder::Decoder::new()?;
    let mut picture = None;
    let to_rgb = |yuv: &openh264::decoder::DecodedYUV| {
        let (w, h) = yuv.dimensions();
        let mut rgb = vec![0u8; w * h * 3];
        yuv.write_rgb8(&mut rgb);
        (w, h, rgb)
    };
    for nal in openh264::nal_units(h264) {
        if let Some(yuv) = decoder.decode(nal)? {
            picture = Some(to_rgb(&yuv));
        }
    }
    if picture.is_none() {
        if let Some(yuv) = decoder.flush_remaining()?.into_iter().last() {
            picture = Some(to_rgb(&yuv));
        }
    }
    picture.ok_or_else(|| "decoder produced no picture".into())
}

/// Person detection settings.
pub struct Person {
    pub detector: crate::person::Detector,
    pub threshold: f32,
    /// Send alerts only when a person is in the picture.
    pub only: bool,
}

/// Everything `send_alert` needs besides the request itself.
pub struct Alerter {
    pub telegram: Arc<Telegram>,
    pub http: reqwest::Client,
    pub detect: Arc<Detect>,
    pub person: Option<Arc<Person>>,
}

/// Handles one alert request: decodes the keyframe, checks it for a person
/// when detection is on, and sends a single Telegram message. A person in the
/// picture replaces the camera's own event name in the message.
/// `footage` is a download link for the recording that contains the event.
pub async fn send_alert(a: Arc<Alerter>, req: Request, h264: Option<Vec<u8>>, footage: Option<String>) {
    let when = a.telegram.stamp(); // the moment of the picture
    // One picture is decoded and checked at a time: each check takes tens of
    // megabytes and most of a CPU core, so overlapping checks slow each other
    // down and pile up until the memory limit. A silent follow-up look is
    // dropped while a check is running; a real alert waits its turn.
    static CHECK: tokio::sync::Semaphore = tokio::sync::Semaphore::const_new(1);
    let turn = if req.recheck {
        match CHECK.try_acquire() {
            Ok(turn) => turn,
            Err(_) => return,
        }
    } else {
        match CHECK.acquire().await {
            Ok(turn) => turn,
            Err(_) => return,
        }
    };
    let person = a.person.clone();
    let work = tokio::task::spawn_blocking(move || -> Res<(Vec<u8>, Option<f32>)> {
        let (w, h, mut rgb) = decode(&h264.ok_or("no H.264 keyframe")?)?;
        let score = match &person {
            Some(p) => {
                let (score, people) = p.detector.people(&rgb, w, h, p.threshold)?;
                for found in &people {
                    found.draw(&mut rgb, w, h);
                }
                Some(score)
            }
            None => None,
        };
        let mut jpeg = Vec::new();
        jpeg_encoder::Encoder::new(&mut jpeg, 80).encode(&rgb, w as u16, h as u16, jpeg_encoder::ColorType::Rgb)?;
        Ok((jpeg, score))
    })
    .await;
    drop(turn);
    let (picture, score) = match work {
        Ok(Ok((jpeg, score))) => (Some(jpeg), score),
        Ok(Err(e)) => {
            log(format!("snapshot failed: {e}"));
            (None, None)
        }
        Err(e) => {
            log(format!("snapshot task failed: {e}"));
            (None, None)
        }
    };
    let found = match (&a.person, score) {
        (Some(p), Some(s)) => Some(s >= p.threshold),
        _ => None,
    };
    let was_in_view = a.detect.person_in_view.swap(found == Some(true), Ordering::SeqCst);
    let note = score.map(|s| format!(" (person score {s:.2})")).unwrap_or_default();
    let mut caption = req.caption.clone();
    if req.recheck {
        // Follow-up look during an ongoing event: only a newly arrived person matters.
        if found != Some(true) || was_in_view {
            return;
        }
        caption = req.person_caption.clone();
    } else if found == Some(true) {
        caption = req.person_caption.clone();
    } else if found == Some(false) && a.person.as_ref().is_some_and(|p| p.only) {
        log(format!("{}: no person in the picture, not sent{note}", req.caption));
        return;
    }
    let mut text = format!("{}\n{when}", escape(&caption));
    if let Some(url) = footage {
        text.push_str(&format!(
            "\n<a href=\"{}\">Download footage</a> (ready about a minute after the alert)",
            escape(&url)
        ));
    }
    let sent = match picture {
        Some(jpeg) => a.telegram.photo(&a.http, &text, jpeg).await,
        None => a.telegram.message(&a.http, &text).await,
    };
    match sent {
        Ok(()) => {
            crate::count_alert();
            log(format!("alert sent: {caption}{note}"))
        }
        Err(e) => log(format!("telegram alert failed: {e}")),
    }
}
