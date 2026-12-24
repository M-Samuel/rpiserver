# camera-recorder

Records a Tapo C310 IP camera 24/7 and sends Telegram alerts when the camera
detects something. One small Rust program in a Docker container (about 3 MB
image, 3–7 MB of RAM, under 1% CPU on a Raspberry Pi).

- **Recording:** pulls the camera's RTSP stream (H.264 video + G.711 audio) and
  stores it without transcoding. Each segment is built in RAM, then saved as a
  Matroska (`.mkv`) file to a local folder or an S3-compatible bucket.
- **Retention:** segments older than `RETENTION_DAYS` are deleted.
- **Alerts:** uses the camera's own detection (no video analysis on this
  machine). The camera pushes its events over ONVIF; each alert is a Telegram
  message with a picture taken from the stream.

## Files produced

```
<CAMERA_DIR>/camera/<yyyy-mm-dd>/<yyyy-mm-dd-HH-mm-ss>.mkv
```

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
3. Create the recordings folder, owned by user 1000:

   ```bash
   mkdir -p /mnt/ssd/camera
   ```

4. For alerts, create a Telegram bot with `@BotFather` (`/newbot`), send your
   new bot any message, and get your chat ID (for example from `@userinfobot`).
5. Add the settings to the stack's `.env` (see `.env.example` at the repo root):

   ```
   CAMERA_RTSP_URL=rtsp://192.168.100.217:554/stream1
   CAMERA_USER=...
   CAMERA_PASSWORD=...
   TELEGRAM_BOT_TOKEN=...
   TELEGRAM_CHAT_ID=...
   ```

6. Start it:

   ```bash
   docker compose up -d --build camera-recorder
   ```

Check it with `docker logs camera-recorder`. Set `CAMERA_NOTIFY_TEST=1` for one
start to receive a test alert with a picture.

## Settings

`.env` variables read by `compose.yaml`. Only the first three are required;
alerts also need the two Telegram values.

| `.env` variable | Default | Meaning |
|---|---|---|
| `CAMERA_RTSP_URL` | required | `rtsp://<camera>:554/stream1` (`stream2` is the 640×360 stream) |
| `CAMERA_USER`, `CAMERA_PASSWORD` | required | Camera account from the Tapo app |
| `CAMERA_SEGMENT_MINUTES` | `1` | Segment length |
| `CAMERA_RETENTION_DAYS` | `7` | Delete segments older than this; `0` keeps everything |
| `CAMERA_UTC_OFFSET_HOURS` | `4` | Local time zone offset used in file names |
| `CAMERA_STORAGE` | `local` | `local` or `s3` |
| `CAMERA_DIR` | `/mnt/ssd/camera` | Host folder for `local` storage |
| `CAMERA_S3_BUCKET`, `CAMERA_S3_ACCESS_KEY`, `CAMERA_S3_SECRET_KEY` | none | Required for `s3` storage |
| `CAMERA_S3_REGION` | `us-east-1` | |
| `CAMERA_S3_ENDPOINT` | Amazon S3 | Set for other providers (e.g. Backblaze B2) |
| `TELEGRAM_BOT_TOKEN`, `TELEGRAM_CHAT_ID` | none | Alerts are on only when both are set |
| `CAMERA_NOTIFY_EVENTS` | all six | Comma-separated detections to alert on (see below) |
| `CAMERA_NOTIFY_COOLDOWN_SECONDS` | `5` | Minimum time between alerts; the first is always immediate |
| `CAMERA_NOTIFY_CLIPS` | `0` | Recorded segments also sent to Telegram per alert (`0` = picture only) |
| `CAMERA_NOTIFY_CALLBACK_URL` | `http://192.168.100.59:18999/hook` | Where the camera sends its events: this host's LAN address |
| `CAMERA_NOTIFY_TEST` | none | `1` sends a test alert with a picture at start |

The program itself reads the same settings without the `CAMERA_` prefix
(`RTSP_URL`, `SEGMENT_MINUTES`, `NOTIFY_EVENTS`, ...), plus a few that
`compose.yaml` leaves at their defaults:

| Variable | Default | Meaning |
|---|---|---|
| `LOCAL_DIR` | `/recordings` | Folder inside the container for `local` storage |
| `S3_PREFIX` | `camera` | Top folder / key prefix |
| `S3_PATH_STYLE` | `false` | `true` for MinIO-style endpoints |
| `MAX_BUFFER_MB` | `100` | Segments held in RAM while storage is unreachable; oldest dropped beyond this |
| `ONVIF_URL` | `http://<camera>:2020/onvif/service` | Camera's ONVIF event service |
| `NOTIFY_LISTEN` | `0.0.0.0:18999` | Address the event endpoint binds to |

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
"Motion detected on the camera". The picture is the next keyframe of the
stream (keyframes come every 2 seconds), decoded and sent about 4 seconds
after the event. If the stream is down, the alert is sent as text after 10
seconds. The first time the camera sends an event type that is not in
`CAMERA_NOTIFY_EVENTS`, the log says so.

Motion and line crossing fire on anything that moves (laundry, trees), so
narrow `CAMERA_NOTIFY_EVENTS` or raise the cooldown if alerts get noisy.

## How the camera delivers events (C310, firmware 1.3.16)

These were found the hard way and explain the network setup:

- **Push only.** The camera returns nothing when polled for events (ONVIF
  PullPoint). It only delivers them by POSTing to a URL we give it (ONVIF
  `Subscribe` with a consumer address). The recorder therefore listens on port
  18999, published on the host's LAN address, and re-subscribes every 5
  minutes, releasing the previous subscription.
- **The camera must be able to reach that port.** If a firewall silently drops
  the connection, the camera's whole event service freezes until the
  subscription expires. On this host: `ufw allow from 192.168.100.217 to
  192.168.100.59 port 18999 proto tcp`.
- **Three subscriptions at most.** Further requests hang or are refused until
  one expires, so test tools must unsubscribe when done.
- **No snapshots.** The camera has no snapshot URL, which is why the picture is
  decoded from the video stream.
- **No firmware change needed.** RTSP and ONVIF come with the stock firmware.

## Storage: local now, S3 later

`CAMERA_STORAGE=local` writes to `CAMERA_DIR`. `CAMERA_STORAGE=s3` uploads each
finished segment with a single PUT and applies the same retention by deleting
old objects. Any S3-compatible provider works through `CAMERA_S3_ENDPOINT`.
The S3 path compiles but has not been run against a real bucket yet.

If storage is unreachable, finished segments wait in RAM up to
`MAX_BUFFER_MB` and the oldest are dropped beyond that. Nothing else is
buffered on disk.

## Behaviour worth knowing

- If the camera stream drops, the partial segment is saved and the recorder
  reconnects every 5 seconds.
- On `docker stop`, the segment in progress is saved before exit.
- Anyone on the LAN can reach port 18999 and could fake an event (which only
  triggers an alert).

## Code

| File | Contents |
|---|---|
| `src/main.rs` | Settings, RTSP recording loop, storage (local / S3), retention |
| `src/mkv.rs` | Minimal Matroska writer (video + audio tracks, seek index) |
| `src/detect.rs` | ONVIF event subscription and endpoint, Telegram, snapshot decoding |
| `Dockerfile` | Static musl build into a `scratch` image |
