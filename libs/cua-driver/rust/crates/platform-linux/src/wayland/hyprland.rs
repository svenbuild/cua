// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Read-only Hyprland identity and geometry, adapted from #3052.
//!
//! Native IDs are full compositor addresses, never title matches or truncated
//! protocol object IDs. IPC and capture must belong to the same compositor.

use anyhow::{bail, Context, Result};
use cua_driver_core::image_utils::RgbaFrame;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use super::compositor_peer::{peer_pid, wayland_connection_with_timeout};

const QUERY_TIMEOUT: Duration = Duration::from_secs(1);
const QUERY_TOTAL_TIMEOUT: Duration = Duration::from_secs(3);
const QUERY_RETRY_BACKOFF: Duration = Duration::from_millis(50);
const QUERY_MAX_ATTEMPTS: usize = 2;
const MAX_REPLY_BYTES: usize = 4 * 1024 * 1024;
const MAX_LOGICAL_PIXELS: u64 = 64 * 1024 * 1024;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
struct Workspace {
    /// Hyprland 0.57.0 omits `id` from an unused `specialWorkspace`
    /// (`{"address":"","type":"","name":""}`), which used to fail the whole
    /// `j/monitors` reply. An absent id reads as 0, the value the visible-set
    /// filter already treats as "not a live workspace".
    #[serde(default)]
    id: i64,
}

#[derive(Clone, Debug, Deserialize)]
struct Client {
    address: String,
    mapped: bool,
    hidden: bool,
    pid: i64,
    title: String,
    class: String,
    at: [i32; 2],
    size: [i32; 2],
    workspace: Workspace,
    /// Id of the output the client is on (`j/monitors` `id`).
    #[serde(default)]
    monitor: Option<i64>,
    /// Absent on compositors that do not report it; never read as native.
    #[serde(default)]
    xwayland: Option<bool>,
    /// 0 is the focused client; larger is longer ago. Absent on old builds,
    /// read as -1, Hyprland's own "not in the focus history".
    #[serde(rename = "focusHistoryID", default = "not_in_focus_history")]
    focus_history: i64,
}

#[derive(Deserialize)]
struct Monitor {
    #[serde(rename = "activeWorkspace")]
    active_workspace: Workspace,
    #[serde(rename = "specialWorkspace")]
    special_workspace: Workspace,
    /// A monitor in DPMS standby still owns its workspaces, but nothing on it
    /// is visible to the user.
    #[serde(rename = "dpmsStatus", default = "powered_by_default")]
    dpms_status: bool,
}

#[derive(Clone, Debug, Deserialize)]
struct DisplayMonitor {
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    name: String,
    width: u32,
    height: u32,
    scale: f64,
    x: i32,
    y: i32,
    transform: u32,
    #[serde(default)]
    disabled: bool,
    #[serde(rename = "dpmsStatus", default = "powered_by_default")]
    dpms_status: bool,
    /// Name of the output this one mirrors, or `"none"`.
    #[serde(rename = "mirrorOf", default)]
    mirror_of: String,
}

fn powered_by_default() -> bool {
    true
}

fn not_in_focus_history() -> i64 {
    -1
}

impl DisplayMonitor {
    /// A mirror repeats another output's content and has no area of its own
    /// in the layout.
    fn in_layout(&self) -> bool {
        !self.disabled && matches!(self.mirror_of.as_str(), "" | "none")
    }

    /// In the layout and not in DPMS standby: the user can actually see it.
    fn powered(&self) -> bool {
        self.in_layout() && self.dpms_status
    }

    /// The output mode divided by its scale, rounded as Hyprland rounds its
    /// logical monitor size. Window geometry and the layout use this size.
    /// Hyprland reports the mode in the panel's native orientation; quarter
    /// turns (wl_output transforms 1 and 3) swap the logical axes, and flipped
    /// transforms (4-7) are refused.
    fn logical_size(&self) -> Result<(u32, u32)> {
        if !self.scale.is_finite() || self.scale <= 0.0 {
            bail!("invalid Hyprland display scale");
        }
        if self.transform > 3 {
            bail!("Hyprland display identity requires unflipped outputs");
        }
        if !valid_dimensions(self.width, self.height) {
            bail!("invalid Hyprland display dimensions");
        }
        let (width, height) = super::logical_output_size((self.width, self.height), self.transform);
        let logical_width = (f64::from(width) / self.scale).round();
        let logical_height = (f64::from(height) / self.scale).round();
        if !logical_width.is_finite()
            || !logical_height.is_finite()
            || logical_width < 1.0
            || logical_height < 1.0
            || logical_width > f64::from(u32::MAX)
            || logical_height > f64::from(u32::MAX)
        {
            bail!("invalid Hyprland logical display dimensions");
        }
        let (logical_width, logical_height) = (logical_width as u32, logical_height as u32);
        if !valid_dimensions(logical_width, logical_height) {
            bail!("invalid Hyprland logical display dimensions");
        }
        Ok((logical_width, logical_height))
    }
}

/// One output's logical rectangle in Hyprland layout coordinates.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrameOutput {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// The desktop action frame: the bounding box of every powered output
/// (enabled and not in DPMS standby), in logical Hyprland layout coordinates.
/// Desktop-scope screenshots, sizes and actions all use this frame, with
/// frame pixel (0, 0) at layout point (`x`, `y`). It is re-derived from the
/// compositor on every call, so monitors turned on or off take effect
/// immediately.
#[derive(Clone, Debug, PartialEq)]
pub struct DesktopFrame {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// Output scale reported with the frame: the largest scale among its
    /// outputs, so a single output reports its own scale.
    pub scale: f64,
    pub outputs: Vec<FrameOutput>,
}

impl DesktopFrame {
    pub fn to_layout(&self, x: i32, y: i32) -> (i32, i32) {
        (self.x.saturating_add(x), self.y.saturating_add(y))
    }

    pub fn from_layout(&self, x: i32, y: i32) -> (i32, i32) {
        (x.saturating_sub(self.x), y.saturating_sub(self.y))
    }

    /// Whether a layout point lies on one of the frame's outputs. With
    /// several outputs the frame's bounding box can include gaps and outputs
    /// in standby, where the compositor would move the pointer to some other
    /// output edge instead of the point the caller saw.
    pub fn output_contains_layout(&self, x: i32, y: i32) -> bool {
        self.outputs.iter().any(|o| {
            let (x, y) = (i64::from(x), i64::from(y));
            x >= i64::from(o.x)
                && y >= i64::from(o.y)
                && x < i64::from(o.x) + i64::from(o.width)
                && y < i64::from(o.y) + i64::from(o.height)
        })
    }

    /// Move window geometry from layout coordinates into this frame, so it
    /// shares an origin with a screenshot of the frame. A window with no
    /// geometry (the compositor did not report one) has nothing to move.
    pub fn rebase_windows(&self, windows: &mut [crate::x11::WindowInfo]) {
        for window in windows.iter_mut().filter(|w| w.width > 0 && w.height > 0) {
            (window.x, window.y) = self.from_layout(window.x, window.y);
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Window {
    pub address: u64,
    pub pid: u32,
    pub title: String,
    pub app_id: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub workspace: i64,
    /// Id of the output Hyprland puts the window on, when it reports one.
    pub monitor: Option<i64>,
    pub visible: bool,
    /// `Some(true)` for XWayland, `Some(false)` for native Wayland, `None`
    /// when the compositor did not report the flag.
    pub xwayland: Option<bool>,
    hidden: bool,
    /// Focus recency (0 = focused); the closest thing to z-order Hyprland
    /// exposes.
    pub focus_order: i64,
}

pub fn is_session() -> bool {
    crate::desktop::desktop().compositor() == Some(crate::desktop::Compositor::Hyprland)
}

fn ipc_path() -> Result<PathBuf> {
    let runtime = std::env::var_os("XDG_RUNTIME_DIR").context("missing XDG_RUNTIME_DIR")?;
    let signature = std::env::var("HYPRLAND_INSTANCE_SIGNATURE")
        .context("missing HYPRLAND_INSTANCE_SIGNATURE")?;
    if signature.is_empty()
        || !signature
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    {
        bail!("invalid Hyprland instance signature");
    }
    let runtime = PathBuf::from(runtime);
    if !runtime.is_absolute() {
        bail!("XDG_RUNTIME_DIR must be absolute");
    }
    Ok(runtime.join("hypr").join(signature).join(".socket.sock"))
}

fn ipc_connection() -> Result<UnixStream> {
    ipc_connection_with_timeout(action_capped(QUERY_TIMEOUT)?)
}

fn ipc_connection_with_timeout(timeout: Duration) -> Result<UnixStream> {
    let socket = socket2::Socket::new(socket2::Domain::UNIX, socket2::Type::STREAM, None)?;
    socket.connect_timeout(&socket2::SockAddr::unix(ipc_path()?)?, timeout)?;
    Ok(socket.into())
}

/// Bound the socket connection as well as protocol dispatch. Inherited
/// WAYLAND_SOCKET descriptors are deliberately unsupported here: this adapter
/// opens independent, attested connections for each observation.
pub(super) fn wayland_connection() -> Result<wayland_client::Connection> {
    wayland_connection_with_timeout(action_capped(QUERY_TIMEOUT)?)
}

/// Bind the Wayland connection to the IPC compositor before accepting pixels.
pub(super) fn verify_capture_peer(connection: &wayland_client::Connection) -> Result<()> {
    let ipc = ipc_connection()?;
    if peer_pid(ipc.as_raw_fd())? != peer_pid(connection.backend().poll_fd().as_raw_fd())? {
        bail!("Hyprland IPC and WAYLAND_DISPLAY name different compositor processes");
    }
    Ok(())
}

fn query<T: serde::de::DeserializeOwned>(command: &str) -> Result<T> {
    serde_json::from_slice(&query_bytes(command)?).context("invalid Hyprland IPC JSON")
}

/// Several observations of one moment, in one request: Hyprland answers
/// `[[BATCH]]a;b` with both replies, one after the other.
fn query_batch(commands: &[&str]) -> Result<Replies> {
    let bytes = query_bytes(&format!("{BATCH}{}", commands.join(";")))?;
    Ok(Replies { bytes, read: 0 })
}

/// The replies to a batch, read in the order of its commands.
struct Replies {
    bytes: Vec<u8>,
    read: usize,
}

impl Replies {
    /// The next reply, parsed as [`query`] would parse it alone.
    fn next<T: serde::de::DeserializeOwned>(&mut self) -> Result<T> {
        let mut replies =
            serde_json::Deserializer::from_slice(&self.bytes[self.read..]).into_iter();
        let reply = replies
            .next()
            .context("Hyprland left a batched IPC request unanswered")?
            .context("invalid Hyprland IPC JSON")?;
        self.read += replies.byte_offset();
        Ok(reply)
    }

    /// Fails when Hyprland answered more than was read.
    fn end(self) -> Result<()> {
        if !self.bytes[self.read..].trim_ascii().is_empty() {
            bail!("Hyprland answered a batched IPC request with more than its replies");
        }
        Ok(())
    }
}

const BATCH: &str = "[[BATCH]]";

fn query_bytes(command: &str) -> Result<Vec<u8>> {
    let mut expected_peer = None;
    query_bytes_with(
        command,
        QUERY_TIMEOUT,
        QUERY_TOTAL_TIMEOUT,
        QUERY_RETRY_BACKOFF,
        |deadline| {
            let ipc = ipc_connection_with_timeout(query_time_remaining(deadline)?)?;
            // A stale inherited instance signature must not supply geometry for
            // a different nested desktop. Re-attest both sockets on every try.
            let wayland = wayland_connection_with_timeout(query_time_remaining(deadline)?)?;
            let peer = peer_pid(ipc.as_raw_fd())?;
            if peer != peer_pid(wayland.backend().poll_fd().as_raw_fd())? {
                bail!("Hyprland IPC and WAYLAND_DISPLAY name different compositor processes");
            }
            if expected_peer.is_some_and(|expected| expected != peer) {
                bail!("Hyprland compositor changed during observation retry");
            }
            expected_peer = Some(peer);
            Ok(ipc)
        },
    )
}

/// What is left of `cap` once capped by the action's deadline.
fn action_capped(cap: Duration) -> Result<Duration> {
    query_time_remaining(crate::interaction::operation_deadline(cap))
}

fn query_time_remaining(deadline: Instant) -> Result<Duration> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "Hyprland IPC query timed out").into());
    }
    Ok(remaining)
}

fn is_query_timeout(error: &anyhow::Error) -> bool {
    error.downcast_ref::<io::Error>().is_some_and(|error| {
        matches!(
            error.kind(),
            io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
        )
    })
}

/// Retry only a timed-out observation, never an action or an identity failure.
/// Each attempt discards all previous bytes and opens newly attested sockets.
fn query_bytes_with(
    command: &str,
    per_attempt: Duration,
    total: Duration,
    backoff: Duration,
    mut connect: impl FnMut(Instant) -> Result<UnixStream>,
) -> Result<Vec<u8>> {
    let deadline = crate::interaction::operation_deadline(total);
    // Keep this a closed list: a generic "j/" prefix also admits JSON-formatted
    // dispatch commands. JSON output does not imply a read-only operation.
    // A batch is read-only when every part of it is.
    let parts = command.strip_prefix(BATCH).unwrap_or(command);
    let read_only = parts.split(';').all(|part| {
        matches!(
            part,
            "j/monitors" | "j/clients" | "j/activewindow" | "j/cursorpos" | "j/locked"
        )
    });
    for attempt in 1..=QUERY_MAX_ATTEMPTS {
        query_time_remaining(deadline)?;
        let attempt_deadline = deadline.min(Instant::now() + per_attempt);
        // Connection and peer-attestation errors are permanent. Only read-only
        // request/reply timeouts below are eligible for a new query.
        let mut ipc = connect(attempt_deadline)?;
        let reply = query_time_remaining(attempt_deadline)
            .and_then(|remaining| read_reply(&mut ipc, command.as_bytes(), remaining));
        match reply {
            Ok(bytes) => return Ok(bytes),
            Err(error) => {
                if !read_only
                    || !is_query_timeout(&error)
                    || attempt == QUERY_MAX_ATTEMPTS
                    || deadline.saturating_duration_since(Instant::now()) <= backoff
                {
                    return Err(error).with_context(|| {
                        format!("Hyprland IPC observation failed after {attempt} attempt(s)")
                    });
                }
                drop(ipc);
                tracing::warn!(
                    command,
                    attempt,
                    "Hyprland IPC observation timed out; retrying on a fresh connection"
                );
                crate::interaction::pause(backoff);
            }
        }
    }
    unreachable!("the final query attempt always returns")
}

fn read_reply(stream: &mut UnixStream, command: &[u8], timeout: Duration) -> Result<Vec<u8>> {
    let deadline = Instant::now() + timeout;
    stream.set_write_timeout(Some(timeout))?;
    stream.write_all(command)?;
    let mut reply = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let remaining = query_time_remaining(deadline)?;
        stream.set_read_timeout(Some(remaining))?;
        let count = stream
            .read(&mut chunk)
            .context("Hyprland IPC reply unavailable")?;
        if count == 0 {
            break;
        }
        if reply.len() + count > MAX_REPLY_BYTES {
            bail!("Hyprland IPC reply exceeds size limit");
        }
        reply.extend_from_slice(&chunk[..count]);
    }
    Ok(reply)
}

fn windows_from_clients(clients: Vec<Client>, active: &HashSet<i64>) -> Result<Vec<Window>> {
    let mut seen = HashSet::new();
    let mut windows = Vec::new();
    for c in clients.into_iter().filter(|c| c.mapped) {
        let address = u64::from_str_radix(c.address.strip_prefix("0x").unwrap_or(&c.address), 16)?;
        if address == 0 || !seen.insert(address) {
            bail!("invalid or duplicate Hyprland window identity");
        }
        let (Ok(pid), Ok(width), Ok(height)) = (
            u32::try_from(c.pid),
            u32::try_from(c.size[0]),
            u32::try_from(c.size[1]),
        ) else {
            continue;
        };
        if pid == 0 || !valid_dimensions(width, height) {
            continue;
        }
        windows.push(Window {
            address,
            pid,
            title: c.title,
            app_id: c.class,
            x: c.at[0],
            y: c.at[1],
            width,
            height,
            workspace: c.workspace.id,
            monitor: c.monitor,
            visible: !c.hidden && active.contains(&c.workspace.id),
            xwayland: c.xwayland,
            hidden: c.hidden,
            focus_order: c.focus_history,
        });
    }
    Ok(windows)
}

fn valid_dimensions(width: u32, height: u32) -> bool {
    width > 0 && height > 0 && u64::from(width) * u64::from(height) <= MAX_LOGICAL_PIXELS
}

/// Content-free logical geometry of the desktop frame (see [`DesktopFrame`])
/// plus its output scale. A single output's frame is its mode divided by its
/// scale, rounded as Hyprland rounds its logical monitor size. Desktop
/// capture, desktop action admission, and the virtual-pointer extent all use
/// this frame, matching the logical window geometry and window captures. The
/// common policy adapter uses it for display-scoped observation. Never
/// substitute a screenshot, XWayland root, or guessed primary monitor here.
pub fn screen_size() -> Result<(u32, u32, f64)> {
    screen_size_from_monitors(query("j/monitors")?)
}

fn screen_size_from_monitors(monitors: Vec<DisplayMonitor>) -> Result<(u32, u32, f64)> {
    let frame = desktop_frame_from_monitors(monitors)?;
    Ok((frame.width, frame.height, frame.scale))
}

/// The desktop frame and every monitor in the layout with its power state
/// and scale, both from one compositor snapshot so the size and the monitor
/// list always describe the same layout. Sizes and positions are
/// desktop-frame (logical) pixels; positions are `None` for monitors outside
/// the frame (standby). Mirrors are omitted: they repeat another output.
pub fn screen_report() -> Result<(DesktopFrame, serde_json::Value)> {
    screen_report_from_monitors(query("j/monitors")?)
}

fn screen_report_from_monitors(
    monitors: Vec<DisplayMonitor>,
) -> Result<(DesktopFrame, serde_json::Value)> {
    let frame = desktop_frame_from_monitors(monitors.clone())?;
    let report = monitor_report_for(&monitors, &frame);
    Ok((frame, report))
}

fn monitor_report_for(monitors: &[DisplayMonitor], frame: &DesktopFrame) -> serde_json::Value {
    serde_json::Value::Array(
        monitors
            .iter()
            .filter(|m| m.in_layout())
            .map(|m| {
                let size = m.logical_size().ok();
                let (fx, fy) = frame.from_layout(m.x, m.y);
                let in_frame = frame.outputs.iter().any(|o| o.name == m.name);
                serde_json::json!({
                    "name": m.name,
                    "width": size.map(|(width, _)| width),
                    "height": size.map(|(_, height)| height),
                    "scale": m.scale,
                    "powered": m.powered(),
                    "frame_x": in_frame.then_some(fx),
                    "frame_y": in_frame.then_some(fy),
                })
            })
            .collect(),
    )
}

/// One compositor snapshot of everything a desktop-scope action needs: the
/// desktop frame (screenshot coordinates) and the virtual-pointer layout.
/// `pointer` is `None` when the layout is a single output the pointer layout
/// cannot qualify; the virtual pointer then keeps that output's own mode.
#[derive(Clone, Debug)]
pub struct DesktopSnapshot {
    pub frame: DesktopFrame,
    pub pointer: Option<(i32, i32, u32, u32)>,
}

pub fn desktop_snapshot() -> Result<DesktopSnapshot> {
    desktop_snapshot_from_monitors(query("j/monitors")?)
}

fn desktop_snapshot_from_monitors(monitors: Vec<DisplayMonitor>) -> Result<DesktopSnapshot> {
    Ok(DesktopSnapshot {
        frame: desktop_frame_from_monitors(monitors.clone())?,
        pointer: pointer_space_from_monitors(monitors)?,
    })
}

/// Current desktop frame spanning every powered output.
pub fn desktop_frame() -> Result<DesktopFrame> {
    desktop_frame_from_monitors(query("j/monitors")?)
}

fn desktop_frame_from_monitors(monitors: Vec<DisplayMonitor>) -> Result<DesktopFrame> {
    let in_layout: Vec<DisplayMonitor> = monitors
        .into_iter()
        .filter(DisplayMonitor::in_layout)
        .collect();
    // An output in DPMS standby shows nothing, so the frame leaves it out
    // while another output is on. With every output in standby the display is
    // only idle (hypridle turned it off): keep the whole layout, as a single
    // output always did, so observation and the input that wakes it still work.
    let powered: Vec<DisplayMonitor> = if in_layout.iter().any(|m| m.dpms_status) {
        in_layout.into_iter().filter(|m| m.dpms_status).collect()
    } else {
        in_layout
    };
    if powered.is_empty() {
        bail!("Hyprland has no enabled output: every monitor is disabled or mirrors another");
    }
    let mut outputs = Vec::with_capacity(powered.len());
    for monitor in &powered {
        // A lone output may be rotated: its logical rectangle swaps axes and
        // the single-output capture rotates into it. Composing several outputs
        // assumes unrotated ones, so a rotated output among others refuses.
        if monitor.transform != 0 && powered.len() > 1 {
            bail!("Hyprland multi-monitor desktops require unrotated outputs");
        }
        outputs.push(frame_output(monitor)?);
    }
    let (x, y, width, height) = bounding_box(&outputs)?;
    let scale = powered.iter().map(|m| m.scale).fold(f64::MIN, f64::max);
    Ok(DesktopFrame {
        x,
        y,
        width,
        height,
        scale,
        outputs,
    })
}

fn frame_output(monitor: &DisplayMonitor) -> Result<FrameOutput> {
    let (width, height) = monitor.logical_size()?;
    Ok(FrameOutput {
        name: monitor.name.clone(),
        x: monitor.x,
        y: monitor.y,
        width,
        height,
    })
}

/// Bounding box of logical output rectangles, in layout coordinates.
pub(super) fn bounding_box(outputs: &[FrameOutput]) -> Result<(i32, i32, u32, u32)> {
    let min_x = outputs
        .iter()
        .map(|o| i64::from(o.x))
        .min()
        .context("no outputs")?;
    let min_y = outputs
        .iter()
        .map(|o| i64::from(o.y))
        .min()
        .context("no outputs")?;
    let max_x = outputs
        .iter()
        .map(|o| i64::from(o.x) + i64::from(o.width))
        .max()
        .context("no outputs")?;
    let max_y = outputs
        .iter()
        .map(|o| i64::from(o.y) + i64::from(o.height))
        .max()
        .context("no outputs")?;
    let width = u32::try_from(max_x - min_x)?;
    let height = u32::try_from(max_y - min_y)?;
    if !valid_dimensions(width, height) {
        bail!("invalid display dimensions: {width}x{height}");
    }
    Ok((i32::try_from(min_x)?, i32::try_from(min_y)?, width, height))
}

/// Hyprland maps absolute virtual-pointer motion across the bounding box of
/// every enabled, unmirrored output's logical rectangle; DPMS standby does
/// not change the layout. Returns `(x, y, width, height)` of that box in
/// layout coordinates. A lone output may be rotated (its logical rectangle
/// swaps axes); a rotated output among others is refused.
fn pointer_layout_from_monitors(monitors: Vec<DisplayMonitor>) -> Result<(i32, i32, u32, u32)> {
    let in_layout: Vec<&DisplayMonitor> = monitors.iter().filter(|m| m.in_layout()).collect();
    let mut outputs = Vec::new();
    for monitor in &in_layout {
        if monitor.transform != 0 && in_layout.len() > 1 {
            bail!(
                "Hyprland pointer layout requires unrotated outputs ({} has transform {}{})",
                monitor.name,
                monitor.transform,
                if monitor.dpms_status {
                    ""
                } else {
                    ", in standby"
                }
            );
        }
        outputs.push(frame_output(monitor)?);
    }
    bounding_box(&outputs)
}

/// Virtual-pointer layout, or `None` for a single output it cannot qualify
/// (a rotated one), whose own mode is then the whole layout. With several
/// outputs in the layout no single output's mode is the layout, so an
/// unqualified output (even one in standby) is an error, not a fallback.
pub fn pointer_space() -> Result<Option<(i32, i32, u32, u32)>> {
    pointer_space_from_monitors(query("j/monitors")?)
}

fn pointer_space_from_monitors(
    monitors: Vec<DisplayMonitor>,
) -> Result<Option<(i32, i32, u32, u32)>> {
    let in_layout = monitors.iter().filter(|m| m.in_layout()).count();
    match pointer_layout_from_monitors(monitors) {
        Ok(layout) => Ok(Some(layout)),
        Err(_) if in_layout <= 1 => Ok(None),
        // Keep the cause in the message itself: tools report only the outer
        // error, and the agent needs to know which output blocks the action.
        Err(error) => Err(anyhow::anyhow!(
            "{error}; the virtual pointer spans every monitor in the layout, including ones in standby, so it cannot be sized"
        )),
    }
}

/// Desktop capture for layouts the generic capture cannot represent. With a
/// single output this returns `None` and the caller keeps its capture
/// cascade, whose buffer is that output. With several outputs the generic
/// capture would copy only the first one, so each powered output is copied
/// on its own (see [`capture_output`]), scaled to its logical size, and placed
/// at its layout offset. Areas no powered output covers stay black. The image
/// is exactly the desktop frame.
///
/// The generic path is kept only once the layout is known to be a single
/// output: if the monitor query fails, the capture fails too, rather than
/// copying one output of what may be a multi-monitor desktop.
pub fn composite_desktop_capture() -> Option<Result<Vec<u8>>> {
    let monitors: Vec<DisplayMonitor> = match query("j/monitors") {
        Ok(monitors) => monitors,
        Err(error) => return Some(Err(error)),
    };
    // One output: use the generic capture. It needs no desktop frame, so
    // pixel-only callers such as trajectory recording keep working on a
    // rotated output, which desktop actions refuse.
    if monitors.len() <= 1 {
        return None;
    }
    Some(desktop_frame_from_monitors(monitors).and_then(|frame| compose_desktop_capture(&frame)))
}

/// The desktop frame and whether capturing it needs per-output composition
/// (more than one monitor in the layout), read from one compositor snapshot.
pub struct DesktopCapturePlan {
    pub frame: DesktopFrame,
    pub composite: bool,
}

pub fn desktop_capture_plan() -> Result<DesktopCapturePlan> {
    desktop_capture_plan_from_monitors(query("j/monitors")?)
}

fn desktop_capture_plan_from_monitors(monitors: Vec<DisplayMonitor>) -> Result<DesktopCapturePlan> {
    let composite = monitors.len() > 1;
    Ok(DesktopCapturePlan {
        frame: desktop_frame_from_monitors(monitors)?,
        composite,
    })
}

/// Compose `frame` from per-output captures (see [`composite_desktop_capture`]).
pub fn compose_desktop_capture(frame: &DesktopFrame) -> Result<Vec<u8>> {
    // The compositor copies an output as its panel is mounted, in panel
    // pixels. That is what the desktop shows only without rotation and scale.
    let plain: HashSet<String> = if captures_need_permission() {
        HashSet::new()
    } else {
        query::<Vec<DisplayMonitor>>("j/monitors")?
            .into_iter()
            .filter(|monitor| monitor.transform == 0 && monitor.scale == 1.0)
            .map(|monitor| monitor.name)
            .collect()
    };
    let captures: Vec<_> = std::thread::scope(|scope| {
        let running: Vec<_> = frame
            .outputs
            .iter()
            .map(|output| {
                let plain = plain.contains(&output.name);
                let capture = move || capture_output(&output.name, plain);
                // Without a free thread the capture runs here.
                std::thread::Builder::new()
                    .spawn_scoped(scope, capture)
                    .map_err(|_| capture())
            })
            .collect();
        running
            .into_iter()
            .map(|capture| match capture {
                Ok(thread) => thread.join().unwrap_or_else(|_| bail!("capture panicked")),
                Err(captured) => captured,
            })
            .collect()
    });
    let names = frame.outputs.iter().map(|output| output.name.as_str());
    let mut captures: HashMap<_, _> = names.zip(captures).collect();
    let canvas = compose_frame(frame, |output| {
        captures
            .remove(output.name.as_str())
            .context("output not captured")?
    })?;
    let mut encoded = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(canvas).write_to(&mut encoded, image::ImageFormat::Png)?;
    Ok(encoded.into_inner())
}

/// Whether Hyprland asks for each program that captures the screen. It
/// answers a denied one with a black picture and no error, so only grim,
/// which the user may have allowed, is used then. An unreadable option counts
/// as set.
fn captures_need_permission() -> bool {
    let option = query::<serde_json::Value>("j/getoption ecosystem:enforce_permissions");
    !matches!(option, Ok(option) if permission_option_is_off(&option))
}

/// `"bool": false` since Hyprland 0.55, `"int": 0` before.
fn permission_option_is_off(option: &serde_json::Value) -> bool {
    option["bool"] == false || option["int"] == 0
}

/// One output as the desktop shows it: the compositor's copy when the output
/// is `plain`, else (rotated, scaled, or a buffer format this crate does not
/// decode) grim's.
fn capture_output(name: &str, plain: bool) -> Result<image::RgbaImage> {
    if plain {
        match super::upright_output_pixels(name) {
            Ok(image) => return Ok(image),
            Err(error) => tracing::debug!("screencopy of output {name} failed: {error:#}"),
        }
    }
    let out = std::process::Command::new("grim")
        .args(["-t", "ppm", "-o", name, "-"])
        .output()
        .context("grim is required for multi-monitor Hyprland desktop capture")?;
    if !out.status.success() || out.stdout.is_empty() {
        bail!(
            "grim could not capture output {name}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    rgba_from_ppm(&out.stdout)
        .with_context(|| format!("grim returned no usable image of output {name}"))
}

/// The pixels of a binary PPM as grim writes it: `P6`, the size and the
/// maximum 255 on a line each, then RGB rows.
fn rgba_from_ppm(ppm: &[u8]) -> Option<image::RgbaImage> {
    let mut parts = ppm.splitn(4, |byte| *byte == b'\n');
    let magic = parts.next()?;
    let size = std::str::from_utf8(parts.next()?).ok()?;
    let maximum = parts.next()?;
    let rgb = parts.next()?;
    let (width, height) = size.split_once(' ')?;
    let (width, height): (u32, u32) = (width.parse().ok()?, height.parse().ok()?);
    if magic != b"P6" || maximum != b"255" || !valid_dimensions(width, height) {
        return None;
    }
    if rgb.len() != width as usize * height as usize * 3 {
        return None;
    }
    let mut rgba = Vec::with_capacity(width as usize * height as usize * 4);
    for pixel in rgb.chunks_exact(3) {
        rgba.extend_from_slice(&[pixel[0], pixel[1], pixel[2], u8::MAX]);
    }
    image::RgbaImage::from_raw(width, height, rgba)
}

/// Place each output's capture at its logical rectangle inside the frame. A
/// scaled output's capture is resized to its logical size, which must be a
/// uniform scaling of the captured image.
pub(super) fn compose_frame(
    frame: &DesktopFrame,
    mut capture: impl FnMut(&FrameOutput) -> Result<image::RgbaImage>,
) -> Result<image::RgbaImage> {
    let mut canvas = image::RgbaImage::new(frame.width, frame.height);
    for output in &frame.outputs {
        let mut image = capture(output)?;
        if (image.width(), image.height()) != (output.width, output.height) {
            let scale_x = f64::from(image.width()) / f64::from(output.width);
            let scale_y = f64::from(image.height()) / f64::from(output.height);
            if (scale_x - scale_y).abs() > 0.01 {
                bail!(
                    "output {} captured at {}x{}, which does not scale uniformly to its {}x{} \
                     logical size",
                    output.name,
                    image.width(),
                    image.height(),
                    output.width,
                    output.height
                );
            }
            let from = image.dimensions();
            let to = (output.width, output.height);
            let filter = crate::resample::Filter::Lanczos3;
            let pixels = crate::resample::resize_rgba(image.into_raw(), from, to, filter)?;
            image = image::RgbaImage::from_raw(to.0, to.1, pixels)
                .context("resized output has the wrong size")?;
        }
        let (left, top) = frame.from_layout(output.x, output.y);
        place(&mut canvas, &image, left, top);
    }
    Ok(canvas)
}

/// `image::imageops::replace`, a row at a time.
fn place(canvas: &mut image::RgbaImage, image: &image::RgbaImage, left: i32, top: i32) {
    let (canvas_width, canvas_height) = canvas.dimensions();
    let from_x = left.min(0).unsigned_abs();
    let to_x = left.max(0) as u32;
    let width = image
        .width()
        .saturating_sub(from_x)
        .min(canvas_width.saturating_sub(to_x)) as usize
        * 4;
    if width == 0 {
        return;
    }
    let (image_stride, canvas_stride) = (image.width() as usize * 4, canvas_width as usize * 4);
    let (from_x, to_x) = (from_x as usize * 4, to_x as usize * 4);
    let canvas: &mut [u8] = canvas;
    for (y, row) in image.as_raw().chunks_exact(image_stride).enumerate() {
        let y = i64::from(top) + y as i64;
        if (0..i64::from(canvas_height)).contains(&y) {
            let start = y as usize * canvas_stride + to_x;
            canvas[start..start + width].copy_from_slice(&row[from_x..from_x + width]);
        }
    }
}

/// wl_output transform of the single active output. Full-display screencopy
/// frames arrive in the panel's native orientation; callers use this to turn
/// them into the logical desktop frame.
pub fn single_output_transform() -> Result<u32> {
    let monitors: Vec<DisplayMonitor> = query("j/monitors")?;
    let [monitor] = monitors.as_slice() else {
        bail!("Hyprland display identity requires exactly one active output");
    };
    Ok(monitor.transform)
}

pub fn list_windows() -> Result<Vec<Window>> {
    let mut replies = query_batch(&["j/monitors", "j/clients"])?;
    let (monitors, clients) = (replies.next()?, replies.next()?);
    replies.end()?;
    windows_from_clients(clients, &active_workspaces(monitors))
}

/// Workspaces whose windows are visible. Windows on an output in DPMS standby
/// are not visible while another output is on. With every output in standby the
/// display is only idle, so its workspaces stay on screen. An absent workspace
/// id (see [`Workspace::id`]) reads as 0 and is dropped here.
fn active_workspaces(monitors: Vec<Monitor>) -> HashSet<i64> {
    let any_powered = monitors.iter().any(|m| m.dpms_status);
    monitors
        .into_iter()
        .filter(|m| m.dpms_status || !any_powered)
        .flat_map(|m| [m.active_workspace.id, m.special_workspace.id])
        .filter(|id| *id != 0)
        .collect()
}

#[derive(Deserialize)]
struct CursorPos {
    x: f64,
    y: f64,
}

/// The pointer in Hyprland's global layout coordinates.
pub fn cursor_position() -> Result<(f64, f64)> {
    let pos: CursorPos = query("j/cursorpos")?;
    Ok((pos.x, pos.y))
}

/// Move the pointer (`dispatch movecursor`), no button state. For the
/// presence shape probe only.
pub fn move_cursor(x: f64, y: f64) -> Result<()> {
    let mut ipc = ipc_connection()?;
    let command = format!(
        "dispatch movecursor {} {}",
        x.round() as i64,
        y.round() as i64
    );
    let reply = read_reply(&mut ipc, command.as_bytes(), action_capped(QUERY_TIMEOUT)?)?;
    if reply.trim_ascii() != b"ok" {
        bail!(
            "Hyprland movecursor refused: {}",
            String::from_utf8_lossy(&reply)
        );
    }
    Ok(())
}

/// Focus the window at `address`. Tries the legacy `focuswindow` dispatcher,
/// then the Lua `hl.dsp.focus` form Hyprland 0.57+ uses with a Lua config.
/// An `ok` reply does not prove focus; callers check `target_is_active`.
pub fn focus_window(address: u64) -> Result<()> {
    let target = format!("address:0x{address:x}");
    let commands = [
        format!("dispatch focuswindow {target}"),
        format!("dispatch hl.dsp.focus({{ window = \"{target}\" }})"),
    ];
    for command in commands {
        let mut ipc = ipc_connection()?;
        let reply = read_reply(&mut ipc, command.as_bytes(), action_capped(QUERY_TIMEOUT)?)?;
        if reply.trim_ascii() == b"ok" {
            return Ok(());
        }
    }
    bail!("Hyprland refused to focus {target}")
}

/// The window Hyprland sends keyboard input to, or `None` while none has it,
/// an output is in standby or the session is locked. Fails when any of it
/// cannot be read, so a lock screen is never mistaken for the old focused
/// window.
pub fn keyboard_focus() -> Result<Option<u64>> {
    let mut replies = query_batch(&["j/monitors", "j/locked", "j/activewindow"])?;
    let monitors: Vec<Monitor> = replies.next()?;
    let locked: Locked = replies.next()?;
    let active: serde_json::Value = replies.next()?;
    replies.end()?;
    if is_asleep(&monitors) || locked.locked {
        return Ok(None);
    }
    Ok(active
        .get("address")
        .and_then(|value| value.as_str())
        .and_then(|address| u64::from_str_radix(address.trim_start_matches("0x"), 16).ok()))
}

/// The active layout index of Hyprland's main keyboard: the xkb group keys
/// go out in.
pub fn keyboard_layout() -> Result<u32> {
    let devices: serde_json::Value = query("j/devices")?;
    devices["keyboards"]
        .as_array()
        .and_then(|keyboards| keyboards.iter().find(|keyboard| keyboard["main"] == true))
        .and_then(|keyboard| keyboard["active_layout_index"].as_u64())
        .and_then(|index| u32::try_from(index).ok())
        .context("Hyprland reports no main keyboard layout")
}

/// A Wayland socket to the same Hyprland process the IPC socket names.
pub(super) fn attested_wayland_socket() -> Result<std::os::unix::net::UnixStream> {
    let socket =
        super::compositor_peer::wayland_socket_with_timeout(action_capped(QUERY_TIMEOUT)?)?;
    let ipc = ipc_connection()?;
    if peer_pid(ipc.as_raw_fd())? != peer_pid(socket.as_raw_fd())? {
        bail!("Hyprland IPC and WAYLAND_DISPLAY name different compositor processes");
    }
    Ok(socket)
}

/// The window that lies above the window at `address` at the global logical
/// `point`, described for a refusal; `None` when the window list shows none.
pub fn occluding_window(address: u64, point: (f64, f64)) -> Result<Option<String>> {
    let mut replies = query_batch(&["j/clients", "j/monitors"])?;
    let clients: Vec<serde_json::Value> = replies.next()?;
    let monitors: Vec<serde_json::Value> = replies.next()?;
    replies.end()?;
    Ok(occluder(&clients, &monitors, address, point))
}

/// Above `address` is a window covering `point` that is shown and, by
/// Hyprland's stacking, drawn over it. Pinned windows are drawn last. A
/// shown special workspace is drawn over the normal one. Over a fullscreen
/// window only pinned windows and those allowed over fullscreen are drawn.
/// Floating windows are drawn over tiled ones, and among floating windows
/// a later one in Hyprland's window list (its stacking order) is drawn over
/// an earlier one. A target that is gone or no longer holds the point is
/// refused too.
///
/// Not covered: popups and tooltips of other clients and of layer surfaces
/// (such as a tray menu; they lie outside their parent's rectangle), and a
/// floating dialog Hyprland keeps over a fullscreen window it was created
/// over (not reported).
fn occluder(
    clients: &[serde_json::Value],
    monitors: &[serde_json::Value],
    address: u64,
    (x, y): (f64, f64),
) -> Option<String> {
    let hex = format!("0x{address:x}");
    let Some(target_index) = clients.iter().position(|c| c["address"] == hex.as_str()) else {
        return Some("the target window is gone".to_owned());
    };
    let target = &clients[target_index];
    let ids = |key: &str| -> HashSet<i64> {
        monitors
            .iter()
            .filter_map(|m| m[key]["id"].as_i64())
            .filter(|id| *id != 0)
            .collect()
    };
    let (active, special) = (ids("activeWorkspace"), ids("specialWorkspace"));
    let workspace = |c: &serde_json::Value| c["workspace"]["id"].as_i64().unwrap_or(0);
    let floating = |c: &serde_json::Value| c["floating"] == true;
    let pinned = |c: &serde_json::Value| c["pinned"] == true;
    let fullscreen = |c: &serde_json::Value| c["fullscreen"].as_i64().unwrap_or(0) > 0;
    let over_fullscreen = |c: &serde_json::Value| c["allowedOverFullscreen"] == true;
    let covers = |c: &serde_json::Value| {
        let (at, size) = (&c["at"], &c["size"]);
        let (Some(cx), Some(cy), Some(w), Some(h)) = (
            at[0].as_f64(),
            at[1].as_f64(),
            size[0].as_f64(),
            size[1].as_f64(),
        ) else {
            return false;
        };
        (cx..cx + w).contains(&x) && (cy..cy + h).contains(&y)
    };
    if !covers(target) {
        return Some("the point is no longer inside the target window".to_owned());
    }
    clients
        .iter()
        .enumerate()
        .filter(|(_, c)| {
            c["address"] != hex.as_str() && c["mapped"] != false && c["hidden"] != true
        })
        .filter(|(_, c)| {
            pinned(c) || active.contains(&workspace(c)) || special.contains(&workspace(c))
        })
        .filter(|(_, c)| covers(c))
        .find(|(index, c)| {
            if pinned(c) != pinned(target) {
                return pinned(c);
            }
            let (c_special, target_special) = (
                special.contains(&workspace(c)),
                special.contains(&workspace(target)),
            );
            if c_special != target_special {
                return c_special;
            }
            if fullscreen(target) {
                return over_fullscreen(c);
            }
            if fullscreen(c) {
                return !over_fullscreen(target);
            }
            if floating(c) != floating(target) {
                return floating(c);
            }
            floating(c) && *index > target_index
        })
        .map(|(_, c)| c)
        .map(|c| {
            format!(
                "window \"{}\" ({})",
                c["title"].as_str().unwrap_or(""),
                c["class"].as_str().unwrap_or("")
            )
        })
}

/// The layer surfaces on the top and overlay levels covering the global
/// logical `point`, other than the agent cursor's own: namespace and
/// rectangle (x, y, width, height) of each. Hyprland does not report a
/// layer's input region, so a covering layer may still let the point
/// through: callers decide by comparing pixels.
pub fn covering_layers(point: (f64, f64)) -> Result<Vec<CoveringLayer>> {
    let layers: serde_json::Value = query("j/layers")?;
    Ok(top_layers_at(&layers, point))
}

/// A top or overlay layer surface over a point. A layer that moves between
/// levels (a panel raising itself on hover) or is replaced compares unequal.
#[derive(Clone, Debug, PartialEq)]
pub struct CoveringLayer {
    pub namespace: String,
    /// Global logical x, y, width, height.
    pub rect: [f64; 4],
    pub level: &'static str,
    pub address: String,
}

fn top_layers_at(layers: &serde_json::Value, (x, y): (f64, f64)) -> Vec<CoveringLayer> {
    let Some(monitors) = layers.as_object() else {
        return Vec::new();
    };
    monitors
        .values()
        .flat_map(|monitor| {
            ["2", "3"].into_iter().flat_map(move |level| {
                monitor["levels"][level]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(move |layer| (level, layer))
            })
        })
        .filter(|(_, layer)| layer["namespace"] != super::overlay::AGENT_CURSOR_LAYER)
        .filter_map(|(level, layer)| {
            let rect = [
                layer["x"].as_f64()?,
                layer["y"].as_f64()?,
                layer["w"].as_f64()?,
                layer["h"].as_f64()?,
            ];
            let [lx, ly, w, h] = rect;
            (w > 1.0 && h > 1.0 && (lx..lx + w).contains(&x) && (ly..ly + h).contains(&y)).then(
                || CoveringLayer {
                    namespace: layer["namespace"].as_str().unwrap_or("").to_owned(),
                    rect,
                    level,
                    address: layer["address"].as_str().unwrap_or("").to_owned(),
                },
            )
        })
        .collect()
}

/// The screen at the global logical rectangle, without the pointer, at
/// `width` x `height` logical pixels. grim renders it at scale 1 so it is
/// not resampled twice; it is stopped after `GRIM_TIMEOUT`.
pub fn capture_region(x: i64, y: i64, width: u32, height: u32) -> Result<image::RgbaImage> {
    use std::io::Read as _;
    const GRIM_TIMEOUT: Duration = Duration::from_secs(2);
    let region = format!("{x},{y} {width}x{height}");
    let mut child = std::process::Command::new("grim")
        .args(["-t", "png", "-l", "0", "-s", "1", "-g", &region, "-"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .context("grim is required to check what covers a Hyprland point")?;
    let deadline = Instant::now() + GRIM_TIMEOUT;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!("grim did not capture {region} in time");
        }
        std::thread::sleep(Duration::from_millis(5));
    };
    let mut png = Vec::new();
    child
        .stdout
        .take()
        .context("grim stdout")?
        .read_to_end(&mut png)?;
    if !status.success() || png.is_empty() {
        bail!("grim could not capture {region}");
    }
    let image = image::load_from_memory_with_format(&png, image::ImageFormat::Png)?;
    Ok(if image.width() == width && image.height() == height {
        image.to_rgba8()
    } else {
        image
            .resize_exact(width, height, image::imageops::FilterType::Triangle)
            .to_rgba8()
    })
}

/// Whether any output is in DPMS standby. The plugin refuses all isolated
/// and foreground input then (`session_unavailable`), by design.
pub fn any_output_asleep() -> Result<bool> {
    Ok(is_asleep(&query::<Vec<Monitor>>("j/monitors")?))
}

fn is_asleep(monitors: &[Monitor]) -> bool {
    monitors.iter().any(|monitor| !monitor.dpms_status)
}

#[derive(Deserialize)]
struct Locked {
    locked: bool,
}

/// Whether the compositor holds a session lock (`hyprctl locked`). Hyprland
/// refuses keyboard focus to windows while locked, whether or not a lock
/// client is still running.
pub fn session_locked() -> Result<bool> {
    Ok(query::<Locked>("j/locked")?.locked)
}

/// The availability predicate a compositor projection can establish, for a
/// plugin that does not name its own: a lock first, then standby.
pub fn projected_unavailable() -> Option<&'static str> {
    if session_locked().ok()? {
        return Some("session_locked");
    }
    any_output_asleep().ok()?.then_some("compositor_dpms_off")
}

pub fn window_for_address(address: u64) -> Option<Window> {
    list_windows()
        .ok()?
        .into_iter()
        .find(|w| w.address == address)
}

/// The window and its rect in the space Chromium's `Browser.getWindowBounds`
/// reports on Hyprland: offset from its output's layout origin, in that
/// output's device pixels. The rect is `None` when the window's output is not
/// in the layout, so its geometry cannot be put in that space.
pub fn browser_window(address: u64) -> Option<(Window, Option<[f64; 4]>)> {
    let window = window_for_address(address)?;
    let monitors: Vec<DisplayMonitor> = query("j/monitors").unwrap_or_default();
    let bounds = output_device_rect(&window, &monitors);
    Some((window, bounds))
}

/// Chromium on Hyprland reports window bounds relative to the window's own
/// output and multiplied by its scale, while the compositor reports global
/// logical layout coordinates (#4944).
fn output_device_rect(window: &Window, monitors: &[DisplayMonitor]) -> Option<[f64; 4]> {
    let monitor = monitors
        .iter()
        .filter(|m| m.in_layout())
        .find(|m| m.id.is_some() && m.id == window.monitor)?;
    let scale = monitor.scale;
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    Some([
        (f64::from(window.x) - f64::from(monitor.x)) * scale,
        (f64::from(window.y) - f64::from(monitor.y)) * scale,
        f64::from(window.width) * scale,
        f64::from(window.height) * scale,
    ])
}

/// AT-SPI has no native Hyprland handle. Correlate only when the title is
/// unique among this PID's mapped compositor clients, as well as AX roots.
pub fn accessibility_window(address: u64, pid: u32) -> Option<Window> {
    accessibility_target(&list_windows().ok()?, address, pid)
}

fn accessibility_target(windows: &[Window], address: u64, pid: u32) -> Option<Window> {
    let target = windows
        .iter()
        .find(|w| w.address == address && w.pid == pid)?;
    (!target.title.is_empty()
        && windows
            .iter()
            .filter(|w| w.pid == pid && w.title == target.title)
            .count()
            == 1)
        .then(|| target.clone())
}

/// True only when the compositor positively identifies the exact
/// `(address, pid)` client as native Wayland. A zero address, missing or
/// mismatched window, or an absent/XWayland flag all refuse.
pub fn native_client_attested(address: u64, pid: u32) -> bool {
    list_windows().is_ok_and(|windows| native_attestation(&windows, address, pid))
}

fn native_attestation(windows: &[Window], address: u64, pid: u32) -> bool {
    address != 0
        && windows
            .iter()
            .find(|w| w.address == address)
            .is_some_and(|w| w.pid == pid && w.xwayland == Some(false))
}

/// The pid's visible window it focused most recently. Hyprland reports no
/// stacking order, so focus history is the only attested "in use" signal.
pub fn window_in_use(pid: u32) -> Option<u64> {
    pick_window_in_use(&list_windows().ok()?, pid)
}

fn pick_window_in_use(windows: &[Window], pid: u32) -> Option<u64> {
    windows
        .iter()
        // -1: never focused, so no evidence it is the one in use.
        .filter(|w| w.pid == pid && w.visible && w.focus_order >= 0)
        .min_by_key(|w| w.focus_order)
        .map(|w| w.address)
}

/// The legacy PID-only bounds caller has no window identity: allow only a
/// single mapped client. Explicit IDs never fall back to this function.
pub fn window_for_pid(pid: u32) -> Option<Window> {
    let mut owned = list_windows().ok()?.into_iter().filter(|w| w.pid == pid);
    let first = owned.next()?;
    owned.next().is_none().then_some(first)
}

pub fn target_is_active(address: u64, pid: Option<u32>) -> Result<bool> {
    let mut replies = query_batch(&["j/monitors", "j/clients", "j/activewindow"])?;
    let (monitors, clients) = (replies.next()?, replies.next()?);
    let active: serde_json::Value = replies.next()?;
    replies.end()?;
    let windows = windows_from_clients(clients, &active_workspaces(monitors))?;
    is_active(&windows, &active, address, pid)
}

/// [`target_is_active`] on an unlocked session with every output awake. An
/// error on any other, or when any of it cannot be read.
pub fn target_takes_input(address: u64, pid: u32) -> Result<bool> {
    let mut replies = query_batch(&["j/locked", "j/monitors", "j/clients", "j/activewindow"])?;
    let locked: Locked = replies.next()?;
    let monitors: Vec<Monitor> = replies.next()?;
    let clients = replies.next()?;
    let active: serde_json::Value = replies.next()?;
    replies.end()?;
    if locked.locked {
        bail!("the session is locked");
    }
    if is_asleep(&monitors) {
        bail!("an output is in DPMS standby");
    }
    let windows = windows_from_clients(clients, &active_workspaces(monitors))?;
    is_active(&windows, &active, address, Some(pid))
}

fn is_active(
    windows: &[Window],
    active: &serde_json::Value,
    address: u64,
    pid: Option<u32>,
) -> Result<bool> {
    let target = windows
        .iter()
        .find(|window| window.address == address)
        .context("Hyprland target no longer exists")?;
    if pid.is_some_and(|pid| pid != target.pid) {
        bail!("Hyprland target belongs to a different process");
    }
    let observed = active
        .get("address")
        .and_then(|v| v.as_str())
        .zip(active.get("pid").and_then(|v| v.as_u64()));
    Ok(crate::interaction::policy::focused(
        &(format!("0x{address:x}").as_str(), u64::from(target.pid)),
        &crate::interaction::facts::Fact::Known(observed),
    ))
}

fn capture_target(windows: &[Window], address: u64, pid: Option<u32>) -> Result<Window> {
    let target = windows
        .iter()
        .find(|w| w.address == address)
        .context("requested Hyprland window no longer exists; refresh list_windows")?;
    if pid.is_some_and(|pid| target.pid != pid) || target.hidden {
        bail!("requested Hyprland target ownership/visibility is unproven");
    }
    // The v1 wire request takes only the low word. Refuse collisions across
    // ALL mapped clients, including other processes and hidden windows.
    if windows
        .iter()
        .filter(|w| w.address as u32 == address as u32)
        .count()
        != 1
    {
        bail!("Hyprland toplevel export handle is ambiguous");
    }
    Ok(target.clone())
}

pub fn capture(address: u64, pid: Option<u32>) -> Result<RgbaFrame> {
    let before = capture_target(&list_windows()?, address, pid)?;
    let frame = super::hyprland_capture::capture_toplevel_rgba(address)?;
    let after = capture_target(&list_windows()?, address, pid)?;
    if before != after {
        bail!("Hyprland target changed during capture; refresh the snapshot");
    }
    if before.width == 0 || before.height == 0 {
        bail!("Hyprland reports no size for the window");
    }
    // Keep the established window-local logical coordinate contract. Physical
    // toplevel buffers can use a fractional render scale; do not make callers
    // infer it from a monitor mode or apply an output-origin offset.
    Ok(RgbaFrame {
        width: before.width,
        height: before.height,
        rgba: crate::resample::resize_rgba(
            frame.rgba,
            (frame.width, frame.height),
            (before.width, before.height),
            crate::resample::Filter::Triangle,
        )?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(address: u64, pid: u32) -> Window {
        Window {
            address,
            pid,
            title: "Fixture".into(),
            app_id: "fixture".into(),
            x: 967,
            y: 38,
            width: 800,
            height: 600,
            workspace: 1,
            monitor: Some(0),
            visible: true,
            xwayland: Some(false),
            hidden: false,
            focus_order: 0,
        }
    }

    fn monitor_with_id(id: i64, (x, y): (i32, i32), scale: f64) -> DisplayMonitor {
        serde_json::from_value(serde_json::json!({
            "id": id, "name": format!("OUT-{id}"),
            "width": 1920, "height": 1200, "scale": scale,
            "x": x, "y": y, "transform": 0,
        }))
        .unwrap()
    }

    /// The #4944 sample: a 1920x1200 output at scale 1.2 placed at (0, 360)
    /// in the layout. Hyprland reported the client at (839, 398) 749x950;
    /// Chromium's `Browser.getWindowBounds` reported (1006, 45) 899x1140.
    #[test]
    fn browser_rect_is_output_local_device_pixels() {
        let browser = Window {
            x: 839,
            y: 398,
            width: 749,
            height: 950,
            monitor: Some(1),
            ..window(0x10, 42)
        };
        let monitors = [
            monitor_with_id(0, (-1920, 0), 1.0),
            monitor_with_id(1, (0, 360), 1.2),
        ];
        let rect = output_device_rect(&browser, &monitors).unwrap();
        let cdp = [1006.0, 45.0, 899.0, 1140.0];
        for (edge, (native, cdp)) in rect.iter().zip(cdp).enumerate() {
            assert!(
                (native - cdp).abs() <= 1.0,
                "edge {edge}: {rect:?} vs {cdp}"
            );
        }
    }

    #[test]
    fn browser_rect_needs_the_window_s_output_in_the_layout() {
        let unplaced = Window {
            monitor: None,
            ..window(0x10, 42)
        };
        let monitors = [monitor_with_id(0, (0, 0), 1.0)];
        assert_eq!(output_device_rect(&unplaced, &monitors), None);
        let elsewhere = Window {
            monitor: Some(2),
            ..window(0x10, 42)
        };
        assert_eq!(output_device_rect(&elsewhere, &monitors), None);
        let mut mirror = monitor_with_id(2, (0, 0), 1.0);
        mirror.mirror_of = "OUT-0".into();
        assert_eq!(output_device_rect(&elsewhere, &[mirror]), None);
        let unnamed = serde_json::from_value::<DisplayMonitor>(serde_json::json!({
            "width": 1920, "height": 1080, "scale": 1.0, "x": 0, "y": 0, "transform": 0,
        }))
        .unwrap();
        assert_eq!(output_device_rect(&unplaced, &[unnamed]), None);
    }

    #[test]
    fn window_in_use_is_the_pid_s_most_recently_focused_visible_window() {
        let ranked = |address, pid, focus_order, visible| Window {
            focus_order,
            visible,
            ..window(address, pid)
        };
        let windows = [
            ranked(0x10, 42, 3, true),
            ranked(0x20, 42, 1, true),
            ranked(0x30, 42, 0, false),
            ranked(0x40, 43, 0, true),
            ranked(0x50, 42, -1, true),
        ];
        assert_eq!(pick_window_in_use(&windows, 42), Some(0x20));
        assert_eq!(pick_window_in_use(&windows[..1], 42), Some(0x10));
        assert_eq!(pick_window_in_use(&windows[4..], 42), None);
        assert_eq!(pick_window_in_use(&windows, 44), None);
    }

    #[test]
    fn native_attestation_requires_exact_address_pid_and_native_flag() {
        let native = window(0x10, 42);
        let mut xwayland = window(0x20, 42);
        xwayland.xwayland = Some(true);
        let mut absent = window(0x30, 42);
        absent.xwayland = None;
        let windows = [native, xwayland, absent];
        assert!(native_attestation(&windows, 0x10, 42));
        assert!(!native_attestation(&windows, 0x20, 42));
        assert!(!native_attestation(&windows, 0x30, 42));
        assert!(!native_attestation(&windows, 0x10, 43));
        assert!(!native_attestation(&windows, 0x40, 42));
        assert!(!native_attestation(&windows, 0, 42));
    }

    #[test]
    fn a_client_without_focus_history_is_never_the_window_in_use() {
        let windows =
            windows_from_clients(vec![client("0x10", 42, [800, 600])], &HashSet::from([1]))
                .unwrap();
        assert_eq!(windows[0].focus_order, -1);
        assert_eq!(pick_window_in_use(&windows, 42), None);
    }

    #[test]
    fn client_xwayland_flag_is_tri_state() {
        let active = HashSet::from([1]);
        let with = |flag: Option<bool>| {
            let mut c = client("0x10", 42, [800, 600]);
            c.xwayland = flag;
            windows_from_clients(vec![c], &active)
                .unwrap()
                .remove(0)
                .xwayland
        };
        assert_eq!(with(Some(true)), Some(true));
        assert_eq!(with(Some(false)), Some(false));
        assert_eq!(with(None), None);
        // `client()` omits the field entirely: absent must deserialize to None.
        assert_eq!(client("0x10", 42, [800, 600]).xwayland, None);
    }

    #[test]
    fn exact_identity_never_falls_back_to_sibling_or_other_pid() {
        let windows = [window(0x10, 42), window(0x20, 42)];
        assert_eq!(
            capture_target(&windows, 0x10, Some(42)).unwrap().address,
            0x10
        );
        assert!(capture_target(&windows, 0x30, Some(42)).is_err());
        assert!(capture_target(&windows, 0x10, Some(43)).is_err());
    }

    #[test]
    fn accessibility_correlation_rejects_duplicate_compositor_titles() {
        let a = window(0x10, 42);
        let b = window(0x20, 42);
        assert!(accessibility_target(std::slice::from_ref(&a), a.address, a.pid).is_some());
        assert!(accessibility_target(&[a.clone(), b], a.address, a.pid).is_none());
    }

    #[test]
    fn truncated_handle_collision_refuses_even_across_pids() {
        assert!(capture_target(
            &[window(0x100000010, 42), window(0x200000010, 43)],
            0x100000010,
            Some(42)
        )
        .is_err());
    }

    #[test]
    fn off_workspace_target_is_capturable_but_hidden_target_refuses() {
        let mut target = window(0x10, 42);
        target.visible = false;
        assert!(capture_target(&[target.clone()], 0x10, Some(42)).is_ok());
        target.hidden = true;
        assert!(capture_target(&[target], 0x10, Some(42)).is_err());
    }

    #[test]
    fn stalled_ipc_reply_is_bounded() {
        let (mut client, _server) = UnixStream::pair().unwrap();
        let start = Instant::now();
        assert!(read_reply(&mut client, b"j/clients", Duration::from_millis(30)).is_err());
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    fn replying_ipc(bytes: Vec<u8>, delay: Duration) -> UnixStream {
        let (client, mut server) = UnixStream::pair().unwrap();
        std::thread::spawn(move || {
            server
                .set_read_timeout(Some(Duration::from_secs(1)))
                .unwrap();
            let mut request = [0; 128];
            assert!(server.read(&mut request).unwrap() > 0);
            std::thread::sleep(delay);
            // An oversized reply may be rejected before the writer finishes.
            let _ = server.write_all(&bytes);
        });
        client
    }

    #[test]
    fn timed_out_observation_uses_fresh_connection_and_discards_partial_bytes() {
        let mut attempts = 0;
        let mut stalled = Vec::new();
        let value: serde_json::Value = parsed_query_with(
            "j/clients",
            Duration::from_millis(30),
            Duration::from_secs(1),
            Duration::from_millis(1),
            |_| {
                attempts += 1;
                if attempts == 1 {
                    let (client, mut server) = UnixStream::pair()?;
                    server.write_all(b"{\"stale\":")?;
                    stalled.push(server);
                    Ok(client)
                } else {
                    Ok(replying_ipc(b"[]".to_vec(), Duration::ZERO))
                }
            },
        )
        .unwrap();
        assert_eq!(value, serde_json::json!([]));
        assert_eq!(attempts, 2);
    }

    #[test]
    fn healthy_slow_observation_is_not_retried() {
        let mut attempts = 0;
        let value: serde_json::Value = parsed_query_with(
            "j/monitors",
            Duration::from_secs(1),
            Duration::from_secs(2),
            Duration::from_millis(1),
            |_| {
                attempts += 1;
                Ok(replying_ipc(b"[]".to_vec(), Duration::from_millis(30)))
            },
        )
        .unwrap();
        assert_eq!(value, serde_json::json!([]));
        assert_eq!(attempts, 1);
    }

    #[test]
    fn observation_connection_and_attestation_errors_are_not_retried() {
        for timeout in [false, true] {
            let mut attempts = 0;
            let error = parsed_query_with(
                "j/clients",
                QUERY_TIMEOUT,
                QUERY_TOTAL_TIMEOUT,
                QUERY_RETRY_BACKOFF,
                |_| {
                    attempts += 1;
                    if timeout {
                        return Err(io::Error::from(io::ErrorKind::TimedOut).into());
                    }
                    bail!("could not verify same-user compositor peer");
                },
            )
            .unwrap_err();
            assert_eq!(attempts, 1);
            assert!(timeout || error.to_string().contains("same-user compositor peer"));
        }
    }

    #[test]
    fn observation_retry_must_pass_fresh_attestation() {
        let mut attempts = 0;
        let mut stalled = Vec::new();
        let error = parsed_query_with(
            "j/activewindow",
            Duration::from_millis(30),
            Duration::from_secs(1),
            Duration::from_millis(1),
            |_| {
                attempts += 1;
                if attempts == 2 {
                    bail!("Hyprland compositor changed during observation retry");
                }
                let (client, server) = UnixStream::pair()?;
                stalled.push(server);
                Ok(client)
            },
        )
        .unwrap_err();
        assert_eq!(attempts, 2);
        assert!(error.to_string().contains("compositor changed"));
    }

    #[test]
    fn malformed_truncated_and_oversized_observations_are_not_retried() {
        for bytes in [
            b"invalid".to_vec(),
            b"{\"pid\"".to_vec(),
            vec![b' '; MAX_REPLY_BYTES + 1],
        ] {
            let mut attempts = 0;
            assert!(parsed_query_with(
                "j/clients",
                QUERY_TIMEOUT,
                QUERY_TOTAL_TIMEOUT,
                QUERY_RETRY_BACKOFF,
                |_| {
                    attempts += 1;
                    Ok(replying_ipc(bytes.clone(), Duration::ZERO))
                },
            )
            .is_err());
            assert_eq!(attempts, 1);
        }
    }

    #[test]
    fn observation_total_deadline_includes_connect_and_read() {
        let mut attempts = 0;
        let mut stalled = Vec::new();
        let start = Instant::now();
        let error = parsed_query_with(
            "j/clients",
            Duration::from_millis(80),
            Duration::from_millis(110),
            Duration::from_millis(1),
            |deadline| {
                attempts += 1;
                assert!(
                    deadline.saturating_duration_since(Instant::now()) <= Duration::from_millis(80)
                );
                std::thread::sleep(Duration::from_millis(10));
                let (client, server) = UnixStream::pair()?;
                stalled.push(server);
                Ok(client)
            },
        )
        .unwrap_err();
        assert!(is_query_timeout(&error));
        assert!(attempts <= QUERY_MAX_ATTEMPTS);
        assert!(start.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn observation_attempt_cap_applies_with_a_generous_total_budget() {
        let mut attempts = 0;
        let mut stalled = Vec::new();
        let error = parsed_query_with(
            "j/clients",
            Duration::from_millis(30),
            Duration::from_secs(10),
            Duration::from_millis(1),
            |_| {
                attempts += 1;
                let (client, server) = UnixStream::pair()?;
                stalled.push(server);
                Ok(client)
            },
        )
        .unwrap_err();
        assert!(is_query_timeout(&error));
        assert_eq!(attempts, 2);
    }

    #[test]
    fn observation_never_writes_after_connect_consumes_total_deadline() {
        let (client, mut server) = UnixStream::pair().unwrap();
        let mut client = Some(client);
        let mut attempts = 0;
        let error = parsed_query_with(
            "j/clients",
            Duration::from_millis(10),
            Duration::from_millis(10),
            Duration::from_millis(1),
            |_| {
                attempts += 1;
                std::thread::sleep(Duration::from_millis(30));
                Ok(client.take().unwrap())
            },
        )
        .unwrap_err();
        assert!(is_query_timeout(&error));
        assert_eq!(attempts, 1);
        // The client was dropped without sending a request: EOF, not bytes.
        assert_eq!(server.read(&mut [0; 64]).unwrap(), 0);
    }

    #[test]
    fn input_and_unknown_json_commands_are_never_retried() {
        for command in ["dispatch nop", "j/dispatch nop", "j/unknown"] {
            let mut attempts = 0;
            let mut stalled = Vec::new();
            assert!(parsed_query_with(
                command,
                Duration::from_millis(30),
                Duration::from_secs(1),
                Duration::from_millis(1),
                |_| {
                    attempts += 1;
                    let (client, server) = UnixStream::pair()?;
                    stalled.push(server);
                    Ok(client)
                },
            )
            .is_err());
            assert_eq!(attempts, 1);
        }
    }

    #[test]
    fn observation_timeout_classifier_is_closed() {
        for (kind, expected) in [
            (io::ErrorKind::WouldBlock, true),
            (io::ErrorKind::TimedOut, true),
            (io::ErrorKind::ConnectionRefused, false),
            (io::ErrorKind::ConnectionReset, false),
            (io::ErrorKind::Interrupted, false),
            (io::ErrorKind::UnexpectedEof, false),
            (io::ErrorKind::PermissionDenied, false),
            (io::ErrorKind::InvalidData, false),
        ] {
            let error = anyhow::Error::from(io::Error::from(kind)).context("query");
            assert_eq!(is_query_timeout(&error), expected);
        }
        assert!(!is_query_timeout(&anyhow::anyhow!("identity unproven")));
        assert!(is_query_timeout(
            &query_time_remaining(Instant::now()).unwrap_err()
        ));
    }

    #[test]
    fn logical_resize_is_bounded_before_allocation() {
        assert!(valid_dimensions(3840, 2160));
        assert!(!valid_dimensions(0, 1));
        assert!(!valid_dimensions(u32::MAX, u32::MAX));
    }

    fn client(address: &str, pid: i64, size: [i32; 2]) -> Client {
        serde_json::from_value(serde_json::json!({
            "address": address,
            "mapped": true,
            "hidden": false,
            "pid": pid,
            "title": "Fixture",
            "class": "fixture",
            "at": [0, 0],
            "size": size,
            "workspace": {"id": 1},
        }))
        .unwrap()
    }

    #[test]
    fn unrepresentable_client_does_not_hide_valid_siblings() {
        let active = HashSet::from([1]);
        let windows = windows_from_clients(
            vec![
                client("0x10", 42, [800, 600]),
                client("0x20", 43, [6, -3]),
                client("0x30", -1, [800, 600]),
                client("0x40", 44, [0, 600]),
                client("0x50", 0, [800, 600]),
                client("0x60", 45, [i32::MAX, i32::MAX]),
                client("0x70", 46, [640, 480]),
            ],
            &active,
        )
        .unwrap();

        assert_eq!(windows.len(), 2);
        assert_eq!(windows[0].address, 0x10);
        assert_eq!(windows[1].address, 0x70);
    }

    #[test]
    fn null_and_duplicate_client_addresses_still_fail() {
        let active = HashSet::from([1]);
        let null_address =
            windows_from_clients(vec![client("0x0", 42, [800, 600])], &active).unwrap_err();
        assert_eq!(
            null_address.to_string(),
            "invalid or duplicate Hyprland window identity"
        );

        let duplicate_address = windows_from_clients(
            vec![
                client("0x10", 42, [800, 600]),
                client("0x10", 43, [800, 600]),
            ],
            &active,
        )
        .unwrap_err();
        assert_eq!(
            duplicate_address.to_string(),
            "invalid or duplicate Hyprland window identity"
        );

        let duplicate_unrepresentable = windows_from_clients(
            vec![client("0x10", 42, [800, 600]), client("0x10", 43, [6, -3])],
            &active,
        )
        .unwrap_err();
        assert_eq!(
            duplicate_unrepresentable.to_string(),
            "invalid or duplicate Hyprland window identity"
        );

        let unrepresentable_duplicate = windows_from_clients(
            vec![client("0x20", 43, [6, -3]), client("0x20", 44, [800, 600])],
            &active,
        )
        .unwrap_err();
        assert_eq!(
            unrepresentable_duplicate.to_string(),
            "invalid or duplicate Hyprland window identity"
        );
    }

    fn display_monitor() -> DisplayMonitor {
        serde_json::from_value(serde_json::json!({
            "width": 1920, "height": 1080, "scale": 1.0,
            "x": 0, "y": 0, "transform": 0,
        }))
        .unwrap()
    }

    fn scaled_monitor(width: u32, height: u32, scale: f64) -> DisplayMonitor {
        let mut monitor = display_monitor();
        (monitor.width, monitor.height, monitor.scale) = (width, height, scale);
        monitor
    }

    // (output mode, scale, logical frame). 1.6666666 is the #4219 laptop.
    type Size = (u32, u32);
    const SCALED_OUTPUTS: [(Size, f64, Size); 5] = [
        ((1920, 1080), 1.0, (1920, 1080)),
        ((2560, 1600), 1.25, (2048, 1280)),
        ((2880, 1800), 1.5, (1920, 1200)),
        ((2160, 1350), 1.6666666, (1296, 810)),
        ((3840, 2160), 2.0, (1920, 1080)),
    ];

    #[test]
    fn display_identity_publishes_the_logical_frame_and_scale() {
        for ((width, height), scale, logical) in SCALED_OUTPUTS {
            assert_eq!(
                screen_size_from_monitors(vec![scaled_monitor(width, height, scale)]).unwrap(),
                (logical.0, logical.1, scale),
                "{width}x{height} @ {scale}"
            );
        }
    }

    /// Hyprland maps `motion_absolute(x, y, x_extent, y_extent)` onto its
    /// logical layout as `x / x_extent`. A desktop screenshot pixel must put
    /// the pointer on the physical pixel the agent saw in the native capture.
    #[test]
    fn scaled_desktop_frame_and_virtual_pointer_extent_agree() {
        for ((mode_w, mode_h), scale, _) in SCALED_OUTPUTS {
            let (frame_w, frame_h, _) =
                screen_size_from_monitors(vec![scaled_monitor(mode_w, mode_h, scale)]).unwrap();
            let layout =
                pointer_layout_from_monitors(vec![scaled_monitor(mode_w, mode_h, scale)]).unwrap();
            let (origin_x, origin_y, extent_w, extent_h) =
                super::super::select_virtual_pointer_space((mode_w, mode_h), Some(layout));
            let extent = (extent_w, extent_h);
            assert_eq!((origin_x, origin_y), (0, 0), "{mode_w}x{mode_h} @ {scale}");
            assert_eq!(extent, (frame_w, frame_h), "{mode_w}x{mode_h} @ {scale}");

            let landed = |(x, y): (u32, u32), (extent_w, extent_h): (u32, u32)| {
                (
                    f64::from(x) / f64::from(extent_w) * f64::from(frame_w) * scale,
                    f64::from(y) / f64::from(extent_h) * f64::from(frame_h) * scale,
                )
            };
            for point in [
                (0, 0),
                (frame_w / 3, frame_h / 5),
                (frame_w / 2, frame_h / 2),
                (frame_w - 1, frame_h - 1),
            ] {
                // Desktop capture resizes the native buffer to the frame.
                let seen = (
                    f64::from(point.0) * f64::from(mode_w) / f64::from(frame_w),
                    f64::from(point.1) * f64::from(mode_h) / f64::from(frame_h),
                );
                let (x, y) = landed(point, extent);
                assert!(
                    (x - seen.0).abs() < 0.5 && (y - seen.1).abs() < 0.5,
                    "{mode_w}x{mode_h} @ {scale}: {point:?} landed at ({x}, {y}), saw {seen:?}"
                );
            }

            // The physical wl_output mode is the wrong extent on scaled
            // outputs: the pointer lands at 1 / scale of the target.
            if scale != 1.0 {
                let center = (frame_w / 2, frame_h / 2);
                let seen_x = f64::from(center.0) * f64::from(mode_w) / f64::from(frame_w);
                let (x, _) = landed(center, (mode_w, mode_h));
                assert!((x - seen_x / scale).abs() < 1.0 && (x - seen_x).abs() > 1.0);
            }
        }
    }

    fn monitor_at(name: &str, x: i32, y: i32) -> DisplayMonitor {
        let mut monitor = display_monitor();
        (monitor.name, monitor.x, monitor.y) = (name.to_string(), x, y);
        monitor
    }

    #[test]
    fn desktop_frame_spans_every_powered_output() {
        let frame =
            desktop_frame_from_monitors(vec![monitor_at("A", -1920, 0), monitor_at("B", 0, 0)])
                .unwrap();
        assert_eq!(
            (frame.x, frame.y, frame.width, frame.height),
            (-1920, 0, 3840, 1080)
        );
        assert_eq!(frame.to_layout(1920, 10), (0, 10));
        assert_eq!(frame.from_layout(-1920, 0), (0, 0));
        assert_eq!(
            screen_size_from_monitors(vec![monitor_at("A", 0, 0), monitor_at("B", 1920, 0)])
                .unwrap(),
            (3840, 1080, 1.0)
        );
    }

    #[test]
    fn desktop_frame_ignores_outputs_in_standby_or_disabled() {
        let mut off = monitor_at("A", -1920, 0);
        off.dpms_status = false;
        let frame = desktop_frame_from_monitors(vec![off.clone(), monitor_at("B", 0, 0)]).unwrap();
        assert_eq!((frame.x, frame.width, frame.outputs.len()), (0, 1920, 1));
        // Only the left monitor on: the frame follows it to its layout offset.
        let mut right_off = monitor_at("B", 0, 0);
        right_off.disabled = true;
        let frame =
            desktop_frame_from_monitors(vec![monitor_at("A", -1920, 0), right_off]).unwrap();
        assert_eq!((frame.x, frame.width), (-1920, 1920));
        // Every output in standby: the display is idle, and the frame keeps it.
        let frame = desktop_frame_from_monitors(vec![off]).unwrap();
        assert_eq!(
            (frame.x, frame.width, frame.outputs.len()),
            (-1920, 1920, 1)
        );
        let mut disabled = monitor_at("A", 0, 0);
        disabled.disabled = true;
        assert!(desktop_frame_from_monitors(vec![disabled]).is_err());
    }

    /// #4161: a laptop panel with a second monitor stacked above it, so the
    /// top output sits at a negative layout offset.
    fn stacked_outputs() -> Vec<DisplayMonitor> {
        vec![monitor_at("eDP-1", 0, 0), monitor_at("HDMI-A-1", 0, -1080)]
    }

    #[test]
    fn desktop_frame_spans_outputs_stacked_at_a_negative_offset() {
        let frame = desktop_frame_from_monitors(stacked_outputs()).unwrap();
        assert_eq!(
            (frame.x, frame.y, frame.width, frame.height, frame.scale),
            (0, -1080, 1920, 2160, 1.0)
        );
        assert_eq!(frame.from_layout(0, -1080), (0, 0));
        assert_eq!(frame.from_layout(0, 0), (0, 1080));
        assert_eq!(frame.to_layout(960, 540), (960, -540));
        assert_eq!(
            pointer_layout_from_monitors(stacked_outputs()).unwrap(),
            (0, -1080, 1920, 2160)
        );
    }

    #[test]
    fn desktop_frame_mixes_output_scales_in_logical_pixels() {
        let mut laptop = scaled_monitor(2160, 1350, 1.6666666);
        laptop.name = "eDP-1".into();
        let mut external = monitor_at("DP-1", 1296, 0);
        (external.width, external.height) = (2560, 1440);
        let frame = desktop_frame_from_monitors(vec![laptop.clone(), external.clone()]).unwrap();
        assert_eq!(
            (frame.x, frame.y, frame.width, frame.height),
            (0, 0, 3856, 1440)
        );
        assert_eq!(frame.scale, 1.6666666);
        assert_eq!(
            frame
                .outputs
                .iter()
                .map(|o| (o.name.as_str(), o.x, o.width, o.height))
                .collect::<Vec<_>>(),
            [("eDP-1", 0, 1296, 810), ("DP-1", 1296, 2560, 1440)]
        );
        assert_eq!(
            pointer_layout_from_monitors(vec![laptop, external]).unwrap(),
            (0, 0, 3856, 1440)
        );
    }

    #[test]
    fn mirrored_outputs_have_no_area_in_the_frame_or_pointer_layout() {
        let mut mirror = monitor_at("HDMI-A-1", 1920, 0);
        mirror.mirror_of = "eDP-1".into();
        let monitors = vec![monitor_at("eDP-1", 0, 0), mirror];
        let frame = desktop_frame_from_monitors(monitors.clone()).unwrap();
        assert_eq!(
            (frame.width, frame.height, frame.outputs.len()),
            (1920, 1080, 1)
        );
        assert_eq!(
            pointer_layout_from_monitors(monitors).unwrap(),
            (0, 0, 1920, 1080)
        );
    }

    #[test]
    fn screen_report_describes_the_same_snapshot_as_its_frame() {
        let mut off = monitor_at("C", 1920, 0);
        off.dpms_status = false;
        let (frame, report) = screen_report_from_monitors(vec![
            monitor_at("A", -1920, 0),
            monitor_at("B", 0, 0),
            off,
        ])
        .unwrap();
        assert_eq!((frame.x, frame.width, frame.height), (-1920, 3840, 1080));
        let report = report.as_array().unwrap();
        assert_eq!(report.len(), 3);
        assert_eq!(
            (report[0]["frame_x"].as_i64(), report[1]["frame_x"].as_i64()),
            (Some(0), Some(1920))
        );
        assert_eq!(
            (
                report[2]["powered"].as_bool(),
                report[2]["frame_x"].as_i64()
            ),
            (Some(false), None)
        );
        assert!(screen_report_from_monitors(vec![]).is_err());
    }

    #[test]
    fn window_geometry_is_rebased_onto_the_frame_origin() {
        let frame =
            desktop_frame_from_monitors(vec![monitor_at("A", -1920, 0), monitor_at("B", 0, 0)])
                .unwrap();
        let mut windows = vec![crate::x11::WindowInfo {
            xid: 1,
            pid: Some(42),
            app_name: "fixture".into(),
            title: "Fixture".into(),
            is_on_screen: true,
            z_index: None,
            x: -1820,
            y: 36,
            width: 800,
            height: 600,
        }];
        frame.rebase_windows(&mut windows);
        assert_eq!((windows[0].x, windows[0].y), (100, 36));

        // A window whose geometry the compositor did not report stays unknown.
        windows[0].x = 0;
        windows[0].y = 0;
        windows[0].width = 0;
        windows[0].height = 0;
        frame.rebase_windows(&mut windows);
        assert_eq!((windows[0].x, windows[0].y), (0, 0));
    }

    #[test]
    fn capture_plan_composes_every_layout_with_more_than_one_monitor() {
        let plan = desktop_capture_plan_from_monitors(vec![monitor_at("A", 0, 0)]).unwrap();
        assert!(!plan.composite);
        // A second monitor, even in standby, means the generic capture (which
        // copies one output) cannot be trusted to be the frame.
        let mut standby = monitor_at("B", 1920, 0);
        standby.dpms_status = false;
        let plan =
            desktop_capture_plan_from_monitors(vec![monitor_at("A", 0, 0), standby]).unwrap();
        assert!(plan.composite);
        assert_eq!((plan.frame.width, plan.frame.outputs.len()), (1920, 1));
    }

    #[test]
    fn pointer_space_falls_back_only_for_a_single_unqualified_output() {
        let mut rotated = monitor_at("B", 0, 0);
        rotated.transform = 1;
        // One rotated output: its logical rectangle (axes swapped) is the layout.
        assert_eq!(
            pointer_space_from_monitors(vec![rotated.clone()]).unwrap(),
            Some((0, 0, 1080, 1920))
        );
        // One flipped output stays unqualified: its own mode is the whole layout.
        let mut flipped = monitor_at("B", 0, 0);
        flipped.transform = 5;
        assert_eq!(pointer_space_from_monitors(vec![flipped]).unwrap(), None);
        // A rotated output in standby beside a powered one: no fallback is right.
        rotated.dpms_status = false;
        let monitors = vec![monitor_at("A", -1920, 0), rotated];
        assert!(desktop_frame_from_monitors(monitors.clone()).is_ok());
        let error = pointer_space_from_monitors(monitors.clone())
            .unwrap_err()
            .to_string();
        assert!(error.contains("B has transform 1, in standby"), "{error}");
        assert!(desktop_snapshot_from_monitors(monitors).is_err());
        // A qualified layout is used as is.
        assert_eq!(
            pointer_space_from_monitors(vec![monitor_at("A", -1920, 0), monitor_at("B", 0, 0)])
                .unwrap(),
            Some((-1920, 0, 3840, 1080))
        );
    }

    #[test]
    fn frame_points_off_every_output_are_detected() {
        // L-shaped layout: a gap at the bottom right of the bounding box.
        let frame =
            desktop_frame_from_monitors(vec![monitor_at("A", 0, 0), monitor_at("B", 1920, -1080)])
                .unwrap();
        assert_eq!(
            (frame.x, frame.y, frame.width, frame.height),
            (0, -1080, 3840, 2160)
        );
        assert!(frame.output_contains_layout(10, 10));
        assert!(frame.output_contains_layout(1920, -1080));
        assert!(frame.output_contains_layout(3839, -1));
        assert!(!frame.output_contains_layout(1920, 0));
        assert!(!frame.output_contains_layout(10, -10));
        assert!(!frame.output_contains_layout(3840, -1));
    }

    #[test]
    fn desktop_frame_allows_rotation_only_for_a_lone_output() {
        let mut rotated = monitor_at("A", 0, 0);
        rotated.transform = 1;
        let frame = desktop_frame_from_monitors(vec![rotated.clone()]).unwrap();
        assert_eq!((frame.width, frame.height), (1080, 1920));
        assert!(desktop_frame_from_monitors(vec![rotated, monitor_at("B", 1080, 0)]).is_err());
        let mut flipped = monitor_at("A", 0, 0);
        flipped.transform = 4;
        assert!(desktop_frame_from_monitors(vec![flipped]).is_err());
    }

    #[test]
    fn pointer_layout_keeps_outputs_in_standby() {
        let mut standby = monitor_at("HDMI-A-1", 0, -1080);
        standby.dpms_status = false;
        let monitors = vec![monitor_at("eDP-1", 0, 0), standby];
        let frame = desktop_frame_from_monitors(monitors.clone()).unwrap();
        assert_eq!((frame.y, frame.height), (0, 1080));
        assert_eq!(
            pointer_layout_from_monitors(monitors).unwrap(),
            (0, -1080, 1920, 2160)
        );
    }

    /// A desktop-frame point must land on the same layout point after the
    /// pointer maps `abs / extent` across its layout box.
    #[test]
    fn frame_points_reach_the_pointer_layout_at_a_negative_offset() {
        let frame = desktop_frame_from_monitors(stacked_outputs()).unwrap();
        let layout = pointer_layout_from_monitors(stacked_outputs()).unwrap();
        let (origin_x, origin_y, extent_w, extent_h) =
            super::super::select_virtual_pointer_space((1920, 1080), Some(layout));
        for point in [(0, 0), (10, 80), (960, 1079), (960, 1080), (1919, 2159)] {
            let (layout_x, layout_y) = frame.to_layout(point.0, point.1);
            let (abs_x, abs_y) = super::super::pointer_abs(
                origin_x, origin_y, extent_w, extent_h, layout_x, layout_y,
            );
            let landed = (
                layout.0
                    + (f64::from(abs_x) / f64::from(extent_w) * f64::from(layout.2)).round() as i32,
                layout.1
                    + (f64::from(abs_y) / f64::from(extent_h) * f64::from(layout.3)).round() as i32,
            );
            assert_eq!(landed, (layout_x, layout_y), "frame point {point:?}");
        }
    }

    #[test]
    fn display_identity_reports_the_logical_frame_of_rotated_outputs() {
        for (transform, expected) in [(1, (1080, 1920)), (2, (1920, 1080)), (3, (1080, 1920))] {
            let mut monitor = display_monitor();
            monitor.transform = transform;
            let (width, height, _) = screen_size_from_monitors(vec![monitor]).unwrap();
            assert_eq!((width, height), expected, "transform {transform}");
        }
    }

    #[test]
    fn composed_frame_places_each_output_at_its_logical_rectangle() {
        let red = image::Rgba([255, 0, 0, 255]);
        let blue = image::Rgba([0, 0, 255, 255]);
        let mut panel = monitor_at("panel", 0, 0);
        (panel.width, panel.height) = (2, 2);
        // A scale-2 output stacked above the panel: its physical 4x4 capture
        // covers a 2x2 logical rectangle and must not spill onto the panel.
        let mut above = scaled_monitor(4, 4, 2.0);
        (above.name, above.y) = ("above".into(), -2);
        let frame = desktop_frame_from_monitors(vec![panel, above]).unwrap();
        let canvas = compose_frame(&frame, |output| {
            Ok(match output.name.as_str() {
                "above" => image::RgbaImage::from_pixel(4, 4, red),
                _ => image::RgbaImage::from_pixel(2, 2, blue),
            })
        })
        .unwrap();
        assert_eq!(canvas.dimensions(), (2, 4));
        for x in 0..2 {
            assert_eq!(*canvas.get_pixel(x, 0), red);
            assert_eq!(*canvas.get_pixel(x, 1), red);
            assert_eq!(*canvas.get_pixel(x, 2), blue);
            assert_eq!(*canvas.get_pixel(x, 3), blue);
        }

        let error = compose_frame(&frame, |_| Ok(image::RgbaImage::new(4, 2))).unwrap_err();
        assert!(
            error.to_string().contains("does not scale uniformly"),
            "{error}"
        );
    }

    #[test]
    fn display_identity_rejects_missing_and_unsupported_frames() {
        assert!(screen_size_from_monitors(vec![]).is_err());
        for scale in [0.0, f64::NAN, f64::INFINITY] {
            let mut monitor = display_monitor();
            monitor.scale = scale;
            assert!(screen_size_from_monitors(vec![monitor]).is_err());
        }
        for transform in [4, 7] {
            let mut monitor = display_monitor();
            monitor.transform = transform;
            assert!(screen_size_from_monitors(vec![monitor]).is_err());
        }
    }

    #[test]
    fn only_a_readable_off_switch_allows_direct_captures() {
        use serde_json::json;
        for off in [json!({"bool": false}), json!({"int": 0, "set": true})] {
            assert!(permission_option_is_off(&off), "{off}");
        }
        for on in [
            json!({"bool": true}),
            json!({"int": 1}),
            json!({}),
            json!(null),
        ] {
            assert!(!permission_option_is_off(&on), "{on}");
        }
    }

    fn parsed_query_with(
        command: &str,
        per_attempt: Duration,
        total: Duration,
        backoff: Duration,
        connect: impl FnMut(Instant) -> Result<UnixStream>,
    ) -> Result<serde_json::Value> {
        let reply = query_bytes_with(command, per_attempt, total, backoff, connect)?;
        serde_json::from_slice(&reply).context("invalid Hyprland IPC JSON")
    }

    #[test]
    fn a_batch_answers_every_part_or_fails() {
        // As Hyprland sends it: the replies are pretty printed and joined.
        let replies = |bytes: &[u8]| Replies {
            bytes: bytes.to_vec(),
            read: 0,
        };
        let reply = b"[{\n  \"title\": \"a;b\"\n}]\n\n\n{\"locked\": false, \"by\": \"\xff\"}\n";
        let mut both = replies(reply);
        let clients: serde_json::Value = both.next().unwrap();
        assert_eq!(clients[0]["title"], "a;b");
        // Broken text in a field nobody reads does not matter, as in `query`.
        assert!(!both.next::<Locked>().unwrap().locked);
        both.end().unwrap();
        // A missing, an unread and an unknown reply are errors.
        let mut both = replies(reply);
        both.next::<serde_json::Value>().unwrap();
        both.next::<Locked>().unwrap();
        assert!(both.next::<serde_json::Value>().is_err());
        let mut both = replies(reply);
        both.next::<serde_json::Value>().unwrap();
        assert!(both.end().is_err());
        assert!(replies(b"unknown request")
            .next::<serde_json::Value>()
            .is_err());
        assert!(replies(b"").next::<serde_json::Value>().is_err());
    }

    #[test]
    fn placed_images_equal_the_image_crate_s_replace() {
        let image = image::RgbaImage::from_fn(5, 3, |x, y| image::Rgba([x as u8, y as u8, 7, 9]));
        for left in -7..9 {
            for top in -5..7 {
                let mut expected = image::RgbaImage::new(6, 4);
                let mut canvas = expected.clone();
                image::imageops::replace(&mut expected, &image, left.into(), top.into());
                place(&mut canvas, &image, left, top);
                assert_eq!(canvas, expected, "{left},{top}");
            }
        }
    }

    #[test]
    fn a_grim_ppm_decodes_to_opaque_pixels() {
        // Pixel bytes may look like header line ends.
        let mut ppm = b"P6\n2 1\n255\n".to_vec();
        ppm.extend_from_slice(&[10, 0, 255, 32, 10, 10]);
        let image = rgba_from_ppm(&ppm).unwrap();
        assert_eq!(image.dimensions(), (2, 1));
        assert_eq!(image.into_raw(), [10, 0, 255, 255, 32, 10, 10, 255]);
        for broken in [
            &ppm[..ppm.len() - 1],
            b"P6\n0 0\n255\n",
            b"P5\n1 1\n255\n1",
            b"",
        ] {
            assert!(rgba_from_ppm(broken).is_none());
        }
    }

    #[test]
    fn compose_frame_places_each_output_at_its_logical_rect() {
        let frame = DesktopFrame {
            x: 0,
            y: 0,
            width: 4,
            height: 2,
            scale: 1.0,
            outputs: vec![
                FrameOutput {
                    name: "A".into(),
                    x: 0,
                    y: 0,
                    width: 2,
                    height: 2,
                },
                FrameOutput {
                    name: "B".into(),
                    x: 2,
                    y: 0,
                    width: 2,
                    height: 2,
                },
            ],
        };
        let canvas = compose_frame(&frame, |output| {
            let pixel = if output.name == "A" {
                [255, 0, 0, 255]
            } else {
                [0, 255, 0, 255]
            };
            Ok(image::RgbaImage::from_pixel(
                output.width,
                output.height,
                image::Rgba(pixel),
            ))
        })
        .unwrap();
        assert_eq!(canvas.dimensions(), (4, 2));
        assert_eq!(canvas.get_pixel(0, 0).0, [255, 0, 0, 255]);
        assert_eq!(canvas.get_pixel(3, 0).0, [0, 255, 0, 255]);
    }

    #[test]
    fn display_identity_rejects_empty_oversized_and_missing_geometry() {
        for (width, height) in [(0, 1080), (1920, 0), (u32::MAX, u32::MAX)] {
            let mut monitor = display_monitor();
            (monitor.width, monitor.height) = (width, height);
            assert!(screen_size_from_monitors(vec![monitor]).is_err());
        }
        let value = serde_json::json!({
            "width": 1920, "height": 1080, "scale": 1.0, "x": 0, "y": 0,
        });
        assert!(serde_json::from_value::<DisplayMonitor>(value).is_err());
    }

    // Only the fields `Monitor` reads are kept from the real `j/monitors` reply.
    // Hyprland 0.57.0 omits `id` from an unused `specialWorkspace`.
    const MONITORS_WITHOUT_SPECIAL_ID: &str = r#"[
        {
            "activeWorkspace": {"id": 1, "name": "1"},
            "specialWorkspace": {"address": "", "type": "", "name": ""},
            "dpmsStatus": true
        }
    ]"#;

    const MONITORS_WITH_SPECIAL_ID: &str = r#"[
        {
            "activeWorkspace": {"id": 1, "name": "1"},
            "specialWorkspace": {
                "id": -99, "address": "0x1", "type": "special",
                "name": "special:scratch"
            },
            "dpmsStatus": true
        }
    ]"#;

    #[test]
    fn monitor_reply_accepts_a_special_workspace_without_an_id() {
        let without_id: Vec<Monitor> = serde_json::from_str(MONITORS_WITHOUT_SPECIAL_ID).unwrap();
        assert_eq!(active_workspaces(without_id), HashSet::from([1]));

        // A reported id still decides visibility, so the tolerance above does
        // not hide windows on a special workspace.
        let with_id: Vec<Monitor> = serde_json::from_str(MONITORS_WITH_SPECIAL_ID).unwrap();
        assert_eq!(active_workspaces(with_id), HashSet::from([1, -99]));
    }
}

#[cfg(test)]
mod occlusion_tests {
    use super::{occluder, top_layers_at};
    use serde_json::json;

    fn client(
        address: &str,
        at: [i64; 2],
        size: [i64; 2],
        extra: serde_json::Value,
    ) -> serde_json::Value {
        let mut c = json!({
            "address": address, "at": at, "size": size, "workspace": {"id": 1},
            "floating": false, "pinned": false, "fullscreen": 0, "focusHistoryID": 5,
            "mapped": true, "hidden": false, "title": "t", "class": "c",
        });
        c.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        c
    }

    fn monitors() -> Vec<serde_json::Value> {
        vec![json!({"activeWorkspace": {"id": 1}, "specialWorkspace": {"id": 0}})]
    }

    #[test]
    fn floating_window_over_a_tiled_target_occludes() {
        let clients = [
            client("0x10", [0, 0], [800, 600], json!({"focusHistoryID": 0})),
            client(
                "0x20",
                [100, 100],
                [200, 200],
                json!({"floating": true, "title": "Popup"}),
            ),
        ];
        assert!(occluder(&clients, &monitors(), 0x10, (150.0, 150.0))
            .unwrap()
            .contains("Popup"));
        assert!(occluder(&clients, &monitors(), 0x10, (50.0, 50.0)).is_none());
    }

    #[test]
    fn windows_below_or_elsewhere_do_not_occlude() {
        // A tiled window, one on a hidden workspace, and a floating window
        // earlier in Hyprland's window list (so stacked below).
        let clients = [
            client(
                "0x40",
                [0, 0],
                [800, 600],
                json!({"floating": true, "focusHistoryID": 3}),
            ),
            client(
                "0x10",
                [0, 0],
                [800, 600],
                json!({"floating": true, "focusHistoryID": 0}),
            ),
            client("0x20", [0, 0], [800, 600], json!({})),
            client(
                "0x30",
                [0, 0],
                [800, 600],
                json!({"floating": true, "workspace": {"id": 2}}),
            ),
        ];
        assert!(occluder(&clients, &monitors(), 0x10, (150.0, 150.0)).is_none());
    }

    #[test]
    fn pinned_and_special_workspace_windows_occlude() {
        let pinned = [
            client("0x10", [0, 0], [800, 600], json!({"focusHistoryID": 0})),
            client(
                "0x20",
                [0, 0],
                [300, 300],
                json!({"pinned": true, "workspace": {"id": 7}}),
            ),
        ];
        assert!(occluder(&pinned, &monitors(), 0x10, (10.0, 10.0)).is_some());
        let special = [
            client("0x10", [0, 0], [800, 600], json!({"focusHistoryID": 0})),
            client(
                "0x20",
                [0, 0],
                [300, 300],
                json!({"workspace": {"id": -98}}),
            ),
        ];
        let shown = vec![json!({"activeWorkspace": {"id": 1}, "specialWorkspace": {"id": -98}})];
        assert!(occluder(&special, &shown, 0x10, (10.0, 10.0)).is_some());
        assert!(occluder(&special, &monitors(), 0x10, (10.0, 10.0)).is_none());
    }

    #[test]
    fn a_special_workspace_target_is_above_the_normal_workspace() {
        let clients = [
            client(
                "0x10",
                [0, 0],
                [800, 600],
                json!({"workspace": {"id": -98}, "focusHistoryID": 0}),
            ),
            client("0x20", [0, 0], [300, 300], json!({"floating": true})),
            client("0x30", [0, 0], [300, 300], json!({"fullscreen": 2})),
        ];
        let shown = vec![json!({"activeWorkspace": {"id": 1}, "specialWorkspace": {"id": -98}})];
        assert!(occluder(&clients, &shown, 0x10, (10.0, 10.0)).is_none());
    }

    #[test]
    fn over_a_fullscreen_target_only_pinned_or_allowed_windows_count() {
        let clients = [
            client(
                "0x10",
                [0, 0],
                [800, 600],
                json!({"fullscreen": 2, "focusHistoryID": 0}),
            ),
            client("0x20", [0, 0], [300, 300], json!({"floating": true})),
        ];
        assert!(occluder(&clients, &monitors(), 0x10, (10.0, 10.0)).is_none());
        let allowed = [
            clients[0].clone(),
            client(
                "0x20",
                [0, 0],
                [300, 300],
                json!({"floating": true, "allowedOverFullscreen": true}),
            ),
        ];
        assert!(occluder(&allowed, &monitors(), 0x10, (10.0, 10.0)).is_some());
    }

    #[test]
    fn floating_windows_stack_in_window_list_order() {
        let below = client("0x20", [0, 0], [300, 300], json!({"floating": true}));
        let target = client(
            "0x10",
            [0, 0],
            [800, 600],
            json!({"floating": true, "focusHistoryID": 0}),
        );
        let above = client(
            "0x30",
            [0, 0],
            [300, 300],
            json!({"floating": true, "focusHistoryID": -1}),
        );
        assert!(occluder(
            &[below.clone(), target.clone()],
            &monitors(),
            0x10,
            (10.0, 10.0)
        )
        .is_none());
        assert!(occluder(&[target, above], &monitors(), 0x10, (10.0, 10.0)).is_some());
    }

    #[test]
    fn a_gone_or_moved_target_is_refused() {
        let clients = [client("0x10", [0, 0], [800, 600], json!({}))];
        assert!(occluder(&clients, &monitors(), 0x99, (10.0, 10.0))
            .unwrap()
            .contains("gone"));
        assert!(occluder(&clients, &monitors(), 0x10, (900.0, 10.0))
            .unwrap()
            .contains("no longer"));
    }

    #[test]
    fn pinned_windows_cover_even_a_special_workspace_target() {
        let clients = [
            client(
                "0x10",
                [0, 0],
                [800, 600],
                json!({"workspace": {"id": -98}}),
            ),
            client(
                "0x20",
                [0, 0],
                [300, 300],
                json!({"pinned": true, "floating": true}),
            ),
        ];
        let shown = vec![json!({"activeWorkspace": {"id": 1}, "specialWorkspace": {"id": -98}})];
        assert!(occluder(&clients, &shown, 0x10, (10.0, 10.0)).is_some());
    }

    #[test]
    fn a_target_allowed_over_fullscreen_is_not_covered_by_it() {
        let clients = [
            client(
                "0x10",
                [0, 0],
                [300, 300],
                json!({"floating": true, "allowedOverFullscreen": true}),
            ),
            client("0x20", [0, 0], [800, 600], json!({"fullscreen": 2})),
        ];
        assert!(occluder(&clients, &monitors(), 0x10, (10.0, 10.0)).is_none());
    }

    #[test]
    fn a_layer_raised_to_overlay_compares_unequal() {
        let at = |level: &str| {
            json!({"DP-1": {"levels": {
                level: [{"namespace": "deck", "address": "0x1", "x": 0, "y": 0, "w": 820, "h": 360}],
            }}})
        };
        let (top, overlay) = (at("2"), at("3"));
        assert_ne!(
            top_layers_at(&top, (10.0, 10.0)),
            top_layers_at(&overlay, (10.0, 10.0))
        );
    }

    #[test]
    fn top_layers_cover_points_but_not_the_agent_cursor() {
        let layers = json!({"DP-1": {"levels": {
            "1": [{"namespace": "home", "x": 0, "y": 0, "w": 1920, "h": 1080}],
            "2": [{"namespace": "bar", "x": 0, "y": 0, "w": 78, "h": 1080}],
            "3": [{"namespace": "cua-agent-cursor", "x": 0, "y": 0, "w": 1920, "h": 1080}],
        }}});
        let names = |point| -> Vec<String> {
            top_layers_at(&layers, point)
                .into_iter()
                .map(|layer| layer.namespace)
                .collect()
        };
        assert_eq!(names((10.0, 500.0)), ["bar"]);
        assert!(names((500.0, 500.0)).is_empty());
    }
}
