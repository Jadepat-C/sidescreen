mod pairing;
mod stream;

use axum::{
    extract::{
        ws::{Message, WebSocket, WebSocketUpgrade},
        ConnectInfo, Path, State,
    },
    http::StatusCode,
    response::{Html, IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use futures_util::{SinkExt, StreamExt};
use pairing::{Control, DeviceInfo, DeviceView, PairedView, Registry, ServerMsg};
use sidescreen_display::{DisplayBackend, DisplayId};
use stream::{Streamer, WireInput};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, net::SocketAddr, sync::Arc};
use tokio::sync::{mpsc, Mutex};

const CLIENT_HTML: &str = include_str!("../web/index.html");
const ADMIN_HTML: &str = include_str!("../web/admin.html");

#[derive(Clone)]
struct App {
    reg: Arc<Mutex<Registry>>,
    /// None when this OS/desktop has no usable display backend; pairing still
    /// works, streaming reports an error to the device.
    backend: Option<Arc<dyn DisplayBackend>>,
    /// Device id -> the monitor it is streaming. Lets the admin send windows to a device.
    streaming: Arc<std::sync::Mutex<HashMap<u64, DisplayId>>>,
    /// Address a phone or tablet opens, and its QR code as SVG, so the admin page can
    /// show them without anyone reading a terminal.
    connect: Arc<Connect>,
}

#[derive(Serialize, Clone)]
struct Connect {
    url: String,
    qr_svg: String,
    /// This PC's LAN address, as shown in `url`.
    ip: String,
    /// The same page by the PC's `<name>.local` name. It keeps working if the IP changes, as long
    /// as the network and the device resolve mDNS names. None if the PC's name is unusable.
    name_url: Option<String>,
    /// Hardware address of the LAN interface, which is what a router's DHCP reservation needs.
    mac: Option<String>,
}

/// What a device may ask: no secrets, and the address is the one it already opened.
#[derive(Serialize)]
struct Address {
    name_url: Option<String>,
}

async fn address(State(app): State<App>) -> Json<Address> {
    Json(Address { name_url: app.connect.name_url.clone() })
}

/// A device uses this to test, from its own browser, whether it can reach the PC by name.
async fn ping() -> impl IntoResponse {
    ([(axum::http::header::CACHE_CONTROL, "no-store")], StatusCode::NO_CONTENT)
}

/// The PC's name as one DNS label, for its `<name>.local` address. None when it is not something
/// a browser can use as a host name (empty, spaces, non-ASCII) or is just the default "localhost".
fn mdns_label() -> Option<String> {
    let raw = std::env::var("COMPUTERNAME")
        .ok()
        .or_else(|| std::fs::read_to_string("/proc/sys/kernel/hostname").ok())
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())?;
    let name = raw.trim().split('.').next()?.to_string();
    let valid = !name.is_empty()
        && name.len() <= 63
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.to_ascii_lowercase().starts_with("localhost");
    valid.then_some(name)
}

#[cfg(target_os = "linux")]
fn mac_of(ip: std::net::IpAddr) -> Option<String> {
    let (iface, _) = local_ip_address::list_afinet_netifas().ok()?.into_iter().find(|(_, a)| *a == ip)?;
    let mac = std::fs::read_to_string(format!("/sys/class/net/{iface}/address")).ok()?;
    Some(mac.trim().to_string())
}

#[cfg(not(target_os = "linux"))]
fn mac_of(_ip: std::net::IpAddr) -> Option<String> {
    None
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ClientMsg {
    Hello {
        token: Option<String>,
        #[serde(flatten)]
        info: DeviceInfo,
    },
    Info {
        #[serde(flatten)]
        info: DeviceInfo,
    },
    /// The paired device wants its monitor + video stream.
    Start,
    Answer { sdp: String },
    Ice { mline: u32, candidate: String },
    /// The device has a connection but no picture: send a full frame now.
    Keyframe,
    /// Touch/pointer input for the device's monitor.
    Input {
        #[serde(flatten)]
        event: WireInput,
    },
}

#[derive(Deserialize)]
struct ConfirmBody {
    code: String,
}

/// Admin endpoints control which devices may become monitors, so they are
/// reachable from the PC itself only.
fn require_local(addr: SocketAddr) -> Result<(), Response> {
    if addr.ip().is_loopback() {
        Ok(())
    } else {
        Err((StatusCode::FORBIDDEN, "admin is only available on the host machine").into_response())
    }
}

async fn client_page() -> Html<&'static str> {
    Html(CLIENT_HTML)
}

async fn admin_page(ConnectInfo(addr): ConnectInfo<SocketAddr>) -> Result<Html<&'static str>, Response> {
    require_local(addr)?;
    Ok(Html(ADMIN_HTML))
}

async fn connect_info(
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    State(app): State<App>,
) -> Result<Json<Connect>, Response> {
    require_local(addr)?;
    Ok(Json((*app.connect).clone()))
}

#[derive(Serialize)]
struct DeviceOut {
    #[serde(flatten)]
    view: DeviceView,
    /// Has a monitor right now, so windows can be sent to it.
    streaming: bool,
}

async fn list_devices(
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    State(app): State<App>,
) -> Result<Json<Vec<DeviceOut>>, Response> {
    require_local(addr)?;
    let streaming = app.streaming.lock().unwrap().clone();
    let devices = app.reg.lock().await.list();
    Ok(Json(devices.into_iter().map(|view| DeviceOut { streaming: streaming.contains_key(&view.id), view }).collect()))
}

#[derive(Serialize)]
struct WindowOut {
    id: u64,
    title: String,
    app: String,
    minimized: bool,
    /// The device whose monitor the window is on, if any.
    device: Option<u64>,
}

#[derive(Serialize)]
struct WindowsOut {
    available: bool,
    /// Why windows cannot be listed, for the admin to show.
    error: Option<String>,
    windows: Vec<WindowOut>,
}

async fn list_windows(
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    State(app): State<App>,
) -> Result<Json<WindowsOut>, Response> {
    require_local(addr)?;
    let unavailable = |why: String| Json(WindowsOut { available: false, error: Some(why), windows: vec![] });
    let Some(backend) = app.backend.clone() else {
        return Ok(unavailable("this PC has no supported display backend".into()));
    };
    let streaming = app.streaming.lock().unwrap().clone();
    match tokio::task::spawn_blocking(move || backend.list_windows()).await {
        Ok(Ok(list)) => Ok(Json(WindowsOut {
            available: true,
            error: None,
            windows: list
                .into_iter()
                .map(|w| WindowOut {
                    id: w.id,
                    title: w.title,
                    app: w.app,
                    minimized: w.minimized,
                    device: w
                        .on_display
                        .and_then(|d| streaming.iter().find(|(_, shown)| **shown == d).map(|(dev, _)| *dev)),
                })
                .collect(),
        })),
        Ok(Err(e)) => Ok(unavailable(format!("{e:#}"))),
        Err(e) => Ok(unavailable(format!("window listing failed: {e}"))),
    }
}

#[derive(Deserialize)]
struct MoveBody {
    /// The device to send the window to; none sends it back to the PC's main monitor.
    device: Option<u64>,
}

async fn move_window(
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    State(app): State<App>,
    Path(window): Path<u64>,
    Json(body): Json<MoveBody>,
) -> Result<StatusCode, Response> {
    require_local(addr)?;
    let bad = |m: String| (StatusCode::BAD_REQUEST, m).into_response();
    let backend = app.backend.clone().ok_or_else(|| bad("this PC has no supported display backend".into()))?;
    let to = match body.device {
        Some(dev) => Some(
            app.streaming
                .lock()
                .unwrap()
                .get(&dev)
                .copied()
                .ok_or_else(|| bad("that device is not showing a monitor right now".into()))?,
        ),
        None => None,
    };
    match tokio::task::spawn_blocking(move || backend.move_window(window, to, to.is_some())).await {
        Ok(Ok(())) => Ok(StatusCode::NO_CONTENT),
        Ok(Err(e)) => Err(bad(format!("{e:#}"))),
        Err(e) => Err(bad(format!("move failed: {e}"))),
    }
}

async fn pair_device(
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    State(app): State<App>,
    Path(id): Path<u64>,
) -> Result<StatusCode, Response> {
    require_local(addr)?;
    app.reg
        .lock()
        .await
        .start_pairing(id)
        .map(|_| StatusCode::NO_CONTENT)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()).into_response())
}

async fn confirm_device(
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    State(app): State<App>,
    Path(id): Path<u64>,
    Json(body): Json<ConfirmBody>,
) -> Result<StatusCode, Response> {
    require_local(addr)?;
    app.reg
        .lock()
        .await
        .confirm(id, &body.code)
        .map(|_| StatusCode::NO_CONTENT)
        .map_err(|e| (StatusCode::BAD_REQUEST, e.to_string()).into_response())
}

async fn list_paired(
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    State(app): State<App>,
) -> Result<Json<Vec<PairedView>>, Response> {
    require_local(addr)?;
    Ok(Json(app.reg.lock().await.paired()))
}

/// Revoke a pairing, for a connected device or one that is offline.
async fn unpair_device(
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    State(app): State<App>,
    Path(key): Path<String>,
) -> Result<StatusCode, Response> {
    require_local(addr)?;
    app.reg
        .lock()
        .await
        .unpair(&key)
        .map(|_| StatusCode::NO_CONTENT)
        .map_err(|e| (StatusCode::NOT_FOUND, e.to_string()).into_response())
}

async fn ws_handler(ws: WebSocketUpgrade, State(app): State<App>) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_ws(socket, app))
}

async fn handle_ws(socket: WebSocket, app: App) {
    let (mut sink, mut stream) = socket.split();
    let (tx, mut rx) = mpsc::unbounded_channel::<ServerMsg>();

    let writer = tokio::spawn(async move {
        while let Some(msg) = rx.recv().await {
            let Ok(text) = serde_json::to_string(&msg) else { continue };
            if sink.send(Message::Text(text.into())).await.is_err() {
                break;
            }
        }
    });

    let (ctl_tx, mut ctl_rx) = mpsc::unbounded_channel::<Control>();
    let mut id: Option<u64> = None;
    let mut streamer: Option<Arc<Streamer>> = None;
    loop {
        let msg = tokio::select! {
            m = stream.next() => match m {
                Some(Ok(m)) => m,
                _ => break,
            },
            // The PC revoked this device: drop its monitor and input at once, but keep the
            // connection so the device shows "waiting" and can be paired again.
            Some(Control::Unpaired) = ctl_rx.recv() => {
                tracing::info!("device {} unpaired", id.unwrap_or(0));
                stop_streaming(&app, id, &mut streamer).await;
                continue;
            }
        };
        let Message::Text(text) = msg else { continue };
        let Ok(parsed) = serde_json::from_str::<ClientMsg>(&text) else { continue };
        match parsed {
            ClientMsg::Hello { token, info } if id.is_none() => {
                tracing::info!("device connected: {} ({}x{})", info.name, info.width, info.height);
                id = Some(app.reg.lock().await.register(info, token, tx.clone(), ctl_tx.clone()));
            }
            ClientMsg::Info { info } => {
                let Some(id) = id else { continue };
                app.reg.lock().await.update_info(id, info.clone());
                if let Some(s) = &streamer {
                    if let Err(e) = s.resize(&info) {
                        tracing::warn!("resize failed: {e}");
                    }
                }
            }
            ClientMsg::Start if streamer.is_none() => {
                let Some(id) = id else { continue };
                let Some(info) = app.reg.lock().await.paired_info(id) else { continue };
                let Some(backend) = app.backend.clone() else {
                    let _ = tx.send(ServerMsg::Error {
                        message: "this PC has no supported display backend".into(),
                    });
                    continue;
                };
                let tx2 = tx.clone();
                match tokio::task::spawn_blocking(move || Streamer::start(backend, &info, tx2)).await {
                    Ok(Ok(s)) => {
                        app.streaming.lock().unwrap().insert(id, s.display());
                        streamer = Some(Arc::new(s));
                    }
                    Ok(Err(e)) => {
                        tracing::error!("could not start the stream: {e:#}");
                        let _ = tx.send(ServerMsg::Error { message: format!("{e:#}") });
                    }
                    Err(e) => tracing::error!("stream task failed: {e}"),
                }
            }
            ClientMsg::Answer { sdp } => {
                if let Some(s) = &streamer {
                    if let Err(e) = s.handle_answer(&sdp) {
                        tracing::warn!("{e}");
                    }
                }
            }
            ClientMsg::Ice { mline, candidate } => {
                if let Some(s) = &streamer {
                    s.add_ice(mline, &candidate);
                }
            }
            ClientMsg::Keyframe => {
                if let Some(s) = &streamer {
                    s.force_keyframe();
                }
            }
            ClientMsg::Input { event } => {
                // Only a streaming (hence paired) device has a streamer.
                if let Some(s) = &streamer {
                    s.input(event);
                }
            }
            _ => {}
        }
    }

    stop_streaming(&app, id, &mut streamer).await;
    if let Some(id) = id {
        app.reg.lock().await.remove(id);
        tracing::info!("device {id} disconnected");
    }
    writer.abort();
}

/// End a device's stream and its monitor, if it has one.
async fn stop_streaming(app: &App, id: Option<u64>, streamer: &mut Option<Arc<Streamer>>) {
    if let Some(id) = id {
        // No longer a target for windows, before its monitor goes away.
        app.streaming.lock().unwrap().remove(&id);
    }
    if let Some(s) = streamer.take() {
        // Only the connection task holds the Arc, so we can take ownership to stop it.
        if let Ok(s) = Arc::try_unwrap(s) {
            let _ = tokio::task::spawn_blocking(move || s.stop()).await;
        }
    }
}

#[cfg(target_os = "linux")]
fn make_backend() -> Option<Arc<dyn DisplayBackend>> {
    match sidescreen_backend_linux::LinuxBackend::new() {
        Ok(b) => Some(Arc::new(b)),
        Err(e) => {
            tracing::warn!("no display backend, pairing only: {e:#}");
            None
        }
    }
}

#[cfg(windows)]
fn make_backend() -> Option<Arc<dyn DisplayBackend>> {
    match sidescreen_backend_windows::WindowsBackend::new() {
        Ok(b) => Some(Arc::new(b)),
        Err(e) => {
            tracing::warn!("no display backend, pairing only: {e:#}");
            None
        }
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
fn make_backend() -> Option<Arc<dyn DisplayBackend>> {
    tracing::warn!("no display backend for this OS yet, pairing only");
    None
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "sidescreen=info".into()),
        )
        .init();

    let port: u16 = std::env::var("SIDESCREEN_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(3070);
    stream::init()?;
    let backend = make_backend();
    let lan_ip = local_ip_address::local_ip().ok();
    let lan = lan_ip.map(|ip| ip.to_string()).unwrap_or_else(|| "localhost".into());
    let url = format!("http://{lan}:{port}");
    let name_url = mdns_label().map(|n| format!("http://{n}.local:{port}"));
    let qr = qrcode::QrCode::new(url.as_bytes()).ok();
    let connect = Arc::new(Connect {
        qr_svg: qr
            .as_ref()
            .map(|q| {
                q.render::<qrcode::render::svg::Color>()
                    .min_dimensions(176, 176)
                    .quiet_zone(true)
                    .build()
            })
            .unwrap_or_default(),
        url: url.clone(),
        ip: lan.clone(),
        name_url: name_url.clone(),
        mac: lan_ip.and_then(mac_of),
    });
    let app_state = App {
        reg: Arc::new(Mutex::new(Registry::load())),
        backend,
        streaming: Default::default(),
        connect,
    };

    let router = Router::new()
        .route("/", get(client_page))
        .route("/ws", get(ws_handler))
        .route("/admin", get(admin_page))
        .route("/ping", get(ping))
        .route("/api/address", get(address))
        .route("/api/info", get(connect_info))
        .route("/api/devices", get(list_devices))
        .route("/api/devices/{id}/pair", post(pair_device))
        .route("/api/devices/{id}/confirm", post(confirm_device))
        .route("/api/paired", get(list_paired))
        .route("/api/paired/{key}/unpair", post(unpair_device))
        .route("/api/windows", get(list_windows))
        .route("/api/windows/{id}/move", post(move_window))
        .with_state(app_state);

    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;

    println!("\nOpen this on your phone/tablet (same Wi-Fi):\n  {url}\n");
    if let Some(qr) = &qr {
        println!("{}", qr.render::<qrcode::render::unicode::Dense1x2>().quiet_zone(true).build());
    }
    if let Some(n) = &name_url {
        println!("By name, which keeps working if this PC's IP changes (if your devices can resolve .local):\n  {n}\n");
    }
    println!("Pair devices on this PC at: http://localhost:{port}/admin\n");

    axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(async { let _ = tokio::signal::ctrl_c().await; })
        .await?;
    Ok(())
}
