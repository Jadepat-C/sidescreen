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
use sidescreen_display::{
    CreatedDisplay, DisplayBackend, DisplayId, DisplaySpec, FrameSource, InputEvent,
};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Mutex,
    },
    thread,
    time::Duration,
};
use zbus::{
    blocking::Connection,
    proxy,
    zvariant::{OwnedObjectPath, Value},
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

pub struct LinuxBackend {
    conn: Connection,
    next_id: AtomicU64,
    sessions: Mutex<HashMap<DisplayId, OwnedObjectPath>>,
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
        Ok(Self { conn, next_id: AtomicU64::new(1), sessions: Mutex::new(HashMap::new()) })
    }

    fn session_proxy(&self, path: &OwnedObjectPath) -> Result<SessionProxyBlocking<'static>> {
        Ok(SessionProxyBlocking::builder(&self.conn).path(path.clone())?.build()?)
    }
}

impl DisplayBackend for LinuxBackend {
    fn create(&self, spec: &DisplaySpec) -> Result<CreatedDisplay> {
        let screencast = ScreenCastProxyBlocking::new(&self.conn)?;
        let session_path = screencast.create_session(HashMap::new())?;
        let session = self.session_proxy(&session_path)?;

        // From here on, any failure must stop the session so no monitor leaks.
        let result = (|| -> Result<u32> {
            let mut props = HashMap::new();
            props.insert("cursor-mode", Value::from(1u32)); // 1 = cursor drawn into the stream
            let stream_path = session.record_virtual(props)?;
            let stream = StreamProxyBlocking::builder(&self.conn).path(stream_path)?.build()?;

            // Subscribe before Start, or the signal can be missed.
            let mut added = stream.receive_pipe_wire_stream_added()?;
            session.start()?;

            let (tx, rx) = mpsc::channel();
            thread::spawn(move || {
                if let Some(sig) = added.next() {
                    let _ = tx.send(sig.args().map(|a| *a.node_id()).map_err(|e| e.to_string()));
                }
            });
            match rx.recv_timeout(Duration::from_secs(5)) {
                Ok(Ok(node)) => Ok(node),
                Ok(Err(e)) => bail!("bad PipeWireStreamAdded signal: {e}"),
                Err(_) => bail!("timed out waiting for the PipeWire stream"),
            }
        })();

        match result {
            Ok(node_id) => {
                let id = DisplayId(self.next_id.fetch_add(1, Ordering::Relaxed));
                self.sessions.lock().unwrap().insert(id, session_path);
                tracing::info!("virtual monitor '{}' ready (pipewire node {node_id})", spec.name);
                Ok(CreatedDisplay { id, source: FrameSource::PipeWire { node_id } })
            }
            Err(e) => {
                let _ = session.stop();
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

    fn destroy(&self, id: DisplayId) -> Result<()> {
        let path = self.sessions.lock().unwrap().remove(&id);
        if let Some(path) = path {
            self.session_proxy(&path)?.stop()?;
            tracing::info!("virtual monitor {id:?} removed");
        }
        Ok(())
    }

    fn inject(&self, _id: DisplayId, _event: &InputEvent) -> Result<()> {
        bail!("input injection is not implemented yet")
    }
}
