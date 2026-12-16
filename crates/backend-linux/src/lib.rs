//! Linux (GNOME/Mutter) virtual monitors via `org.gnome.Mutter.ScreenCast`.
//!
//! `Session.RecordVirtual` makes Mutter create a real extra monitor. Its size
//! is whatever the PipeWire consumer negotiates, so `resize` is a no-op here:
//! the host changes the caps on its `pipewiresrc` instead.
//!
//! Every session lives on one D-Bus connection owned by this struct. Mutter
//! tears sessions down when that connection closes, so a crash of the host
//! cannot leave stray monitors behind.

mod layout;

use anyhow::{anyhow, bail, Context, Result};
use layout::{arrange, bounds, derive, origin_shift, Placement, Rect};
use sidescreen_display::{WindowInfo, 
    CreatedDisplay, DisplayBackend, DisplayId, DisplaySpec, FrameSource, InputEvent,
};
use std::{
    collections::HashMap,
    path::PathBuf,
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
    #[zbus(signal)]
    fn monitors_changed(&self) -> zbus::Result<()>;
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

const METHOD_VERIFY: u32 = 0; // check a layout without applying it
const METHOD_TEMPORARY: u32 = 1; // not persisted: gone on logout, no confirmation dialog

fn current_mode(m: &Monitor) -> Option<&Mode> {
    m.1.iter().find(|mode| mode.6.get("is-current").and_then(|v| v.downcast_ref::<bool>().ok()).unwrap_or(false))
}

/// A monitor's identity as Mutter reports it: connector, vendor, product, serial.
type Spec = (String, String, String, String);

/// One of the monitors Mutter made for a ScreenCast session. Mutter's own
/// `--virtual-monitor` output (the only display of a headless session) also uses a
/// `Meta-N` connector but is a real display for our purposes, so tell them apart
/// by product name.
fn is_virtual(spec: &Spec) -> bool {
    spec.0.starts_with("Meta-") && spec.2 != "MetaVirtualMonitor"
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
        if mons.first().is_none_or(is_virtual) {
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

/// What the backend and its arrangement-watching thread both need.
struct Shared {
    /// display -> Mutter connector name ("Meta-0"), learned on first set_scale.
    connectors: Mutex<HashMap<DisplayId, String>>,
    /// Serialises layout changes: each apply rewrites the whole layout.
    layout_lock: Mutex<()>,
    arrangement: Mutex<Arrangement>,
}

/// Where the user wants each virtual monitor, relative to their real ones.
#[derive(Default)]
struct Arrangement {
    /// Current placement of every display.
    placements: HashMap<DisplayId, Placement>,
    /// Device name of every display, the key for what is kept between connections.
    names: HashMap<DisplayId, String>,
    /// Placement by device name, mirrored to `file`, so an arrangement survives a reconnect
    /// (Mutter forgets it: each new virtual monitor looks like a different display).
    saved: HashMap<String, Placement>,
    /// The connectors of our monitors as of the last layout we wrote, each with its pixel
    /// size then. The arrangement is only read from a layout that still matches this.
    written: HashMap<String, (i32, i32)>,
    file: Option<PathBuf>,
}

impl Arrangement {
    fn load() -> Self {
        let file = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .map(|d| d.join("sidescreen").join("placement.json"));
        let saved = file
            .as_ref()
            .and_then(|f| std::fs::read_to_string(f).ok())
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default();
        Arrangement { saved, file, ..Default::default() }
    }

    fn save(&self) {
        let Some(file) = &self.file else { return };
        let result = (|| -> std::io::Result<()> {
            if let Some(dir) = file.parent() {
                std::fs::create_dir_all(dir)?;
            }
            let tmp = file.with_extension("json.tmp");
            std::fs::write(&tmp, serde_json::to_vec_pretty(&self.saved).unwrap_or_default())?;
            std::fs::rename(tmp, file)
        })();
        if let Err(e) = result {
            tracing::warn!("could not save the monitor arrangement: {e}");
        }
    }
}

fn mode_of<'a>(state: &'a CurrentState, connector: &str) -> Option<&'a Mode> {
    state.1.iter().find(|m| m.0 .0 == connector).and_then(current_mode)
}

/// A logical monitor as a rectangle in the desktop layout.
fn logical_rect(state: &CurrentState, l: &Logical) -> Option<Rect> {
    let (w, h) = logical_size(mode_of(state, &l.5.first()?.0)?, l.2, l.3);
    Some(Rect { x: l.0, y: l.1, w, h })
}

impl Shared {
    /// The user may have dragged a monitor around in GNOME Settings: remember where it went.
    /// Only a layout that still has exactly the monitors, at the sizes, that we last wrote
    /// counts. While monitors come and go or change size (a phone rotating) Mutter
    /// rearranges them by itself, and that is not a choice of the user's.
    fn learn(&self, state: &CurrentState) {
        let connectors = self.connectors.lock().unwrap().clone();
        let mut arr = self.arrangement.lock().unwrap();
        let ours: Vec<&Logical> = state.2.iter().filter(|l| l.5.first().is_some_and(is_virtual)).collect();
        if ours.is_empty()
            || ours.len() != arr.written.len()
            || ours.iter().any(|l| !arr.written.contains_key(&l.5[0].0))
        {
            return;
        }
        let reals: Vec<Rect> = state
            .2
            .iter()
            .filter(|l| !l.5.first().is_some_and(is_virtual))
            .filter_map(|l| logical_rect(state, l))
            .collect();
        let Some(real) = bounds(&reals) else { return };
        let mut changed = false;
        for l in ours {
            let conn = &l.5[0].0;
            let Some((&id, _)) = connectors.iter().find(|(_, c)| *c == conn) else { continue };
            let Some(mode) = mode_of(state, conn) else { continue };
            if (mode.1, mode.2) != arr.written[conn] {
                continue; // being resized right now
            }
            let Some(rect) = logical_rect(state, l) else { continue };
            let placement = derive(real, rect);
            if arr.placements.get(&id) != Some(&placement) {
                arr.placements.insert(id, placement);
                if let Some(name) = arr.names.get(&id).cloned() {
                    arr.saved.insert(name, placement);
                }
                changed = true;
            }
        }
        if changed {
            arr.save();
        }
    }
}

/// Watch for the layout changing and let `learn` see it.
fn spawn_arrangement_watcher(sh: Arc<Shared>) {
    let spawned = thread::Builder::new().name("arrangement".into()).spawn(move || {
        let run = || -> Result<()> {
            let conn = Connection::session()?;
            let cfg = DisplayConfigProxyBlocking::new(&conn)?;
            for _ in cfg.receive_monitors_changed()? {
                // Behind any layout change of our own, so we read the result of it.
                let _guard = sh.layout_lock.lock().unwrap();
                match cfg.get_current_state() {
                    Ok(state) => sh.learn(&state),
                    Err(e) => tracing::debug!("could not read the monitor layout: {e}"),
                }
            }
            Ok(())
        };
        if let Err(e) = run() {
            tracing::warn!("not watching for monitor arrangement changes: {e:#}");
        }
    });
    if let Err(e) = spawned {
        tracing::warn!("not watching for monitor arrangement changes: {e}");
    }
}

pub struct LinuxBackend {
    conn: Connection,
    next_id: AtomicU64,
    sessions: Mutex<HashMap<DisplayId, Arc<Handle>>>,
    sh: Arc<Shared>,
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
        let sh = Arc::new(Shared {
            connectors: Mutex::new(HashMap::new()),
            layout_lock: Mutex::new(()),
            arrangement: Mutex::new(Arrangement::load()),
        });
        spawn_arrangement_watcher(sh.clone());
        Ok(Self {
            conn,
            next_id: AtomicU64::new(1),
            sessions: Mutex::new(HashMap::new()),
            sh,
            baseline: Mutex::new(None),
            scales: Mutex::new(HashMap::new()),
        })
    }

    /// Snapshot the real layout, but only while no virtual monitor exists (once
    /// one does, the settings we would read are Mutter's temporary defaults).
    fn remember_real_layout(&self) {
        let _guard = self.sh.layout_lock.lock().unwrap();
        if !self.sessions.lock().unwrap().is_empty() || self.baseline.lock().unwrap().is_some() {
            return;
        }
        let Ok(cfg) = DisplayConfigProxyBlocking::new(&self.conn) else { return };
        let Ok(state) = cfg.get_current_state() else { return };
        if state.1.iter().any(|m| is_virtual(&m.0)) {
            return;
        }
        let base = snapshot_real(&state);
        if !base.is_empty() {
            *self.baseline.lock().unwrap() = Some(base);
        }
    }

    /// Write the whole layout: the user's real monitors with the modes, scales and rotation
    /// they had before any virtual monitor, and each virtual monitor on the side of them,
    /// and at the offset, where the user put it (to the right of them until they say
    /// otherwise), with the scale chosen for it. Call with `layout_lock` held.
    fn apply_layout(&self, cfg: &DisplayConfigProxyBlocking<'_>, state: &CurrentState) -> Result<()> {
        // Real monitors: the saved settings if still valid, else what they are now.
        let mut layout: Vec<ApplyLogical> = Vec::new();
        let mut real_rects: Vec<Rect> = Vec::new();
        let saved = self.baseline.lock().unwrap().clone().filter(|b| baseline_valid(state, b));
        for entry in saved.unwrap_or_else(|| snapshot_real(state)) {
            let (x, y, scale_r, transform, _, members) = &entry;
            let mode = members.first().and_then(|(conn, mode_id, _)| {
                let m = state.1.iter().find(|m| &m.0 .0 == conn)?;
                m.1.iter().find(|md| &md.0 == mode_id)
            });
            if let Some(mode) = mode {
                let (w, h) = logical_size(mode, *scale_r, *transform);
                real_rects.push(Rect { x: *x, y: *y, w, h });
            }
            layout.push(entry);
        }
        let real = bounds(&real_rects).unwrap_or(Rect { x: 0, y: 0, w: 0, h: 0 });

        // Virtual monitors, with the scale chosen for the display that owns each connector.
        struct Virt {
            conn: String,
            id: Option<DisplayId>,
            entry: ApplyLogical,
            w: i32,
            h: i32,
            pixels: (i32, i32),
        }
        let connectors = self.sh.connectors.lock().unwrap().clone();
        let mut virts: Vec<Virt> = Vec::new();
        for (x, y, lscale, transform, primary, mons, _) in &state.2 {
            let Some(first) = mons.first().filter(|m| is_virtual(m)) else { continue };
            let id = connectors.iter().find(|(_, c)| **c == first.0).map(|(id, _)| *id);
            let scale_now = id.and_then(|id| self.scales.lock().unwrap().get(&id).copied()).unwrap_or(*lscale);
            let members: Vec<(String, String, HashMap<String, Value<'static>>)> = mons
                .iter()
                .filter_map(|m| mode_of(state, &m.0).map(|md| (m.0.clone(), md.0.clone(), HashMap::new())))
                .collect();
            let Some(mode) = mode_of(state, &first.0) else { continue };
            let (w, h) = logical_size(mode, scale_now, *transform);
            virts.push(Virt {
                conn: first.0.clone(),
                id,
                entry: (*x, *y, scale_now, *transform, *primary, members),
                w,
                h,
                pixels: (mode.1, mode.2),
            });
        }
        // A stable order, so monitors stacked on one side keep their places.
        virts.sort_by(|a, b| (a.id.map_or(u64::MAX, |i| i.0), &a.conn).cmp(&(b.id.map_or(u64::MAX, |i| i.0), &b.conn)));

        let wanted: Vec<Placement> = {
            let arr = self.sh.arrangement.lock().unwrap();
            virts.iter().map(|v| v.id.and_then(|id| arr.placements.get(&id)).copied().unwrap_or_default()).collect()
        };
        let build = |placements: &[Placement]| -> Vec<ApplyLogical> {
            let items: Vec<(i32, i32, Placement)> = virts.iter().zip(placements).map(|(v, p)| (v.w, v.h, *p)).collect();
            let spots = arrange(real, &items);
            let mut rects = real_rects.clone();
            rects.extend(virts.iter().zip(&spots).map(|(v, (x, y))| Rect { x: *x, y: *y, w: v.w, h: v.h }));
            let (dx, dy) = origin_shift(&rects);
            let mut out: Vec<ApplyLogical> = layout
                .iter()
                .cloned()
                .map(|mut e| {
                    e.0 += dx;
                    e.1 += dy;
                    e
                })
                .collect();
            for (v, (x, y)) in virts.iter().zip(spots) {
                let mut e = v.entry.clone();
                e.0 = x + dx;
                e.1 = y + dy;
                out.push(e);
            }
            out
        };

        // Ask Mutter first. If it will not take the arrangement (say the real monitors are not
        // one rectangle) put the newest monitors back to the right of the real ones, as few as
        // it takes, rather than leave the layout as Mutter's default.
        let mut used = wanted.clone();
        let mut config = build(&used);
        let mut refusal = None;
        for keep in (0..=wanted.len()).rev() {
            used = wanted.iter().take(keep).copied().chain(std::iter::repeat(Placement::default()).take(wanted.len() - keep)).collect();
            config = build(&used);
            match cfg.apply_monitors_config(state.0, METHOD_VERIFY, config.clone(), HashMap::new()) {
                Ok(()) => {
                    refusal = None;
                    if keep < wanted.len() {
                        tracing::warn!(
                            "GNOME would not accept that monitor arrangement; {} monitor(s) went back to the right of the real ones",
                            wanted.len() - keep
                        );
                    }
                    break;
                }
                Err(e) => refusal = Some(e),
            }
        }
        if let Some(e) = refusal {
            return Err(e).context("GNOME refused the monitor layout");
        }
        cfg.apply_monitors_config(state.0, METHOD_TEMPORARY, config, HashMap::new())
            .context("GNOME refused the monitor layout")?;

        let mut arr = self.sh.arrangement.lock().unwrap();
        for (v, p) in virts.iter().zip(&used) {
            if let Some(id) = v.id {
                arr.placements.insert(id, *p);
            }
        }
        arr.written = virts.iter().map(|v| (v.conn.clone(), v.pixels)).collect();
        Ok(())
    }

    /// A monitor went away while others remain: Mutter falls back to its
    /// default layout for the new set (60 Hz, scale 1), so put ours back.
    fn restore_layout(&self) {
        let _guard = self.sh.layout_lock.lock().unwrap();
        let Ok(cfg) = DisplayConfigProxyBlocking::new(&self.conn) else { return };
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let Ok(state) = cfg.get_current_state() else { return };
            let known: Vec<String> = self.sh.connectors.lock().unwrap().values().cloned().collect();
            let virtuals: Vec<&str> = state.1.iter().filter(|m| is_virtual(&m.0)).map(|m| m.0 .0.as_str()).collect();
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
        let connectors = self.sh.connectors.lock().unwrap();
        let mut ours = HashMap::new();
        let mut primary = (0, 0);
        for (x, y, _, _, is_primary, mons, _) in &state.2 {
            let Some(first) = mons.first() else { continue };
            let name = first.0.as_str();
            if is_virtual(first) {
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
                {
                    // A device that was arranged before comes back where the user put it.
                    let mut arr = self.sh.arrangement.lock().unwrap();
                    arr.names.insert(id, spec.name.clone());
                    if let Some(p) = arr.saved.get(&spec.name).copied() {
                        arr.placements.insert(id, p);
                    }
                }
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
        let cfg = DisplayConfigProxyBlocking::new(&self.conn)?;
        let (w, h) = (width as i32, height as i32);
        // A rotation can take Mutter several seconds to carry out, and if we gave up early
        // the monitor would be left in Mutter's own default arrangement.
        let deadline = Instant::now() + Duration::from_secs(20);

        // Wait until Mutter has this monitor at the requested pixel size. The layout lock is
        // not held meanwhile, so other devices can come and go.
        let connector = loop {
            let state = cfg.get_current_state()?;
            let known = self.sh.connectors.lock().unwrap().get(&id).cloned();
            let taken: Vec<String> = self.sh.connectors.lock().unwrap().values().cloned().collect();
            let found = state.1.iter().find_map(|m| {
                let name = &m.0 .0;
                let at_size = current_mode(m).is_some_and(|mode| (mode.1, mode.2) == (w, h));
                let ours = match &known {
                    Some(k) => k == name,
                    None => is_virtual(&m.0) && !taken.contains(name),
                };
                (ours && at_size).then(|| name.clone())
            });
            if let Some(name) = found {
                break name;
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
        self.sh.connectors.lock().unwrap().insert(id, connector.clone());

        // Layout changes one at a time, from a fresh reading of the layout.
        let _guard = self.sh.layout_lock.lock().unwrap();
        let state = cfg.get_current_state()?;
        if !mode_of(&state, &connector).is_some_and(|mode| (mode.1, mode.2) == (w, h)) {
            tracing::debug!("{id:?} changed size again before it could be scaled");
            return Ok(()); // the newer size has its own set_scale
        }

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
        let connector = self.sh.connectors.lock().unwrap().remove(&id);
        {
            let mut arr = self.sh.arrangement.lock().unwrap();
            arr.placements.remove(&id);
            arr.names.remove(&id);
            if let Some(c) = connector {
                arr.written.remove(&c);
            }
        }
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
