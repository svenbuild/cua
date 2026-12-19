// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Foreground input on Hyprland without the Cua plugin.
//!
//! Uses the wlroots `zwlr_virtual_pointer_v1` and `zwp_virtual_keyboard_v1`
//! protocols that Hyprland exposes. Input goes to the user's seat, so the
//! target window is focused first and focus is re-checked before every
//! action and every text chunk; nothing is sent when focus cannot be proven.
//!
//! Each keyboard upload carries a keymap holding exactly the keysyms it
//! needs, so text and keys come out the same under any user layout
//! (German, Swiss, ...), including characters that layout has no key for.
//!
//! Opt-in: `CUA_DRIVER_RS_HYPRLAND_VIRTUAL_INPUT=1`, used only while the
//! plugin's input sockets are absent.

use std::ffi::CString;
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::os::fd::{AsFd, FromRawFd};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use wayland_client::protocol::wl_pointer::{Axis, AxisSource, ButtonState};
use wayland_client::protocol::{wl_registry, wl_seat::WlSeat};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1,
    zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

use super::hyprland_input::Action;
use super::virtual_keyboard::protocol::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1,
    zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};
use super::xkb;

pub const ENV: &str = "CUA_DRIVER_RS_HYPRLAND_VIRTUAL_INPUT";

const KEY_RELEASED: u32 = 0;
const KEY_PRESSED: u32 = 1;
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
/// Re-check focus after this many typed characters.
const TEXT_CHUNK: usize = 16;
/// A new virtual keyboard drops its first events on Hyprland; wait this long
/// after the keymap upload before the first real key.
const KEYBOARD_SETTLE: Duration = Duration::from_millis(60);
const FOCUS_TIMEOUT: Duration = Duration::from_millis(600);

/// Whether this fallback handles foreground input right now.
pub fn enabled() -> bool {
    std::env::var(ENV).is_ok_and(|value| value == "1")
        && super::is_wayland()
        && super::hyprland::is_session()
        && !super::hyprland_input::enabled()
}

fn refusal(code: &str, detail: impl Into<String>) -> Value {
    json!({"ok": false, "code": code, "detail": detail.into(), "route": "hyprland_virtual"})
}

/// Run window-local `actions` on the window at `address` owned by `pid`.
pub fn execute(pid: u32, address: u64, actions: &[Action]) -> Result<Value> {
    if let Some(refused) = preflight(pid, address)? {
        return Ok(refused);
    }
    let mut devices = Devices::connect()?;
    for action in actions {
        if !focused(pid, address)? {
            return Ok(refusal(
                "foreground_keyboard_focus",
                "target window lost focus; nothing more was sent",
            ));
        }
        match action {
            Action::Activate => {}
            Action::Click {
                x,
                y,
                button,
                count,
            } => {
                devices.move_local(address, *x, *y)?;
                let button = linux_button(*button)?;
                for _ in 0..(*count).max(1) {
                    devices.button(button, ButtonState::Pressed)?;
                    devices.button(button, ButtonState::Released)?;
                }
            }
            Action::Hover { x, y } => devices.move_local(address, *x, *y)?,
            Action::Key { key, modifiers } => devices.key(key, modifiers)?,
            Action::Scroll {
                point,
                direction,
                amount,
            } => {
                if let Some((x, y)) = point {
                    devices.move_local(address, *x, *y)?;
                }
                devices.scroll(direction, *amount)?;
            }
            Action::Drag {
                from,
                to,
                duration_ms,
            } => {
                devices.move_local(address, from.0, from.1)?;
                devices.button(BTN_LEFT, ButtonState::Pressed)?;
                let steps = (*duration_ms / 16).clamp(4, 60);
                for step in 1..=steps {
                    let t = step as f64 / steps as f64;
                    let x = from.0 + (to.0 - from.0) * t;
                    let y = from.1 + (to.1 - from.1) * t;
                    devices.move_local(address, x, y)?;
                    std::thread::sleep(Duration::from_millis(*duration_ms / steps));
                }
                devices.button(BTN_LEFT, ButtonState::Released)?;
            }
            Action::TextKey { .. } => {
                return Ok(refusal(
                    "unsupported_operation",
                    "physical text keys are not used here; text goes through execute_text",
                ))
            }
        }
    }
    Ok(json!({"ok": true, "route": "hyprland_virtual"}))
}

/// Type `text` into the focused window at `address`, layout-independent.
pub fn execute_text(pid: u32, address: u64, text: &str) -> Result<Value> {
    if text.is_empty() {
        return Ok(refusal(
            "invalid_argument",
            "foreground text must not be empty",
        ));
    }
    if let Some(refused) = preflight(pid, address)? {
        return Ok(refused);
    }
    let mut devices = Devices::connect()?;
    let chars: Vec<char> = text.chars().collect();
    let keysyms = chars
        .iter()
        .map(|&c| char_keysym(c))
        .collect::<Result<Vec<_>>>()?;
    let keyboard = devices.keyboard(&keysyms)?;
    let mut typed = 0;
    for chunk in keysyms.chunks(TEXT_CHUNK) {
        if !focused(pid, address)? {
            return Ok(json!({
                "ok": false,
                "code": "foreground_partial_unknown",
                "detail": format!("target lost focus after {typed} of {} characters", chars.len()),
                "delivery": {"delivered_count": typed},
                "route": "hyprland_virtual",
            }));
        }
        devices.type_keysyms(&keyboard, chunk)?;
        typed += chunk.len();
    }
    keyboard.proxy.destroy();
    devices.roundtrip()?;
    Ok(json!({"ok": true, "route": "hyprland_virtual", "typed": typed}))
}

/// Refuse up front when input cannot reach a proven target.
fn preflight(pid: u32, address: u64) -> Result<Option<Value>> {
    if super::hyprland::session_locked().unwrap_or(false) {
        return Ok(Some(refusal("session_locked", "the session is locked")));
    }
    if super::hyprland::any_output_asleep().unwrap_or(false) {
        return Ok(Some(refusal(
            "compositor_dpms_off",
            "an output is in DPMS standby",
        )));
    }
    if !focused(pid, address)? {
        super::hyprland::focus_window(address)?;
        let deadline = Instant::now() + FOCUS_TIMEOUT;
        while !focused(pid, address)? {
            if Instant::now() > deadline {
                return Ok(Some(refusal(
                    "foreground_keyboard_focus",
                    "Hyprland did not give the target window focus (a layer may hold the \
                     keyboard); nothing was sent",
                )));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }
    Ok(None)
}

fn focused(pid: u32, address: u64) -> Result<bool> {
    super::hyprland::target_is_active(address, Some(pid))
}

fn linux_button(button: u32) -> Result<u32> {
    Ok(match button {
        1 => BTN_LEFT,
        2 => BTN_MIDDLE,
        3 => BTN_RIGHT,
        b if (BTN_LEFT..=0x117).contains(&b) => b,
        other => bail!("unsupported pointer button {other}"),
    })
}

fn char_keysym(c: char) -> Result<u32> {
    match c {
        '\n' => Ok(key_name_keysym("Return")?),
        '\t' => Ok(key_name_keysym("Tab")?),
        _ => {
            let keysym = unsafe { xkb::ffi::xkb_utf32_to_keysym(c as u32) };
            if keysym == 0 {
                bail!("character {c:?} has no keysym");
            }
            Ok(keysym)
        }
    }
}

fn key_name_keysym(name: &str) -> Result<u32> {
    let name = match name.to_ascii_lowercase().as_str() {
        "enter" | "return" => "Return",
        "esc" | "escape" => "Escape",
        "backspace" => "BackSpace",
        "del" | "delete" => "Delete",
        "space" => "space",
        "pageup" | "page_up" => "Prior",
        "pagedown" | "page_down" => "Next",
        "arrowup" => "Up",
        "arrowdown" => "Down",
        "arrowleft" => "Left",
        "arrowright" => "Right",
        _ => name,
    };
    let mut chars = name.chars();
    if let (Some(c), None) = (chars.next(), chars.next()) {
        return char_keysym(c);
    }
    let keysym = xkb::keysym_from_name(name, xkb::KEYSYM_CASE_INSENSITIVE).raw();
    if keysym == 0 {
        bail!("unknown key '{name}'");
    }
    Ok(keysym)
}

fn modifier(name: &str) -> Result<(&'static str, &'static str, u32)> {
    // (keysym name, xkb modifier name, modifier mask)
    Ok(match name.to_ascii_lowercase().as_str() {
        "shift" => ("Shift_L", "Shift", 1),
        "ctrl" | "control" => ("Control_L", "Control", 4),
        "alt" | "option" => ("Alt_L", "Mod1", 8),
        "super" | "logo" | "meta" | "cmd" | "win" => ("Super_L", "Mod4", 64),
        other => bail!("unsupported modifier '{other}'"),
    })
}

/// A keymap with one keycode per keysym, plus modifier keys.
fn keymap_text(keysyms: &[u32], modifiers: &[(&str, &str)]) -> String {
    let mut codes = String::new();
    let mut symbols = String::new();
    let mut code = 9;
    for keysym in keysyms {
        codes.push_str(&format!(" <K{code}> = {code};\n"));
        symbols.push_str(&format!(" key <K{code}> {{ [ 0x{keysym:x} ] }};\n"));
        code += 1;
    }
    for (name, xkb_modifier) in modifiers {
        codes.push_str(&format!(" <K{code}> = {code};\n"));
        symbols.push_str(&format!(" key <K{code}> {{ [ {name} ] }};\n"));
        symbols.push_str(&format!(" modifier_map {xkb_modifier} {{ <K{code}> }};\n"));
        code += 1;
    }
    format!(
        "xkb_keymap {{\nxkb_keycodes \"cua\" {{\n minimum = 8;\n maximum = {max};\n{codes}}};\n\
         xkb_types \"cua\" {{ include \"complete\" }};\n\
         xkb_compatibility \"cua\" {{ include \"complete\" }};\n\
         xkb_symbols \"cua\" {{\n{symbols}}};\n}};\n",
        max = (code - 1).max(9),
    )
}

fn memfd(text: &str) -> Result<File> {
    let name = CString::new("cua-driver-hyprland-keymap")?;
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.write_all(text.as_bytes())?;
    file.write_all(&[0])?;
    file.seek(SeekFrom::Start(0))?;
    Ok(file)
}

struct Keyboard {
    proxy: ZwpVirtualKeyboardV1,
    keysyms: Vec<u32>,
}

impl Keyboard {
    /// Evdev keycode (xkb keycode - 8) of `keysym` in this keymap.
    fn keycode(&self, keysym: u32) -> u32 {
        let index = self.keysyms.iter().position(|k| *k == keysym).unwrap_or(0);
        index as u32 + 1
    }
}

#[derive(Default)]
struct State {
    seats: super::primary_seat::Seats<WlSeat>,
    keyboards: Option<ZwpVirtualKeyboardManagerV1>,
    pointers: Option<ZwlrVirtualPointerManagerV1>,
}

struct Devices {
    queue: EventQueue<State>,
    state: State,
    seat: WlSeat,
    pointer: Option<ZwlrVirtualPointerV1>,
}

impl Devices {
    fn connect() -> Result<Self> {
        let conn = Connection::connect_to_env()?;
        let mut queue = conn.new_event_queue::<State>();
        let qh = queue.handle();
        conn.display().get_registry(&qh, ());
        let mut state = State::default();
        queue.roundtrip(&mut state)?;
        queue.roundtrip(&mut state)?;
        let seat = state
            .seats
            .selected()
            .context("compositor exposes no wl_seat")?;
        Ok(Self {
            queue,
            state,
            seat,
            pointer: None,
        })
    }

    fn roundtrip(&mut self) -> Result<()> {
        self.queue.roundtrip(&mut self.state)?;
        Ok(())
    }

    fn keyboard(&mut self, keysyms: &[u32]) -> Result<Keyboard> {
        self.keyboard_with(keysyms, &[])
    }

    fn keyboard_with(&mut self, keysyms: &[u32], modifiers: &[(&str, &str)]) -> Result<Keyboard> {
        let mut unique: Vec<u32> = Vec::new();
        for keysym in keysyms {
            if !unique.contains(keysym) {
                unique.push(*keysym);
            }
        }
        let manager = self
            .state
            .keyboards
            .clone()
            .context("compositor exposes no zwp_virtual_keyboard_manager_v1")?;
        let qh = self.queue.handle();
        let proxy = manager.create_virtual_keyboard(&self.seat, &qh, ());
        let text = keymap_text(&unique, modifiers);
        let file = memfd(&text)?;
        proxy.keymap(1, file.as_fd(), text.len() as u32 + 1);
        self.roundtrip()?;
        std::thread::sleep(KEYBOARD_SETTLE);
        Ok(Keyboard {
            proxy,
            keysyms: unique,
        })
    }

    fn raw_key(&mut self, keyboard: &ZwpVirtualKeyboardV1, keycode: u32, state: u32) -> Result<()> {
        keyboard.key(super::event_time_ms(), keycode, state);
        self.roundtrip()?;
        crate::interaction::pause(Duration::from_millis(2));
        Ok(())
    }

    fn type_keysyms(&mut self, keyboard: &Keyboard, keysyms: &[u32]) -> Result<()> {
        for keysym in keysyms {
            let keycode = keyboard.keycode(*keysym);
            self.raw_key(&keyboard.proxy, keycode, KEY_PRESSED)?;
            self.raw_key(&keyboard.proxy, keycode, KEY_RELEASED)?;
        }
        Ok(())
    }

    fn key(&mut self, key: &str, modifiers: &[String]) -> Result<()> {
        let keysym = key_name_keysym(key)?;
        let mods = modifiers
            .iter()
            .map(|m| modifier(m))
            .collect::<Result<Vec<_>>>()?;
        let pairs: Vec<(&str, &str)> = mods
            .iter()
            .map(|(name, xkb_mod, _)| (*name, *xkb_mod))
            .collect();
        let keyboard = self.keyboard_with(&[keysym], &pairs)?;
        // Modifier keycodes follow the single key in the keymap.
        let mut mask = 0;
        for (index, (_, _, bit)) in mods.iter().enumerate() {
            self.raw_key(&keyboard.proxy, 2 + index as u32, KEY_PRESSED)?;
            mask |= bit;
            keyboard.proxy.modifiers(mask, 0, 0, 0);
        }
        self.raw_key(&keyboard.proxy, 1, KEY_PRESSED)?;
        self.raw_key(&keyboard.proxy, 1, KEY_RELEASED)?;
        for (index, (_, _, bit)) in mods.iter().enumerate().rev() {
            self.raw_key(&keyboard.proxy, 2 + index as u32, KEY_RELEASED)?;
            mask &= !bit;
            keyboard.proxy.modifiers(mask, 0, 0, 0);
        }
        keyboard.proxy.destroy();
        self.roundtrip()
    }

    fn pointer(&mut self) -> Result<ZwlrVirtualPointerV1> {
        if let Some(pointer) = &self.pointer {
            return Ok(pointer.clone());
        }
        let manager = self
            .state
            .pointers
            .clone()
            .context("compositor exposes no zwlr_virtual_pointer_manager_v1")?;
        let qh = self.queue.handle();
        let pointer = manager.create_virtual_pointer(Some(&self.seat), &qh, ());
        self.pointer = Some(pointer.clone());
        Ok(pointer)
    }

    /// Move to window-local logical `(x, y)` of the window at `address`.
    fn move_local(&mut self, address: u64, x: f64, y: f64) -> Result<()> {
        let window = super::hyprland::window_for_address(address)
            .context("Hyprland target no longer exists")?;
        let (gx, gy) = (window.x as f64 + x, window.y as f64 + y);
        let (bx, by, bw, bh) =
            super::hyprland::pointer_space()?.context("Hyprland reports no pointer layout")?;
        let px = (gx - bx as f64).clamp(0.0, bw as f64 - 1.0);
        let py = (gy - by as f64).clamp(0.0, bh as f64 - 1.0);
        let pointer = self.pointer()?;
        pointer.motion_absolute(
            super::event_time_ms(),
            px.round() as u32,
            py.round() as u32,
            bw,
            bh,
        );
        pointer.frame();
        self.roundtrip()
    }

    fn button(&mut self, button: u32, state: ButtonState) -> Result<()> {
        let pointer = self.pointer()?;
        pointer.button(super::event_time_ms(), button, state);
        pointer.frame();
        self.roundtrip()?;
        crate::interaction::pause(Duration::from_millis(15));
        Ok(())
    }

    fn scroll(&mut self, direction: &str, amount: usize) -> Result<()> {
        let (axis, sign) = match direction {
            "up" => (Axis::VerticalScroll, -1),
            "down" => (Axis::VerticalScroll, 1),
            "left" => (Axis::HorizontalScroll, -1),
            "right" => (Axis::HorizontalScroll, 1),
            other => bail!("unsupported scroll direction '{other}'"),
        };
        let pointer = self.pointer()?;
        for _ in 0..amount.max(1) {
            pointer.axis_source(AxisSource::Wheel);
            pointer.axis_discrete(super::event_time_ms(), axis, 15.0 * sign as f64, sign);
            pointer.frame();
            self.roundtrip()?;
            crate::interaction::pause(Duration::from_millis(10));
        }
        Ok(())
    }
}

impl Drop for Devices {
    fn drop(&mut self) {
        if let Some(pointer) = self.pointer.take() {
            pointer.destroy();
            let _ = self.queue.roundtrip(&mut self.state);
        }
    }
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            if interface == WlSeat::interface().name {
                state.seats.add(registry.bind(name, version.min(7), qh, ()));
            } else if interface == ZwpVirtualKeyboardManagerV1::interface().name {
                state.keyboards = Some(registry.bind(name, version.min(1), qh, ()));
            } else if interface == ZwlrVirtualPointerManagerV1::interface().name {
                state.pointers = Some(registry.bind(name, version.min(2), qh, ()));
            }
        }
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: <WlSeat as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wayland_client::protocol::wl_seat::Event::Name { name } = event {
            state.seats.name(seat, name);
        }
    }
}

wayland_client::delegate_noop!(State: ignore ZwpVirtualKeyboardManagerV1);
wayland_client::delegate_noop!(State: ignore ZwpVirtualKeyboardV1);
wayland_client::delegate_noop!(State: ignore ZwlrVirtualPointerManagerV1);
wayland_client::delegate_noop!(State: ignore ZwlrVirtualPointerV1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keymap_lists_each_keysym_and_modifier_once() {
        let text = keymap_text(&[0xfc, 0x20ac], &[("Control_L", "Control")]);
        assert!(text.contains("<K9> = 9;"));
        assert!(text.contains("key <K9> { [ 0xfc ] };"));
        assert!(text.contains("key <K10> { [ 0x20ac ] };"));
        assert!(text.contains("modifier_map Control { <K11> };"));
        assert!(text.contains("maximum = 11;"));
    }

    /// Run against any wlroots compositor whose focused window has a text
    /// field: `WAYLAND_DISPLAY=... cargo test ... -- --ignored live_keyboard`.
    #[test]
    #[ignore = "needs a wlroots compositor with a focused text field"]
    fn live_keyboard_types_text_and_chords() {
        let mut devices = Devices::connect().unwrap();
        let type_text = |devices: &mut Devices, text: &str| {
            let keysyms: Vec<u32> = text.chars().map(|c| char_keysym(c).unwrap()).collect();
            let keyboard = devices.keyboard(&keysyms).unwrap();
            devices.type_keysyms(&keyboard, &keysyms).unwrap();
            keyboard.proxy.destroy();
        };
        type_text(&mut devices, "Zürich Äpfel yz €@ 123");
        devices.key("Return", &[]).unwrap();
        devices.key("a", &["ctrl".to_owned()]).unwrap();
        type_text(&mut devices, "Ende");
        devices.key("enter", &[]).unwrap();
    }

    #[test]
    fn buttons_map_from_x11_numbers() {
        assert_eq!(linux_button(1).unwrap(), BTN_LEFT);
        assert_eq!(linux_button(3).unwrap(), BTN_RIGHT);
        assert!(linux_button(9).is_err());
    }
}
