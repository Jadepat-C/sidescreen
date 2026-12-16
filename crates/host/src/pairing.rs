//! Device registry + pairing state machine.
//!
//! Flow: a device opens the web page and registers over WebSocket (status
//! `Waiting`). The user picks it on the PC (`start_pairing`), the device shows
//! a 4-digit code, the user types that code on the PC (`confirm`). The device
//! gets a token it stores, so later connections are `Paired` automatically.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, path::PathBuf};
use tokio::sync::mpsc::UnboundedSender;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct DeviceInfo {
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub dpr: f64,
    pub landscape: bool,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    Waiting,
    Pairing,
    Paired,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMsg {
    Status {
        status: Status,
        code: Option<String>,
        token: Option<String>,
    },
    /// WebRTC offer from the host.
    Offer { sdp: String },
    /// Host ICE candidate.
    Ice { mline: u32, candidate: String },
    Error { message: String },
    /// Host-side numbers for the device's stats overlay.
    Stats {
        capture_fps: f64,
        encode_fps: f64,
        kbps: u32,
        target_kbps: u32,
        max_frame_kb: u32,
        rtt_ms: Option<f64>,
        loss_pct: Option<f64>,
    },
}

/// Sent to a connection's own task, which owns its stream and must stop it.
#[derive(Debug)]
pub enum Control {
    /// The PC revoked this device's pairing: its monitor and input must stop now.
    Unpaired,
}

/// What the admin UI sees. Never includes the code or token.
#[derive(Serialize)]
pub struct DeviceView {
    pub id: u64,
    #[serde(flatten)]
    pub info: DeviceInfo,
    pub status: Status,
    /// Handle for `unpair`, present once the device is paired.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

/// A stored pairing, whether or not the device is connected right now.
#[derive(Serialize)]
pub struct PairedView {
    pub key: String,
    pub name: String,
    pub online: bool,
}

/// Opaque handle for a stored pairing. The admin gets this instead of the token, which
/// would let anyone who saw it act as the device. Only needs to be stable within a run.
fn key_of(token: &str) -> String {
    use std::hash::{DefaultHasher, Hasher};
    let mut h = DefaultHasher::new();
    h.write(token.as_bytes());
    format!("{:016x}", h.finish())
}

struct Live {
    info: DeviceInfo,
    status: Status,
    code: Option<String>,
    /// Only set for the instant the token is sent to the device.
    token: Option<String>,
    /// The token this device is paired with, so the pairing can be revoked.
    paired_token: Option<String>,
    tx: UnboundedSender<ServerMsg>,
    ctl: UnboundedSender<Control>,
}

impl Live {
    fn notify(&self) {
        let _ = self.tx.send(ServerMsg::Status {
            status: self.status,
            code: self.code.clone(),
            token: self.token.clone(),
        });
    }
}

pub struct Registry {
    live: HashMap<u64, Live>,
    /// token -> device name, persisted.
    known: HashMap<String, String>,
    next_id: u64,
    path: Option<PathBuf>,
}

impl Registry {
    pub fn load() -> Self {
        let path = dirs::config_dir().map(|d| d.join("sidescreen").join("devices.json"));
        let known = path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        Self { live: HashMap::new(), known, next_id: 1, path }
    }

    fn save(&self) {
        let Some(path) = &self.path else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(json) = serde_json::to_string_pretty(&self.known) {
            if let Err(e) = std::fs::write(path, json) {
                tracing::warn!("could not save paired devices: {e}");
            }
        }
    }

    pub fn register(
        &mut self,
        info: DeviceInfo,
        token: Option<String>,
        tx: UnboundedSender<ServerMsg>,
        ctl: UnboundedSender<Control>,
    ) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        // A token we issued earlier means this device is already paired.
        let paired = token.filter(|t| self.known.contains_key(t));
        if let Some(t) = &paired {
            self.rename(t, &info.name);
        }
        let live = Live {
            info,
            status: if paired.is_some() { Status::Paired } else { Status::Waiting },
            code: None,
            token: None,
            paired_token: paired,
            tx,
            ctl,
        };
        live.notify();
        self.live.insert(id, live);
        id
    }

    pub fn update_info(&mut self, id: u64, info: DeviceInfo) {
        let Some(d) = self.live.get_mut(&id) else { return };
        d.info = info;
        if let Some(t) = d.paired_token.clone() {
            let name = d.info.name.clone();
            self.rename(&t, &name);
        }
    }

    /// Keep the stored name current, so the list of paired devices stays recognisable.
    fn rename(&mut self, token: &str, name: &str) {
        if self.known.get(token).is_some_and(|n| n != name) {
            self.known.insert(token.to_string(), name.to_string());
            self.save();
        }
    }

    pub fn remove(&mut self, id: u64) {
        self.live.remove(&id);
    }

    /// The device's current info, but only if it has been paired. Streaming
    /// must never start for a device that has not been approved on the PC.
    pub fn paired_info(&self, id: u64) -> Option<DeviceInfo> {
        self.live.get(&id).filter(|d| d.status == Status::Paired).map(|d| d.info.clone())
    }

    pub fn list(&self) -> Vec<DeviceView> {
        let mut v: Vec<_> = self
            .live
            .iter()
            .map(|(id, d)| DeviceView {
                id: *id,
                info: d.info.clone(),
                status: d.status,
                key: d.paired_token.as_deref().map(key_of),
            })
            .collect();
        v.sort_by_key(|d| d.id);
        v
    }

    pub fn start_pairing(&mut self, id: u64) -> Result<()> {
        let Some(d) = self.live.get_mut(&id) else { bail!("no such device") };
        if d.status == Status::Paired {
            bail!("already paired");
        }
        d.code = Some(format!("{:04}", rand::random_range(0..10_000)));
        d.status = Status::Pairing;
        d.notify();
        Ok(())
    }

    pub fn confirm(&mut self, id: u64, code: &str) -> Result<()> {
        let Some(d) = self.live.get_mut(&id) else { bail!("no such device") };
        if d.status != Status::Pairing || d.code.as_deref() != Some(code.trim()) {
            bail!("wrong code");
        }
        let bytes: [u8; 16] = rand::random();
        let token: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
        d.status = Status::Paired;
        d.code = None;
        d.paired_token = Some(token.clone());
        d.token = Some(token.clone());
        d.notify();
        d.token = None; // only ever sent once
        self.known.insert(token, d.info.name.clone());
        self.save();
        Ok(())
    }

    /// Every stored pairing, sorted by name. Includes devices that are not connected,
    /// which is what a lost or switched-off phone looks like.
    pub fn paired(&self) -> Vec<PairedView> {
        let mut v: Vec<_> = self
            .known
            .iter()
            .map(|(t, name)| PairedView {
                key: key_of(t),
                name: name.clone(),
                online: self.live.values().any(|d| d.paired_token.as_deref() == Some(t)),
            })
            .collect();
        v.sort_by(|a, b| a.name.cmp(&b.name).then(a.key.cmp(&b.key)));
        v
    }

    /// Revoke a pairing. The device's token stops working, and every connection holding it
    /// goes back to waiting and is told to stop streaming.
    pub fn unpair(&mut self, key: &str) -> Result<()> {
        let Some(token) = self.known.keys().find(|t| key_of(t) == key).cloned() else {
            bail!("no such pairing");
        };
        self.known.remove(&token);
        self.save();
        for d in self.live.values_mut().filter(|d| d.paired_token.as_deref() == Some(token.as_str())) {
            d.paired_token = None;
            d.status = Status::Waiting;
            d.code = None;
            d.notify();
            let _ = d.ctl.send(Control::Unpaired);
        }
        Ok(())
    }
}
