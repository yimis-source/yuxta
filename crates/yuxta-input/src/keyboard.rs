//! An optional wlr virtual keyboard. Touch remains available on
//! compositors without the keyboard protocol.

use std::io::Write;
use std::os::fd::AsFd;

use anyhow::Context;
use rustix::fs::{MemfdFlags, memfd_create};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{zwp_virtual_keyboard_manager_v1, zwp_virtual_keyboard_v1};

use super::{State, VirtualPointer};

pub(super) type Manager = zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
type VirtualKeyboard = zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;
wayland_client::delegate_noop!(State: ignore Manager);
wayland_client::delegate_noop!(State: ignore VirtualKeyboard);

pub(super) struct Keyboard {
    keyboard: VirtualKeyboard,
    modifiers: [bool; 8],
    character: char,
}

impl VirtualPointer {
    pub(super) fn keyboard(&mut self) -> anyhow::Result<&mut Keyboard> {
        if self.keyboard.is_none() {
            let manager = self.state.keyboard.as_ref().context("the compositor offers no virtual keyboard")?;
            let seat = self.state.seat.as_ref().context("no seat for the virtual keyboard")?;
            let keyboard = manager.create_virtual_keyboard(seat, &self.queue.handle(), ());
            let mut keys = Keyboard { keyboard, modifiers: [false; 8], character: '\0' };
            keys.keymap(' ')?;
            self.keyboard = Some(keys);
        }
        Ok(self.keyboard.as_mut().unwrap())
    }
}

impl Keyboard {
    // XKB adds 8 to evdev codes. Reserve key 240 (KEY_UNKNOWN) for
    // Unicode characters that cannot be typed with the US keymap.
    fn keymap(&mut self, ch: char) -> anyhow::Result<()> {
        if self.character == ch {
            return Ok(());
        }
        let map = format!(
            r#"xkb_keymap {{
            xkb_keycodes {{ include "evdev+aliases(qwerty)" }};
            xkb_types {{ include "complete" }};
            xkb_compatibility {{ include "complete" }};
            xkb_symbols {{ include "pc+us+inet(evdev)" replace key <I248> {{ [ U{:04X} ] }}; }};
        }};"#,
            ch as u32
        );
        let mut fd = std::fs::File::from(memfd_create(c"yuxta-keymap", MemfdFlags::CLOEXEC)?);
        fd.write_all(map.as_bytes())?;
        fd.write_all(&[0])?;
        self.keyboard.keymap(1, fd.as_fd(), map.len() as u32 + 1);
        self.character = ch;
        Ok(())
    }

    pub(super) fn unicode(&mut self, time: u32, ch: char) -> anyhow::Result<()> {
        self.keymap(ch)?;
        self.key(time, 240, true);
        self.key(time, 240, false);
        Ok(())
    }

    pub(super) fn key(&mut self, time: u32, code: u16, pressed: bool) {
        self.keyboard.key(time, u32::from(code), u32::from(pressed));
        // A virtual keyboard must send its own depressed modifier mask.
        const CODES: [u16; 8] = [42, 54, 29, 97, 56, 100, 125, 126];
        const MASKS: [u32; 8] = [1, 1, 4, 4, 8, 8, 64, 64];
        if let Some(index) = CODES.iter().position(|&c| c == code) {
            self.modifiers[index] = pressed;
            let mask = self.modifiers.iter().zip(MASKS).fold(0, |bits, (&held, bit)| if held { bits | bit } else { bits });
            self.keyboard.modifiers(mask, 0, 0, 0);
        }
    }
}

impl Drop for Keyboard {
    fn drop(&mut self) {
        self.keyboard.destroy();
    }
}
