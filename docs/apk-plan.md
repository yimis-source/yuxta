# Android viewer plan

Use a Kotlin activity with a SurfaceView, a lifecycle-owned connection and
separate decode, audio and UI queues. No Android build is needed for the
[protocol v1](protocol-v1.md) server or browser.

| Kotlin component | Protocol responsibility |
|---|---|
| NsdManager and QR scanner | Browse `_yuxta._tcp.` with TXT `v=1`, `tls=1`. Confirm the endpoint and obtain the token separately from the session QR. For USB use the QR's 127.0.0.1 endpoint. |
| TLS and WebSocket client | Before sending the token, verify the self-signed host certificate against a fingerprint confirmed on the PC. Pin per host and require confirmation on changes. Keep tokens out of logs, intents and analytics. Upgrade `/ws?t=TOKEN&v=1`, send tag 1 + `hello 1 NAME` within three seconds. |
| Dispatcher | Require binary messages. Decode the tag, verify lengths, and read little-endian timestamps. Parse tag 1 replies as UTF-8 JSON. Handle pings while the decoder is busy. |
| MediaCodec and SurfaceView | On `config`, configure video/avc with the encoded size and the next keyframe's Annex B SPS/PPS as codec-specific data. Queue tag 0 access units with their presentation times. Render promptly, including refinement frames. On overflow, surface loss or reconfiguration discard stale buffers and send `keyframe`. |
| AudioTrack | On tag 2, queue 480 interleaved stereo PCM16 pairs at 48 kHz. Use a small bounded ring, drop stale chunks and drain on pause. Use timestamps and the measured clock offset to align audio and video. |
| MotionEvent | Undo letterboxing and normalize coordinates. Map taps and drags to `m` and `d/u`, scroll to `s`, captured mouse deltas to `r`. For stylus use `p`, converting tilt and orientation to signed X/Y degrees. Release all contacts on cancel. |
| InputConnection and KeyEvent | Split committed text into Unicode scalars for `text`. Map hardware shortcuts and special keys to Linux evdev `k` codes. Suppress duplicate text from physical key events. |
| Quality panel | Send `q KBPS PERCENT FPS` together and explain that changes affect every viewer. Handle a new config and keyframe without terminating the activity. |
| Telemetry | Send `t` with elapsed realtime in ms. Use `time` replies to map local time to the PC clock as in v1. Send `l` every five seconds with non-refinement frame percentiles, RTT, sample count and arrival median. |
| Lifecycle | Release held input before backgrounding, close the socket and free codecs. Back off transient reconnects. Handle codes 4001–4004 explicitly, including stopping after replacement. |

## Host-controlled output changes

Keep the socket and device identity when the PC changes modes or routes
the viewer to another monitor. Treat even an identical `config` as a new
stream boundary. Discard queued pictures, wait for the new keyframe and
update touch mapping to the rendered surface. Test with two same-size
extensions and then switch to a different-size mirror. Preview and routing
controls are local to the PC and need no APK endpoint or permission.

## USB acceptance test

Enable USB debugging, connect one authorized Android device by data cable,
and confirm `adb devices` shows one entry in state `device`. Start
`yuxta up --usb` or `yuxta mirror --usb`. Check `adb reverse --list` for
the printed port. On Android open the exact HTTPS URL in Chrome, including
the query token. Accept the PC certificate after verifying it. Disable
Wi-Fi and confirm changing video, touch, sound if enabled, and a scale
change. Run `yuxta status` while there is motion. Stop with `yuxta down`
and check that the mapping disappeared. If the process was killed, remove
only the stale mapping with `adb reverse --remove tcp:7420`, substituting
the actual port. Repeat using the APK when available.

For comparison use the same device, encoder, output, content, settings and
sample duration on the LAN without `--usb`. Record frame counts, p50/p95
and RTT for both. A desktop loopback test cannot establish cable latency.
