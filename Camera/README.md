# camera-recorder

Records a Tapo C310 IP camera 24/7 and sends Telegram alerts when the camera
detects something, with a picture, a person check and a footage link. One Rust
program in a Docker container (about 20 MB image). On a Raspberry Pi 4 it uses
9–17 MB of RAM and about 1% of one core while only recording; a person check
is a 2-second burst of one core and peaks around 60 MB.

- **Recording:** pulls the camera's RTSP stream (H.264 video + G.711 audio) and
  stores it without transcoding. Each segment is built in RAM, then saved as a
  Matroska (`.mkv`) file to a local folder or an S3-compatible bucket.
- **Retention:** segments older than `RETENTION_DAYS` are deleted.
- **Outages:** if S3 is unreachable, segments wait in memory, then on the SSD,
  and are uploaded when it is back.
- **Alerts:** triggered by the camera's own detection, pushed over ONVIF. Each
  alert is one Telegram message with a picture taken from the stream and, with
  S3 storage, a download link for the footage.
- **Person check:** the camera only reports motion locally, so the alert
  picture is checked for a person on this machine. A person in view turns the
  alert into "Person detected".

## Files produced

```
<CAMERA_S3_PREFIX>/<yyyy-mm-dd>/<yyyy-mm-dd-HH-mm-ss>.mkv
```

in the bucket with S3 storage, or under `CAMERA_DIR` with local storage.
This installation uses the bucket `sm44-security-camera` and the folder
`frontdoor`.

Names use local time (UTC shifted by `UTC_OFFSET_HOURS`). A segment ends on the
first keyframe after `SEGMENT_MINUTES`, so it can run a second or two over. At
the camera's default quality (1080p, about 1 Mbps) a 1-minute segment is about
7 MB, which is roughly 11 GB a day or 76 GB for 7 days. The files play in VLC
and ffmpeg; browsers do not play them because of the G.711 audio.

## Setup

1. In the Tapo app, open the camera's **Advanced Settings → Camera Account**
   and create a username and password. This enables RTSP and ONVIF.
2. Enable the detections you want in the Tapo app (motion, person, line
   crossing, ...). The recorder only relays what the camera detects.
3. Create the data folder, owned by user 1000. It holds the log and the
   outage backlog, and the recordings themselves with local storage:

   ```bash
   mkdir -p /mnt/ssd/camera
   ```

4. Nothing to do for the camera's address: if the router moves the camera,
   the recorder finds it again (see "Camera address" below).
5. For alerts, create a Telegram bot with `@BotFather` (`/newbot`), send your
   new bot any message, and get your chat ID (for example from `@userinfobot`).
6. For S3 storage, create a bucket and an access key with the policy listed
   under "Storage".
7. Add the settings to the stack's `.env` (see `.env.example` at the repo root):

   ```
   CAMERA_RTSP_URL=rtsp://192.168.100.217:554/stream1
   CAMERA_USER=...
   CAMERA_PASSWORD=...
   TELEGRAM_BOT_TOKEN=...
   TELEGRAM_CHAT_ID=...
   CAMERA_STORAGE=s3
   CAMERA_S3_BUCKET=...
   CAMERA_S3_PREFIX=frontdoor
   CAMERA_S3_ACCESS_KEY=...
   CAMERA_S3_SECRET_KEY=...
   ```

8. Build and start it from the repository root:

   ```bash
   docker compose up -d --build camera-recorder
   ```

Check it by reading the log (`docker logs` shows nothing, see "Log"):

```bash
tail -f /mnt/ssd/camera/.logs/camera-recorder.log
```

Set `CAMERA_NOTIFY_TEST=1` for one start to receive a test alert with a
picture.

### Camera address

`CAMERA_RTSP_URL` holds the address the camera had at setup. After three
failures in a row (a refused connection, or a stream that drops within a
minute) the recorder looks for the camera on the same
/24 network: every device with the RTSP port open is asked for the stream
with the camera's user name and password, and the one that accepts them is
the camera. Recording and the event subscription move to that address, and
it is kept in `<CAMERA_DIR>/.camera-address` for the next start. The log
says `camera found at <new> (was <old>)`. A scan runs at most every two
minutes; `CAMERA_FIND=0` turns it off.

Do not reserve an address on the router for a camera behind a Wi-Fi
repeater. The router sees the repeater's made-up hardware address
(`a6:a9:30:0c:8f:96` here) instead of the camera's (`54:af:97:1f:4d:8e`),
and the repeater uses the same one for itself: a reservation gave both the
same IP, and the repeater then answered in the camera's place every few
seconds (clips of random length, `Connection reset by peer` in the log).
A reservation is safe only when the camera connects straight to the router.

## Settings

`.env` variables read by `compose.yaml`. Only the first three are required;
alerts also need the two Telegram values.

| `.env` variable | Default | Meaning |
|---|---|---|
| `CAMERA_RTSP_URL` | required | `rtsp://<camera>:554/stream1` (`stream2` is the 640×360 stream) |
| `CAMERA_FIND` | `1` | Look for the camera on the network when it stops answering at its address |
| `CAMERA_DOWN_ALERT_SECONDS` | `120` | Telegram message after this long without steady video, and one when it is back. `0` = off |
| `CAMERA_REPORT_HOURS` | `0,6,12,18` | Local hours of the health report. Empty = none |
| `CAMERA_USER`, `CAMERA_PASSWORD` | required | Camera account from the Tapo app |
| `CAMERA_SEGMENT_MINUTES` | `1` | Segment length |
| `CAMERA_RETENTION_DAYS` | `7` | Delete segments older than this; `0` keeps everything |
| `CAMERA_UTC_OFFSET_HOURS` | `4` | Local time zone offset used in file names |
| `CAMERA_STORAGE` | `local` | `local` or `s3` |
| `CAMERA_DIR` | `/mnt/ssd/camera` | Host folder for the log (`.logs`), the outage backlog (`.pending`) and, with `local` storage, the recordings |
| `CAMERA_S3_BUCKET`, `CAMERA_S3_ACCESS_KEY`, `CAMERA_S3_SECRET_KEY` | none | Required for `s3` storage |
| `CAMERA_S3_PREFIX` | `camera` | Top folder for the footage, in the bucket or under `CAMERA_DIR`. The S3 policy must cover this folder |
| `CAMERA_S3_REGION` | `us-east-1` | |
| `CAMERA_MAX_BUFFER_MB` | `100` | Clips held in memory while S3 is unreachable; beyond this they go to the SSD |
| `CAMERA_MAX_SPOOL_GB` | `50` | Clips held on the SSD (`CAMERA_DIR/.pending`) until S3 is back; oldest dropped beyond this |
| `CAMERA_LOG_MAX_MB` | `50` | Size limit of the log kept on the SSD |
| `CAMERA_S3_ENDPOINT` | Amazon S3 | Set for other providers (e.g. Backblaze B2) |
| `TELEGRAM_BOT_TOKEN`, `TELEGRAM_CHAT_ID` | none | Alerts are on only when both are set |
| `CAMERA_NOTIFY_EVENTS` | `IsPeople,IsLineCross,IsTamper` | Comma-separated detections that send an alert (see below) |
| `CAMERA_PERSON_TRIGGER_EVENTS` | `IsMotion` | Detections that send nothing themselves but have the picture checked for a person |
| `CAMERA_NOTIFY_COOLDOWN_SECONDS` | `5` | Minimum time between alerts; the first is always immediate |
| `CAMERA_PERSON_DETECTION` | `1` | Check alert pictures for a person; `0` turns it off |
| `CAMERA_PERSON_THRESHOLD` | `0.25` | Minimum score (0–1) to call it a person; lower misses fewer people and raises more false alerts |
| `CAMERA_PERSON_RECHECK_SECONDS` | `2` | While an event lasts, how often the picture is checked again for a person |
| `CAMERA_PERSON_ONLY` | `0` | `1` sends alerts only when a person is in the picture |
| `CAMERA_NOTIFY_DEBUG` | none | `1` logs the raw content of every camera event |
| `CAMERA_NOTIFY_CALLBACK_URL` | `http://192.168.100.59:18999/hook` | Where the camera sends its events: this host's LAN address |
| `CAMERA_NOTIFY_TEST` | none | `1` sends a test alert with a picture at start |

The program itself reads the same settings without the `CAMERA_` prefix
(`RTSP_URL`, `SEGMENT_MINUTES`, `NOTIFY_EVENTS`, ...), plus a few that
`compose.yaml` leaves at their defaults:

| Variable | Default | Meaning |
|---|---|---|
| `LOCAL_DIR` | `/recordings` | Folder inside the container for `local` storage |
| `S3_PATH_STYLE` | `false` | `true` for MinIO-style endpoints |
| `ONVIF_URL` | `http://<camera>:2020/onvif/service` | Camera's ONVIF event service |
| `NOTIFY_LISTEN` | `0.0.0.0:18999` | Address the event endpoint binds to |
| `PERSON_MODEL` | `/yolox_nano.onnx` | Detection model inside the image |
| `PERSON_MODEL_SIZE` | `416` | The model's input size |

## Alerts

Event types the C310 advertises, and the name to use in `CAMERA_NOTIFY_EVENTS`:

| Name | Detection | Seen from this camera |
|---|---|---|
| `IsMotion` | Motion | yes |
| `IsLineCross` | Line crossing | yes |
| `IsPeople` | Person | not yet |
| `IsIntrusion` | Intrusion (area) | not yet |
| `IsTamper` | Camera tampering | not yet |
| `IsTPSmartEvent` | TP-Link smart event | not yet |

On a detection the recorder sends one Telegram photo with a caption such as
"Line crossing detected on the camera", followed by the local date and time
of the picture (`CAMERA_UTC_OFFSET_HOURS`). The picture is the next keyframe of
the stream (keyframes come every 2 seconds); the alert arrives 4–5 seconds
after the event. If the stream is down, the alert is sent as text after 10
seconds. The first time the camera sends an event type that is not in
`CAMERA_NOTIFY_EVENTS`, the log says so.

### Person check

This camera (hardware 1.0, firmware 1.3.16) keeps person detection inside the
Tapo app: locally it only publishes motion and line crossing, even with a
person in view. So the recorder checks the alert picture itself with a small
object-detection model (YOLOX-nano, run with `tract`):

- Motion (`CAMERA_PERSON_TRIGGER_EVENTS`) sends nothing by itself. It makes the
  recorder check the picture, and only a person in it produces an alert:
  "Person detected on the camera".
- An alerting event keeps its name; with a person in the picture it says so,
  e.g. "Line crossing detected on the camera, person in view". There is never
  a second message for the same picture.
- While any event stays active, the recorder looks again every
  `CAMERA_PERSON_RECHECK_SECONDS` and alerts if a person has arrived since.
  At 2 seconds that is every keyframe, which keeps one core busy while
  motion lasts.
- With `IsMotion` in `CAMERA_NOTIFY_EVENTS` instead, every motion alerts, and
  the caption becomes "Person detected" when a person is in the picture.
- Each person found is marked in the alert picture with a half-transparent
  yellow outline.
- `CAMERA_PERSON_ONLY=1` drops alerts whose picture has no person.
- The score is logged with every alert, to help tune `CAMERA_PERSON_THRESHOLD`.

Each check takes about 2 seconds of one core on a Pi 4 (the picture is checked
whole and as two halves, so that distant people are large enough) and about
30 MB of RAM. It runs only while the camera reports an event. The container
is limited to one core: with half a core, alerts took about 11 seconds
instead of 4–5. On test frames
from this camera, people scored 0.54–0.85 and empty scenes 0.12 or less.

With the defaults you get three kinds of alert: line crossing, tampering and
person. Plain motion (laundry, trees) is checked and dropped silently; the log
still shows the score of every alert sent.

### Footage link

With `CAMERA_STORAGE=s3`, each alert ends with a "Download footage" link to the
recording that contains the event. It is a pre-signed URL: it works for anyone
who has the link, without an AWS login, while the bucket stays private. The
link is in the alert straight away but the file only exists once that segment
is finished and uploaded, up to a minute later. Links expire with the
retention period, at most 7 days (an AWS limit).

### Recording stopped / back

Short drops heal by themselves and stay silent. One message, "Recording
stopped", goes out when there has been no steady video for
`CAMERA_DOWN_ALERT_SECONDS` (a camera that reconnects but drops again within
a minute counts as not steady). One message, "Recording is back", follows
once the stream has run for 5 minutes without a break, with how long the
trouble lasted. A camera that keeps cutting out for hours therefore gives two
messages in all. If Telegram cannot be reached the message is retried until
it goes through.

### Health report

At each hour in `CAMERA_REPORT_HOURS` a report covers the time since the
previous one: recording state, clips saved and their size, stream drops and
how long video was missing, alerts sent, clips waiting to be uploaded, and
the camera's current address. A normal period shows about 60 clips an hour,
a handful of drops and a few seconds missing.

## How the camera delivers events (C310, firmware 1.3.16)

These were found the hard way and explain the network setup:

- **Push only.** The camera returns nothing when polled for events (ONVIF
  PullPoint). It only delivers them by POSTing to a URL we give it (ONVIF
  `Subscribe` with a consumer address). The recorder therefore listens on port
  18999, published on the host's LAN address. Subscriptions last 5 minutes;
  the recorder replaces its own every 2 minutes and releases it on shutdown.
- **The camera must be able to reach that port.** If a firewall silently drops
  the connection, the camera's whole event service freezes until the
  subscription expires. On this host: `ufw allow from 192.168.100.217 to
  192.168.100.59 port 18999 proto tcp`. (Docker-published ports bypass ufw,
  so the rule only matters if the port is ever served without Docker; it
  names the camera's address at setup and would need updating after a move.)
- **Three subscriptions at most.** Further requests hang or are refused until
  one expires, so test tools must unsubscribe when done.
- **No snapshots.** The camera has no snapshot URL, which is why the picture is
  decoded from the video stream.
- **No firmware change needed.** RTSP and ONVIF come with the stock firmware.

## Storage

`CAMERA_STORAGE=local` writes to `CAMERA_DIR`. `CAMERA_STORAGE=s3` uploads each
finished segment with a single PUT and applies the same retention by deleting
old objects. Any S3-compatible provider works through `CAMERA_S3_ENDPOINT`.

For Amazon S3, the access key needs this policy (bucket name as an example):

- `s3:PutObject`, `s3:GetObject`, `s3:DeleteObject` on
  `arn:aws:s3:::sm44-security-camera/frontdoor/*` (the folder set by
  `CAMERA_S3_PREFIX`)
- `s3:ListBucket` on `arn:aws:s3:::sm44-security-camera`

`GetObject` is what makes the footage links work.

### When S3 is unreachable

Finished segments wait in memory, up to `CAMERA_MAX_BUFFER_MB`. Beyond that
the oldest are written to `CAMERA_DIR/.pending` on the SSD, up to
`CAMERA_MAX_SPOOL_GB` (50 GB is about four and a half days). Once S3 answers
again, the segments in memory are uploaded first, then those on disk, and each
file is removed from the SSD as soon as it is uploaded. Segments still in
memory when the container stops are written to disk too. A power cut loses
what was in memory at that moment.

With `CAMERA_STORAGE=local` there is no second place to write to: segments
wait in memory and the oldest are dropped beyond the limit.

## Container hardening

- Runs as an unprivileged user in a `scratch` image: no shell, no package
  manager, only the program and the model file.
- Read-only root filesystem, all capabilities dropped, `no-new-privileges`.
- Its own Docker network, so it cannot reach the other containers.
- Limits: 256 MB of memory with no swap on top, one CPU core, 64 processes.
- The only writable path is the recordings folder on the SSD.
- The event endpoint (port 18999) is published on the LAN address only and
  accepts connections from the camera's current IP address alone (it follows
  the camera when a scan finds it elsewhere). Docker-published
  ports bypass ufw, so this check is done by the program itself.

## Log

To spare the SD card, Docker keeps no log for this container (`docker logs`
shows nothing). The recorder writes its log to the SSD instead:

```bash
tail -f /mnt/ssd/camera/.logs/camera-recorder.log
```

At half of `CAMERA_LOG_MAX_MB` the file is renamed to `camera-recorder.log.1`
(replacing the previous one) and a new file starts, so the two together stay
within the limit.

## Behaviour worth knowing

- If the camera stream drops, the partial segment is saved and the recorder
  reconnects at once (1-3 s of video lost), then after 1 second, then every
  5 seconds. A stream that had run for less than 10 seconds goes straight to
  the 5-second retries. Clips of uneven length on S3 therefore mean the
  stream is dropping: check the log for `stream error` lines.
- After three failures in a row the recorder looks for the camera at another
  address and follows it (see "Camera address"). It cannot help when two
  devices share the camera's address: that shows as `Connection reset by
  peer` and `Connection refused` every few seconds while ping stays fine.
- Two minutes without steady video give one "Recording stopped" message; a
  report goes out four times a day (see "Alerts").
- On `docker stop`, the segment in progress is saved before exit.
- After a power cut or reboot, Docker restarts the container. The minute being
  recorded and anything still waiting in memory are lost.
- An alert that Telegram refuses or cannot receive is logged, not retried.
- Download links in alerts sent before a change of `CAMERA_S3_PREFIX` stop
  working if the footage is moved.
- The S3 key and the other secrets are passed as environment variables, so
  they are visible to anyone who can run `docker inspect` on the host.

## Running cost (Amazon S3, us-east-1, from memory, not checked)

About $2 a month at one segment a minute and 7 days of retention: roughly
$1.75 for 76 GB of storage, $0.22 for upload requests and a few cents for
listing. Uploading data and deleting are free; downloads are free up to
100 GB a month.

## Code

| File | Contents |
|---|---|
| `src/main.rs` | Settings, RTSP recording loop, camera scan, storage (local / S3), retention, recording watchdog and health report |
| `src/mkv.rs` | Minimal Matroska writer (video + audio tracks, seek index) |
| `src/detect.rs` | ONVIF event subscription and endpoint, Telegram, snapshot decoding, alert logic |
| `src/person.rs` | Person check on a picture (YOLOX model run with tract) |
| `Dockerfile` | Static musl build into a `scratch` image, plus the model file |

The first image build compiles the model runtime and takes about 30 minutes on
a Raspberry Pi 4; later builds reuse the cache and take a minute or two.

To try the person check on a picture (raw RGB, e.g. from
`ffmpeg -i frame.jpg -pix_fmt rgb24 -f rawvideo frame.rgb`):

```bash
camera-recorder detect /yolox_nano.onnx 416 1920 1080 frame.rgb
```
