//! Version 1 wire format, independent of the WebSocket carrier.
//! See docs/protocol-v1.md for message ordering and playback.

use serde::{Deserialize, Serialize};

use crate::{Button, InputEvent};

pub const PCM_BYTES: usize = 480 * 2 * 2;
pub const CONTROL_LIMIT: usize = 1024;
pub const MAX_SCROLL: f64 = 1000.0;

/// Connection IDs are assigned by the server, never by a remote device.
#[derive(Debug, PartialEq, Eq)]
pub enum DeviceEvent {
    Connected { id: u64, name: String },
    Disconnected { id: u64, name: String },
}

/// A missing event releases all input held by the departing device.
pub type DeviceInput = (u64, Option<InputEvent>);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Quality {
    pub bitrate_kbps: u32,
    pub scale_percent: u32,
    pub fps: u32,
}

impl Quality {
    pub fn valid(&self) -> bool {
        (500..=200_000).contains(&self.bitrate_kbps) && (25..=100).contains(&self.scale_percent) && (1..=240).contains(&self.fps)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Frame<'a> {
    Video { keyframe: bool, refine: bool, presented_us: u64, data: &'a [u8] },
    Control(&'a str),
    Audio { presented_us: u64, pcm: &'a [u8] },
}

impl<'a> Frame<'a> {
    pub fn encode(&self) -> Vec<u8> {
        match *self {
            Self::Video { keyframe, refine, presented_us, data } => {
                let flags = if keyframe {
                    1
                } else if refine {
                    2
                } else {
                    0
                };
                [&[0, flags], &presented_us.to_le_bytes()[..], data].concat()
            }
            Self::Control(text) => [&[1], text.as_bytes()].concat(),
            Self::Audio { presented_us, pcm } => [&[2], &presented_us.to_le_bytes()[..], pcm].concat(),
        }
    }

    pub fn decode(bytes: &'a [u8]) -> Option<Self> {
        let (&tag, rest) = bytes.split_first()?;
        match tag {
            0 => {
                let (&flags, payload) = rest.split_first()?;
                let (time, data) = payload.split_first_chunk::<8>()?;
                (flags <= 2 && !data.is_empty()).then_some(Self::Video {
                    keyframe: flags == 1,
                    refine: flags == 2,
                    presented_us: u64::from_le_bytes(*time),
                    data,
                })
            }
            1 if !rest.is_empty() && rest.len() <= CONTROL_LIMIT => Some(Self::Control(std::str::from_utf8(rest).ok()?)),
            2 => {
                let (time, pcm) = rest.split_first_chunk::<8>()?;
                (pcm.len() == PCM_BYTES).then_some(Self::Audio { presented_us: u64::from_le_bytes(*time), pcm })
            }
            _ => None,
        }
    }
}

pub fn hello(text: &str) -> Option<&str> {
    let name = text.strip_prefix("hello 1 ")?;
    (!name.trim().is_empty() && name.len() <= 128 && !name.chars().any(char::is_control)).then_some(name)
}

pub fn quality(text: &str) -> Option<Quality> {
    let mut fields = text.strip_prefix("q ")?.split(' ');
    let q = Quality { bitrate_kbps: fields.next()?.parse().ok()?, scale_percent: fields.next()?.parse().ok()?, fps: fields.next()?.parse().ok()? };
    (q.valid() && fields.next().is_none()).then_some(q)
}

fn finite(value: &str) -> Option<f64> {
    value.parse::<f64>().ok().filter(|v| v.is_finite())
}

fn pressed(value: &str) -> Option<bool> {
    match value {
        "1" => Some(true),
        "0" => Some(false),
        _ => None,
    }
}

pub fn parse_input(text: &str) -> Option<InputEvent> {
    if let Some(value) = text.strip_prefix("text ") {
        let mut chars = value.chars();
        let c = chars.next()?;
        return (!c.is_control() && chars.next().is_none()).then_some(InputEvent::Text(c));
    }
    let mut parts = text.split(' ');
    let kind = parts.next()?;
    let mut num = || finite(parts.next()?);
    let event = match kind {
        "m" => InputEvent::Move { x: num()?.clamp(0.0, 1.0), y: num()?.clamp(0.0, 1.0) },
        "d" | "u" => {
            let button = match parts.next()? {
                "l" => Button::Left,
                "r" => Button::Right,
                _ => return None,
            };
            InputEvent::Button { button, pressed: kind == "d" }
        }
        "s" => InputEvent::Scroll { dx: num()?.clamp(-MAX_SCROLL, MAX_SCROLL), dy: num()?.clamp(-MAX_SCROLL, MAX_SCROLL) },
        "r" => InputEvent::Relative { dx: num()?.clamp(-10000.0, 10000.0), dy: num()?.clamp(-10000.0, 10000.0) },
        "p" => InputEvent::Pen {
            x: num()?.clamp(0.0, 1.0),
            y: num()?.clamp(0.0, 1.0),
            pressure: num()?.clamp(0.0, 1.0),
            tilt_x: parts.next()?.parse::<i16>().ok()?.clamp(-90, 90),
            tilt_y: parts.next()?.parse::<i16>().ok()?.clamp(-90, 90),
            pressed: pressed(parts.next()?)?,
        },
        "k" => {
            let code = parts.next()?.parse().ok()?;
            if !matches!(code, 1..=115 | 117..=127) {
                return None;
            }
            InputEvent::Key { code, pressed: pressed(parts.next()?)? }
        }
        _ => return None,
    };
    parts.next().is_none().then_some(event)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_and_control_round_trip() {
        for frame in [
            Frame::Control("hello 1 café"),
            Frame::Audio { presented_us: 12345, pcm: &[7; PCM_BYTES] },
            Frame::Video { keyframe: true, refine: false, presented_us: u64::MAX, data: &[1, 2, 3] },
            Frame::Video { keyframe: false, refine: true, presented_us: 9, data: &[0] },
        ] {
            assert_eq!(Frame::decode(&frame.encode()), Some(frame));
        }
        for malformed in [&[][..], &[1, 0xff], &[0, 1], &[0, 3, 0, 0, 0, 0, 0, 0, 0, 0, 1], &[2; 10], &[3]] {
            assert_eq!(Frame::decode(malformed), None);
        }
    }

    #[test]
    fn validates_controls() {
        assert_eq!(hello("hello 1 My phone"), Some("My phone"));
        for bad in ["hello 2 phone", "hello 1 ", "hello 1 bad\nname", "hello 1 bad\0name"] {
            assert_eq!(hello(bad), None);
        }
        assert_eq!(quality("q 20000 75 30"), Some(Quality { bitrate_kbps: 20000, scale_percent: 75, fps: 30 }));
        for bad in ["q 0 50 30", "q 5000 100 0", "q 5000 101 24", "q 5000 100 240 1"] {
            assert_eq!(quality(bad), None);
        }
        assert_eq!(parse_input("text  "), Some(InputEvent::Text(' ')));
        assert_eq!(parse_input("text 𐐀"), Some(InputEvent::Text('𐐀')));
        assert_eq!(parse_input("k 28 1"), Some(InputEvent::Key { code: 28, pressed: true }));
        assert_eq!(parse_input("r -30 2"), Some(InputEvent::Relative { dx: -30.0, dy: 2.0 }));
        assert_eq!(parse_input("p 0.1 0.4 0.5 90 -90 0"), Some(InputEvent::Pen { x: 0.1, y: 0.4, pressure: 0.5, tilt_x: 90, tilt_y: -90, pressed: false }));
        for bad in ["p 0 1 NaN 40 40 1", "r inf 3", "text \n", "text aa", "k 116 1", "k 30 2"] {
            assert_eq!(parse_input(bad), None);
        }
    }
}
