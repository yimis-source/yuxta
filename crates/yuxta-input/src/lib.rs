//! Touch from the device as a Wayland virtual pointer
//! (`wlr-virtual-pointer`). Version 2 ties the pointer to one output, so
//! absolute positions land on the virtual monitor only and never on the
//! others. With version 1 the position is mapped into the monitor's
//! rectangle of the whole layout instead. No root and no uinput needed.

mod devices;
mod keyboard;
pub use devices::Devices;

use anyhow::{Context as _, bail};
use wayland_client::protocol::{wl_output, wl_pointer, wl_registry, wl_seat};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle};
use wayland_protocols_wlr::virtual_pointer::v1::client::{zwlr_virtual_pointer_manager_v1 as manager_v1, zwlr_virtual_pointer_v1 as pointer_v1};
use yuxta_core::{Button, InputBackend, InputEvent, Monitor};

/// `wl_output` version with the `name` event.
const OUTPUT_VERSION: u32 = 4;
/// Manager version with `create_virtual_pointer_with_output`.
const POINTER_VERSION: u32 = 2;
/// Linux input event codes (`linux/input-event-codes.h`).
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;

#[derive(Default)]
struct State {
    outputs: Vec<(wl_output::WlOutput, Option<String>)>,
    seat: Option<wl_seat::WlSeat>,
    keyboard: Option<keyboard::Manager>,
    manager: Option<(manager_v1::ZwlrVirtualPointerManagerV1, u32)>,
}

/// Where absolute positions go.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Mapping {
    /// The monitor's rectangle inside the extent: `x, y, width, height`.
    rect: (f64, f64, f64, f64),
    extent: (u32, u32),
}

impl Mapping {
    fn point(&self, x: f64, y: f64) -> (u32, u32) {
        let (rx, ry, rw, rh) = self.rect;
        let px = (rx + x.clamp(0.0, 1.0) * (rw - 1.0)).round();
        let py = (ry + y.clamp(0.0, 1.0) * (rh - 1.0)).round();
        (px as u32, py as u32)
    }
}

pub struct VirtualPointer {
    queue: EventQueue<State>,
    state: State,
    pointer: pointer_v1::ZwlrVirtualPointerV1,
    mapping: Mapping,
    keyboard: Option<keyboard::Keyboard>,
    start: std::time::Instant,
    _connection: Connection,
}

impl VirtualPointer {
    /// A pointer on `monitor`. `layout` is every monitor, for compositors
    /// that only offer version 1.
    pub fn connect(monitor: &Monitor, layout: &[Monitor]) -> anyhow::Result<Self> {
        let connection = Connection::connect_to_env().context("connecting to the Wayland display (is WAYLAND_DISPLAY set?)")?;
        let mut queue = connection.new_event_queue();
        let qh = queue.handle();
        connection.display().get_registry(&qh, ());
        let mut state = State::default();
        queue.roundtrip(&mut state)?;
        queue.roundtrip(&mut state)?;
        let Some((manager, version)) = state.manager.clone() else {
            bail!("the compositor offers no wlr-virtual-pointer; yuxta needs it for touch input");
        };
        let output = state.outputs.iter().find(|(_, n)| n.as_deref() == Some(monitor.name.as_str())).map(|(o, _)| o.clone());
        let (pointer, mapping) = match output {
            Some(output) if version >= POINTER_VERSION => (
                manager.create_virtual_pointer_with_output(state.seat.as_ref(), Some(&output), &qh, ()),
                Mapping { rect: (0.0, 0.0, f64::from(monitor.width), f64::from(monitor.height)), extent: (monitor.width, monitor.height) },
            ),
            _ => (manager.create_virtual_pointer(state.seat.as_ref(), &qh, ()), layout_mapping(monitor, layout)?),
        };
        queue.roundtrip(&mut state)?;
        let mut input = Self { queue, state, pointer, mapping, keyboard: None, start: std::time::Instant::now(), _connection: connection };
        // Give a headless seat a keyboard before the first window takes focus.
        if input.state.keyboard.is_some() && input.state.seat.is_some() && input.keyboard().is_ok() {
            input.queue.roundtrip(&mut input.state)?;
        }
        Ok(input)
    }

    fn time(&self) -> u32 {
        self.start.elapsed().as_millis() as u32
    }
}

/// Version 1: the monitor's rectangle inside the bounding box of the layout.
fn layout_mapping(monitor: &Monitor, layout: &[Monitor]) -> anyhow::Result<Mapping> {
    let min_x = layout.iter().map(|m| m.x).min().context("no monitors")?;
    let min_y = layout.iter().map(|m| m.y).min().context("no monitors")?;
    let max_x = layout.iter().map(|m| m.x + m.width as i32).max().context("no monitors")?;
    let max_y = layout.iter().map(|m| m.y + m.height as i32).max().context("no monitors")?;
    Ok(Mapping {
        rect: (f64::from(monitor.x - min_x), f64::from(monitor.y - min_y), f64::from(monitor.width), f64::from(monitor.height)),
        extent: ((max_x - min_x) as u32, (max_y - min_y) as u32),
    })
}

impl InputBackend for VirtualPointer {
    fn send(&mut self, event: InputEvent) -> anyhow::Result<()> {
        let t = self.time();
        match event {
            InputEvent::Key { code, pressed } => self.keyboard()?.key(t, code, pressed),
            InputEvent::Text(ch) if ch.is_ascii() => return self.type_us(ch),
            InputEvent::Text(ch) => self.keyboard()?.unicode(t, ch)?,
            InputEvent::Relative { dx, dy } => self.pointer.motion(t, dx, dy),
            InputEvent::Move { x, y } | InputEvent::Pen { x, y, .. } => {
                let (px, py) = self.mapping.point(x, y);
                self.pointer.motion_absolute(t, px, py, self.mapping.extent.0, self.mapping.extent.1);
            }
            InputEvent::Button { button, pressed } => {
                let code = match button {
                    Button::Left => BTN_LEFT,
                    Button::Right => BTN_RIGHT,
                };
                let state = if pressed { wl_pointer::ButtonState::Pressed } else { wl_pointer::ButtonState::Released };
                self.pointer.button(t, code, state);
            }
            InputEvent::Scroll { dx, dy } => {
                self.pointer.axis_source(wl_pointer::AxisSource::Finger);
                if dy != 0.0 {
                    self.pointer.axis(t, wl_pointer::Axis::VerticalScroll, dy);
                }
                if dx != 0.0 {
                    self.pointer.axis(t, wl_pointer::Axis::HorizontalScroll, dx);
                }
            }
        }
        self.pointer.frame();
        self.queue.flush().context("sending input to the compositor")?;
        self.queue.dispatch_pending(&mut self.state)?;
        Ok(())
    }
}

impl Drop for VirtualPointer {
    fn drop(&mut self) {
        self.pointer.destroy();
        let _ = self.queue.flush();
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(state: &mut Self, registry: &wl_registry::WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        let wl_registry::Event::Global { name, interface, version } = event else { return };
        match interface.as_str() {
            "wl_output" if version >= OUTPUT_VERSION => state.outputs.push((registry.bind(name, OUTPUT_VERSION, qh, ()), None)),
            "wl_seat" if state.seat.is_none() => state.seat = Some(registry.bind(name, 1, qh, ())),
            "zwp_virtual_keyboard_manager_v1" => state.keyboard = Some(registry.bind(name, 1, qh, ())),
            "zwlr_virtual_pointer_manager_v1" => {
                let v = version.min(POINTER_VERSION);
                state.manager = Some((registry.bind(name, v, qh, ()), v));
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_output::WlOutput, ()> for State {
    fn event(state: &mut Self, output: &wl_output::WlOutput, event: wl_output::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let wl_output::Event::Name { name } = event
            && let Some(entry) = state.outputs.iter_mut().find(|(o, _)| o == output)
        {
            entry.1 = Some(name);
        }
    }
}

wayland_client::delegate_noop!(State: ignore wl_seat::WlSeat);
wayland_client::delegate_noop!(State: ignore manager_v1::ZwlrVirtualPointerManagerV1);
wayland_client::delegate_noop!(State: ignore pointer_v1::ZwlrVirtualPointerV1);

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(name: &str, x: i32, y: i32, width: u32, height: u32) -> Monitor {
        Monitor { name: name.into(), x, y, width, height }
    }

    #[test]
    fn positions_stay_inside_the_monitor() {
        let m = Mapping { rect: (0.0, 0.0, 2000.0, 1200.0), extent: (2000, 1200) };
        assert_eq!(m.point(0.0, 0.0), (0, 0));
        assert_eq!(m.point(1.0, 1.0), (1999, 1199));
        assert_eq!(m.point(7.0, -3.0), (1999, 0), "clamped");
    }

    #[test]
    fn version_one_maps_into_the_monitor_rectangle_of_the_layout() {
        let layout = [monitor("HDMI-A-2", 0, 0, 1920, 1080), monitor("YUXTA", 1920, 0, 2000, 1200)];
        let m = layout_mapping(&layout[1], &layout).unwrap();
        assert_eq!(m.extent, (3920, 1200));
        assert_eq!(m.point(0.0, 0.0), (1920, 0), "left edge of the virtual monitor, not of the real one");
        assert_eq!(m.point(1.0, 1.0), (3919, 1199));
    }
}
