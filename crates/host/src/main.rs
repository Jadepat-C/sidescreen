mod pairing;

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
use pairing::{DeviceInfo, DeviceView, Registry, ServerMsg};
use serde::Deserialize;
use std::{net::SocketAddr, sync::Arc};
use tokio::sync::{mpsc, Mutex};

const CLIENT_HTML: &str = include_str!("../web/index.html");
const ADMIN_HTML: &str = include_str!("../web/admin.html");

#[derive(Clone)]
struct App {
    reg: Arc<Mutex<Registry>>,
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

async fn list_devices(
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    State(app): State<App>,
) -> Result<Json<Vec<DeviceView>>, Response> {
    require_local(addr)?;
    Ok(Json(app.reg.lock().await.list()))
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

    let mut id: Option<u64> = None;
    while let Some(Ok(msg)) = stream.next().await {
        let Message::Text(text) = msg else { continue };
        let Ok(parsed) = serde_json::from_str::<ClientMsg>(&text) else { continue };
        match parsed {
            ClientMsg::Hello { token, info } if id.is_none() => {
                tracing::info!("device connected: {} ({}x{})", info.name, info.width, info.height);
                id = Some(app.reg.lock().await.register(info, token, tx.clone()));
            }
            ClientMsg::Info { info } => {
                if let Some(id) = id {
                    app.reg.lock().await.update_info(id, info);
                }
            }
            _ => {}
        }
    }

    if let Some(id) = id {
        app.reg.lock().await.remove(id);
        tracing::info!("device {id} disconnected");
    }
    writer.abort();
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
    let app_state = App { reg: Arc::new(Mutex::new(Registry::load())) };

    let router = Router::new()
        .route("/", get(client_page))
        .route("/ws", get(ws_handler))
        .route("/admin", get(admin_page))
        .route("/api/devices", get(list_devices))
        .route("/api/devices/{id}/pair", post(pair_device))
        .route("/api/devices/{id}/confirm", post(confirm_device))
        .with_state(app_state);

    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port)).await?;

    let lan = local_ip_address::local_ip().map(|ip| ip.to_string()).unwrap_or_else(|_| "localhost".into());
    let url = format!("http://{lan}:{port}");
    println!("\nOpen this on your phone/tablet (same Wi-Fi):\n  {url}\n");
    if let Ok(qr) = qrcode::QrCode::new(url.as_bytes()) {
        println!("{}", qr.render::<qrcode::render::unicode::Dense1x2>().quiet_zone(true).build());
    }
    println!("Pair devices on this PC at: http://localhost:{port}/admin\n");

    axum::serve(listener, router.into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(async { let _ = tokio::signal::ctrl_c().await; })
        .await?;
    Ok(())
}
