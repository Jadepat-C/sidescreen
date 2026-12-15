//! Linux (GNOME/Mutter) virtual monitors via `org.gnome.Mutter.ScreenCast`.
//!
//! `Session.RecordVirtual` makes Mutter create a real extra monitor. Its size
//! is whatever the PipeWire consumer negotiates, so `resize` is a no-op here:
//! the host changes the caps on its `pipewiresrc` instead.
//!
//! Every session lives on one D-Bus connection owned by this struct. Mutter
//! tears sessions down when that connection closes, so a crash of the host
//! cannot leave stray monitors behind.

use anyhow::{anyhow, bail, Context, Result};
use sidescreen_display::{WindowInfo, 
    CreatedDisplay, DisplayBackend, DisplayId, DisplaySpec, FrameSource, InputEvent,
};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    thread,
    time::{Duration, Instant},
};
use zbus::{
    blocking::Connection,
    proxy,
    zvariant::{OwnedObjectPath, OwnedValue, Value},
};

#[proxy(
    interface = "org.gnome.Mutter.ScreenCast",
    default_service = "org.gnome.Mutter.ScreenCast",
    default_path = "/org/gnome/Mutter/ScreenCast"
)]
trait ScreenCast {
    fn create_session(&self, properties: HashMap<&str, Value<'_>>) -> zbus::Result<OwnedObjectPath>;
}

#[proxy(
    interface = "org.gnome.Mutter.ScreenCast.Session",
    default_service = "org.gnome.Mutter.ScreenCast"
)]
trait Session {
    fn start(&self) -> zbus::Result<()>;
    fn stop(&self) -> zbus::Result<()>;
    fn record_virtual(&self, properties: HashMap<&str, Value<'_>>) -> zbus::Result<OwnedObjectPath>;
}

#[proxy(
    interface = "org.gnome.Mutter.ScreenCast.Stream",
    default_service = "org.gnome.Mutter.ScreenCast"
)]
trait Stream {
    #[zbus(signal)]
    fn pipe_wire_stream_added(&self, node_id: u32) -> zbus::Result<()>;
}

// --- org.gnome.Mutter.DisplayConfig, only what scaling needs -------------------

type Mode = (String, i32, i32, f64, f64, Vec<f64>, HashMap<String, OwnedValue>);
type Monitor = ((String, String, String, String), Vec<Mode>, HashMap<String, OwnedValue>);
type Logical = (i32, i32, f64, u32, bool, Vec<(String, String, String, String)>, HashMap<String, OwnedValue>);
type CurrentState = (u32, Vec<Monitor>, Vec<Logical>, HashMap<String, OwnedValue>);
type ApplyLogical = (i32, i32, f64, u32, bool, Vec<(String, String, HashMap<String, Value<'static>>)>);

#[proxy(
    interface = "org.gnome.Mutter.DisplayConfig",
    default_service = "org.gnome.Mutter.DisplayConfig",
    default_path = "/org/gnome/Mutter/DisplayConfig"
)]
trait DisplayConfig {
    fn get_current_state(&self) -> zbus::Result<CurrentState>;
    fn apply_monitors_config(
        &self,
        serial: u32,
        method: u32,
        logical_monitors: Vec<ApplyLogical>,
        properties: HashMap<&str, Value<'_>>,
    ) -> zbus::Result<()>;
}

/// The Sidescreen GNOME Shell extension (extensions/gnome/sidescreen@local), the only
/// way on Wayland to list and move other programs' windows.
#[proxy(
    interface = "org.sidescreen.Windows",
    default_service = "org.sidescreen.Shell",
    default_path = "/org/sidescreen/Windows"
)]
trait SidescreenShell {
    fn version(&self) -> zbus::Result<u32>;
    fn list_windows(&self) -> zbus::Result<String>;
    fn move_to_point(&self, id: u64, x: i32, y: i32, fill: bool) -> zbus::Result<bool>;
}

#[derive(serde::Deserialize)]
struct RawRect {
    x: i32,
    y: i32,
}

#[derive(serde::Deserialize)]
struct RawWindow {
    id: u64,
    title: String,
    app: String,
    monitor: RawRect,
    minimized: bool,
}

const EXTENSION_MISSING: &str = "The Sidescreen GNOME extension is not running. Install it from \
extensions/gnome/sidescreen@local (see docs/gnome-extension.md), enable it, and log out and back in once.";

const METHOD_TEMPORARY: u32 = 1; // not persisted: gone on logout, no confirmation dialog

fn current_mode(m: &Monitor) -> Option<&Mode> {
    m.1.iter().find(|mode| mode.6.get("is-current").and_then(|v| v.downcast_ref::<bool>().ok()).unwrap_or(false))
}

fn is_virtual(connector: &str) -> bool {
    connector.starts_with("Meta-")
}

/// Logical (post-scale) size of a monitor in the layout.
fn logical_size(mode: &Mode, scale: f64, transform: u32) -> (i32, i32) {
    let (w, h) = ((mode.1 as f64 / scale).round() as i32, (mode.2 as f64 / scale).round() as i32);
    if transform % 2 == 1 { (h, w) } else { (w, h) }
}

/// A real monitor's layout entry, as ApplyMonitorsConfig wants it.
type Baseline = Vec<ApplyLogical>;

/// The real monitors as they are right now: position, scale, rotation and the
/// exact mode (resolution + refresh rate) in use.
fn snapshot_real(state: &CurrentState) -> Baseline {
    let mut out = Vec::new();
    for (x, y, scale, transform, primary, mons, _) in &state.2 {
        if mons.first().is_none_or(|m| is_virtual(&m.0)) {
            continue;
        }
        let members: Vec<_> = mons
            .iter()
            .filter_map(|m| {
                let mon = state.1.iter().find(|mon| mon.0 .0 == m.0)?;
                Some((m.0.clone(), current_mode(mon)?.0.clone(), HashMap::new()))
            })
            .collect();
        out.push((*x, *y, *scale, *transform, *primary, members));
    }
    out
}

/// A saved layout is only reusable while every monitor in it is still
/// connected and still offers the saved mode.
fn baseline_valid(state: &CurrentState, base: &Baseline) -> bool {
    !base.is_empty()
        && base.iter().all(|(.., members)| {
            members.iter().all(|(conn, mode_id, _)| {
                state.1.iter().find(|m| &m.0 .0 == conn).is_some_and(|m| m.1.iter().any(|mode| &mode.0 == mode_id))
            })
        })
}

#[proxy(
    interface = "org.gnome.Mutter.RemoteDesktop",
    default_service = "org.gnome.Mutter.RemoteDesktop",
    default_path = "/org/gnome/Mutter/RemoteDesktop"
)]
trait RemoteDesktop {
    fn create_session(&self) -> zbus::Result<OwnedObjectPath>;
}

/// A RemoteDesktop session linked to a ScreenCast session: input sent through
/// it is addressed to that session's stream, i.e. to that virtual monitor.
#[proxy(
    interface = "org.gnome.Mutter.RemoteDesktop.Session",
    default_service = "org.gnome.Mutter.RemoteDesktop"
)]
trait RdSession {
    #[zbus(property)]
    fn session_id(&self) -> zbus::Result<String>;
    fn start(&self) -> zbus::Result<()>;
    fn stop(&self) -> zbus::Result<()>;
    fn notify_pointer_motion_absolute(&self, stream: &str, x: f64, y: f64) -> zbus::Result<()>;
    fn notify_pointer_button(&self, button: i32, state: bool) -> zbus::Result<()>;
    fn notify_pointer_axis(&self, dx: f64, dy: f64, flags: u32) -> zbus::Result<()>;
    fn notify_touch_down(&self, stream: &str, slot: u32, x: f64, y: f64) -> zbus::Result<()>;
    fn notify_touch_motion(&self, stream: &str, slot: u32, x: f64, y: f64) -> zbus::Result<()>;
    fn notify_touch_up(&self, slot: u32) -> zbus::Result<()>;
}

/// Everything needed to drive one virtual monitor.
struct Handle {
    screencast: SessionProxyBlocking<'static>,
    /// None when RemoteDesktop was unavailable: the monitor streams but takes no input.
    remote: Option<RdSessionProxyBlocking<'static>>,
    /// Object path of the ScreenCast stream, the target for pointer/touch events.
    stream: String,
}

impl Handle {
    fn stop(&self) -> zbus::Result<()> {
        match &self.remote {
            Some(rd) => rd.stop(), // also closes the linked ScreenCast session
            None => self.screencast.stop(),
        }
    }
}

// Linux evdev button codes, which is what Mutter expects.
const BTN_LEFT: i32 = 0x110;
const BTN_RIGHT: i32 = 0x111;
const BTN_MIDDLE: i32 = 0x112;

pub struct LinuxBackend {
    conn: Connection,
    next_id: AtomicU64,
    sessions: Mutex<HashMap<DisplayId, Arc<Handle>>>,
    /// display -> Mutter connector name ("Meta-0"), learned on first set_scale.
    connectors: Mutex<HashMap<DisplayId, String>>,
    /// Serialises layout changes: each apply rewrites the whole layout.
    layout_lock: Mutex<()>,
    /// The user's real monitor settings from before the first virtual monitor.
    /// Mutter falls back to a default layout (e.g. 60 Hz, scale 1) for a new
    /// set of monitors; we put the real ones back so the main display does not
    /// change just because a phone connected.
    baseline: Mutex<Option<Baseline>>,
    /// Scale chosen for each display, re-applied whenever the layout is rewritten.
    scales: Mutex<HashMap<DisplayId, f64>>,
}

impl LinuxBackend {
    pub fn new() -> Result<Self> {
        let conn = Connection::session().context("cannot reach the D-Bus session bus")?;
        // Fail early on non-GNOME desktops instead of at first pairing.
        let not_gnome = |e: &dyn std::fmt::Display| {
            anyhow!("org.gnome.Mutter.ScreenCast is not available (is this GNOME?): {e}")
        };
        let probe = ScreenCastProxyBlocking::new(&conn).map_err(|e| not_gnome(&e))?;
        probe.inner().introspect().map_err(|e| not_gnome(&e))?;
        Ok(Self {
            conn,
            next_id: AtomicU64::new(1),
            sessions: Mutex::new(HashMap::new()),
            connectors: Mutex::new(HashMap::new()),
            layout_lock: Mutex::new(()),
            baseline: Mutex::new(None),
            scales: Mutex::new(HashMap::new()),
        })
    }

    /// Snapshot the real layout, but only while no virtual monitor exists (once
    /// one does, the settings we would read are Mutter's temporary defaults).
    fn remember_real_layout(&self) {
        let _guard = self.layout_lock.lock().unwrap();
        if !self.sessions.lock().unwrap().is_empty() || self.baseline.lock().unwrap().is_some() {
            return;
        }
        let Ok(cfg) = DisplayConfigProxyBlocking::new(&self.conn) else { return };
        let Ok(state) = cfg.get_current_state() else { return };
        if state.1.iter().any(|m| is_virtual(&m.0 .0)) {
            return;
        }
        let base = snapshot_real(&state);
        if !base.is_empty() {
            *self.baseline.lock().unwrap() = Some(base);
        }
    }

    /// Write the whole layout: the user's real monitors exactly as they were
    /// before any virtual monitor, then the virtual ones side by side to the
    /// right of them with the scale chosen for each. Call with `layout_lock` held.
    fn apply_layout(&self, cfg: &DisplayConfigProxyBlocking<'_>, state: &CurrentState) -> Result<()> {
        let mode_id_of = |conn: &str| -> Option<(String, &Mode)> {
            let m = state.1.iter().find(|m| m.0 .0 == conn)?;
            let mode = current_mode(m)?;
            Some((mode.0.clone(), mode))
        };
        let mut layout: Vec<ApplyLogical> = Vec::new();
        let mut virtuals: Vec<(String, ApplyLogical, i32)> = Vec::new();
        let mut right_edge = 0;

        // Real monitors: the saved settings if still valid, else what they are now.
        let saved = self.baseline.lock().unwrap().clone().filter(|b| baseline_valid(state, b));
        for entry in saved.unwrap_or_else(|| snapshot_real(state)) {
            let (x, _, scale_r, transform, _, members) = &entry;
            if let Some((conn, mode_id, _)) = members.first() {
                let mode = state.1.iter().find(|m| &m.0 .0 == conn).and_then(|m| m.1.iter().find(|md| &md.0 == mode_id));
                if let Some(mode) = mode {
                    right_edge = right_edge.max(x + logical_size(mode, *scale_r, *transform).0);
                }
            }
            layout.push(entry);
        }

        // Virtual monitors: the scale chosen for the display that owns each connector.
        let wanted = |name: &str| -> Option<f64> {
            let owner = self.connectors.lock().unwrap().iter().find(|(_, c)| c.as_str() == name).map(|(id, _)| *id)?;
            self.scales.lock().unwrap().get(&owner).copied()
        };
        for (x, y, lscale, transform, primary, mons, _) in &state.2 {
            let names: Vec<&str> = mons.iter().map(|m| m.0.as_str()).collect();
            let Some(first) = names.first().filter(|n| is_virtual(n)) else { continue };
            let scale_now = wanted(first).unwrap_or(*lscale);
            let members: Vec<(String, String, HashMap<String, Value<'static>>)> = names
                .iter()
                .filter_map(|n| mode_id_of(n).map(|(id, _)| (n.to_string(), id, HashMap::new())))
                .collect();
            let Some((_, mode)) = mode_id_of(first) else { continue };
            let (lw, _) = logical_size(mode, scale_now, *transform);
            virtuals.push((first.to_string(), (*x, *y, scale_now, *transform, *primary, members), lw));
        }
        virtuals.sort_by(|a, b| a.0.cmp(&b.0));
        let mut x = right_edge;
        for (_, mut entry, lw) in virtuals {
            entry.0 = x;
            entry.1 = 0;
            x += lw;
            layout.push(entry);
        }

        cfg.apply_monitors_config(state.0, METHOD_TEMPORARY, layout, HashMap::new())
            .context("GNOME refused the monitor layout")
    }

    /// A monitor went away while others remain: Mutter falls back to its
    /// default layout for the new set (60 Hz, scale 1), so put ours back.
    fn restore_layout(&self) {
        let _guard = self.layout_lock.lock().unwrap();
        let Ok(cfg) = DisplayConfigProxyBlocking::new(&self.conn) else { return };
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let Ok(state) = cfg.get_current_state() else { return };
            let known: Vec<String> = self.connectors.lock().unwrap().values().cloned().collect();
            let virtuals: Vec<&str> = state.1.iter().map(|m| m.0 .0.as_str()).filter(|n| is_virtual(n)).collect();
            // Settled once Mutter's virtual monitors are exactly the ones still ours.
            if virtuals.len() == known.len() || Instant::now() > deadline {
                if let Err(e) = self.apply_layout(&cfg, &state) {
                    tracing::warn!("could not restore the monitor layout: {e:#}");
                }
                return;
            }
            thread::sleep(Duration::from_millis(100));
        }
    }

    /// A fresh RemoteDesktop session and its id (to link the ScreenCast session).
    fn new_remote_session(&self) -> Result<(RdSessionProxyBlocking<'static>, String)> {
        let path = RemoteDesktopProxyBlocking::new(&self.conn)?.create_session()?;
        let rd = RdSessionProxyBlocking::builder(&self.conn).path(path)?.build()?;
        let id = rd.session_id()?;
        Ok((rd, id))
    }

    fn session_proxy(&self, path: &OwnedObjectPath) -> Result<SessionProxyBlocking<'static>> {
        Ok(SessionProxyBlocking::builder(&self.conn).path(path.clone())?.build()?)
    }
}

impl LinuxBackend {
    fn shell_extension(&self) -> Result<SidescreenShellProxyBlocking<'_>> {
        let ext = SidescreenShellProxyBlocking::new(&self.conn)?;
        match ext.version() {
            Ok(_) => Ok(ext),
            Err(e) if e.to_string().contains("ServiceUnknown") || e.to_string().contains("NameHasNoOwner") => {
                bail!("{EXTENSION_MISSING}")
            }
            Err(e) => Err(e.into()),
        }
    }

    /// Where each of our virtual monitors starts in the desktop layout, and where the
    /// main (primary) monitor starts. The shell reports windows in the same space.
    fn monitor_origins(&self) -> Result<(HashMap<DisplayId, (i32, i32)>, (i32, i32))> {
        let state = DisplayConfigProxyBlocking::new(&self.conn)?.get_current_state()?;
        let connectors = self.connectors.lock().unwrap();
        let mut ours = HashMap::new();
        let mut primary = (0, 0);
        for (x, y, _, _, is_primary, mons, _) in &state.2 {
            let Some(name) = mons.first().map(|m| m.0.as_str()) else { continue };
            if is_virtual(name) {
                if let Some((id, _)) = connectors.iter().find(|(_, c)| c.as_str() == name) {
                    ours.insert(*id, (*x, *y));
                }
            } else if *is_primary {
                primary = (*x, *y);
            }
        }
        Ok((ours, primary))
    }
}

impl DisplayBackend for LinuxBackend {
    fn create(&self, spec: &DisplaySpec) -> Result<CreatedDisplay> {
        self.remember_real_layout();

        // A linked RemoteDesktop session gives us input for this monitor. If it
        // is unavailable we still stream, just without input.
        let remote = match self.new_remote_session() {
            Ok(r) => Some(r),
            Err(e) => {
                tracing::warn!("input will not work, RemoteDesktop is unavailable: {e:#}");
                None
            }
        };
        let mut props = HashMap::new();
        if let Some((_, session_id)) = &remote {
            props.insert("remote-desktop-session-id", Value::from(session_id.clone()));
        }
        let screencast = ScreenCastProxyBlocking::new(&self.conn)?;
        let session_path = screencast.create_session(props)?;
        let session = self.session_proxy(&session_path)?;
        let remote = remote.map(|(rd, _)| rd);

        // From here on, any failure must stop the session so no monitor leaks.
        let result = (|| -> Result<(u32, String)> {
            let mut props = HashMap::new();
            props.insert("cursor-mode", Value::from(1u32)); // 1 = cursor drawn into the stream
            let stream_path = session.record_virtual(props)?;
            let stream = StreamProxyBlocking::builder(&self.conn).path(stream_path.clone())?.build()?;

            // Subscribe before Start, or the signal can be missed.
            let mut added = stream.receive_pipe_wire_stream_added()?;
            match &remote {
                Some(rd) => rd.start()?, // starts the linked ScreenCast session too
                None => session.start()?,
            }

            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                if let Some(sig) = added.next() {
                    let _ = tx.send(sig.args().map(|a| *a.node_id()).map_err(|e| e.to_string()));
                }
            });
            match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(Ok(node)) => Ok((node, stream_path.as_str().to_string())),
                Ok(Err(e)) => bail!("bad PipeWireStreamAdded signal: {e}"),
                Err(_) => bail!("timed out waiting for the PipeWire stream"),
            }
        })();

        let handle = Handle { screencast: session, remote, stream: String::new() };
        match result {
            Ok((node_id, stream)) => {
                let id = DisplayId(self.next_id.fetch_add(1, Ordering::Relaxed));
                let handle = Arc::new(Handle { stream, ..handle });
                let input = handle.remote.is_some();
                self.sessions.lock().unwrap().insert(id, handle);
                tracing::info!(
                    "virtual monitor '{}' ready (pipewire node {node_id}, input {})",
                    spec.name,
                    if input { "on" } else { "off" }
                );
                Ok(CreatedDisplay { id, source: FrameSource::PipeWire { node_id } })
            }
            Err(e) => {
                let _ = handle.stop();
                Err(e)
            }
        }
    }

    fn resize(&self, id: DisplayId, _width: u32, _height: u32) -> Result<()> {
        if self.sessions.lock().unwrap().contains_key(&id) {
            Ok(()) // size follows the consumer's caps
        } else {
            bail!("unknown display")
        }
    }

    fn set_scale(&self, id: DisplayId, width: u32, height: u32, scale: f64) -> Result<()> {
        let _guard = self.layout_lock.lock().unwrap();
        let cfg = DisplayConfigProxyBlocking::new(&self.conn)?;
        let (w, h) = (width as i32, height as i32);
        let deadline = Instant::now() + Duration::from_secs(6);

        // Wait until Mutter has this monitor at the requested pixel size.
        let (state, connector) = loop {
            let state = cfg.get_current_state()?;
            let known = self.connectors.lock().unwrap().get(&id).cloned();
            let taken: Vec<String> = self.connectors.lock().unwrap().values().cloned().collect();
            let found = state.1.iter().find_map(|m| {
                let name = &m.0 .0;
                let at_size = current_mode(m).is_some_and(|mode| (mode.1, mode.2) == (w, h));
                let ours = match &known {
                    Some(k) => k == name,
                    None => is_virtual(name) && !taken.contains(name),
                };
                (ours && at_size).then(|| name.clone())
            });
            if let Some(name) = found {
                break (state, name);
            }
            if !self.sessions.lock().unwrap().contains_key(&id) {
                tracing::debug!("{id:?} was removed before it could be scaled");
                return Ok(());
            }
            if Instant::now() > deadline {
                bail!("the virtual monitor did not appear at {width}x{height} in time");
            }
            thread::sleep(Duration::from_millis(100));
        };
        self.connectors.lock().unwrap().insert(id, connector.clone());

        // Snap to the closest scale Mutter offers for this exact mode.
        let monitor = state.1.iter().find(|m| m.0 .0 == connector).unwrap();
        let mode = current_mode(monitor).unwrap();
        let applied = mode
            .5
            .iter()
            .copied()
            .min_by(|a, b| (a - scale).abs().total_cmp(&(b - scale).abs()))
            .unwrap_or(1.0);
        if (applied - scale).abs() > 0.01 {
            tracing::warn!("scale {scale} is not offered for {width}x{height}; using {applied}");
        }
        self.scales.lock().unwrap().insert(id, applied);
        self.apply_layout(&cfg, &state)?;
        tracing::info!("{connector}: scale {applied} ({}x{} logical)", (w as f64 / applied).round(), (h as f64 / applied).round());
        Ok(())
    }

    fn destroy(&self, id: DisplayId) -> Result<()> {
        self.connectors.lock().unwrap().remove(&id);
        let path = self.sessions.lock().unwrap().remove(&id);
        if self.sessions.lock().unwrap().is_empty() {
            // Mutter restores the user's own layout by itself; take a fresh
            // snapshot next time in case they changed it meanwhile.
            *self.baseline.lock().unwrap() = None;
        }
        self.scales.lock().unwrap().remove(&id);
        if let Some(handle) = path {
            handle.stop()?;
            tracing::info!("virtual monitor {id:?} removed");
        }
        if !self.sessions.lock().unwrap().is_empty() {
            self.restore_layout();
        }
        Ok(())
    }

    fn list_windows(&self) -> Result<Vec<WindowInfo>> {
        let ext = self.shell_extension()?;
        let raw: Vec<RawWindow> = serde_json::from_str(&ext.list_windows()?).context("unreadable window list")?;
        let (origins, _) = self.monitor_origins()?;
        Ok(raw
            .into_iter()
            .map(|w| WindowInfo {
                id: w.id,
                title: w.title,
                app: w.app,
                on_display: origins.iter().find(|(_, o)| **o == (w.monitor.x, w.monitor.y)).map(|(id, _)| *id),
                minimized: w.minimized,
            })
            .collect())
    }

    fn move_window(&self, window: u64, to: Option<DisplayId>, fill: bool) -> Result<()> {
        let ext = self.shell_extension()?;
        let (origins, primary) = self.monitor_origins()?;
        let (x, y) = match to {
            Some(id) => *origins.get(&id).ok_or_else(|| anyhow!("that device's monitor is not ready"))?,
            None => primary,
        };
        // Aim a little inside the monitor's corner, not at the exact corner pixel.
        if ext.move_to_point(window, x + 16, y + 16, fill)? {
            Ok(())
        } else {
            bail!("that window has closed or cannot be moved")
        }
    }

    fn session_ready(&self, id: DisplayId) {
        // Mutter creates its virtual touch device lazily and drops the very first
        // touch of a session, which would swallow the user's first tap. Spend that
        // touch on the monitor's top-left corner, which is empty on a new monitor.
        let _ = self.inject(id, &InputEvent::TouchDown { slot: 0, x: 0.0, y: 0.0 });
        let _ = self.inject(id, &InputEvent::TouchUp { slot: 0 });
    }

    fn pointer_settle_ms(&self) -> &'static [u64] {
        // Mutter does not always draw a frame for the last cursor move.
        &[30, 70, 150]
    }

    fn inject(&self, id: DisplayId, event: &InputEvent) -> Result<()> {
        let handle = self.sessions.lock().unwrap().get(&id).cloned().ok_or_else(|| anyhow!("unknown display"))?;
        let Some(rd) = &handle.remote else { bail!("input is not available for this monitor") };
        let stream = handle.stream.as_str();
        // Mutter reads absolute positions in logical pixels (monitor pixels divided
        // by its scale); the shared InputEvent is in monitor pixels.
        let scale = self.scales.lock().unwrap().get(&id).copied().unwrap_or(1.0);
        let event = &match event {
            InputEvent::PointerMove { x, y } => InputEvent::PointerMove { x: x / scale, y: y / scale },
            InputEvent::TouchDown { slot, x, y } => InputEvent::TouchDown { slot: *slot, x: x / scale, y: y / scale },
            InputEvent::TouchMove { slot, x, y } => InputEvent::TouchMove { slot: *slot, x: x / scale, y: y / scale },
            other => other.clone(),
        };
        match *event {
            InputEvent::PointerMove { x, y } => rd.notify_pointer_motion_absolute(stream, x, y)?,
            InputEvent::PointerButton { button, pressed } => {
                // Web convention in, evdev out: 0 left, 1 middle, 2 right.
                let code = match button {
                    0 => BTN_LEFT,
                    1 => BTN_MIDDLE,
                    2 => BTN_RIGHT,
                    n => BTN_LEFT + n as i32,
                };
                rd.notify_pointer_button(code, pressed)?
            }
            InputEvent::Scroll { dx, dy } => rd.notify_pointer_axis(dx, dy, 0)?,
            InputEvent::TouchDown { slot, x, y } => rd.notify_touch_down(stream, slot, x, y)?,
            InputEvent::TouchMove { slot, x, y } => rd.notify_touch_motion(stream, slot, x, y)?,
            InputEvent::TouchUp { slot } => rd.notify_touch_up(slot)?,
        }
        Ok(())
    }
}
