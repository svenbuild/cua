// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Foreground input on Hyprland without the Cua plugin.
//!
//! Keys and text go through the virtual-keyboard session niri uses
//! ([`super::niri::keyboard`]): it carries Hyprland's own keymap, so every
//! character goes out on the key the user's layout has it on (Chromium and
//! Electron read the DOM `code` from it), and characters the layout lacks go
//! on spare keys. The pointer is a `zwlr_virtual_pointer_v1` on the user's
//! seat.
//!
//! Input goes to the user's seat, so the target window is focused first and
//! focus, the session lock and DPMS are checked again before every action and
//! every key; any failed check stops the call. Points must lie inside the
//! target window, but a popup or floating window above that point still
//! receives the click: Hyprland reports no stacking for layer surfaces.
//!
//! Opt-in: `CUA_DRIVER_RS_HYPRLAND_VIRTUAL_INPUT=1`, used only while the
//! plugin's input sockets are absent.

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

use super::hyprland_input::{Action, ActionCancellation};
use super::niri::keyboard::{press_on, type_text_on, Compositor};

pub const ENV: &str = "CUA_DRIVER_RS_HYPRLAND_VIRTUAL_INPUT";

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
const FOCUS_TIMEOUT: Duration = Duration::from_millis(600);
const ROUNDTRIP_TIMEOUT: Duration = Duration::from_secs(2);

/// Whether this fallback handles foreground input right now.
pub fn enabled() -> bool {
    std::env::var(ENV).is_ok_and(|value| value == "1")
        && super::is_wayland()
        && super::hyprland::is_session()
        && !super::hyprland_input::enabled()
}

struct Hyprland;

impl Compositor for Hyprland {
    const NAME: &'static str = "Hyprland";
    fn wayland_socket() -> Result<std::os::unix::net::UnixStream> {
        super::hyprland::attested_wayland_socket()
    }
    fn keyboard_focus() -> Result<Option<u64>> {
        if super::hyprland::any_output_asleep()? {
            return Ok(None);
        }
        super::hyprland::keyboard_focus()
    }
    fn keyboard_layout() -> Result<u32> {
        super::hyprland::keyboard_layout()
    }
}

fn refusal(detail: impl Into<String>) -> Value {
    json!({
        "ok": false,
        "code": "foreground_unavailable",
        "detail": detail.into(),
        "route": "hyprland_virtual",
    })
}

/// A stop after `done` actions or keys went out, or while one was underway.
fn partial(done: usize, detail: impl Into<String>) -> Value {
    json!({
        "ok": false,
        "code": "foreground_partial_unknown",
        "detail": detail.into(),
        "delivery": {"delivered_count": done},
        "route": "hyprland_virtual",
    })
}

/// Run window-local `actions` on the window at `address` owned by `pid`.
/// `started` fires once the first input has gone out.
pub(crate) fn execute(
    pid: u32,
    address: u64,
    actions: &[Action],
    mut started: Option<tokio::sync::oneshot::Sender<()>>,
    cancellation: &ActionCancellation,
) -> Result<Value> {
    if let Err(error) = preflight(pid, address) {
        return Ok(refusal(format!("{error:#}; nothing was sent")));
    }
    let mut pointer = None;
    for (done, action) in actions.iter().enumerate() {
        if let Err(error) = cancellation.check().and_then(|()| ready(pid, address)) {
            return Ok(match done {
                0 => refusal(format!("{error:#}; nothing was sent")),
                _ => partial(done, format!("stopped after {done} actions: {error:#}")),
            });
        }
        if let Err(error) = run(action, pid, address, &mut pointer, &mut started) {
            return Ok(partial(
                done,
                format!("action {} may have gone out: {error:#}", done + 1),
            ));
        }
    }
    if let Some(started) = started.take() {
        let _ = started.send(());
    }
    Ok(json!({"ok": true, "route": "hyprland_virtual"}))
}

/// Type `text` into the window at `address` owned by `pid`.
pub(crate) fn execute_text(
    pid: u32,
    address: u64,
    text: &str,
    cancellation: &ActionCancellation,
) -> Result<Value> {
    if let Err(error) = preflight(pid, address).and_then(|()| cancellation.check()) {
        return Ok(refusal(format!("{error:#}; nothing was typed")));
    }
    Ok(match type_text_on::<Hyprland>(Some(address), text) {
        Ok(()) => json!({"ok": true, "route": "hyprland_virtual"}),
        Err(error) => keyboard_error(error),
    })
}

/// A keyboard session error: a refusal when nothing went out, else partial.
fn keyboard_error(error: anyhow::Error) -> Value {
    let detail = format!("{error:#}");
    if detail.starts_with("type_text stopped after") || detail.contains("may have gone out") {
        partial(0, detail)
    } else {
        refusal(detail)
    }
}

fn run(
    action: &Action,
    pid: u32,
    address: u64,
    slot: &mut Option<Pointer>,
    started: &mut Option<tokio::sync::oneshot::Sender<()>>,
) -> Result<()> {
    match action {
        Action::Activate => Ok(()),
        Action::Key { key, modifiers } => {
            let modifiers = modifiers
                .iter()
                .map(|m| modifier(m))
                .collect::<Result<Vec<_>>>()?;
            press_on::<Hyprland>(Some(address), &modifiers, &super::chord_keysym(key))
        }
        Action::TextKey { .. } => bail!("text goes through execute_text"),
        Action::Click {
            x,
            y,
            button,
            count,
        } => {
            let frame = Frame::of(pid, address)?;
            let button = linux_button(*button)?;
            let pointer = pointer(slot)?;
            pointer.move_to(frame.point(*x, *y)?)?;
            for _ in 0..(*count).max(1) {
                pointer.button(button, ButtonState::Pressed)?;
                pointer.button(button, ButtonState::Released)?;
            }
            Ok(())
        }
        Action::Hover { x, y } => {
            let frame = Frame::of(pid, address)?;
            pointer(slot)?.move_to(frame.point(*x, *y)?)
        }
        Action::Scroll {
            point,
            direction,
            amount,
        } => {
            let frame = Frame::of(pid, address)?;
            let (x, y) = point.unwrap_or((frame.width / 2.0, frame.height / 2.0));
            let pointer = pointer(slot)?;
            pointer.move_to(frame.point(x, y)?)?;
            pointer.scroll(direction, *amount)
        }
        Action::Drag {
            from,
            to,
            duration_ms,
        } => {
            // One frame for the whole gesture: dragging a title bar moves the
            // window, and the end point must not chase it.
            let frame = Frame::of(pid, address)?;
            let (start, end) = (frame.point(from.0, from.1)?, frame.point(to.0, to.1)?);
            let pointer = pointer(slot)?;
            pointer.move_to(start)?;
            pointer.button(BTN_LEFT, ButtonState::Pressed)?;
            if let Some(started) = started.take() {
                let _ = started.send(());
            }
            let moved = drag_path(pointer, start, end, *duration_ms);
            let released = pointer.button(BTN_LEFT, ButtonState::Released);
            moved.and(released)
        }
    }
}

/// The call's virtual pointer, made on first use.
fn pointer(slot: &mut Option<Pointer>) -> Result<&mut Pointer> {
    if slot.is_none() {
        *slot = Some(Pointer::connect()?);
    }
    Ok(slot.as_mut().expect("pointer was just connected"))
}

fn drag_path(
    pointer: &mut Pointer,
    start: (f64, f64),
    end: (f64, f64),
    duration_ms: u64,
) -> Result<()> {
    let steps = (duration_ms / 16).clamp(4, 60);
    for step in 1..=steps {
        let t = step as f64 / steps as f64;
        pointer.move_to((
            start.0 + (end.0 - start.0) * t,
            start.1 + (end.1 - start.1) * t,
        ))?;
        std::thread::sleep(Duration::from_millis(duration_ms / steps));
    }
    Ok(())
}

/// Focus the target unless it has focus, then prove it does. A lock or a
/// sleeping output refuses at once: focusing cannot change either.
fn preflight(pid: u32, address: u64) -> Result<()> {
    available()?;
    if ready(pid, address).is_ok() {
        return Ok(());
    }
    super::hyprland::focus_window(address)?;
    let deadline = Instant::now() + FOCUS_TIMEOUT;
    loop {
        match ready(pid, address) {
            Ok(()) => return Ok(()),
            Err(error) if Instant::now() > deadline => return Err(error),
            Err(_) => std::thread::sleep(Duration::from_millis(20)),
        }
    }
}

/// The session is unlocked, every output is awake and the target has
/// keyboard focus. Fails closed when any of it cannot be read.
fn ready(pid: u32, address: u64) -> Result<()> {
    available()?;
    if !super::hyprland::target_is_active(address, Some(pid))? {
        bail!("the target window does not have keyboard focus (a layer may hold the keyboard)");
    }
    Ok(())
}

/// The session is unlocked and every output is awake.
fn available() -> Result<()> {
    if super::hyprland::session_locked()? {
        bail!("the session is locked");
    }
    if super::hyprland::any_output_asleep()? {
        bail!("an output is in DPMS standby");
    }
    Ok(())
}

fn modifier(name: &str) -> Result<String> {
    Ok(match name.to_ascii_lowercase().as_str() {
        "ctrl" | "control" => "ctrl",
        "shift" => "shift",
        "alt" | "option" => "alt",
        "logo" | "super" | "meta" | "cmd" | "command" | "win" | "windows" => "logo",
        other => bail!("unsupported modifier '{other}'"),
    }
    .to_owned())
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

/// The target window's place in the pointer layout, read once.
struct Frame {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    /// Pointer layout box: origin and extent.
    space: (i32, i32, u32, u32),
}

impl Frame {
    fn of(pid: u32, address: u64) -> Result<Self> {
        let window = super::hyprland::window_for_address(address)
            .context("Hyprland target no longer exists")?;
        if window.pid != pid {
            bail!("Hyprland target belongs to a different process");
        }
        let space =
            super::hyprland::pointer_space()?.context("Hyprland reports no pointer layout")?;
        Ok(Self {
            x: window.x as f64,
            y: window.y as f64,
            width: window.width as f64,
            height: window.height as f64,
            space,
        })
    }

    /// Window-local logical `(x, y)` as a point in the layout box, refusing
    /// points outside the window.
    fn point(&self, x: f64, y: f64) -> Result<(f64, f64)> {
        if !(0.0..self.width).contains(&x) || !(0.0..self.height).contains(&y) {
            bail!(
                "point ({x:.1}, {y:.1}) is outside the {}x{} window",
                self.width,
                self.height
            );
        }
        let (bx, by, _, _) = self.space;
        Ok((self.x + x - bx as f64, self.y + y - by as f64))
    }
}

#[derive(Default)]
struct State {
    seats: super::primary_seat::Seats<WlSeat>,
    manager: Option<ZwlrVirtualPointerManagerV1>,
}

struct Pointer {
    connection: Connection,
    queue: EventQueue<State>,
    state: State,
    device: ZwlrVirtualPointerV1,
    extent: (u32, u32),
}

impl Pointer {
    fn connect() -> Result<Self> {
        let connection = Connection::from_socket(super::hyprland::attested_wayland_socket()?)
            .context("connect to Hyprland's Wayland display")?;
        let mut queue = connection.new_event_queue::<State>();
        let handle = queue.handle();
        connection.display().get_registry(&handle, ());
        let mut state = State::default();
        let deadline = Instant::now() + ROUNDTRIP_TIMEOUT;
        super::bounded_roundtrip(&connection, &mut queue, &mut state, deadline)?;
        super::bounded_roundtrip(&connection, &mut queue, &mut state, deadline)?;
        let seat = state
            .seats
            .selected()
            .context("Hyprland exposes no wl_seat")?;
        let manager = state
            .manager
            .clone()
            .context("Hyprland exposes no zwlr_virtual_pointer_manager_v1")?;
        let device = manager.create_virtual_pointer(Some(&seat), &handle, ());
        let (_, _, width, height) =
            super::hyprland::pointer_space()?.context("Hyprland reports no pointer layout")?;
        Ok(Self {
            connection,
            queue,
            state,
            device,
            extent: (width, height),
        })
    }

    fn roundtrip(&mut self) -> Result<()> {
        let deadline = Instant::now() + ROUNDTRIP_TIMEOUT;
        super::bounded_roundtrip(&self.connection, &mut self.queue, &mut self.state, deadline)
    }

    fn move_to(&mut self, (x, y): (f64, f64)) -> Result<()> {
        let (width, height) = self.extent;
        self.device.motion_absolute(
            super::event_time_ms(),
            x.round() as u32,
            y.round() as u32,
            width,
            height,
        );
        self.device.frame();
        self.roundtrip()
    }

    fn button(&mut self, button: u32, state: ButtonState) -> Result<()> {
        self.device.button(super::event_time_ms(), button, state);
        self.device.frame();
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
        for _ in 0..amount.max(1) {
            self.device.axis_source(AxisSource::Wheel);
            self.device
                .axis_discrete(super::event_time_ms(), axis, 15.0 * f64::from(sign), sign);
            self.device.frame();
            self.roundtrip()?;
            crate::interaction::pause(Duration::from_millis(10));
        }
        Ok(())
    }
}

impl Drop for Pointer {
    fn drop(&mut self) {
        self.device.destroy();
        let _ = self.roundtrip();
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
            } else if interface == ZwlrVirtualPointerManagerV1::interface().name {
                state.manager = Some(registry.bind(name, version.min(2), qh, ()));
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

wayland_client::delegate_noop!(State: ignore ZwlrVirtualPointerManagerV1);
wayland_client::delegate_noop!(State: ignore ZwlrVirtualPointerV1);
wayland_client::delegate_dispatch!(State: [wayland_client::protocol::wl_callback::WlCallback: super::Answered] => super::Answered);

#[cfg(test)]
mod tests {
    use super::*;

    fn frame() -> Frame {
        Frame {
            x: 100.0,
            y: 50.0,
            width: 200.0,
            height: 100.0,
            space: (-20, 0, 3000, 1080),
        }
    }

    #[test]
    fn points_map_into_the_layout_box() {
        assert_eq!(frame().point(10.0, 20.0).unwrap(), (130.0, 70.0));
    }

    #[test]
    fn points_outside_the_window_are_refused() {
        assert!(frame().point(200.0, 10.0).is_err());
        assert!(frame().point(-1.0, 10.0).is_err());
        assert!(frame().point(10.0, 100.0).is_err());
    }

    /// Any wlroots compositor, trusting that its focused window is the target.
    struct Focused;

    impl Compositor for Focused {
        const NAME: &'static str = "test compositor";
        fn wayland_socket() -> Result<std::os::unix::net::UnixStream> {
            super::super::compositor_peer::wayland_socket_with_timeout(ROUNDTRIP_TIMEOUT)
        }
        fn keyboard_focus() -> Result<Option<u64>> {
            Ok(Some(1))
        }
        fn keyboard_layout() -> Result<u32> {
            Ok(0)
        }
    }

    /// Run against a wlroots compositor with a real keyboard layout whose
    /// focused window has a text field:
    /// `WAYLAND_DISPLAY=... cargo test ... -- --ignored live_session`.
    /// "/" and "!" open the strings: on evdev code 1 Chromium drops them.
    #[test]
    #[ignore = "needs a wlroots compositor with a focused text field"]
    fn live_session_types_text_and_chords() {
        type_text_on::<Focused>(Some(1), "/help Zürich Äpfel yz €@ 123\n").unwrap();
        press_on::<Focused>(Some(1), &["ctrl".to_owned()], "a").unwrap();
        type_text_on::<Focused>(Some(1), "!Ende\n").unwrap();
    }

    #[test]
    fn buttons_map_from_x11_numbers() {
        assert_eq!(linux_button(1).unwrap(), BTN_LEFT);
        assert_eq!(linux_button(3).unwrap(), BTN_RIGHT);
        assert!(linux_button(9).is_err());
    }

    #[test]
    fn modifiers_normalise_to_keyboard_session_names() {
        assert_eq!(modifier("Control").unwrap(), "ctrl");
        assert_eq!(modifier("super").unwrap(), "logo");
        assert!(modifier("hyper").is_err());
    }

    #[test]
    fn keyboard_errors_after_output_are_partial() {
        let partial = keyboard_error(anyhow::anyhow!("type_text stopped after 2 of 5 characters"));
        assert_eq!(partial["code"], "foreground_partial_unknown");
        let refused = keyboard_error(anyhow::anyhow!("foreground_unavailable: no window"));
        assert_eq!(refused["code"], "foreground_unavailable");
    }
}
