//! Platform abstraction for virtual monitors.
//!
//! One implementation per OS (planned: `backend-linux` via Mutter
//! ScreenCast/RemoteDesktop, `backend-windows` via an indirect display driver
//! + DXGI capture). The host only talks to this trait.
//!
//! `create` returns a [`FrameSource`] that the host's GStreamer pipeline
//! turns into video.

use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DisplayId(pub u64);

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DisplaySpec {
    pub name: String,
    pub width: u32,
    pub height: u32,
    /// Logical scale factor the OS should apply (the device's DPR, clamped).
    pub scale: f64,
}

/// Input from the paired device, in the virtual monitor's own pixel space.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum InputEvent {
    PointerMove { x: f64, y: f64 },
    /// `button`: 0 left, 1 middle, 2 right (web convention).
    PointerButton { button: u8, pressed: bool },
    Scroll { dx: f64, dy: f64 },
    TouchDown { slot: u32, x: f64, y: f64 },
    TouchMove { slot: u32, x: f64, y: f64 },
    TouchUp { slot: u32 },
}

/// Where the host reads this monitor's pixels from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FrameSource {
    /// Linux: a PipeWire node (consumer picks the size via caps).
    PipeWire { node_id: u32 },
    /// Windows: an `HMONITOR`, captured with Direct3D 11 desktop duplication.
    Windows { monitor_handle: u64, device_name: String },
}

#[derive(Clone, Debug)]
pub struct CreatedDisplay {
    pub id: DisplayId,
    pub source: FrameSource,
}

/// A window on the PC that can be sent to a device's monitor.
#[derive(Clone, Debug, Serialize)]
pub struct WindowInfo {
    /// Stable for as long as the window exists; what `move_window` takes.
    pub id: u64,
    pub title: String,
    /// Application name.
    pub app: String,
    /// The device monitor the window is on now, if it is on one of ours.
    pub on_display: Option<DisplayId>,
    pub minimized: bool,
}

pub trait DisplayBackend: Send + Sync {
    /// Create a new virtual monitor. It must appear in the OS display settings
    /// as a real extended monitor.
    fn create(&self, spec: &DisplaySpec) -> anyhow::Result<CreatedDisplay>;
    /// Change the monitor's resolution (device rotated / resized).
    fn resize(&self, id: DisplayId, width: u32, height: u32) -> anyhow::Result<()>;
    /// Apply a UI scale to the monitor (`width`/`height` are its pixel size, so
    /// the backend can wait until the OS has the monitor at that size). The
    /// backend uses the closest scale the OS supports. No-op where the OS
    /// handles scaling itself.
    fn set_scale(&self, _id: DisplayId, _width: u32, _height: u32, _scale: f64) -> anyhow::Result<()> {
        Ok(())
    }
    fn destroy(&self, id: DisplayId) -> anyhow::Result<()>;
    /// Inject input so it lands on this specific monitor.
    fn inject(&self, id: DisplayId, event: &InputEvent) -> anyhow::Result<()>;
    /// Windows currently open on the PC, for the admin to pick from. Backends that
    /// cannot do this say why in the error.
    fn list_windows(&self) -> anyhow::Result<Vec<WindowInfo>> {
        anyhow::bail!("choosing windows is not supported on this system")
    }
    /// Move a window onto a device's monitor (`Some`), or back to the PC's main
    /// monitor (`None`). With `fill` the window is made to fill the monitor, which
    /// suits a phone or tablet screen.
    fn move_window(&self, _window: u64, _to: Option<DisplayId>, _fill: bool) -> anyhow::Result<()> {
        anyhow::bail!("choosing windows is not supported on this system")
    }
    /// Called once, on the input thread, when the display's stream is running and
    /// input is about to be accepted. For backends that need to warm up input.
    fn session_ready(&self, _id: DisplayId) {}
    /// Delays (ms) after the pointer stops at which its position is sent again.
    /// Empty (the default) means never. Only for compositors that sometimes fail
    /// to redraw the cursor after the last move.
    fn pointer_settle_ms(&self) -> &'static [u64] {
        &[]
    }
}
