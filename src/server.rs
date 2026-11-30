use std::future::Future;
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use axum::Router;
use axum::extract::{ConnectInfo, DefaultBodyLimit, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum_server::tls_rustls::{RustlsAcceptor, RustlsConfig};
use rust_embed::Embed;
use serde::Deserialize;
use thiserror::Error;
use tokio::net::TcpListener;
use tokio::sync::{broadcast, watch};

use crate::clipboard::{self, Clipboard};
use crate::config::SharedDir;
use crate::events::{self, Event};
use crate::hotspot::{self, Hotspot};
use crate::picker::Picker;
use crate::share::{self, Share};
use crate::watcher::Viewers;
use crate::{auth, files, human, qr, session, socket, upload, watcher};

/// How many ports to try, starting from the requested one.
pub const PORT_ATTEMPTS: u16 = 10;

/// After Ctrl+C, how long transfers in progress get to finish. Anything
/// still running is then dropped, and its `.part` file is deleted.
pub const SHUTDOWN_GRACE: Duration = Duration::from_secs(2);

#[derive(Embed)]
#[folder = "web/"]
struct Assets;

#[derive(Clone)]
pub struct AppState {
    pub token: Arc<str>,
    /// How long a phone's login lasts after it scans (`--session`).
    pub session: Duration,
    /// The shared folder and files shared from elsewhere.
    pub share: Arc<Share>,
    /// Live updates for every connected page.
    pub events: broadcast::Sender<Event>,
    /// The URLs a phone can open (with the token), best first. Shown as QR
    /// codes on `/qr`, and replaced when the PC changes network.
    pub phone_urls: PhoneLinks,
    pub clipboard: Clipboard,
    /// This PC's Wi-Fi hotspot, for connecting the phone directly.
    pub hotspot: Arc<Hotspot>,
    /// The PC's own folder and file chooser, for the PC's page.
    pub picker: Picker,
    /// Folders inside the shared folder that phones have open.
    pub viewers: Viewers,
    pub(crate) secure_cookies: bool,
    /// Flips to `true` on Ctrl+C so long-lived tasks (WebSockets, the
    /// watcher) stop on their own instead of holding up the shutdown.
    shutdown: Arc<watch::Sender<bool>>,
}

impl AppState {
    /// Uses the PC's real clipboard, which is only touched when the phone
    /// asks. Tests swap in [`clipboard::Memory`] with [`Self::with_clipboard`].
    pub fn new(token: String, folder: SharedDir) -> Self {
        Self {
            token: token.into(),
            session: session::DEFAULT,
            share: Arc::new(Share::new(folder)),
            events: events::channel(),
            phone_urls: PhoneLinks::default(),
            clipboard: Clipboard::system(),
            hotspot: Arc::new(Hotspot::new(String::new())),
            picker: Picker::system(),
            viewers: Viewers::default(),
            secure_cookies: false,
            shutdown: Arc::new(watch::channel(false).0),
        }
    }

    pub fn with_session(mut self, length: Duration) -> Self {
        self.session = length;
        self
    }

    pub fn with_hotspot(mut self, hotspot: Hotspot) -> Self {
        self.hotspot = Arc::new(hotspot);
        self
    }

    pub fn with_phone_urls(self, urls: Vec<String>) -> Self {
        self.phone_urls.set(urls);
        self
    }

    pub fn with_picker(mut self, picker: Picker) -> Self {
        self.picker = picker;
        self
    }

    pub fn with_clipboard(mut self, clipboard: Clipboard) -> Self {
        self.clipboard = clipboard;
        self
    }

    pub fn shutdown_signal(&self) -> watch::Receiver<bool> {
        self.shutdown.subscribe()
    }

    pub fn begin_shutdown(&self) {
        self.shutdown.send_replace(true);
    }
}

/// The phone URLs, with a number that goes up each time they change so the
/// `/qr` page can tell.
#[derive(Clone, Default)]
pub struct PhoneLinks(Arc<RwLock<(u64, Arc<Vec<String>>)>>);

impl PhoneLinks {
    pub fn get(&self) -> (u64, Arc<Vec<String>>) {
        // Nothing can panic while holding the lock, but don't take the
        // server down over it if something ever did.
        let guard = self.0.read().unwrap_or_else(|e| e.into_inner());
        (guard.0, guard.1.clone())
    }

    pub fn set(&self, urls: Vec<String>) {
        let mut guard = self.0.write().unwrap_or_else(|e| e.into_inner());
        guard.0 += 1;
        guard.1 = Arc::new(urls);
    }
}

#[derive(Debug, Error)]
pub enum BindError {
    #[error("ports {first} to {last} are all in use; pick another with --port")]
    AllInUse { first: u16, last: u16 },
    #[error("could not listen on port {port}: {source}")]
    Io { port: u16, source: io::Error },
}

/// Binds `0.0.0.0:port`, moving to the next port if it's taken.
pub async fn bind(port: u16) -> Result<TcpListener, BindError> {
    bind_on(Ipv4Addr::UNSPECIFIED, port).await
}

/// Like [`bind`] on a chosen address. Tests use loopback so Windows doesn't
/// show a firewall prompt.
///
/// Async only to make sure this runs inside the tokio runtime, which
/// registering the listener requires.
pub async fn bind_on(ip: Ipv4Addr, port: u16) -> Result<TcpListener, BindError> {
    let last = port.saturating_add(PORT_ATTEMPTS - 1);
    for p in port..=last {
        match socket::listen_exclusive(SocketAddrV4::new(ip, p)) {
            Ok(listener) => return Ok(listener),
            // Windows reports ports reserved by Hyper-V/WSL as PermissionDenied.
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::AddrInUse | io::ErrorKind::PermissionDenied
                ) =>
            {
                tracing::debug!("port {p} unavailable: {e}");
            }
            Err(source) => return Err(BindError::Io { port: p, source }),
        }
    }
    Err(BindError::AllInUse { first: port, last })
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/qr", get(qr_page))
        .route("/api/qr", get(qr_codes))
        // axum's default 2 MB body limit would cut off any real upload.
        // The upload handler streams to disk, so lifting it costs no memory.
        .route(
            "/api/upload",
            post(upload::handle).layer(DefaultBodyLimit::disable()),
        )
        .route("/api/files", get(files::list_handler))
        // A name, or a path into a folder like `Movies/2024/film.mp4`.
        .route("/api/files/{*path}", get(files::download_handler))
        .route("/api/search", get(files::search_handler))
        .route(
            "/api/clipboard",
            get(clipboard::get_handler)
                .put(clipboard::put_handler)
                .layer(DefaultBodyLimit::max(clipboard::MAX_BODY_BYTES)),
        )
        // Changing what's shared: from the PC itself only (see share.rs).
        .route("/api/share", get(share::get_handler))
        .route("/api/share/folder", put(share::folder_handler))
        .route("/api/share/files/{id}", delete(share::remove_handler))
        .route(
            "/api/share/choose-folder",
            post(share::choose_folder_handler),
        )
        .route("/api/share/choose-files", post(share::choose_files_handler))
        // The PC's own hotspot: from the PC itself only, too.
        .route("/api/hotspot", get(hotspot::get_handler))
        .route("/api/hotspot/start", post(hotspot::start_handler))
        .route("/api/hotspot/stop", post(hotspot::stop_handler))
        .route("/ws", get(events::ws_handler))
        .fallback(not_found)
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth::require_auth,
        ))
        .with_state(state)
}

/// Watches the folder and serves until `shutdown` resolves, then gives
/// transfers in progress [`SHUTDOWN_GRACE`] to finish.
pub async fn serve(
    listener: TcpListener,
    mut state: AppState,
    tls: Option<RustlsConfig>,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> io::Result<()> {
    state.secure_cookies = tls.is_some();
    let _watcher = watcher::start(state.clone()).await;
    let service = router(state.clone()).into_make_service_with_connect_info::<SocketAddr>();
    let (stop_http, wait_http) = tokio::sync::oneshot::channel::<()>();
    let tls_handle = axum_server::Handle::new();
    let server = async {
        match tls {
            Some(tls) => {
                axum_server::Server::<SocketAddr>::from_listener(listener)
                    .acceptor(RustlsAcceptor::new(tls))
                    .handle(tls_handle.clone())
                    .serve(service)
                    .await
            }
            None => {
                axum::serve(listener, service)
                    .with_graceful_shutdown(async {
                        let _ = wait_http.await;
                    })
                    .await
            }
        }
    };
    tokio::pin!(server);

    tokio::select! {
        result = &mut server => {
            state.begin_shutdown();
            return result;
        }
        () = shutdown => {}
    }
    state.begin_shutdown();
    if state.secure_cookies {
        tls_handle.graceful_shutdown(None);
    } else {
        let _ = stop_http.send(());
    }
    match tokio::time::timeout(SHUTDOWN_GRACE, server).await {
        Ok(result) => result,
        Err(_) => {
            tls_handle.shutdown();
            tracing::info!("Stopping without waiting for unfinished transfers.");
            Ok(())
        }
    }
}

#[derive(Deserialize)]
struct IndexQuery {
    t: Option<String>,
    /// `qr` sends the browser to `/qr` after the exchange. Only that value
    /// is honored, so this can't be used as an open redirect.
    next: Option<String>,
}

/// `/?t=<token>` exchanges the token for a cookie; plain `/` serves the app.
async fn index(
    State(state): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    Query(query): Query<IndexQuery>,
    headers: HeaderMap,
) -> Response {
    match query.t {
        Some(t) if auth::tokens_match(&state.token, &t) => {
            let ua = headers
                .get(header::USER_AGENT)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("");
            if peer.ip().is_loopback() {
                tracing::info!("Opened on this PC ({})", human::agent(ua));
            } else {
                tracing::info!("Connected: {} ({})", peer.ip(), human::agent(ua));
            }
            tracing::debug!("user agent: {ua}");
            let target = if query.next.as_deref() == Some("qr") {
                "/qr"
            } else {
                "/"
            };
            connected_response(&state, target)
        }
        Some(_) => {
            tracing::warn!(
                "Rejected {}: wrong or expired token (old QR code?)",
                peer.ip()
            );
            unauthorized_page()
        }
        None if auth::has_valid_cookie(&headers, &state.token, state.secure_cookies) => {
            html_page(StatusCode::OK, "index.html")
        }
        None => unauthorized_page(),
    }
}

/// Sets the cookie and sends the browser on to `target`.
///
/// This is a 200 page with a meta refresh instead of a 30x redirect. The
/// cookie is `SameSite=Strict` and the QR scan arrives as a cross-site
/// navigation. A server redirect keeps that cross-site context, so the
/// browser could drop the new cookie on the follow-up request. A refresh
/// started by our own page counts as same-site.
fn connected_response(state: &AppState, target: &str) -> Response {
    let mut res = html_template(StatusCode::OK, "connected.html", &[("{{TARGET}}", target)]);
    match HeaderValue::from_str(&auth::session_cookie(
        &state.token,
        state.session,
        state.secure_cookies,
    )) {
        Ok(cookie) => {
            res.headers_mut().insert(header::SET_COOKIE, cookie);
        }
        Err(e) => {
            // Can't happen with a hex token, but don't panic on a request path.
            tracing::error!("could not build session cookie: {e}");
            return (StatusCode::INTERNAL_SERVER_ERROR, "Internal error").into_response();
        }
    }
    res
}

fn unauthorized_page() -> Response {
    html_page(StatusCode::UNAUTHORIZED, "unauthorized.html")
}

fn html_page(status: StatusCode, name: &str) -> Response {
    match Assets::get(name) {
        Some(file) => html_response(status, file.data),
        None => missing_page(name),
    }
}

/// An embedded page with `{{PLACEHOLDER}}`s filled in. Values must already
/// be safe HTML.
fn html_template(status: StatusCode, name: &str, values: &[(&str, &str)]) -> Response {
    let Some(file) = Assets::get(name) else {
        return missing_page(name);
    };
    let mut page = String::from_utf8_lossy(&file.data).into_owned();
    for (key, value) in values {
        page = page.replace(key, value);
    }
    html_response(status, page)
}

fn html_response(status: StatusCode, body: impl Into<axum::body::Body>) -> Response {
    (
        status,
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            // Always ask the server, so a stale copy never bypasses the auth check.
            (header::CACHE_CONTROL, "no-store"),
            // Keep the token URL out of any Referer header.
            (header::REFERRER_POLICY, "no-referrer"),
        ],
        body.into(),
    )
        .into_response()
}

fn missing_page(name: &str) -> Response {
    tracing::error!("embedded page {name} is missing from the build");
    (StatusCode::INTERNAL_SERVER_ERROR, "Internal error").into_response()
}

/// `GET /qr`: big QR codes for the PC's screen, easier to scan than the
/// terminal. Behind the normal cookie check, because the codes contain
/// the token.
async fn qr_page(State(state): State<AppState>) -> Response {
    let (version, urls) = state.phone_urls.get();
    html_template(
        StatusCode::OK,
        "qr.html",
        &[
            ("{{CODES}}", &qr_codes_html(&urls)),
            ("{{VERSION}}", &version.to_string()),
        ],
    )
}

#[derive(Deserialize)]
struct QrQuery {
    /// The version the page already shows.
    have: Option<u64>,
}

/// `GET /api/qr`: the `/qr` page asks this every few seconds, so its codes
/// follow the PC to a new network. The codes come back only when they
/// changed.
async fn qr_codes(State(state): State<AppState>, Query(query): Query<QrQuery>) -> Response {
    let (version, urls) = state.phone_urls.get();
    let codes = (query.have != Some(version)).then(|| qr_codes_html(&urls));
    (
        [(header::CACHE_CONTROL, "no-store")],
        axum::Json(serde_json::json!({
            "version": version,
            "codes": codes,
        })),
    )
        .into_response()
}

fn qr_codes_html(urls: &[String]) -> String {
    use std::fmt::Write as _;
    if urls.is_empty() {
        return "<p class=\"none\">No local network address found. Is this PC connected \
                to Wi-Fi?</p>"
            .to_owned();
    }
    let mut codes = String::new();
    let mut picker = String::new();
    for (i, url) in urls.iter().enumerate() {
        let Some(svg) = qr::svg(url) else { continue };
        let hidden = if i == 0 { "" } else { " hidden" };
        let url = escape_html(url);
        let _ = write!(
            codes,
            "<figure class=\"qr\" data-i=\"{i}\"{hidden}>{svg}<figcaption>{url}</figcaption></figure>"
        );
        let host = url
            .trim_start_matches("http://")
            .trim_start_matches("https://")
            .split(':')
            .next()
            .unwrap_or_default();
        let _ = write!(
            picker,
            "<button type=\"button\" data-pick=\"{i}\" aria-pressed=\"{}\">{host}</button>",
            i == 0
        );
    }
    if urls.len() > 1 {
        let _ = write!(
            codes,
            "<div class=\"alts\"><p>Not connecting? Try another address of this PC:</p>{picker}</div>"
        );
    }
    codes
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

async fn not_found() -> impl IntoResponse {
    (StatusCode::NOT_FOUND, "Not found")
}
