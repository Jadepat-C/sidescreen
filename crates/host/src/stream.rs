//! One streaming session = one virtual monitor + one GStreamer pipeline +
//! one WebRTC peer connection to the paired device.
//!
//! pipewiresrc (Linux) / d3d11screencapturesrc (Windows) -> size filter -> x264 (zero latency) -> RTP -> webrtcbin
//!
//! The host is the WebRTC offerer. The offer and ICE candidates travel over the
//! device's existing WebSocket (see `ServerMsg`).

use crate::pairing::{DeviceInfo, ServerMsg};
use anyhow::{anyhow, bail, Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_sdp as gst_sdp;
use gstreamer_webrtc as gst_webrtc;
use serde::Deserialize;
use sidescreen_display::{DisplayBackend, DisplayId, DisplaySpec, FrameSource, InputEvent};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::sync::mpsc::UnboundedSender;

/// Software x264 has to keep up, so cap the monitor size. A phone's native
/// 1080x2400 and a tablet's 2360x1640 both fit under this budget unchanged or
/// close to it.
const MAX_PIXELS: f64 = 1_000_000.0;
const MAX_EDGE: f64 = 2560.0;
/// An idle desktop repeats its last frame this often (ms). This is deliberately fast:
/// the encoder budgets every frame as if it came at the capture's 60 fps ceiling, so
/// with slow repeats (it was 250 ms) a window that has just arrived took about five
/// seconds to sharpen, a few frames at a time. At about 30 fps it settles in about a
/// second, and an unchanged picture costs only ~3% of one core.
const KEEPALIVE_MS: u32 = 33;
/// Frames between forced keyframes. At the idle repeat rate above, 120 meant a new
/// keyframe every 4 s, and each one is coarser than the refined picture it replaces,
/// so text visibly "breathed" on a still screen. Recovery after packet loss, a new
/// connection or a page reload does not depend on this: those ask for a keyframe.
const KEYFRAME_INTERVAL: u32 = 1800;
/// A picture that has not changed for this long has finished sharpening. From then
/// on, repeats are thinned to one every `IDLE_REPEAT_MS`: at the fast rate an idle
/// screen costs about 3.5 Mbps (and the device keeps decoding), against 0.4 Mbps.
const SETTLE_MS: u64 = 4_000;
const IDLE_REPEAT_MS: u64 = 250;
/// The encoder starts here and adapts between the limits using the device's
/// RTCP loss/RTT reports (there is no congestion-control element available).
const START_KBPS: u32 = 8_000;
const MIN_KBPS: u32 = 1_500;
const MAX_KBPS: u32 = 12_000;

/// Counters fed by pad probes, read once a second by the stats loop.
#[derive(Default)]
struct Counters {
    captured: AtomicU64,
    encoded: AtomicU64,
    bytes: AtomicU64,
    max_frame: AtomicU32,
}

/// Latest receiver report for our video stream.
#[derive(Default, Clone, Copy)]
struct Remote {
    rtt_ms: Option<f64>,
    loss: Option<f64>,
}

/// Decides which captured frames reach the encoder; see `SETTLE_MS`.
#[derive(Default)]
struct IdleFilter {
    last: Vec<u8>,
    changed_at: Option<Instant>,
    passed_at: Option<Instant>,
}

impl IdleFilter {
    fn keep(&mut self, frame: &[u8], now: Instant) -> bool {
        if self.last.as_slice() != frame {
            self.last.clear();
            self.last.extend_from_slice(frame);
            self.changed_at = Some(now);
            self.passed_at = Some(now);
            return true;
        }
        let settled = self
            .changed_at
            .is_some_and(|t| now.duration_since(t) >= Duration::from_millis(SETTLE_MS));
        let due = self
            .passed_at
            .map_or(true, |t| now.duration_since(t) >= Duration::from_millis(IDLE_REPEAT_MS));
        if !settled || due {
            self.passed_at = Some(now);
            return true;
        }
        false
    }
}

fn count_buffers(pad: gst::Pad, on_buffer: impl Fn(usize) + Send + Sync + 'static) {
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        if let Some(gst::PadProbeData::Buffer(buf)) = &info.data {
            on_buffer(buf.size());
        }
        gst::PadProbeReturn::Ok
    });
}

#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub width: u32,
    pub height: u32,
    /// UI scale to ask the OS for, so text on the device is readable.
    pub scale: f64,
}

const SCALES: [f64; 5] = [1.0, 1.5, 2.0, 2.5, 3.0];
/// Below this many logical pixels on the short edge, desktop apps stop fitting.
const MIN_LOGICAL_SHORT: f64 = 560.0;

/// A scale only exists for a mode if width and height divide into whole
/// logical pixels; video also needs even sizes. This is the pixel multiple that
/// guarantees both.
fn step_for(scale: f64) -> u32 {
    if (scale - 2.5).abs() < 0.01 {
        10
    } else if (scale - 1.5).abs() < 0.01 || (scale - 3.0).abs() < 0.01 {
        6
    } else {
        2
    }
}

/// Size and scale of the monitor for a device. The size is the device's
/// orientation-aware pixel size scaled down to the encoder budget; the scale is
/// the one closest to the device's natural pixel density that still leaves a
/// usable desktop. On rotation pass `keep_scale` so text stays the same size.
pub fn plan_layout(info: &DeviceInfo, keep_scale: Option<f64>) -> Layout {
    let long = info.width.max(info.height).max(2) as f64;
    let short = info.width.min(info.height).max(2) as f64;
    // SIDESCREEN_MAX_MPIXELS (e.g. 1.0) lowers the pixel budget, to test whether a
    // device's decoder or the network is what makes the picture lag.
    let max_pixels = std::env::var("SIDESCREEN_MAX_MPIXELS")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .filter(|m| *m >= 0.2)
        .map_or(MAX_PIXELS, |m| m * 1_000_000.0);
    let k = 1.0f64.min(MAX_EDGE / long).min((max_pixels / (long * short)).sqrt());
    let (pl, ps) = (long * k, short * k);
    let natural = info.dpr.max(1.0) * k;
    let scale = keep_scale.unwrap_or_else(|| {
        SCALES
            .iter()
            .copied()
            .filter(|s| ps / s >= MIN_LOGICAL_SHORT)
            .min_by(|a, b| (a - natural).abs().total_cmp(&(b - natural).abs()))
            .unwrap_or(1.0)
    });
    let step = step_for(scale);
    let snap = |v: f64| (((v as u32) / step) * step).max(step);
    let (l, s) = (snap(pl), snap(ps));
    let (width, height) = if info.landscape { (l, s) } else { (s, l) };
    Layout { width, height, scale }
}

fn size_caps(w: u32, h: u32) -> gst::Caps {
    gst::Caps::builder("video/x-raw").field("width", w as i32).field("height", h as i32).build()
}

/// Input as the device sends it: positions are fractions (0..1) of the video,
/// so the device never needs to know the monitor's pixel size.
#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum WireInput {
    PointerMove { x: f64, y: f64 },
    PointerButton { button: u8, pressed: bool },
    Scroll { dx: f64, dy: f64 },
    TouchDown { slot: u32, x: f64, y: f64 },
    TouchMove { slot: u32, x: f64, y: f64 },
    TouchUp { slot: u32 },
}

/// Drop motion events that a later one in the same batch supersedes, keeping
/// everything else (presses, releases) in order. Without this a burst of
/// events behind a slow call turns into visible lag.
fn coalesce(batch: Vec<InputEvent>) -> Vec<InputEvent> {
    let mut out: Vec<InputEvent> = Vec::with_capacity(batch.len());
    let mut pending_pointer: Option<usize> = None;
    let mut pending_touch: std::collections::HashMap<u32, usize> = Default::default();
    for ev in batch {
        match ev {
            InputEvent::PointerMove { .. } => match pending_pointer {
                Some(i) => out[i] = ev,
                None => {
                    pending_pointer = Some(out.len());
                    out.push(ev);
                }
            },
            InputEvent::TouchMove { slot, .. } => match pending_touch.get(&slot) {
                Some(&i) => out[i] = ev,
                None => {
                    pending_touch.insert(slot, out.len());
                    out.push(ev);
                }
            },
            InputEvent::TouchDown { slot, .. } | InputEvent::TouchUp { slot } => {
                pending_touch.remove(&slot);
                out.push(ev);
            }
            InputEvent::PointerButton { .. } => {
                pending_pointer = None; // a click must see the pointer where it was
                out.push(ev);
            }
            InputEvent::Scroll { .. } => out.push(ev),
        }
    }
    out
}

pub struct Streamer {
    backend: Arc<dyn DisplayBackend>,
    display: DisplayId,
    pipeline: gst::Pipeline,
    webrtc: gst::Element,
    size_filter: gst::Element,
    stop_bus: Arc<AtomicBool>,
    layout: Mutex<Layout>,
    input_tx: std::sync::mpsc::Sender<InputEvent>,
}

impl Streamer {
    /// Blocking: talks to D-Bus and starts GStreamer. Call from `spawn_blocking`.
    pub fn start(
        backend: Arc<dyn DisplayBackend>,
        info: &DeviceInfo,
        tx: UnboundedSender<ServerMsg>,
    ) -> Result<Self> {
        let layout = plan_layout(info, None);
        let (w, h) = (layout.width, layout.height);
        let created = backend
            .create(&DisplaySpec { name: info.name.clone(), width: w, height: h, scale: layout.scale })
            .context("could not create the virtual monitor")?;
        match Self::build(backend.clone(), created.id, &created.source, layout, tx) {
            Ok(s) => {
                tracing::info!("streaming '{}' at {w}x{h}, scale {}", info.name, layout.scale);
                s.apply_scale(layout);
                Ok(s)
            }
            Err(e) => {
                let _ = backend.destroy(created.id);
                Err(e)
            }
        }
    }

    fn build(
        backend: Arc<dyn DisplayBackend>,
        display: DisplayId,
        source: &FrameSource,
        layout: Layout,
        tx: UnboundedSender<ServerMsg>,
    ) -> Result<Self> {
        let (w, h) = (layout.width, layout.height);
        let src = match source {
            FrameSource::PipeWire { node_id } => {
                // always-copy is required with keepalive: without a private copy the
                // repeated frame aliases a PipeWire buffer that is already being
                // overwritten, which shows stale or half-updated content.
                format!("pipewiresrc path={node_id} do-timestamp=true keepalive-time={KEEPALIVE_MS} always-copy=true")
            }
            FrameSource::Windows { monitor_handle, .. } => {
                // Direct3D desktop duplication of the virtual monitor. d3d11convert does the
                // scaling on the GPU, d3d11download brings the frame into system memory for x264.
                // Desktop duplication only delivers a frame when something changes, so the
                // frame-rate cap also makes it repeat the last one on a static screen.
                format!(
                    "d3d11screencapturesrc monitor-handle={monitor_handle} show-cursor=true \
                     ! d3d11convert ! d3d11download ! video/x-raw,framerate=60/1"
                )
            }
        };
        let desc = format!(
            "{src} ! capsfilter name=size caps=\"video/x-raw,width={w},height={h}\" \
             ! valve name=gate drop=true \
             ! queue max-size-buffers=2 leaky=downstream \
             ! videoconvert ! video/x-raw,format=I420 \
             ! x264enc name=enc tune=zerolatency speed-preset=ultrafast bitrate={START_KBPS} \
               vbv-buf-capacity=200 key-int-max={KEYFRAME_INTERVAL} bframes=0 \
             ! video/x-h264,profile=constrained-baseline \
             ! h264parse name=parse config-interval=-1 \
             ! rtph264pay config-interval=-1 aggregate-mode=zero-latency pt=96 \
             ! application/x-rtp,media=video,encoding-name=H264,payload=96,clock-rate=90000 \
             ! webrtcbin name=webrtc bundle-policy=max-bundle"
        );
        tracing::debug!("pipeline: {desc}");
        let pipeline = gst::parse::launch(&desc)
            .context("could not build the video pipeline")?
            .downcast::<gst::Pipeline>()
            .map_err(|_| anyhow!("pipeline is not a gst::Pipeline"))?;
        let webrtc = pipeline.by_name("webrtc").ok_or_else(|| anyhow!("no webrtcbin"))?;
        let size_filter = pipeline.by_name("size").ok_or_else(|| anyhow!("no size filter"))?;

        // Local ICE candidates go to the device.
        let ice_tx = tx.clone();
        webrtc.connect("on-ice-candidate", false, move |values| {
            let mline = values[1].get::<u32>().ok()?;
            let candidate = values[2].get::<String>().ok()?;
            let _ = ice_tx.send(ServerMsg::Ice { mline, candidate });
            None
        });

        // The first frames are encoded before the device is connected and are lost. As
        // soon as the connection is up, and again shortly after in case the first
        // one was too early for the receiver, send a fresh full frame.
        // The encoder stays idle behind a closed valve until then: a pipeline that
        // runs into a webrtcbin with no connection backs up, and recovers badly once
        // the device finally connects (seconds of frozen picture).
        if let (Some(enc), Some(gate)) = (pipeline.by_name("enc"), pipeline.by_name("gate")) {
            let weak = enc.downgrade();
            webrtc.connect_notify(Some("connection-state"), move |w, _| {
                let state = w.property::<gst_webrtc::WebRTCPeerConnectionState>("connection-state");
                tracing::info!("webrtc connection: {state:?}");
                if state != gst_webrtc::WebRTCPeerConnectionState::Connected {
                    return;
                }
                gate.set_property("drop", false);
                let weak = weak.clone();
                std::thread::spawn(move || {
                    for wait in [0u64, 300, 1000] {
                        std::thread::sleep(Duration::from_millis(wait));
                        match weak.upgrade() {
                            Some(enc) => force_keyframe(&enc),
                            None => return,
                        }
                    }
                });
            });
        }

        let stop_bus = Arc::new(AtomicBool::new(false));
        Self::watch_bus(&pipeline, stop_bus.clone(), tx.clone());

        // When the device connects, downstream caps settle and ask the capture source to
        // renegotiate. That tears the capture stream down and reconnects it, and a still
        // desktop then sends no new frame, so the device sees nothing until something
        // moves. Our own size changes reconfigure the filter's *input* side, so they
        // are unaffected; only requests arriving from downstream are dropped.
        if let Some(pad) = size_filter.static_pad("src") {
            pad.add_probe(gst::PadProbeType::EVENT_UPSTREAM, |_, info| match &info.data {
                Some(gst::PadProbeData::Event(ev)) if ev.type_() == gst::EventType::Reconfigure => {
                    gst::PadProbeReturn::Drop
                }
                _ => gst::PadProbeReturn::Ok,
            });
        }

        let counters = Arc::new(Counters::default());
        if let Some(pad) = size_filter.static_pad("src") {
            let c = counters.clone();
            count_buffers(pad, move |_| {
                c.captured.fetch_add(1, Ordering::Relaxed);
            });
        }
        // Fast repeats only help while the picture is still sharpening. Once the
        // capture has been identical for SETTLE_MS, pass one frame per IDLE_REPEAT_MS
        // and drop the rest. Any change passes at once and restarts the fast rate.
        if let Some(pad) = size_filter.static_pad("src") {
            let state = Mutex::new(IdleFilter::default());
            pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
                let Some(gst::PadProbeData::Buffer(buf)) = &info.data else {
                    return gst::PadProbeReturn::Ok;
                };
                let Ok(map) = buf.map_readable() else { return gst::PadProbeReturn::Ok };
                let mut f = state.lock().unwrap();
                if f.keep(map.as_slice(), Instant::now()) {
                    gst::PadProbeReturn::Ok
                } else {
                    gst::PadProbeReturn::Drop
                }
            });
        }

        if let Some(pad) = pipeline.by_name("parse").and_then(|e| e.static_pad("src")) {
            let c = counters.clone();
            count_buffers(pad, move |size| {
                c.encoded.fetch_add(1, Ordering::Relaxed);
                c.bytes.fetch_add(size as u64, Ordering::Relaxed);
                c.max_frame.fetch_max(size as u32, Ordering::Relaxed);
            });
        }
        if let Some(enc) = pipeline.by_name("enc") {
            Self::spawn_stats_loop(&webrtc, &enc, counters, stop_bus.clone(), tx.clone());
        }

        pipeline.set_state(gst::State::Playing).context("pipeline would not start")?;
        // Input runs on its own thread so a slow D-Bus call never blocks the
        // WebSocket task, and bursts can be coalesced.
        let (input_tx, input_rx) = std::sync::mpsc::channel::<InputEvent>();
        {
            let backend = backend.clone();
            std::thread::spawn(move || {
                backend.session_ready(display);

                // After the pointer stops, some compositors need its position sent
                // again (see `DisplayBackend::pointer_settle_ms`). The middle send is
                // one pixel off so it counts as a real change.
                let settle = backend.pointer_settle_ms();
                let mut resend: Option<(InputEvent, u8)> = None;
                loop {
                    let first = match resend.take() {
                        Some((last, step)) => {
                            match input_rx.recv_timeout(Duration::from_millis(settle[step as usize])) {
                                Ok(ev) => ev,
                                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                                    let ev = match (&last, step) {
                                        (InputEvent::PointerMove { x, y }, 1) => InputEvent::PointerMove { x: x + 1.0, y: *y },
                                        _ => last.clone(),
                                    };
                                    let _ = backend.inject(display, &ev);
                                    if (step as usize) + 1 < settle.len() {
                                        resend = Some((last, step + 1));
                                    }
                                    continue;
                                }
                                Err(_) => break,
                            }
                        }
                        None => match input_rx.recv() {
                            Ok(ev) => ev,
                            Err(_) => break,
                        },
                    };
                    let mut batch = vec![first];
                    batch.extend(input_rx.try_iter());
                    for ev in coalesce(batch) {
                        if let Err(e) = backend.inject(display, &ev) {
                            tracing::warn!("input not delivered: {e:#}");
                        }
                        resend = (matches!(ev, InputEvent::PointerMove { .. }) && !settle.is_empty()).then(|| (ev.clone(), 0));
                    }
                }
            });
        }
        let this = Self { backend, display, pipeline, webrtc, size_filter, stop_bus, layout: Mutex::new(layout), input_tx };
        this.create_offer(tx);
        Ok(this)
    }

    fn watch_bus(pipeline: &gst::Pipeline, stop: Arc<AtomicBool>, tx: UnboundedSender<ServerMsg>) {
        let Some(bus) = pipeline.bus() else { return };
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(300)) else { continue };
                if let gst::MessageView::Error(err) = msg.view() {
                    tracing::error!("pipeline error: {} ({:?})", err.error(), err.debug());
                    let _ = tx.send(ServerMsg::Error { message: err.error().to_string() });
                    break;
                }
            }
        });
    }

    /// Once a second: read the receiver report, adapt the bitrate, tell the
    /// device (for its overlay) and log a line for debugging lag.
    fn spawn_stats_loop(
        webrtc: &gst::Element,
        enc: &gst::Element,
        counters: Arc<Counters>,
        stop: Arc<AtomicBool>,
        tx: UnboundedSender<ServerMsg>,
    ) {
        let webrtc = webrtc.downgrade();
        let enc = enc.downgrade();
        std::thread::spawn(move || {
            let remote = Arc::new(Mutex::new(Remote::default()));
            let mut target = START_KBPS;
            let mut hold_until = Instant::now();
            let mut last = Instant::now();
            let mut tick = 0u32;
            while !stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_secs(1));
                let (Some(webrtc), Some(enc)) = (webrtc.upgrade(), enc.upgrade()) else { break };

                // Ask webrtcbin for fresh RTCP-derived stats; the reply lands in `remote`.
                let sink = remote.clone();
                let promise = gst::Promise::with_change_func(move |reply| {
                    let Ok(Some(stats)) = reply else { return };
                    for (_, value) in stats.iter() {
                        let Ok(s) = value.get::<gst::Structure>() else { continue };
                        if s.get::<gst_webrtc::WebRTCStatsType>("type").ok()
                            != Some(gst_webrtc::WebRTCStatsType::RemoteInboundRtp)
                        {
                            continue;
                        }
                        let mut r = sink.lock().unwrap();
                        r.rtt_ms = s.get::<f64>("round-trip-time").ok().map(|v| v * 1000.0);
                        r.loss = s.get::<f64>("fraction-lost").ok();
                    }
                });
                webrtc.emit_by_name::<()>("get-stats", &[&None::<gst::Pad>, &promise]);

                let secs = last.elapsed().as_secs_f64().max(0.001);
                last = Instant::now();
                let captured = counters.captured.swap(0, Ordering::Relaxed) as f64 / secs;
                let encoded = counters.encoded.swap(0, Ordering::Relaxed) as f64 / secs;
                let kbps = (counters.bytes.swap(0, Ordering::Relaxed) as f64 * 8.0 / 1000.0 / secs) as u32;
                let max_frame_kb = counters.max_frame.swap(0, Ordering::Relaxed) / 1024;
                let r = *remote.lock().unwrap();

                // Back off fast on loss or a growing RTT, creep back up when clean.
                let bad = r.loss.is_some_and(|l| l > 0.04) || r.rtt_ms.is_some_and(|t| t > 200.0);
                let clean = r.loss.is_some_and(|l| l < 0.01) && r.rtt_ms.is_some_and(|t| t < 100.0);
                let before = target;
                if bad {
                    target = (target * 7 / 10).max(MIN_KBPS);
                    hold_until = Instant::now() + Duration::from_secs(4);
                } else if clean && Instant::now() >= hold_until && kbps * 10 >= target * 6 {
                    // Only raise the limit when the stream is actually using most of it.
                    target = (target + target / 16).min(MAX_KBPS);
                }
                if target != before {
                    enc.set_property("bitrate", target);
                    tracing::info!("bitrate {before} -> {target} kbps (loss {:?}, rtt {:?} ms)", r.loss, r.rtt_ms);
                }

                let _ = tx.send(ServerMsg::Stats {
                    capture_fps: captured,
                    encode_fps: encoded,
                    kbps,
                    target_kbps: target,
                    max_frame_kb,
                    rtt_ms: r.rtt_ms,
                    loss_pct: r.loss.map(|l| l * 100.0),
                });
                tick += 1;
                if tick % 5 == 0 {
                    tracing::info!(
                        "stream: capture {captured:.0} fps, encode {encoded:.0} fps, {kbps} kbps (target {target}), \
                         biggest frame {max_frame_kb} KB, rtt {:?} ms, loss {:?}%",
                        r.rtt_ms.map(|v| v.round()),
                        r.loss.map(|l| (l * 1000.0).round() / 10.0),
                    );
                }
            }
        });
    }

    fn create_offer(&self, tx: UnboundedSender<ServerMsg>) {
        let webrtc = self.webrtc.downgrade();
        let promise = gst::Promise::with_change_func(move |reply| {
            let Some(webrtc) = webrtc.upgrade() else { return };
            let offer = match reply {
                Ok(Some(reply)) => reply
                    .value("offer")
                    .ok()
                    .and_then(|v| v.get::<gst_webrtc::WebRTCSessionDescription>().ok()),
                _ => None,
            };
            let Some(offer) = offer else {
                let _ = tx.send(ServerMsg::Error { message: "could not create a WebRTC offer".into() });
                return;
            };
            // Send the offer before set-local-description: that call is what
            // starts ICE candidate gathering, and candidates must follow the offer.
            let _ = tx.send(ServerMsg::Offer { sdp: offer.sdp().to_string() });
            webrtc.emit_by_name::<()>("set-local-description", &[&offer, &None::<gst::Promise>]);
        });
        self.webrtc.emit_by_name::<()>("create-offer", &[&None::<gst::Structure>, &promise]);
    }

    pub fn handle_answer(&self, sdp: &str) -> Result<()> {
        let sdp = gst_sdp::SDPMessage::parse_buffer(sdp.as_bytes())
            .map_err(|_| anyhow!("device sent an invalid SDP answer"))?;
        let answer = gst_webrtc::WebRTCSessionDescription::new(gst_webrtc::WebRTCSDPType::Answer, sdp);
        self.webrtc.emit_by_name::<()>("set-remote-description", &[&answer, &None::<gst::Promise>]);
        Ok(())
    }

    pub fn add_ice(&self, mline: u32, candidate: &str) {
        self.webrtc.emit_by_name::<()>("add-ice-candidate", &[&mline, &candidate]);
    }

    /// Apply the UI scale once the OS has the monitor at this size. Done on a
    /// separate thread: the monitor only appears after the capture attaches and
    /// the OS can take a moment, and the video offer must not wait for it.
    fn apply_scale(&self, layout: Layout) {
        let backend = self.backend.clone();
        let display = self.display;
        std::thread::spawn(move || {
            if let Err(e) = backend.set_scale(display, layout.width, layout.height, layout.scale) {
                tracing::warn!("could not set the monitor scale: {e:#}");
            }
        });
    }

    pub fn display(&self) -> DisplayId {
        self.display
    }

    pub fn force_keyframe(&self) {
        if let Some(enc) = self.pipeline.by_name("enc") {
            force_keyframe(&enc);
        }
    }

    /// Forward a touch/pointer event from the device to its monitor.
    pub fn input(&self, ev: WireInput) {
        let l = *self.layout.lock().unwrap();
        let (w, h) = (l.width as f64, l.height as f64);
        // Stay strictly inside the monitor: the last pixel can fall off the edge.
        let px = |v: f64| v.clamp(0.0, 1.0) * (w - 1.0);
        let py = |v: f64| v.clamp(0.0, 1.0) * (h - 1.0);
        let event = match ev {
            WireInput::PointerMove { x, y } => InputEvent::PointerMove { x: px(x), y: py(y) },
            WireInput::PointerButton { button, pressed } => InputEvent::PointerButton { button, pressed },
            WireInput::Scroll { dx, dy } => InputEvent::Scroll { dx, dy },
            WireInput::TouchDown { slot, x, y } => InputEvent::TouchDown { slot, x: px(x), y: py(y) },
            WireInput::TouchMove { slot, x, y } => InputEvent::TouchMove { slot, x: px(x), y: py(y) },
            WireInput::TouchUp { slot } => InputEvent::TouchUp { slot },
        };
        tracing::trace!("input {event:?}");
        let _ = self.input_tx.send(event);
    }

    /// The device rotated or resized: renegotiate the capture size in place.
    /// The scale is kept so text stays the same size.
    pub fn resize(&self, info: &DeviceInfo) -> Result<()> {
        let keep = self.layout.lock().unwrap().scale;
        let layout = plan_layout(info, Some(keep));
        {
            let mut current = self.layout.lock().unwrap();
            if (current.width, current.height) == (layout.width, layout.height) {
                return Ok(()); // same size: nothing to do
            }
            *current = layout;
        }
        self.backend.resize(self.display, layout.width, layout.height)?;
        self.size_filter.set_property("caps", size_caps(layout.width, layout.height));
        tracing::info!("'{}' resized to {}x{}", info.name, layout.width, layout.height);
        self.apply_scale(layout);
        Ok(())
    }

    /// Blocking. Stops the pipeline first so nothing reads from a monitor that
    /// is about to disappear, then removes the monitor.
    pub fn stop(self) {
        self.stop_bus.store(true, Ordering::Relaxed);
        let _ = self.pipeline.set_state(gst::State::Null);
        // Wait until the state change completes before tearing the monitor down.
        let _ = self.pipeline.state(gst::ClockTime::from_seconds(2));
        if let Err(e) = self.backend.destroy(self.display) {
            tracing::warn!("could not remove the virtual monitor: {e}");
        }
    }
}

/// Ask the encoder for a full (IDR) frame with fresh parameter sets. A device that
/// joins a still desktop would otherwise wait for the next scheduled keyframe, which
/// on an idle screen can be many seconds away, and show nothing until then.
fn force_keyframe(enc: &gst::Element) {
    let ev = gst::event::CustomUpstream::new(
        gst::Structure::builder("GstForceKeyUnit").field("all-headers", true).build(),
    );
    if let Some(pad) = enc.static_pad("src") {
        pad.send_event(ev);
    }
}

pub fn init() -> Result<()> {
    gst::init().map_err(|e| anyhow!("GStreamer failed to initialise: {e}"))?;
    let capture = if cfg!(windows) { "d3d11screencapturesrc" } else { "pipewiresrc" };
    for needed in [capture, "x264enc", "webrtcbin", "rtph264pay", "h264parse", "videoconvert"] {
        if gst::ElementFactory::find(needed).is_none() {
            bail!("GStreamer element '{needed}' is missing; install the matching gstreamer1 plugin package");
        }
    }
    Ok(())
}
