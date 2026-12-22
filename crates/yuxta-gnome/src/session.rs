//! Typed calls on the live Mutter session. A second process cannot control
//! these objects, which belong to the D-Bus connection that created them.
//! See GNOME/mutter data/dbus-interfaces/org.gnome.Mutter.RemoteDesktop.xml.

use std::collections::HashMap;
use zbus::zvariant::{OwnedFd, OwnedValue};

pub type Options = HashMap<String, OwnedValue>;

#[zbus::proxy(interface = "org.gnome.Mutter.RemoteDesktop.Session", default_service = "org.gnome.Mutter.RemoteDesktop", gen_async = false)]
pub trait RemoteSession {
    fn start(&self) -> zbus::Result<()>;
    fn stop(&self) -> zbus::Result<()>;
    fn notify_keyboard_keycode(&self, keycode: u32, state: bool) -> zbus::Result<()>;
    fn notify_keyboard_keysym(&self, keysym: u32, state: bool) -> zbus::Result<()>;
    fn notify_pointer_button(&self, button: i32, state: bool) -> zbus::Result<()>;
    fn notify_pointer_axis(&self, dx: f64, dy: f64, flags: u32) -> zbus::Result<()>;
    fn notify_pointer_axis_discrete(&self, axis: u32, steps: i32) -> zbus::Result<()>;
    fn notify_pointer_motion_relative(&self, dx: f64, dy: f64) -> zbus::Result<()>;
    fn notify_pointer_motion_absolute(&self, stream: &str, x: f64, y: f64) -> zbus::Result<()>;
    fn notify_touch_down(&self, stream: &str, slot: u32, x: f64, y: f64) -> zbus::Result<()>;
    fn notify_touch_motion(&self, stream: &str, slot: u32, x: f64, y: f64) -> zbus::Result<()>;
    fn notify_touch_up(&self, slot: u32) -> zbus::Result<()>;
    fn enable_clipboard(&self, options: Options) -> zbus::Result<()>;
    fn disable_clipboard(&self) -> zbus::Result<()>;
    fn set_selection(&self, options: Options) -> zbus::Result<()>;
    fn selection_write(&self, serial: u32) -> zbus::Result<OwnedFd>;
    fn selection_write_done(&self, serial: u32, success: bool) -> zbus::Result<()>;
    fn selection_read(&self, mime_type: &str) -> zbus::Result<OwnedFd>;
    #[zbus(name = "ConnectToEIS")]
    fn connect_to_eis(&self, options: Options) -> zbus::Result<OwnedFd>;
    fn set_keymap(&self, options: Options) -> zbus::Result<()>;
    fn set_keymap_layout_index(&self, index: u32) -> zbus::Result<()>;
    #[zbus(property)]
    fn session_id(&self) -> zbus::Result<String>;
    #[zbus(property)]
    fn caps_lock_state(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn num_lock_state(&self) -> zbus::Result<bool>;
    #[zbus(property)]
    fn keymap_capabilities(&self) -> zbus::Result<Options>;
    #[zbus(property)]
    fn current_keymap(&self) -> zbus::Result<Options>;
    #[zbus(signal)]
    fn closed(&self) -> zbus::Result<()>;
    #[zbus(signal)]
    fn selection_owner_changed(&self, options: Options) -> zbus::Result<()>;
    #[zbus(signal)]
    fn selection_transfer(&self, mime_type: String, serial: u32) -> zbus::Result<()>;
}
