//! Device-local pointer positions and held keys on a shared desktop seat.

use std::collections::HashMap;

use evdev::{AbsInfo, AbsoluteAxisCode as Axis, AbsoluteAxisEvent, AttributeSet, KeyCode, KeyEvent, UinputAbsSetup, uinput::VirtualDevice};
use yuxta_core::{Button, InputBackend, InputEvent};

#[derive(Default)]
struct Device {
    position: Option<InputEvent>,
    held: Vec<InputEvent>,
    tablet: Option<VirtualDevice>,
    attempted_tablet: bool,
}

/// The host has one cursor. A tap may arrive after another device moved it,
/// so restore the tapping device's own position before pressing. Release a
/// shared button or key only after the last device lets go.
pub struct Devices {
    backend: Box<dyn InputBackend + Send>,
    devices: HashMap<u64, Device>,
    cursor: Option<u64>,
    tablet: bool,
}

impl Devices {
    pub fn new(backend: Box<dyn InputBackend + Send>) -> Self {
        Self { backend, devices: HashMap::new(), cursor: None, tablet: std::env::var("YUXTA_TABLET").as_deref() == Ok("1") }
    }

    /// A disconnect is represented by None.
    pub fn send(&mut self, id: u64, event: Option<InputEvent>) -> anyhow::Result<()> {
        let Some(event) = event else {
            if let Some(device) = self.devices.remove(&id) {
                let mut result = Ok(());
                for down in device.held {
                    if !self.devices.values().any(|other| other.held.contains(&down)) {
                        result = result.and(self.backend.send(with_state(down, false)));
                    }
                }
                return result;
            }
            return Ok(());
        };
        let device = self.devices.entry(id).or_default();
        match event {
            InputEvent::Move { .. } => {
                self.cursor = Some(id);
                device.position = Some(event);
            }
            InputEvent::Relative { .. } => {
                self.cursor = Some(id);
                device.position = None;
            }
            InputEvent::Pen { x, y, pressure, tilt_x, tilt_y, pressed } => {
                if self.tablet && !device.attempted_tablet {
                    device.attempted_tablet = true;
                    match tablet() {
                        Ok(pen) => device.tablet = Some(pen),
                        Err(e) => eprintln!("yuxta: cannot create a tablet ({e}), using the pointer"),
                    }
                }
                if let Some(pen) = device.tablet.as_mut() {
                    pen.emit(&[
                        *KeyEvent::new(KeyCode::BTN_TOOL_PEN, i32::from(pressed)),
                        *AbsoluteAxisEvent::new(Axis::ABS_X, (x * 32767.).round() as i32),
                        *AbsoluteAxisEvent::new(Axis::ABS_Y, (y * 32767.).round() as i32),
                        *AbsoluteAxisEvent::new(Axis::ABS_PRESSURE, (pressure * 4095.).round() as i32),
                        *AbsoluteAxisEvent::new(Axis::ABS_TILT_X, i32::from(tilt_x)),
                        *AbsoluteAxisEvent::new(Axis::ABS_TILT_Y, i32::from(tilt_y)),
                        *KeyEvent::new(KeyCode::BTN_TOUCH, i32::from(pressed)),
                    ])?;
                    return Ok(());
                }
                self.send(id, Some(InputEvent::Move { x, y }))?;
                return self.send(id, Some(InputEvent::Button { button: Button::Left, pressed }));
            }
            InputEvent::Button { pressed, .. } | InputEvent::Key { pressed, .. } => {
                let down = with_state(event, true);
                if pressed == device.held.contains(&down) {
                    return Ok(());
                }
                if pressed
                    && matches!(event, InputEvent::Button { .. })
                    && self.cursor != Some(id)
                    && let Some(position) = device.position
                {
                    self.backend.send(position)?;
                    self.cursor = Some(id);
                }
                if pressed {
                    device.held.push(down);
                } else {
                    device.held.retain(|held| *held != down);
                }
                if self.devices.iter().any(|(&other, device)| other != id && device.held.contains(&down)) {
                    return Ok(());
                }
            }
            _ => {}
        }
        self.backend.send(event)
    }
}

impl Drop for Devices {
    fn drop(&mut self) {
        for id in self.devices.keys().copied().collect::<Vec<_>>() {
            let _ = self.send(id, None);
        }
    }
}

fn with_state(event: InputEvent, pressed: bool) -> InputEvent {
    match event {
        InputEvent::Key { code, .. } => InputEvent::Key { code, pressed },
        InputEvent::Button { button, .. } => InputEvent::Button { button, pressed },
        _ => unreachable!("only keys and buttons can be held"),
    }
}

fn tablet() -> std::io::Result<VirtualDevice> {
    let mut builder =
        VirtualDevice::builder()?.name("Yuxta pen").with_keys(&AttributeSet::from_iter([KeyCode::BTN_TOOL_PEN, KeyCode::BTN_TOUCH, KeyCode::BTN_STYLUS]))?;
    for (axis, min, max, resolution) in [
        (Axis::ABS_X, 0, 32767, 128),
        (Axis::ABS_Y, 0, 32767, 128),
        (Axis::ABS_PRESSURE, 0, 4095, 0),
        (Axis::ABS_TILT_X, -90, 90, 1),
        (Axis::ABS_TILT_Y, -90, 90, 1),
    ] {
        builder = builder.with_absolute_axis(&UinputAbsSetup::new(axis, AbsInfo::new(0, min, max, 0, 0, resolution)))?;
    }
    builder.build()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<InputEvent>>>);
    impl InputBackend for Sink {
        fn send(&mut self, event: InputEvent) -> anyhow::Result<()> {
            self.0.lock().unwrap().push(event);
            Ok(())
        }
    }

    #[test]
    fn devices_restore_positions_and_disconnect_independently() {
        let sink = Sink::default();
        let mut inputs = Devices::new(Box::new(sink.clone()));
        let a = InputEvent::Move { x: 0.1, y: 0.2 };
        let b = InputEvent::Move { x: 0.2, y: 0.3 };
        let button = InputEvent::Button { button: Button::Left, pressed: true };
        let key = InputEvent::Key { code: 29, pressed: true };
        for (id, event) in [(1, a), (2, b), (1, button), (1, key), (2, key)] {
            inputs.send(id, Some(event)).unwrap();
        }
        inputs.send(1, None).unwrap();
        assert_eq!(*sink.0.lock().unwrap(), [a, b, a, button, key, with_state(button, false)]);
        drop(inputs);
        assert_eq!(sink.0.lock().unwrap().last(), Some(&with_state(key, false)));
    }
}
