# Yuxta protocol v1

The browser and a native viewer use the same protocol. The wire codec lives
in `yuxta_core::protocol`. `MediaSink` accepts frames and changes of encoded
size, while `Transport` reports viewer feedback. Each viewer has its own
input identity, queue and keyframe recovery state. The host assigns each viewer
to one monitor. Viewers on the same monitor
share one encoder. The host can change that assignment without a new hello,
a new socket or a new wire message. Input coordinates follow the assignment.

## Pairing and lifetime

1. Read the host, port and secret token from the session URL. Keep the token
   private. Discovery only locates a host. Verify the host's self-signed
   certificate before trusting a session.
2. Connect to `wss://HOST:PORT/ws?t=TOKEN&v=1`. USB uses the same endpoint
   through the device's forwarded loopback port.
3. Within three seconds send the binary control frame `hello 1 NAME`. NAME
   is a nonblank UTF-8 string of at most 128 bytes without control characters.
   Spaces are allowed. This is a device-supplied label for matching profiles,
   never proof of identity. The server assigns an internal connection ID.
4. Answer standard WebSocket pings. The server pings every two seconds and
   ends connections that are silent or blocked on a write for ten seconds.
   Reconnect with a new hello after a network interruption. Disconnection
   releases that connection's input.

| WebSocket close code | Meaning |
|---|---|
| 4001 | Token invalid. Pair again. |
| 4002 | Replaced in single-device mode. Stop reconnecting. |
| 4003 | All slots occupied in multi-device mode. Try later. |
| 4004 | Unsupported version or missing or malformed hello. |

A legacy URL without `v` preserves pre-v1 behavior. The server assigns the
name `Browser`, accepts text controls with no hello and sends text replies
and binary video. Audio requires v1.

## Framing

One binary WebSocket message carries one frame. The first byte is a tag.
Message boundaries supply lengths. All binary integers are little endian.
Timestamps use the PC's monotonic clock in microseconds.

| Tag | Direction | Bytes after the tag |
|---|---|---|
| 0 | PC to viewer | One flag byte, u64 presentation time, then one H.264 Annex B access unit |
| 1 | Either | 1–1024 bytes of UTF-8 control text, no terminator |
| 2 | PC to viewer | u64 sample timestamp, then 480 stereo PCM sample pairs, signed 16-bit left then right at 48 kHz |

Video flags are 0 for a delta, 1 for a keyframe and 2 for a refinement
of the preceding still picture. Do decode refinements, but omit them from
latency measurements. Audio is optional and each frame spans 10 ms. Keep
playback bounded and discard stale samples on an overrun. Audio packets can
be dropped independently. The browser schedules audio on a short local
queue after a user gesture. It does not perform timestamp-based lip sync.

For example, the four bytes `01 64 20 6c` mean left button down. A keyframe
presented at 42 µs starts with `00 01 2a 00 00 00 00 00 00 00`.

## Controls from the viewer

Use one ASCII space between fields. All numbers are finite decimal values.
Use 1 for pressed and 0 for released. Touch gestures become normalized
pointer, button and scroll messages on the viewer. No desktop-specific
command or shell string is part of the protocol.

| Payload | Meaning |
|---|---|
| `hello 1 NAME` | Required first frame, once per connection |
| `m X Y` | Absolute position, normalized to the selected output from top left, clamped to 0–1 |
| `d l`, `u l`, `d r`, `u r` | Left or right button down or up |
| `s DX DY` | Scroll in monitor pixels, clamped to ±1000 per axis |
| `r DX DY` | Relative movement in pixels, clamped to ±10000 per axis |
| `text CHAR` | One Unicode scalar, excluding control characters. Two spaces after `text` type one space. |
| `k CODE PRESSED` | Linux evdev keyboard code 1–127 except 116, then its state |
| `p X Y PRESSURE TILT_X TILT_Y PRESSED` | Pen position as for `m`, pressure 0–1, signed integer tilt in degrees from −90 to 90, then contact state |
| `q KBPS PERCENT FPS` | Shared encoder request. Integers 500–200000 kbit/s, 25–100 percent of source dimensions and 1–240 target frames/s. The latest valid request wins. |
| `keyframe` | Request a fresh keyframe after loss or decoder reset |
| `t CLIENT_MS` | Clock probe with the viewer's monotonic time in milliseconds |
| `l P50 P95 RTT FRAMES ARRIVAL50` | Decode latency percentiles, round trip, sample count and median latency through arrival. Durations are in milliseconds. |

Input capabilities depend on the desktop backend. The server ignores unknown
or invalid controls after hello and may disconnect senders that overflow
the bounded input queue. A connection never supplies another viewer's ID.

## Controls from the PC

Control replies are JSON objects following the byte 1 tag.

```json
{"type":"config","codec":"avc1.4d4033","width":800,"height":600}
```

Configure an Annex B decoder using the codec from the sequence parameter
set and encoded dimensions. The PC sends config before the first keyframe
and again when the codec, dimensions or source change. A repeated identical
config can signal a switch between two monitors of the same size.
Replace the previous decoder,
discard deltas until a keyframe and request another keyframe if setup was
asynchronous. A full viewer queue drops video until the next keyframe and
requests one from the shared encoder. Other viewers can continue decoding.

```json
{"type":"time","client":123.5,"server_us":987654}
```

For a probe sent at A and received at B in viewer milliseconds, RTT is B−A.
Estimate the offset as server_us/1000 − (A+B)/2. The browser uses the
lowest RTT of the last ten samples. Add that offset to the local arrival
or decoder output time and subtract the PC presentation time in milliseconds
to produce the report for `yuxta status`. These figures omit panel scanout.
