//! One streaming session = one virtual monitor + one GStreamer pipeline +
//! one WebRTC peer connection to the paired device.
//!
//! pipewiresrc -> size filter -> x264 (zero latency) -> RTP -> webrtcbin
//!
//! The host is the WebRTC offerer. The offer and ICE candidates travel over the
//! device's existing WebSocket (see `ServerMsg`).

use crate::pairing::{DeviceInfo, ServerMsg};
use anyhow::{anyhow, bail, Context, Result};
use gstreamer as gst;
use gstreamer::prelude::*;
use gstreamer_sdp as gst_sdp;
use gstreamer_webrtc as gst_webrtc;
use sidescreen_display::{DisplayBackend, DisplayId, DisplaySpec, FrameSource};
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
const MAX_PIXELS: f64 = 2_800_000.0;
const MAX_EDGE: f64 = 2560.0;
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

fn count_buffers(pad: gst::Pad, on_buffer: impl Fn(usize) + Send + Sync + 'static) {
    pad.add_probe(gst::PadProbeType::BUFFER, move |_, info| {
        if let Some(gst::PadProbeData::Buffer(buf)) = &info.data {
            on_buffer(buf.size());
        }
        gst::PadProbeReturn::Ok
    });
}

/// Monitor size for a device: its orientation-aware pixel size, scaled down to
/// the budget, with even dimensions (required by 4:2:0 video).
pub fn fit_size(info: &DeviceInfo) -> (u32, u32) {
    let long = info.width.max(info.height).max(2) as f64;
    let short = info.width.min(info.height).max(2) as f64;
    let k = 1.0f64.min(MAX_EDGE / long).min((MAX_PIXELS / (long * short)).sqrt());
    let even = |v: f64| (((v * k).round() as u32) & !1).max(2);
    let (l, s) = (even(long), even(short));
    if info.landscape {
        (l, s)
    } else {
        (s, l)
    }
}

fn size_caps(w: u32, h: u32) -> gst::Caps {
    gst::Caps::builder("video/x-raw").field("width", w as i32).field("height", h as i32).build()
}

pub struct Streamer {
    backend: Arc<dyn DisplayBackend>,
    display: DisplayId,
    pipeline: gst::Pipeline,
    webrtc: gst::Element,
    size_filter: gst::Element,
    stop_bus: Arc<AtomicBool>,
}

impl Streamer {
    /// Blocking: talks to D-Bus and starts GStreamer. Call from `spawn_blocking`.
    pub fn start(
        backend: Arc<dyn DisplayBackend>,
        info: &DeviceInfo,
        tx: UnboundedSender<ServerMsg>,
    ) -> Result<Self> {
        let (w, h) = fit_size(info);
        let created = backend
            .create(&DisplaySpec { name: info.name.clone(), width: w, height: h, scale: info.dpr })
            .context("could not create the virtual monitor")?;
        match Self::build(backend.clone(), created.id, &created.source, w, h, tx) {
            Ok(s) => {
                tracing::info!("streaming '{}' at {w}x{h}", info.name);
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
        w: u32,
        h: u32,
        tx: UnboundedSender<ServerMsg>,
    ) -> Result<Self> {
        let src = match source {
            FrameSource::PipeWire { node_id } => {
                format!("pipewiresrc path={node_id} do-timestamp=true keepalive-time=250")
            }
        };
        let desc = format!(
            "{src} ! capsfilter name=size caps=\"video/x-raw,width={w},height={h}\" \
             ! queue max-size-buffers=2 leaky=downstream \
             ! videoconvert ! video/x-raw,format=I420 \
             ! x264enc name=enc tune=zerolatency speed-preset=ultrafast bitrate={START_KBPS} \
               vbv-buf-capacity=200 key-int-max=120 bframes=0 \
             ! video/x-h264,profile=constrained-baseline \
             ! h264parse name=parse config-interval=-1 \
             ! rtph264pay config-interval=-1 aggregate-mode=zero-latency pt=96 \
             ! application/x-rtp,media=video,encoding-name=H264,payload=96,clock-rate=90000 \
             ! webrtcbin name=webrtc bundle-policy=max-bundle"
        );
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

        let stop_bus = Arc::new(AtomicBool::new(false));
        Self::watch_bus(&pipeline, stop_bus.clone(), tx.clone());

        let counters = Arc::new(Counters::default());
        if let Some(pad) = size_filter.static_pad("src") {
            let c = counters.clone();
            count_buffers(pad, move |_| {
                c.captured.fetch_add(1, Ordering::Relaxed);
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
        let this = Self { backend, display, pipeline, webrtc, size_filter, stop_bus };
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

    /// The device rotated or resized: renegotiate the capture size in place.
    pub fn resize(&self, info: &DeviceInfo) -> Result<()> {
        let (w, h) = fit_size(info);
        self.backend.resize(self.display, w, h)?;
        self.size_filter.set_property("caps", size_caps(w, h));
        tracing::info!("'{}' resized to {w}x{h}", info.name);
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

pub fn init() -> Result<()> {
    gst::init().map_err(|e| anyhow!("GStreamer failed to initialise: {e}"))?;
    for needed in ["pipewiresrc", "x264enc", "webrtcbin", "rtph264pay", "h264parse", "videoconvert"] {
        if gst::ElementFactory::find(needed).is_none() {
            bail!("GStreamer element '{needed}' is missing; install the matching gstreamer1 plugin package");
        }
    }
    Ok(())
}
