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
use super::niri::keyboard::{call_budget, press_on, type_text_on, Compositor};
use crate::input::foreground::{error_code, CODE_UNAVAILABLE};

pub const ENV: &str = "CUA_DRIVER_RS_HYPRLAND_VIRTUAL_INPUT";

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
const FOCUS_TIMEOUT: Duration = Duration::from_millis(600);
const ROUNDTRIP_TIMEOUT: Duration = Duration::from_secs(2);
/// Time a layer over the point gets to react to the pointer arriving (a
/// panel that slides in or raises itself on hover) before it is judged.
const LAYER_SETTLE: Duration = Duration::from_millis(200);
/// Side of the square compared when a layer surface may cover a point.
const PATCH: u32 = 7;
/// Largest mean RGB difference, per channel, of a patch still seen as the
/// target's own pixels (compression and blending noise).
const MAX_PATCH_DIFFERENCE: f64 = 12.0;
/// Budget of a pointer call before its own gesture time.
const POINTER_BUDGET: Duration = Duration::from_secs(10);
/// Time a call keeps after its keyboard session's deadline to report.
const REPORT_MARGIN: Duration = Duration::from_secs(2);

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
    if let Err(error) = cancellation.check().and_then(|()| preflight(pid, address)) {
        return Ok(refusal(format!("{error:#}; nothing was sent")));
    }
    let gestures: u64 = actions
        .iter()
        .map(|action| match action {
            Action::Drag { duration_ms, .. } => *duration_ms,
            _ => 0,
        })
        .sum();
    let _action = BoundAction::new(
        POINTER_BUDGET + Duration::from_millis(gestures),
        cancellation,
    );
    let mut pointer: Option<Pointer> = None;
    for (done, action) in actions.iter().enumerate() {
        if let Err(error) = cancellation.check().and_then(|()| ready(pid, address)) {
            return Ok(match done {
                0 => refusal(format!("{error:#}; nothing was sent")),
                _ => partial(done, format!("stopped after {done} actions: {error:#}")),
            });
        }
        let events = pointer.as_ref().map_or(0, |pointer| pointer.events);
        if let Err(error) = run(action, pid, address, &mut pointer, &mut started) {
            // A coded error means nothing went out only if this action sent
            // no pointer event either; a key press reports its own.
            let sent = pointer.as_ref().map_or(0, |pointer| pointer.events) != events;
            return Ok(match (done, error_code(&error), sent) {
                (0, Some(_), false) => refusal(format!("{error:#}")),
                _ => partial(
                    done,
                    format!("action {} may have gone out: {error:#}", done + 1),
                ),
            });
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
    if let Err(error) = cancellation.check().and_then(|()| preflight(pid, address)) {
        return Ok(refusal(format!("{error:#}; nothing was typed")));
    }
    let budget = call_budget(text.chars().count()) + REPORT_MARGIN;
    let _action = BoundAction::new(budget, cancellation);
    Ok(match type_text_on::<Hyprland>(Some(address), text) {
        Ok(()) => json!({"ok": true, "route": "hyprland_virtual"}),
        Err(error) => keyboard_error(error),
    })
}

/// A keyboard session error: a refusal when it carries the code that means
/// nothing went out (the keyboard session's own rule), else partial.
fn keyboard_error(error: anyhow::Error) -> Value {
    let detail = format!("{error:#}");
    if error_code(&error).is_some() {
        refusal(detail)
    } else {
        partial(typed_count(&detail), detail)
    }
}

/// The characters a keyboard session error says went out.
fn typed_count(detail: &str) -> usize {
    ["type_text stopped after ", "typed all "]
        .iter()
        .find_map(|prefix| detail.strip_prefix(prefix))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|count| count.parse().ok())
        .unwrap_or(0)
}

/// An error raised before anything was sent.
fn unsent(detail: impl std::fmt::Display) -> anyhow::Error {
    anyhow::anyhow!("{CODE_UNAVAILABLE}: {detail:#}")
}

/// An input action bound to this thread for `budget` and abandoned the
/// moment the call's cancellation fires: the keyboard session and pointer
/// sends stop with the call instead of typing on after it.
struct BoundAction(#[allow(dead_code)] crate::input::action::Bound);

impl BoundAction {
    fn new(budget: Duration, cancellation: &ActionCancellation) -> Self {
        let action = crate::input::action::Action::new(budget);
        cancellation.abandon_on_cancel(action.clone());
        Self(crate::input::action::bind(action))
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
                .collect::<Result<Vec<_>>>()
                .map_err(unsent)?;
            press_on::<Hyprland>(Some(address), &modifiers, &super::chord_keysym(key))
        }
        Action::TextKey { .. } => Err(unsent("text goes through execute_text")),
        Action::Click {
            x,
            y,
            button,
            count,
        } => {
            let frame = Frame::of(pid, address)?;
            let point = frame.point(*x, *y)?;
            no_window_over(address, &frame, point)?;
            let button = linux_button(*button).map_err(unsent)?;
            let pointer = pointer(slot)?;
            pointer.move_to(point)?;
            // Motion (hover can open a layer) and each click can move focus
            // or cover the point.
            let layers = unobstructed(pid, address, &frame, point)?;
            for _ in 0..(*count).max(1) {
                still_clear(pid, address, &frame, point, &layers)?;
                let pressed = pointer.press(button);
                let released = pointer.release(button);
                pressed.and(released)?;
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
            let target = frame.point(x, y)?;
            no_window_over(address, &frame, target)?;
            let pointer = pointer(slot)?;
            pointer.move_to(target)?;
            let layers = unobstructed(pid, address, &frame, target)?;
            pointer.scroll(direction, *amount, || {
                still_clear(pid, address, &frame, target, &layers)
            })
        }
        Action::Drag {
            from,
            to,
            duration_ms,
        } => {
            // One frame for the whole gesture: dragging a title bar moves the
            // window, and the end point must not chase it. The end point is
            // not checked for covers: the press grab keeps the motion at the
            // target, but a drag-and-drop drop goes to the surface under it.
            let frame = Frame::of(pid, address)?;
            let (start, end) = (frame.point(from.0, from.1)?, frame.point(to.0, to.1)?);
            no_window_over(address, &frame, start)?;
            let pointer = pointer(slot)?;
            pointer.move_to(start)?;
            let layers = unobstructed(pid, address, &frame, start)?;
            still_clear(pid, address, &frame, start, &layers)?;
            let moved = pointer.press(BTN_LEFT).and_then(|()| {
                if let Some(started) = started.take() {
                    let _ = started.send(());
                }
                drag_path(pointer, start, end, *duration_ms)
            });
            let released = pointer.release(BTN_LEFT);
            moved.and(released)
        }
    }
}

/// Layer surfaces over a point, as Hyprland reported them.
type Layers = Vec<super::hyprland::CoveringLayer>;

/// The global logical point of the layout-box `point`.
fn global(frame: &Frame, point: (f64, f64)) -> (f64, f64) {
    let (bx, by, _, _) = frame.space;
    (point.0 + f64::from(bx), point.1 + f64::from(by))
}

/// Refuse when the window list shows a window over the layout-box `point`,
/// or the target is gone or no longer holds it.
fn no_window_over(address: u64, frame: &Frame, point: (f64, f64)) -> Result<()> {
    match super::hyprland::occluding_window(address, global(frame, point)).map_err(unsent)? {
        Some(window) => Err(unsent(format!("{window} lies over the point"))),
        None => Ok(()),
    }
}

/// The full check, run once the pointer is at the layout-box `point`:
/// no window over it, and for any top or overlay layer surface over it the
/// screen there shows the target's own pixels (the backup check, since
/// Hyprland reports no layer input regions). Returns the layers it cleared.
fn unobstructed(pid: u32, address: u64, frame: &Frame, point: (f64, f64)) -> Result<Layers> {
    no_window_over(address, frame, point)?;
    let global = global(frame, point);
    if super::hyprland::covering_layers(global)
        .map_err(unsent)?
        .is_empty()
    {
        return Ok(Vec::new());
    }
    std::thread::sleep(LAYER_SETTLE);
    no_window_over(address, frame, point)?;
    let layers = super::hyprland::covering_layers(global).map_err(unsent)?;
    let Some(first) = layers.first() else {
        return Ok(layers);
    };
    let layer = &first.namespace;
    // The patch must lie under every covering layer to show what covers it.
    let rect = layers
        .iter()
        .map(|layer| layer.rect)
        .reduce(|[ax, ay, aw, ah], [bx, by, bw, bh]| {
            let (x, y) = (ax.max(bx), ay.max(by));
            [x, y, (ax + aw).min(bx + bw) - x, (ay + ah).min(by + bh) - y]
        })
        .expect("at least one layer");
    for attempt in 0..2 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_millis(60));
        }
        match pixels_match(pid, address, frame, global, rect).map_err(unsent)? {
            Some(true) => return Ok(layers),
            Some(false) => {}
            None => {
                return Err(unsent(format!(
                    "the \"{layer}\" layer may cover the point, and the target is translucent \
                     there, so its pixels cannot tell"
                )))
            }
        }
    }
    Err(unsent(format!("the \"{layer}\" layer covers the point")))
}

/// The quick check right before each press or wheel detent: the target has
/// focus, no window lies over the point, the same layers do as when it was
/// cleared, and the pointer is still there (the user did not move it).
fn still_clear(
    pid: u32,
    address: u64,
    frame: &Frame,
    point: (f64, f64),
    layers: &Layers,
) -> Result<()> {
    ready(pid, address)?;
    no_window_over(address, frame, point)?;
    let global = global(frame, point);
    if super::hyprland::covering_layers(global).map_err(unsent)? != *layers {
        return Err(unsent("the layers over the point changed"));
    }
    let (x, y) = super::hyprland::cursor_position().map_err(unsent)?;
    if (x - global.0).abs() > 0.5 || (y - global.1).abs() > 0.5 {
        return Err(unsent("the pointer moved away from the point"));
    }
    Ok(())
}

/// Whether the screen shows the target's own pixels at the global `point`,
/// or `None` when the target has no opaque pixel there to tell by.
fn pixels_match(
    pid: u32,
    address: u64,
    frame: &Frame,
    point: (f64, f64),
    layer: [f64; 4],
) -> Result<Option<bool>> {
    let [lx, ly, lw, lh] = layer;
    let x = patch_span(point.0, (frame.x, frame.x + frame.width), (lx, lx + lw));
    let y = patch_span(point.1, (frame.y, frame.y + frame.height), (ly, ly + lh));
    let window = super::hyprland::capture(address, Some(pid))?;
    let window = image::RgbaImage::from_raw(window.width, window.height, window.rgba)
        .context("the window capture has the wrong size")?;
    let screen = super::hyprland::capture_region(x.0 as i64, y.0 as i64, x.1, y.1)?;
    let corner = ((x.0 - frame.x) as u32, (y.0 - frame.y) as u32);
    let at = ((point.0 - x.0) as u32, (point.1 - y.0) as u32);
    Ok(patch_difference(&window, corner, &screen, at).map(|d| d <= MAX_PATCH_DIFFERENCE))
}

/// Start and length on one axis of the patch compared at `at`: it ends at
/// the point, so it holds the point itself while an agent cursor drawn with
/// its tip there stays out of the rest, and it lies inside both the window
/// and the layer, so it shows what covers the point.
fn patch_span(at: f64, window: (f64, f64), layer: (f64, f64)) -> (f64, u32) {
    let (low, high) = (window.0.max(layer.0), window.1.min(layer.1));
    let length = (high - low).clamp(1.0, f64::from(PATCH));
    let start = (at - length + 1.0).clamp(low, (high - length).max(low));
    (start, length as u32)
}

/// Mean RGB difference per channel between `screen` and the same-sized
/// patch of `window` at `corner`, over the window's opaque pixels only: a
/// translucent one shows blended with what lies behind it. `None` when the
/// window pixel at `at` (the point, within the patch) is not opaque, so the
/// point itself cannot be judged.
fn patch_difference(
    window: &image::RgbaImage,
    corner: (u32, u32),
    screen: &image::RgbaImage,
    at: (u32, u32),
) -> Option<f64> {
    if window.get_pixel_checked(corner.0 + at.0, corner.1 + at.1)?[3] < u8::MAX {
        return None;
    }
    let mut total = 0.0;
    let mut count = 0.0;
    for (x, y, pixel) in screen.enumerate_pixels() {
        let Some(own) = window.get_pixel_checked(corner.0 + x, corner.1 + y) else {
            continue;
        };
        if own[3] < u8::MAX {
            continue;
        }
        for channel in 0..3 {
            total += f64::from(own[channel].abs_diff(pixel[channel]));
            count += 1.0;
        }
    }
    (count > 0.0).then(|| total / count)
}

/// The call's virtual pointer, made on first use.
fn pointer(slot: &mut Option<Pointer>) -> Result<&mut Pointer> {
    if slot.is_none() {
        *slot = Some(Pointer::connect().map_err(unsent)?);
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
    // Focus only a target proven to be `pid`'s and merely unfocused: any
    // other failed check refuses as it is.
    if focused(pid, address)? {
        return Ok(());
    }
    super::hyprland::focus_window(address)?;
    let deadline = Instant::now() + FOCUS_TIMEOUT;
    while !focused(pid, address)? {
        if Instant::now() > deadline {
            bail!("Hyprland did not give the target window keyboard focus");
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

/// Whether the target has keyboard focus in an unlocked, awake session.
/// Fails when the session is locked or asleep, the window is gone or not
/// `pid`'s, or any of it cannot be read.
fn focused(pid: u32, address: u64) -> Result<bool> {
    available()?;
    super::hyprland::target_is_active(address, Some(pid))
}

/// [`focused`], failing when the target lost focus.
fn ready(pid: u32, address: u64) -> Result<()> {
    if !focused(pid, address)? {
        bail!("the target window lost keyboard focus");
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
            .ok_or_else(|| unsent("Hyprland target no longer exists"))?;
        if window.pid != pid {
            return Err(unsent("Hyprland target belongs to a different process"));
        }
        let space = super::hyprland::pointer_space()
            .map_err(unsent)?
            .ok_or_else(|| unsent("Hyprland reports no pointer layout"))?;
        Ok(Self {
            x: window.x as f64,
            y: window.y as f64,
            width: window.width as f64,
            height: window.height as f64,
            space,
        })
    }

    /// Window-local logical `(x, y)` as a whole-pixel point in the layout
    /// box, refusing points that round outside the window or the box.
    fn point(&self, x: f64, y: f64) -> Result<(f64, f64)> {
        let (bx, by, bw, bh) = self.space;
        let (px, py) = (
            (self.x + x - f64::from(bx)).round(),
            (self.y + y - f64::from(by)).round(),
        );
        let (lx, ly) = (px + f64::from(bx) - self.x, py + f64::from(by) - self.y);
        if !(0.0..self.width).contains(&lx)
            || !(0.0..self.height).contains(&ly)
            || !(0.0..f64::from(bw)).contains(&px)
            || !(0.0..f64::from(bh)).contains(&py)
        {
            return Err(unsent(format!(
                "point ({x:.1}, {y:.1}) is outside the {}x{} window",
                self.width, self.height
            )));
        }
        Ok((px, py))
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
    /// Buttons pressed and not yet released, released on drop.
    held: Vec<u32>,
    /// Button and wheel events handed to the compositor, so a caller can
    /// tell whether a failed action did anything. Motion alone presses
    /// nothing in the target.
    events: usize,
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
            held: Vec::new(),
            events: 0,
        })
    }

    fn roundtrip(&mut self) -> Result<()> {
        let deadline = Instant::now() + ROUNDTRIP_TIMEOUT;
        super::bounded_roundtrip(&self.connection, &mut self.queue, &mut self.state, deadline)
    }

    fn move_to(&mut self, (x, y): (f64, f64)) -> Result<()> {
        let (width, height) = self.extent;
        let device = &self.device;
        crate::input::action::admit(|| {
            device.motion_absolute(super::event_time_ms(), x as u32, y as u32, width, height);
            device.frame();
        })?;
        self.roundtrip()
    }

    /// Press `button` while the call is live. It counts as held from the
    /// moment it is handed to the compositor.
    fn press(&mut self, button: u32) -> Result<()> {
        let (device, held) = (&self.device, &mut self.held);
        crate::input::action::admit(|| {
            held.push(button);
            device.button(super::event_time_ms(), button, ButtonState::Pressed);
            device.frame();
        })?;
        self.events += 1;
        self.settle()
    }

    /// Release `button` if this pointer holds it. Cleanup: it goes out even
    /// after the call ended.
    fn release(&mut self, button: u32) -> Result<()> {
        if !self.held.contains(&button) {
            return Ok(());
        }
        self.device
            .button(super::event_time_ms(), button, ButtonState::Released);
        self.device.frame();
        self.held.retain(|held| *held != button);
        self.events += 1;
        self.settle()
    }

    fn settle(&mut self) -> Result<()> {
        self.roundtrip()?;
        crate::interaction::pause(Duration::from_millis(15));
        Ok(())
    }

    /// Scroll `amount` wheel detents, each only once `still_ready` admits it.
    fn scroll(
        &mut self,
        direction: &str,
        amount: usize,
        still_ready: impl Fn() -> Result<()>,
    ) -> Result<()> {
        let (axis, sign) = match direction {
            "up" => (Axis::VerticalScroll, -1),
            "down" => (Axis::VerticalScroll, 1),
            "left" => (Axis::HorizontalScroll, -1),
            "right" => (Axis::HorizontalScroll, 1),
            other => bail!("unsupported scroll direction '{other}'"),
        };
        for _ in 0..amount.max(1) {
            still_ready()?;
            let device = &self.device;
            crate::input::action::admit(|| {
                device.axis_source(AxisSource::Wheel);
                device.axis_discrete(super::event_time_ms(), axis, 15.0 * f64::from(sign), sign);
                device.frame();
            })?;
            self.events += 1;
            self.roundtrip()?;
            crate::interaction::pause(Duration::from_millis(10));
        }
        Ok(())
    }
}

impl Drop for Pointer {
    fn drop(&mut self) {
        for button in std::mem::take(&mut self.held) {
            self.device
                .button(super::event_time_ms(), button, ButtonState::Released);
            self.device.frame();
        }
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
        assert_eq!(frame().point(10.4, 20.6).unwrap(), (130.0, 71.0));
    }

    #[test]
    fn points_outside_the_window_are_refused() {
        assert!(frame().point(200.0, 10.0).is_err());
        assert!(frame().point(-1.0, 10.0).is_err());
        assert!(frame().point(10.0, 100.0).is_err());
        // 199.8 rounds onto the window's right edge, which is outside it.
        assert!(frame().point(199.8, 10.0).is_err());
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
    fn cancelling_abandons_bound_actions_at_once() {
        let (guard, cancellation) = ActionCancellation::invocation();
        let action = crate::input::action::Action::new(Duration::from_secs(60));
        cancellation.abandon_on_cancel(action.clone());
        assert!(!action.is_abandoned());
        drop(guard);
        assert!(action.is_abandoned());
        let late = crate::input::action::Action::new(Duration::from_secs(60));
        cancellation.abandon_on_cancel(late.clone());
        assert!(late.is_abandoned());
    }

    #[test]
    fn patches_match_only_the_targets_own_pixels() {
        let window =
            image::RgbaImage::from_fn(20, 20, |x, _| image::Rgba([x as u8 * 10, 0, 0, 255]));
        let same = image::RgbaImage::from_fn(PATCH, PATCH, |x, _| {
            image::Rgba([(x as u8 + 5) * 10, 0, 0, 255])
        });
        assert_eq!(patch_difference(&window, (5, 5), &same, (0, 0)), Some(0.0));
        let covered = image::RgbaImage::from_pixel(PATCH, PATCH, image::Rgba([200, 200, 200, 255]));
        assert!(
            patch_difference(&window, (5, 5), &covered, (0, 0)).unwrap() > MAX_PATCH_DIFFERENCE
        );
        let translucent = image::RgbaImage::from_pixel(20, 20, image::Rgba([0, 0, 0, 200]));
        assert_eq!(
            patch_difference(&translucent, (5, 5), &covered, (0, 0)),
            None
        );
    }

    #[test]
    fn a_translucent_point_cannot_be_judged() {
        let mut window = image::RgbaImage::from_pixel(20, 20, image::Rgba([10, 10, 10, 255]));
        window.put_pixel(11, 11, image::Rgba([10, 10, 10, 128]));
        let screen = image::RgbaImage::from_pixel(PATCH, PATCH, image::Rgba([10, 10, 10, 255]));
        assert_eq!(patch_difference(&window, (5, 5), &screen, (6, 6)), None);
        assert_eq!(
            patch_difference(&window, (5, 5), &screen, (0, 0)),
            Some(0.0)
        );
    }

    #[test]
    fn patches_end_at_the_point_inside_window_and_layer() {
        // Free space: the 7 pixels up to and including the point.
        assert_eq!(
            patch_span(100.0, (0.0, 800.0), (0.0, 1920.0)),
            (94.0, PATCH)
        );
        // A layer starting at the point: the patch moves into it.
        assert_eq!(
            patch_span(300.0, (0.0, 800.0), (300.0, 1120.0)),
            (300.0, PATCH)
        );
        // A window edge 3 pixels away: the patch stays inside the window.
        assert_eq!(patch_span(2.0, (0.0, 800.0), (0.0, 1920.0)), (0.0, PATCH));
        // A 3 pixel wide overlap: the patch shrinks to it.
        assert_eq!(patch_span(798.0, (0.0, 800.0), (797.0, 1000.0)), (797.0, 3));
    }

    /// Moves the real pointer on a live Hyprland session:
    /// `cargo test ... -- --ignored live_pointer_lands`.
    #[test]
    #[ignore = "moves the pointer of a live Hyprland session"]
    fn live_pointer_lands_on_the_layout_point() {
        let (bx, by, bw, bh) = super::super::hyprland::pointer_space().unwrap().unwrap();
        let mut pointer = Pointer::connect().unwrap();
        for (x, y) in [
            (2640.0, 540.0),
            (1700.0, 100.0),
            (4000.0, 900.0),
            (100.0, 100.0),
        ] {
            pointer
                .move_to((x - f64::from(bx), y - f64::from(by)))
                .unwrap();
            std::thread::sleep(Duration::from_millis(50));
            let at = super::super::hyprland::cursor_position().unwrap();
            eprintln!("asked ({x}, {y}) in box {bx},{by} {bw}x{bh}: cursor at {at:?}");
        }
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
        assert_eq!(partial["delivery"]["delivered_count"], 2);
        let restored = keyboard_error(anyhow::anyhow!(
            "typed all 5 characters, but could not put the compositor's keymap back"
        ));
        assert_eq!(restored["code"], "foreground_partial_unknown");
        assert_eq!(restored["delivery"]["delivered_count"], 5);
        let refused = keyboard_error(anyhow::anyhow!("foreground_unavailable: no window"));
        assert_eq!(refused["code"], "foreground_unavailable");
    }
}
