//! Speechek's in-process loopback backend.
//!
//! One Axum service owns the exclusively bound ephemeral loopback socket this
//! process reserved. It hands the fifteen `public/` files to the overlay, lab
//! and settings windows from memory and proxies transcription to Gemini and
//! to applied OpenAI-compatible connections.
//!
//! Four properties outrank the rest:
//!
//! * The socket is claimed exclusively with `SO_EXCLUSIVEADDRUSE`: Windows
//!   otherwise lets a second process bind (and silently share) a port that
//!   somebody is already serving.
//! * A key rotates only for an *accepted* request. Every rejection - origin,
//!   mode, content type, WAV shape, busy server - happens before a key is
//!   chosen, so malformed traffic never consumes a turn of the rotation.
//! * No configured key can reach a response body, an error message or a log
//!   line: every outgoing message passes through [`redact`].
//! * Every request is served by one revision. A tagged audio request
//!   (`?session=<generation>`) is answered from the settings and the key ring
//!   its dictation pinned; a tag that no longer resolves is a 409 and never
//!   falls forward to newer settings. Untagged requests observe the current
//!   revision, which is the comparison lab's contract.
//!
//! The HTTP and WebSocket wire contracts preserve the original local backend's
//! status codes, headers, rejection order and JSON shapes consumed by the
//! shared recorder and comparison lab.

use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, TcpListener};
use std::sync::{mpsc, Arc};
use std::time::Duration;

use axum::body::Body;
use axum::extract::ws::WebSocketUpgrade;
use axum::extract::{DefaultBodyLimit, FromRequestParts, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode, Uri};
use axum::response::Response;
use axum::routing::any;
use axum::Router;
use futures_util::StreamExt;
use serde_json::{json, Value};
use socket2::{Domain, Protocol, Socket, Type};
use tokio::sync::{oneshot, Semaphore};

use crate::i18n::{render, Language, MessageId, UiError, UiMessage};
use crate::live;
use crate::openai::{self, Stage, TransportError};
use crate::provider::Provider;
use crate::secrets::{Connection, SecretKey};
use crate::settings::{ProviderRef, RuntimeSnapshot, SharedRuntime};
use crate::{RecognitionMethod, RecognitionSessions};
#[cfg(all(debug_assertions, feature = "dev-diagnostics"))]
use crate::diagnostics::{ContentFormat, ContentKind, Diagnostics, Owner, Outcome, RendererReport, ReportAdmission, RequestTrace, Route, SessionKey, RENDERER_CONTENT_MAX_BYTES, RENDERER_REPORT_MAX_BYTES};

/* -------------------------------------------------------------------------- */
/* Constants                                                                  */
/* -------------------------------------------------------------------------- */

const HOST: Ipv4Addr = Ipv4Addr::LOCALHOST;

/// The settings `mode` that drives `/api/live`. A tagged socket is only served
/// from a revision whose settings say exactly this: the Live relay and a batch
/// recording are two different dictations.
const LIVE_MODE: &str = "live";

/// `Number.MAX_SAFE_INTEGER`: the largest generation a browser can name
/// without losing it to float rounding. A larger tag could not have come out of
/// the shell's generation counter.
const MAX_SESSION_ID: u64 = 9_007_199_254_740_991;

/// Audio contract shared by both paths: raw 16-bit PCM, 16 kHz, mono.
const SAMPLE_RATE: u32 = 16_000;
const CHANNELS: u16 = 1;
const BITS_PER_SAMPLE: u16 = 16;
const BYTES_PER_SAMPLE: u32 = (BITS_PER_SAMPLE / 8) as u32;

/// 10 minutes, the documented Live session limit.
const MAX_RECORDING_SECONDS: u32 = 600;
const MAX_AUDIO_BYTES: u32 =
    SAMPLE_RATE * (CHANNELS as u32) * BYTES_PER_SAMPLE * MAX_RECORDING_SECONDS;
/// Header/container room; the duration check speaks before this cap does.
const MAX_UPLOAD_BYTES: u64 = MAX_AUDIO_BYTES as u64 + 64 * 1024;
const MAX_CONCURRENT_BATCH: usize = 2;
const MAX_CONCURRENT_CONNECTIONS: usize = 4;

/// Message size cap for `/api/live`: one message may not exceed 2 MiB.
const MAX_WS_PAYLOAD: usize = 1 << 21;

/// Bound on draining spawned work while the backend shuts down.
const DRAIN_TIMEOUT: Duration = Duration::from_millis(1_500);

const MIME_HTML: &str = "text/html;charset=utf-8";
const MIME_JS: &str = "text/javascript;charset=utf-8";
const MIME_CSS: &str = "text/css;charset=utf-8";
const MIME_TEXT: &str = "text/plain;charset=utf-8";

/* -------------------------------------------------------------------------- */
/* Errors and redaction                                                       */
/* -------------------------------------------------------------------------- */

/// An HTTP-visible failure. `status` and `code` are the stable machine-readable
/// fields the browser switches on; `message` is the English diagnostic rendered
/// from `ui`, and `ui` is the descriptor the interface language renders.
#[derive(Debug, Clone)]
pub struct ApiError {
    pub status: u16,
    pub code: &'static str,
    pub message: String,
    pub ui: UiMessage,
}

impl ApiError {
    /// Build a failure from its semantic descriptor; the English diagnostic is
    /// rendered from that descriptor, not kept as a second source of copy.
    pub fn new(status: u16, code: &'static str, ui: UiMessage) -> Self {
        let message = render(Language::En, &ui).into_owned();
        Self {
            status,
            code,
            message,
            ui,
        }
    }
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{} ({})", self.message, self.code)
    }
}

impl std::error::Error for ApiError {}

/// Never let any configured key escape through an error string, a log line or a
/// response body. The keys are borrowed `Arc<SecretKey>` handles, so redaction
/// never copies a secret. Empty keys are skipped: replacing an empty needle
/// would insert `[redacted]` between every single character.
pub fn redact(message: &str, keys: &[Arc<SecretKey>]) -> String {
    let mut safe = message.to_string();
    redact_string(&mut safe, keys.iter().map(|key| key.as_str()));
    safe
}

/// Replaces every configured key inside one string, in place.
pub(crate) fn redact_string<'a>(text: &mut String, keys: impl Iterator<Item = &'a str>) {
    for key in keys {
        if key.is_empty() || !text.contains(key) {
            continue;
        }
        *text = text.replace(key, "[redacted]");
    }
}

#[cfg(all(debug_assertions, feature = "dev-diagnostics"))]
pub(crate) use crate::diagnostics::redaction::{diagnostic_json, diagnostic_text};

/// Redacts one descriptor in place: every string argument, however deeply nested
/// behind a nested `UiMessage`, is cleaned against the same ring the message's
/// own HTTP or WebSocket boundary selected. Numbers and identifiers are left
/// alone, and the keys stay borrowed handles rather than copies of a secret.
pub fn redact_ui(ui: &mut UiMessage, keys: &[Arc<SecretKey>]) {
    redact_ui_with(ui, keys.iter().map(|key| key.as_str()));
}

pub(crate) fn snapshot_keys(snapshot: &RuntimeSnapshot) -> impl Iterator<Item = &str> + Clone {
    snapshot.keys.keys().iter().map(|key| key.as_str())
        .chain(snapshot.connections.iter().map(|conn| conn.key.as_str()))
}

pub(crate) fn redact_snapshot_ui(ui: &mut UiMessage, snapshot: &RuntimeSnapshot) {
    redact_ui_with(ui, snapshot_keys(snapshot));
}

fn redact_ui_with<'a>(ui: &mut UiMessage, keys: impl Iterator<Item = &'a str> + Clone) {
    if let Some(args) = ui.args.as_mut() {
        for value in args.values_mut() {
            redact_value(value, keys.clone());
        }
    }
}

pub(crate) fn redact_value<'a>(value: &mut Value, keys: impl Iterator<Item = &'a str> + Clone) {
    match value {
        Value::String(text) => redact_string(text, keys),
        Value::Array(items) => {
            for item in items {
                redact_value(item, keys.clone());
            }
        }
        Value::Object(map) => {
            for nested in map.values_mut() {
                redact_value(nested, keys.clone());
            }
        }
        _ => {}
    }
}

/// Redacts both halves of one outgoing failure against `keys`, the ring the
/// request selected: the English diagnostic and the descriptor, argument by
/// argument. A newer ring is never consulted here.
pub(crate) fn redact_api_error(error: &mut ApiError, snapshot: &RuntimeSnapshot, request_key: Option<&str>) {
    let keys = snapshot_keys(snapshot).chain(request_key);
    redact_string(&mut error.message, keys.clone());
    redact_ui_with(&mut error.ui, keys);
}

/// The response boundary retains the selected request revision even if Save or
/// dictation retirement changes the runtime while the request is in flight.
fn request_error_response(
    mut error: ApiError,
    selected: Option<&RequestSnapshot>,
    runtime: &SharedRuntime,
) -> Response {
    let current;
    let snapshot = match selected {
        Some(request) => &request.snapshot,
        None => {
            current = runtime.snapshot();
            &current
        }
    };
    redact_api_error(&mut error, snapshot, None);
    api_error_response(error)
}

fn missing_key_error() -> ApiError {
    ApiError::new(503, "MISSING_API_KEY", UiMessage::new(MessageId::MissingApiKey))
}

fn cross_origin_error() -> ApiError {
    ApiError::new(403, "CROSS_ORIGIN", UiMessage::new(MessageId::CrossOrigin))
}

/// A `session` tag that is not the exact decimal spelling of one positive
/// integer a browser can hold. An unreadable tag is refused rather than treated
/// as an absent one: silently untagging a request would let it run on settings
/// it does not belong to.
fn invalid_session_error() -> ApiError {
    ApiError::new(400, "INVALID_SESSION", UiMessage::new(MessageId::InvalidSession))
}

/// The dictation's revision is gone: it was retired when the take ended. A late
/// request of that take must not run on newer settings instead.
fn stale_session_error() -> ApiError {
    ApiError::new(409, "STALE_SESSION", UiMessage::new(MessageId::StaleSession))
}

/// The request is not the dictation it claims to be part of: a batch request
/// asks for a mode the pinned settings do not have, or the Live socket asks to
/// be served by a dictation that is not Live.
fn mode_mismatch_error() -> ApiError {
    ApiError::new(409, "MODE_MISMATCH", UiMessage::new(MessageId::ModeMismatch))
}

fn provider_unavailable_error() -> ApiError {
    ApiError::new(503, "PROVIDER_UNAVAILABLE", UiMessage::new(MessageId::ProviderUnavailable))
}

pub(crate) fn upstream_error(error: TransportError, name: &str, language_sent: bool) -> ApiError {
    let (code, message) = match error {
        TransportError::Key => ("UPSTREAM_KEY", MessageId::UpstreamConnectionKey),
        TransportError::Access => ("UPSTREAM_ACCESS", MessageId::UpstreamConnectionAccess),
        TransportError::NotFound => ("UPSTREAM_NOT_FOUND", MessageId::UpstreamConnectionNotFound),
        TransportError::Rejected => ("UPSTREAM_REJECTED", if language_sent {
            MessageId::UpstreamConnectionRejectedLanguage
        } else {
            MessageId::UpstreamConnectionRejected
        }),
        TransportError::TooLarge => ("UPSTREAM_TOO_LARGE", MessageId::UpstreamConnectionTooLarge),
        TransportError::Limit => ("UPSTREAM_LIMIT", MessageId::UpstreamConnectionLimit),
        TransportError::Redirect => ("UPSTREAM_REDIRECT", MessageId::UpstreamConnectionRedirect),
        TransportError::Unavailable => ("UPSTREAM_UNAVAILABLE", MessageId::UpstreamConnectionUnavailable),
        TransportError::BadResponse => ("UPSTREAM_BAD_RESPONSE", MessageId::UpstreamConnectionBadResponse),
        TransportError::Cancelled => return stale_session_error(),
    };
    ApiError::new(502, code, UiMessage::new(message).with_arg("name", json!(name)))
}

fn server_busy_error() -> ApiError {
    ApiError::new(429, "SERVER_BUSY", UiMessage::new(MessageId::ServerBusy))
}

/// Shared by the HTTP routes and native history retry. A clone shares the
/// same client pool, origin locks and limit, not a second set of any of them.
#[derive(Clone)]
pub(crate) struct OpenAiRuntime {
    pub(crate) client: reqwest::Client,
    pub(crate) locks: openai::OriginLocks,
    permits: Arc<Semaphore>,
}

impl OpenAiRuntime {
    pub(crate) fn new() -> Self {
        Self {
            client: openai::client(),
            locks: openai::OriginLocks::default(),
            permits: Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS)),
        }
    }

    pub(crate) fn try_admit(&self) -> Result<tokio::sync::SemaphorePermit<'_>, ApiError> {
        self.permits.try_acquire().map_err(|_| server_busy_error())
    }
}

#[derive(Clone, serde::Serialize)]
pub(crate) struct TranscribeProgress {
    pub(crate) generation: u64,
    stage: &'static str,
    done: usize,
    total: usize,
}

pub(crate) type ProgressEmitter = Box<dyn Fn(TranscribeProgress) + Send + Sync>;

/* -------------------------------------------------------------------------- */
/* State                                                                      */
/* -------------------------------------------------------------------------- */

/// Everything a request needs: the runtime revisions with their key rings, the
/// one provider client and the batch admission counter. The rotation state lives
/// in the snapshot's [`KeyRing`](crate::secrets::KeyRing), so a request can never
/// observe half of a Save.
struct AppState {
    runtime: Arc<SharedRuntime>,
    provider: Arc<Provider>,
    openai: OpenAiRuntime,
    recognition: Arc<RecognitionSessions>,
    emit_progress: ProgressEmitter,
    #[cfg(all(debug_assertions, feature = "dev-diagnostics"))]
    diagnostics: Arc<Diagnostics>,
    /// Two concurrent batch transcriptions, mirroring `MAX_CONCURRENT_BATCH`.
    batches: Arc<Semaphore>,
    /// The loopback origins allowed to drive the audio endpoints, derived once
    /// from the port the operating system assigned to the reserved socket.
    allowed_origins: [String; 3],
}

/* -------------------------------------------------------------------------- */
/* Backend lifecycle                                                          */
/* -------------------------------------------------------------------------- */

/// The running loopback backend: one bound socket, one Tokio runtime thread and
/// the shutdown signal that retires both.
pub struct Backend {
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Backend {
    /// Serve the socket [`reserve`] already bound.
    ///
    /// Returns only once the listener is owned by the runtime thread and
    /// accepting, so the caller may create windows and register hotkeys
    /// immediately afterwards. The single bound socket is the reservation's, so
    /// the operating system assigned the port before any window existed and
    /// nothing can take it between that decision and the accept loop.
    pub(crate) fn start(
        reservation: ReservedListener,
        runtime: Arc<SharedRuntime>,
        provider: Arc<Provider>,
        openai: OpenAiRuntime,
        recognition: Arc<RecognitionSessions>,
        emit_progress: ProgressEmitter,
        #[cfg(all(debug_assertions, feature = "dev-diagnostics"))]
        diagnostics: Arc<Diagnostics>,
    ) -> Result<Self, UiError> {
        let ReservedListener { listener, port } = reservation;

        let state = Arc::new(AppState {
            runtime,
            provider,
            openai,
            recognition,
            emit_progress,
            #[cfg(all(debug_assertions, feature = "dev-diagnostics"))]
            diagnostics,
            batches: Arc::new(Semaphore::new(MAX_CONCURRENT_BATCH)),
            allowed_origins: loopback_origins(port),
        });

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("speechek-backend")
            .build()
            .map_err(|error| UiError::new("BACKEND_RUNTIME", UiMessage::new(MessageId::BackendRuntimeFailed)
                .with_arg("detail", json!(error.to_string()))))?;

        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<(), UiError>>(1);
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

        let thread = std::thread::Builder::new()
            .name("speechek-backend".to_string())
            .spawn(move || {
                runtime.block_on(async move {
                    let listener = match tokio::net::TcpListener::from_std(listener) {
                        Ok(listener) => listener,
                        Err(error) => {
                            let _ = ready_tx.send(Err(UiError::new("BACKEND_SERVE",
                                UiMessage::new(MessageId::BackendServeFailed)
                                    .with_arg("port", json!(port))
                                    .with_arg("detail", json!(error.to_string())))));
                            return;
                        }
                    };

                    let mut server = tokio::spawn(async move {
                        if let Err(error) = axum::serve(listener, router(state)).await {
                            eprintln!("speechek backend stopped serving: {error}");
                        }
                    });
                    // The socket has been listening since the bind; accept is
                    // running now, so anything already queued is about to be served.
                    let _ = ready_tx.send(Ok(()));

                    tokio::select! {
                        _ = shutdown_rx => {}
                        _ = &mut server => {}
                    }
                    // Aborting drops the accept loop and its listener, so the port
                    // is free immediately instead of waiting out an open Live socket.
                    server.abort();
                });

                // Spawned work (Live sockets, in-flight uploads) is bounded rather
                // than awaited forever: this backend is on its way out either way.
                runtime.shutdown_timeout(DRAIN_TIMEOUT);
            })
            .map_err(|error| UiError::new("BACKEND_THREAD", UiMessage::new(MessageId::BackendThreadFailed)
                .with_arg("detail", json!(error.to_string()))))?;

        match ready_rx.recv() {
            Ok(Ok(())) => Ok(Self {
                shutdown: Some(shutdown_tx),
                thread: Some(thread),
            }),
            Ok(Err(error)) => Err(error),
            Err(_) => Err(UiError::new("BACKEND_NOT_READY", UiMessage::new(MessageId::BackendStoppedBeforeReady))),
        }
    }

    /// Release the port, stop accepting and retire the runtime thread.
    pub fn shutdown(&mut self) {
        if let Some(signal) = self.shutdown.take() {
            let _ = signal.send(());
        }
        if let Some(thread) = self.thread.take() {
            if thread.join().is_err() {
                eprintln!("speechek backend thread ended abnormally");
            }
        }
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// An exclusively bound ephemeral loopback socket, held until the runtime owns it.
pub struct ReservedListener {
    listener: TcpListener,
    port: u16,
}

impl ReservedListener {
    /// The port assigned by the operating system.
    pub fn port(&self) -> u16 {
        self.port
    }
}

/// Claim an exclusive OS-assigned loopback socket before any window exists.
pub fn reserve() -> Result<ReservedListener, UiError> {
    let listener = bind_exclusive(0)?;
    let port = listener.local_addr().map_err(|error| {
        UiError::new("BACKEND_PORT_READ", UiMessage::new(MessageId::BackendPortReadFailed)
            .with_arg("detail", json!(error.to_string())))
    })?.port();
    Ok(ReservedListener { listener, port })
}

/// Bind and listen on loopback without allowing another process to share it.
fn bind_exclusive(port: u16) -> Result<TcpListener, UiError> {
    let address = SocketAddrV4::new(HOST, port);
    let socket = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).map_err(|error| {
        UiError::new("BACKEND_SOCKET", UiMessage::new(MessageId::BackendSocketCreateFailed)
            .with_arg("detail", json!(error.to_string())))
    })?;
    // Never enable SO_REUSEADDR: Windows otherwise permits a later bind to steal it.
    #[cfg(windows)]
    set_exclusive_address_use(&socket)?;
    #[cfg(not(windows))]
    socket.set_reuse_address(false).map_err(|error| {
        UiError::new("BACKEND_SOCKET_CONFIG", UiMessage::new(MessageId::BackendSocketConfigureFailed)
            .with_arg("detail", json!(error.to_string())))
    })?;
    socket.bind(&address.into()).map_err(|error| {
        UiError::new("BACKEND_BIND", UiMessage::new(MessageId::BackendBindFailed)
            .with_arg("detail", json!(error.to_string())))
    })?;
    socket.listen(128).map_err(|error| {
        UiError::new("BACKEND_LISTEN", UiMessage::new(MessageId::BackendListenFailed)
            .with_arg("detail", json!(error.to_string())))
    })?;
    socket.set_nonblocking(true).map_err(|error| {
        UiError::new("BACKEND_PREPARE", UiMessage::new(MessageId::BackendPrepareFailed)
            .with_arg("detail", json!(error.to_string())))
    })?;
    Ok(socket.into())
}

/// `SO_EXCLUSIVEADDRUSE` makes every later bind of this port fail, including one
/// that asks for `SO_REUSEADDR`: the one socket this process bound is the only
/// one that may serve the assigned port.
#[cfg(windows)]
fn set_exclusive_address_use(socket: &Socket) -> Result<(), UiError> {
    use std::os::windows::io::AsRawSocket;
    use windows::Win32::Networking::WinSock::{
        setsockopt, SOCKET, SOL_SOCKET, SO_EXCLUSIVEADDRUSE,
    };

    let enabled = 1i32.to_ne_bytes();
    // SAFETY: `socket` owns a live socket handle for the duration of this call.
    let result = unsafe {
        setsockopt(
            SOCKET(socket.as_raw_socket() as usize),
            SOL_SOCKET,
            SO_EXCLUSIVEADDRUSE,
            Some(&enabled[..]),
        )
    };
    if result != 0 {
        return Err(UiError::new("BACKEND_EXCLUSIVE", UiMessage::new(MessageId::BackendExclusiveFailed)
            .with_arg("detail", json!(io::Error::last_os_error().to_string()))));
    }
    Ok(())
}

/* -------------------------------------------------------------------------- */
/* Router                                                                     */
/* -------------------------------------------------------------------------- */

fn router(state: Arc<AppState>) -> Router {
    // `DefaultBodyLimit::disable()` hands body sizing to `read_body_capped`,
    // which enforces the same limit with the JSON error the browser expects: the
    // default 2 MiB cap would reject every long recording before it is parsed.
    Router::new()
        .fallback(any(dispatch))
        .layer(DefaultBodyLimit::disable())
        .with_state(state)
}

#[cfg(all(test, debug_assertions, feature = "dev-diagnostics"))]
pub(crate) fn diagnostic_test_router(
    runtime: Arc<SharedRuntime>,
    provider: Arc<Provider>,
    diagnostics: Arc<Diagnostics>,
    port: u16,
) -> Router {
    router(Arc::new(AppState {
        runtime,
        provider,
        openai: OpenAiRuntime::new(),
        recognition: Arc::default(),
        emit_progress: Box::new(|_| {}),
        diagnostics,
        batches: Arc::new(Semaphore::new(MAX_CONCURRENT_BATCH)),
        allowed_origins: loopback_origins(port),
    }))
}

#[cfg(all(debug_assertions, feature = "dev-diagnostics"))]
fn diagnostic_trace(
    state: &AppState,
    uri: &Uri,
    session: Option<u64>,
    route: Route,
    snapshot: &RuntimeSnapshot,
) -> Option<RequestTrace> {
    let mut key = None;
    for pair in uri.query()?.split('&') {
        let (name, value) = pair.split_once('=').unwrap_or((pair, ""));
        if percent_decode(name, false).as_deref() != Some("diagnostics") {
            continue;
        }
        if key.is_some() {
            return None;
        }
        key = Some(SessionKey::parse_tag(&percent_decode(value, false)?)?);
    }
    let key = key?;
    if key.owner == Owner::Dictation && session != Some(key.generation) {
        return None;
    }
    let handle = state.diagnostics.lookup(key)?;
    handle.remember_snapshot(snapshot);
    handle.request(route)
}

/// The one revision a request is served with, plus the tag that chose it.
#[derive(Clone)]
struct RequestSnapshot {
    /// Pinned for a tagged audio request, current for everything else: the
    /// settings a request reads and the ring it is redacted against.
    snapshot: Arc<RuntimeSnapshot>,
    /// The generation the request tagged itself with, when it carried a tag.
    session: Option<u64>,
}

impl RequestSnapshot {
    /// The key ring behind this revision, for [`redact`].
    fn keys(&self) -> &[Arc<SecretKey>] {
        self.snapshot.keys.keys()
    }
}

/// Chooses the revision one audio request is served with.
///
/// Called only after the route's own gates (method, upgrade request, Origin) have
/// passed: a foreign Origin keeps answering `CROSS_ORIGIN` and never looks like a
/// session problem. A request without a tag observes the current revision, which
/// is the comparison lab's contract. A tag binds the request to the dictation
/// that pinned that generation; a generation that is no longer pinned - a
/// finished, cancelled or never-started take - is a 409, never a silent fallback
/// to newer settings.
fn select_request_snapshot(
    state: &AppState,
    uri: &Uri,
) -> Result<RequestSnapshot, ApiError> {
    let Some(generation) = query_session(uri.query())? else {
        return Ok(RequestSnapshot {
            snapshot: state.runtime.snapshot(),
            session: None,
        });
    };
    let Some(snapshot) = state.runtime.resolve(Some(generation)) else {
        return Err(stale_session_error());
    };
    Ok(RequestSnapshot {
        snapshot,
        session: Some(generation),
    })
}

async fn dispatch(State(state): State<Arc<AppState>>, request: Request) -> Response {
    let (mut parts, body) = request.into_parts();
    // The upgrade is taken out of the request by hand rather than declared as a
    // handler extractor: `WebSocketUpgrade` claims the `OnUpgrade` extension, so
    // it has to see this request, and only `/api/live` has any use for it.
    let upgrade = WebSocketUpgrade::from_request_parts(&mut parts, &state)
        .await
        .ok();
    let method = parts.method;
    let uri = parts.uri;
    let headers = parts.headers;
    let path = normalize_path(uri.path());

    // The revision this request is served with, recorded by an audio route once
    // its own gates have passed. An error raised before that point is redacted
    // against the current revision, because the request never got a ring of its
    // own.
    let mut selected: Option<RequestSnapshot> = None;

    // Bound before the match, so the handler future - and with it the mutable
    // borrow of `selected` - is done with before the error path reads it back.
    let outcome = handle(
        &state,
        &mut selected,
        &method,
        &path,
        &uri,
        &headers,
        upgrade,
        body,
    )
    .await;

    match outcome {
        Ok(response) => response,
        Err(error) => {
            // Method, status and code only: untrusted paths can contain secrets.
            eprintln!("{method} -> {} {}", error.status, error.code);
            request_error_response(error, selected.as_ref(), &state.runtime)
        }
    }
}

async fn handle(
    state: &Arc<AppState>,
    selected: &mut Option<RequestSnapshot>,
    method: &Method,
    path: &str,
    uri: &Uri,
    headers: &HeaderMap,
    upgrade: Option<WebSocketUpgrade>,
    body: Body,
) -> Result<Response, ApiError> {
    #[cfg(all(debug_assertions, feature = "dev-diagnostics"))]
    if path == "/api/dev-diagnostics" && state.diagnostics.is_enabled() {
        return Ok(handle_diagnostic_report(state, method, headers, body).await);
    }

    if path == "/api/health" {
        if *method != Method::GET {
            return Err(ApiError::new(
                405,
                "METHOD_NOT_ALLOWED",
                UiMessage::new(MessageId::HealthGetOnly),
            ));
        }
        return Ok(json_response(StatusCode::OK, json!({ "status": "ok" })));
    }

    if path == "/api/settings" {
        if *method != Method::GET {
            return Err(ApiError::new(
                405,
                "METHOD_NOT_ALLOWED",
                UiMessage::new(MessageId::SettingsGetOnly),
            ));
        }
        // Read by the launcher before it starts a recording. One revision answers
        // the whole request, so the hotkey and the mode always describe the same
        // configuration; ordinary dictation uses exactly the selected mode. The
        // ring, its keys and count, the configuration paths and any unsaved draft
        // stay on this side of the loopback.
        let snapshot = state.runtime.snapshot();
        return Ok(json_response(
            StatusCode::OK,
            json!({
                "hotkey": snapshot.settings.hotkey.as_str(),
                "mode": snapshot.settings.mode.as_str(),
                "language": snapshot.settings.language,
                "revision": snapshot.revision,
                "provider": snapshot.settings.provider,
                "providers": public_providers(&snapshot),
            }),
        ));
    }

    if path == "/api/live" {
        if !upgrade_requested(headers) {
            return Err(ApiError::new(
                426,
                "UPGRADE_REQUIRED",
                UiMessage::new(MessageId::LiveUpgradeRequired),
            ));
        }
        if !origin_allowed(headers, &state.allowed_origins) {
            return Err(cross_origin_error());
        }

        // The upgrade request and the Origin are settled, so a session tag may now
        // pick the revision this socket is bound to.
        let request = select_request_snapshot(state, uri)?;
        // Recorded before the remaining answers: every error from here on is
        // redacted against the ring this socket would have used.
        *selected = Some(request.clone());

        if request.session.is_some() && (request.snapshot.settings.provider != "gemini"
            || request.snapshot.settings.mode != LIVE_MODE)
        {
            return Err(mode_mismatch_error());
        }
        if request.snapshot.keys.is_empty() {
            return Err(missing_key_error());
        }

        let Some(upgrade) = upgrade else {
            return Err(ApiError::new(
                400,
                "UPGRADE_FAILED",
                UiMessage::new(MessageId::LiveUpgradeFailed),
            ));
        };

        // One key per socket, taken only once the upgrade is actually there and
        // reused for the whole Live session. The pinned ring is re-read under the
        // runtime lock, so a socket whose dictation ended in the meantime is stale
        // instead of silently running on newer keys.
        let key = match request.session {
            Some(generation) => state
                .runtime
                .pinned_key(generation)
                .ok_or_else(stale_session_error)?
                .ok_or_else(missing_key_error)?,
            None => request
                .snapshot
                .keys
                .next_key()
                .ok_or_else(missing_key_error)?,
        };
        let provider = Arc::clone(&state.provider);
        #[cfg(all(debug_assertions, feature = "dev-diagnostics"))]
        let trace = diagnostic_trace(state, uri, request.session, Route::Live, &request.snapshot);
        let snapshot = request.snapshot;
        return Ok(upgrade
            .max_message_size(MAX_WS_PAYLOAD)
            .on_upgrade(move |socket| async move {
                live::serve(
                    socket, provider, key, snapshot,
                    #[cfg(all(debug_assertions, feature = "dev-diagnostics"))]
                    trace,
                ).await;
            }));
    }

    if path == "/api/transcribe" {
        if *method != Method::POST {
            return Err(ApiError::new(
                405,
                "METHOD_NOT_ALLOWED",
                UiMessage::new(MessageId::TranscribePostOnly),
            ));
        }
        return handle_transcribe(state, selected, uri, headers, body).await;
    }

    if path.starts_with("/api/") {
        return Err(ApiError::new(
            404,
            "NOT_FOUND",
            UiMessage::new(MessageId::UnknownApiRoute).with_arg("path", json!(path)),
        ));
    }

    handle_static(
        method, uri.path(), path,
        #[cfg(all(debug_assertions, feature = "dev-diagnostics"))]
        state.diagnostics.is_enabled(),
    )
}

#[cfg(all(debug_assertions, feature = "dev-diagnostics"))]
async fn handle_diagnostic_report(
    state: &AppState,
    method: &Method,
    headers: &HeaderMap,
    body: Body,
) -> Response {
    let rejected = |status, code| {
        json_response(status, json!({ "accepted": false, "code": code }))
    };
    if *method != Method::POST {
        let mut response = rejected(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed");
        response.headers_mut().insert(header::ALLOW, HeaderValue::from_static("POST"));
        return response;
    }
    if headers.get_all(header::ORIGIN).iter().count() != 1
        || !headers.get(header::ORIGIN)
            .and_then(|origin| origin.to_str().ok())
            .is_some_and(|origin| !origin.trim().is_empty())
        || !origin_allowed(headers, &state.allowed_origins)
    {
        return rejected(StatusCode::FORBIDDEN, "cross_origin");
    }
    if !headers.get(header::CONTENT_TYPE)
        .and_then(|kind| kind.to_str().ok())
        .and_then(|kind| kind.split(';').next())
        .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("application/json"))
    {
        return rejected(StatusCode::UNSUPPORTED_MEDIA_TYPE, "unsupported_type");
    }
    if let Some(length) = headers.get(header::CONTENT_LENGTH) {
        match length.to_str().ok().and_then(|value| value.parse::<u64>().ok()) {
            Some(length) if length > RENDERER_CONTENT_MAX_BYTES as u64 => {
                return rejected(StatusCode::PAYLOAD_TOO_LARGE, "report_too_large");
            }
            None => return rejected(StatusCode::BAD_REQUEST, "invalid_report"),
            _ => {}
        }
    }
    let mut bytes = Vec::new();
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let Ok(chunk) = chunk else {
            return rejected(StatusCode::BAD_REQUEST, "invalid_report");
        };
        if chunk.len() > RENDERER_CONTENT_MAX_BYTES - bytes.len() {
            return rejected(StatusCode::PAYLOAD_TOO_LARGE, "report_too_large");
        }
        bytes.extend_from_slice(&chunk);
    }
    let Ok(mut report) = serde_json::from_slice::<RendererReport>(&bytes) else {
        return rejected(StatusCode::BAD_REQUEST, "invalid_report");
    };
    if report.result.is_none() && report.errors.is_empty() && bytes.len() > RENDERER_REPORT_MAX_BYTES {
        return rejected(StatusCode::PAYLOAD_TOO_LARGE, "report_too_large");
    }
    if let Some(handle) = state.diagnostics.lookup(report.key()) {
        let current = state.runtime.snapshot();
        handle.remember_snapshot(&current);
        handle.redact_renderer_content(&mut report);
    }
    match state.diagnostics.admit_renderer_report(report) {
        ReportAdmission::Accepted => json_response(StatusCode::ACCEPTED, json!({ "accepted": true })),
        ReportAdmission::StaleReport => rejected(StatusCode::OK, "stale_report"),
        ReportAdmission::StaleSession => rejected(StatusCode::GONE, "stale_session"),
        ReportAdmission::QueueFull => rejected(StatusCode::TOO_MANY_REQUESTS, "queue_full"),
        ReportAdmission::Unavailable => rejected(StatusCode::SERVICE_UNAVAILABLE, "diagnostics_unavailable"),
        ReportAdmission::InvalidReport => rejected(StatusCode::BAD_REQUEST, "invalid_report"),
    }
}

/* -------------------------------------------------------------------------- */
/* POST /api/transcribe                                                       */
/* -------------------------------------------------------------------------- */

fn public_providers(snapshot: &RuntimeSnapshot) -> Vec<Value> {
    let mut providers = Vec::with_capacity(1 + snapshot.connections.len());
    providers.push(json!({
        "id": "gemini", "kind": "gemini", "name": "Gemini", "available": !snapshot.keys.is_empty(),
    }));
    for connection in snapshot.connections.iter() {
        let mut provider = connection_descriptor(connection, snapshot);
        let mut model = connection.model.clone();
        redact_string(&mut model, snapshot_keys(snapshot));
        provider["available"] = Value::Bool(true);
        provider["model"] = Value::String(model);
        if connection.cleanup.enabled {
            let mut model = connection.cleanup.model.clone();
            redact_string(&mut model, snapshot_keys(snapshot));
            provider["cleanupModel"] = Value::String(model);
        }
        providers.push(provider);
    }
    providers
}

pub(crate) fn connection_descriptor(connection: &Connection, snapshot: &RuntimeSnapshot) -> Value {
    let mut name = connection.name.clone();
    redact_string(&mut name, snapshot_keys(snapshot));
    Value::Object(serde_json::Map::from_iter([
        ("id".into(), Value::String(format!("conn:{}", connection.id))),
        ("kind".into(), Value::String("openai".into())),
        ("name".into(), Value::String(name)),
        ("cleanup".into(), Value::Bool(connection.cleanup.enabled)),
    ]))
}

/// Resolves only against the revision already selected for this request. A lab
/// request selects its own provider; a tagged request cannot change provider.
enum BatchTarget<'a> {
    Gemini(&'static str),
    Connection(&'a Connection),
}

fn batch_target<'a>(request: &'a RequestSnapshot, uri: &Uri) -> Result<BatchTarget<'a>, ApiError> {
    let snapshot = &request.snapshot;
    let mode = query_arg(uri.query(), "mode");
    let provider = query_arg(uri.query(), "provider");
    if mode.is_some() && provider.is_some() {
        return Err(ApiError::new(400, "INVALID_MODE", UiMessage::new(MessageId::ProviderBatchArguments)));
    }
    if request.session.is_some() {
        if provider.as_ref().is_some_and(|id| id != &snapshot.settings.provider) {
            return Err(ApiError::new(409, "PROVIDER_MISMATCH", UiMessage::new(MessageId::ProviderMismatch)));
        }
        match snapshot.selected_provider() {
            ProviderRef::Connection(connection) if mode.is_none() => return Ok(BatchTarget::Connection(connection)),
            ProviderRef::Gemini => {}
            _ if mode.is_some() => return Err(mode_mismatch_error()),
            ProviderRef::Unavailable => return Err(provider_unavailable_error()),
            ProviderRef::Connection(_) => unreachable!("a Gemini mode was already rejected"),
        }
    } else if let Some(id) = provider.as_deref().filter(|id| *id != "gemini") {
        if let Some(connection) = snapshot.connection(id) {
            return Ok(BatchTarget::Connection(connection));
        }
        return Err(if id == snapshot.settings.provider {
            provider_unavailable_error()
        } else {
            ApiError::new(400, "UNKNOWN_PROVIDER", UiMessage::new(MessageId::ProviderUnknown))
        });
    }

    if snapshot.keys.is_empty() && provider.is_none() {
        return Err(missing_key_error());
    }
    // Legacy callers may omit mode and get Smart; an explicit Gemini provider
    // without a mode is not one of those calls.
    let mode = match (provider, mode.as_deref()) {
        (None, None | Some("smart")) => "smart",
        (None, Some("verbatim")) => "verbatim",
        _ => return Err(ApiError::new(400, "INVALID_MODE", UiMessage::new(MessageId::InvalidBatchMode))),
    };
    if request.session.is_some() && !batch_mode_allowed(&snapshot.settings.mode, mode) {
        return Err(mode_mismatch_error());
    }
    Ok(BatchTarget::Gemini(mode))
}

fn batch_mode_allowed(pinned: &str, requested: &str) -> bool {
    requested == pinned || (pinned == LIVE_MODE && requested == "smart")
}

async fn handle_transcribe(
    state: &Arc<AppState>,
    selected: &mut Option<RequestSnapshot>,
    uri: &Uri,
    headers: &HeaderMap,
    body: Body,
) -> Result<Response, ApiError> {
    if !origin_allowed(headers, &state.allowed_origins) {
        return Err(cross_origin_error());
    }

    // The Origin is settled, so a session tag may now pick the revision this
    // recording is served from. The choice is recorded before anything else can
    // fail, so every later error is redacted against the ring this request would
    // have used.
    let request = select_request_snapshot(state, uri)?;
    *selected = Some(request.clone());
    let target = batch_target(&request, uri)?;
    let cancel = match target {
        BatchTarget::Connection(_) => Some(match request.session {
            Some(generation) => state.recognition.cancel_token_for(generation)
                .ok_or_else(stale_session_error)?,
            None => state.recognition.lab_token(),
        }),
        BatchTarget::Gemini(_) => None,
    };

    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("")
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if content_type != "audio/wav" && content_type != "audio/wave" && content_type != "audio/x-wav"
    {
        return Err(ApiError::new(
            415,
            "UNSUPPORTED_TYPE",
            UiMessage::new(MessageId::TranscribeUnsupportedType),
        ));
    }

    let bytes = if let Some(cancel) = &cancel {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(stale_session_error()),
            body = read_body_capped(body, headers) => body?,
        }
    } else {
        read_body_capped(body, headers).await?
    };
    let pcm = parse_wav(&bytes)?;
    let duration = pcm.len() as f64 / (SAMPLE_RATE * BYTES_PER_SAMPLE) as f64;
    if duration > MAX_RECORDING_SECONDS as f64 + 0.5 {
        return Err(ApiError::new(
            413,
            "AUDIO_TOO_LONG",
            UiMessage::new(MessageId::AudioTooLong)
                .with_arg("seconds", json!((duration + 0.5).floor() as i64))
                .with_arg("minutes", json!(MAX_RECORDING_SECONDS / 60)),
        ));
    }

    let mode = match target {
        BatchTarget::Connection(connection) => return handle_connection(
            state, &request, connection, pcm, cancel.expect("connection cancellation"),
            #[cfg(all(debug_assertions, feature = "dev-diagnostics"))]
            (uri, bytes.len() as u64, duration),
        ).await,
        BatchTarget::Gemini(mode) => mode,
    };
    // A busy server must not consume a turn of the Gemini key rotation.
    let _permit = state.batches.try_acquire().map_err(|_| server_busy_error())?;

    // One key per recording: upload, transcription interaction and delete all run
    // on this same key. A tagged recording takes it from the ring its dictation
    // pinned - re-read under the runtime lock, so a take that ended during the
    // upload of its WAV is a 409 instead of a turn of the newer rotation. An
    // untagged recording takes it from the revision it was already reading.
    let key = match request.session {
        Some(generation) => state
            .runtime
            .pinned_key(generation)
            .ok_or_else(stale_session_error)?
            .ok_or_else(missing_key_error)?,
        None => request
            .snapshot
            .keys
            .next_key()
            .ok_or_else(missing_key_error)?,
    };
    #[cfg(all(debug_assertions, feature = "dev-diagnostics"))]
    let trace = diagnostic_trace(
        state, uri, request.session,
        if mode == "smart" { Route::Smart } else { Route::Verbatim },
        &request.snapshot,
    );
    #[cfg(all(debug_assertions, feature = "dev-diagnostics"))]
    if let Some(trace) = &trace {
        trace.batch_audio(bytes.len() as u64, Duration::from_secs_f64(duration));
    }
    let result = state.provider.transcribe(
        &key, request.keys(), mode, &request.snapshot.settings.custom_vocabulary,
        &request.snapshot.settings.dictation_languages, bytes,
        #[cfg(all(debug_assertions, feature = "dev-diagnostics"))]
        trace.clone(),
    ).await;
    #[cfg(all(debug_assertions, feature = "dev-diagnostics"))]
    if let Some(trace) = &trace {
        match &result {
            Ok(text) => {
                trace.content(ContentKind::ProviderResponse, ContentFormat::Json,
                    diagnostic_json(&json!({ "applicationResult": { "text": text } }), request.keys()));
            }
            Err(error) => {
                trace.content(ContentKind::TransportError, ContentFormat::Json,
                    diagnostic_json(&json!({ "status": error.status, "code": error.code, "message": error.message, "ui": error.ui }), request.keys()));
            }
        }
        trace.finish(if result.is_ok() { Outcome::Success } else { Outcome::Error });
    }
    let mut text = result?;
    if let Some(generation) = request.session {
        state.recognition.note_result(generation, RecognitionMethod::GeminiBatch(mode));
    }
    redact_string(&mut text, snapshot_keys(&request.snapshot));
    Ok(json_response(StatusCode::OK, json!({ "text": text })))
}

async fn handle_connection(
    state: &AppState,
    request: &RequestSnapshot,
    connection: &Connection,
    pcm: &[u8],
    cancel: openai::CancelToken,
    #[cfg(all(debug_assertions, feature = "dev-diagnostics"))]
    (uri, wav_bytes, duration): (&Uri, u64, f64),
) -> Result<Response, ApiError> {
    let _permit = state.openai.try_admit()?;
    let params = connection.recognize_params();
    #[cfg(all(debug_assertions, feature = "dev-diagnostics"))]
    let trace = diagnostic_trace(state, uri, request.session, Route::OpenAi, &request.snapshot);
    #[cfg(all(debug_assertions, feature = "dev-diagnostics"))]
    if let Some(trace) = &trace {
        trace.batch_audio(wav_bytes, Duration::from_secs_f64(duration));
        let origin = connection.transcription_url.origin();
        trace.content(ContentKind::ProviderRequest, ContentFormat::Json, json!({
            "origin": { "scheme": origin.scheme, "host": origin.host, "port": origin.port },
        }).to_string());
    }
    let progress = |stage, done, total| {
        if let Some(generation) = request.session {
            if !cancel.is_cancelled() && state.runtime.resolve(Some(generation)).is_some()
                && (stage == Stage::Cleanup || total > 1)
            {
                (state.emit_progress)(TranscribeProgress {
                    generation,
                    stage: match stage { Stage::Fragment => "fragment", Stage::Cleanup => "cleanup" },
                    done,
                    total,
                });
            }
        }
    };
    let result = openai::recognize(
        &state.openai.client, &state.openai.locks, &params, pcm, &cancel, &progress,
    ).await;
    let mut result = match result {
        Ok(result) => result,
        Err(category) => {
            let error = upstream_error(category, &connection.name, params.language.is_some());
            #[cfg(all(debug_assertions, feature = "dev-diagnostics"))]
            if let Some(trace) = &trace {
                trace.content(ContentKind::TransportError, ContentFormat::Json, json!({
                    "code": error.code, "ui": error.ui,
                }).to_string());
                trace.finish(if category == TransportError::Cancelled { Outcome::Cancelled } else { Outcome::Error });
            }
            return Err(error);
        }
    };
    if cancel.is_cancelled() || request.session.is_some_and(|generation| {
        !state.recognition.note_result(generation, RecognitionMethod::OpenAi {
            cleanup_applied: result.raw.is_some() && result.cleanup_error.is_none(),
            cleanup_failed: result.cleanup_error.is_some(),
        })
    }) {
        #[cfg(all(debug_assertions, feature = "dev-diagnostics"))]
        if let Some(trace) = &trace {
            trace.finish(Outcome::Cancelled);
        }
        return Err(stale_session_error());
    }
    let keys = snapshot_keys(&request.snapshot);
    redact_string(&mut result.text, keys.clone());
    let mut body = serde_json::Map::new();
    body.insert("text".into(), Value::String(result.text));
    if let Some(mut raw) = result.raw {
        redact_string(&mut raw, keys);
        body.insert("raw".into(), Value::String(raw));
    }
    if let Some(category) = result.cleanup_error {
        let mut error = upstream_error(category, &connection.name, false);
        redact_api_error(&mut error, &request.snapshot, None);
        body.insert("cleanupError".into(), json!({"code": error.code, "message": error.message, "ui": error.ui}));
    }
    let body = Value::Object(body);
    #[cfg(all(debug_assertions, feature = "dev-diagnostics"))]
    if let Some(trace) = &trace {
        trace.content(ContentKind::ProviderResponse, ContentFormat::Json, body.to_string());
        trace.finish(Outcome::Success);
    }
    Ok(json_response(StatusCode::OK, body))
}

/// Reads the request body, refusing anything above the upload cap.
///
/// The declared length is checked first so an oversize recording is rejected
/// before a single byte is pulled off the socket; the running total catches a
/// chunked body that lied about (or omitted) its length. A body that fails while
/// being read is a server-side failure, not a size problem.
async fn read_body_capped(body: Body, headers: &HeaderMap) -> Result<Vec<u8>, ApiError> {
    fn too_large() -> ApiError {
        ApiError::new(
            413,
            "AUDIO_TOO_LARGE",
            UiMessage::new(MessageId::AudioTooLarge)
                .with_arg("minutes", json!(MAX_RECORDING_SECONDS / 60)),
        )
    }

    if let Some(declared) = headers
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
    {
        if let Ok(length) = declared.trim().parse::<f64>() {
            if length > MAX_UPLOAD_BYTES as f64 {
                return Err(too_large());
            }
        }
    }

    let mut chunks: Vec<u8> = Vec::new();
    let mut total: u64 = 0;
    let mut stream = body.into_data_stream();
    while let Some(chunk) = stream.next().await {
        let chunk =
            chunk.map_err(|_| ApiError::new(500, "INTERNAL", UiMessage::new(MessageId::InternalError)))?;
        if chunk.is_empty() {
            continue;
        }
        total += chunk.len() as u64;
        if total > MAX_UPLOAD_BYTES {
            return Err(too_large());
        }
        chunks.extend_from_slice(&chunk);
    }
    Ok(chunks)
}

/// Accepts only the format the browser promised to send: RIFF/WAVE, PCM16,
/// 16 kHz, mono. Borrows the raw PCM data, excluding any RIFF metadata.
fn parse_wav(bytes: &[u8]) -> Result<&[u8], ApiError> {
    if bytes.len() < 44 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
        return Err(ApiError::new(
            400,
            "INVALID_WAV",
            UiMessage::new(MessageId::WavNotRiff),
        ));
    }

    let mut offset = 12usize;
    let mut audio_format = 0u16;
    let mut channels = 0u16;
    let mut sample_rate = 0u32;
    let mut bits_per_sample = 0u16;
    let mut pcm = None;

    while offset + 8 <= bytes.len() {
        let id = &bytes[offset..offset + 4];
        let size = read_u32_le(bytes, offset + 4) as usize;
        let data_start = offset + 8;
        let available = size.min(bytes.len().saturating_sub(data_start));

        if id == b"fmt " && available >= 16 {
            audio_format = read_u16_le(bytes, data_start);
            channels = read_u16_le(bytes, data_start + 2);
            sample_rate = read_u32_le(bytes, data_start + 4);
            bits_per_sample = read_u16_le(bytes, data_start + 14);
        } else if id == b"data" && pcm.is_none() {
            pcm = Some(&bytes[data_start..data_start + available]);
        }

        offset = data_start + available + (size % 2); // chunks are word aligned
    }

    if audio_format != 1 {
        return Err(ApiError::new(
            400,
            "INVALID_WAV",
            UiMessage::new(MessageId::WavNotPcm),
        ));
    }
    if channels != CHANNELS || sample_rate != SAMPLE_RATE || bits_per_sample != BITS_PER_SAMPLE {
        return Err(ApiError::new(
            400,
            "INVALID_WAV",
            UiMessage::new(MessageId::WavFormatMismatch)
                .with_arg("rate", json!(SAMPLE_RATE))
                .with_arg("channels", json!(CHANNELS))
                .with_arg("bits", json!(BITS_PER_SAMPLE))
                .with_arg("gotRate", json!(sample_rate))
                .with_arg("gotChannels", json!(channels))
                .with_arg("gotBits", json!(bits_per_sample)),
        ));
    }
    pcm.filter(|pcm| !pcm.is_empty()).ok_or_else(|| ApiError::new(
        400, "INVALID_WAV", UiMessage::new(MessageId::WavNoSamples),
    ))
}

fn read_u32_le(bytes: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes([
        bytes.get(offset).copied().unwrap_or(0),
        bytes.get(offset + 1).copied().unwrap_or(0),
        bytes.get(offset + 2).copied().unwrap_or(0),
        bytes.get(offset + 3).copied().unwrap_or(0),
    ])
}

fn read_u16_le(bytes: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([
        bytes.get(offset).copied().unwrap_or(0),
        bytes.get(offset + 1).copied().unwrap_or(0),
    ])
}

/* -------------------------------------------------------------------------- */
/* Embedded static files                                                      */
/* -------------------------------------------------------------------------- */

/// One file the loopback server hands out. Everything is compiled into the EXE:
/// the distributed application never reads `public/` from disk, so a lone
/// `speechek.exe` in an empty directory serves every window unchanged.
struct StaticAsset {
    path: &'static str,
    body: &'static [u8],
    content_type: &'static str,
}

#[cfg(all(debug_assertions, feature = "dev-diagnostics"))]
const DEV_ASSETS: [StaticAsset; 3] = [
    StaticAsset {
        path: "/recorder.js",
        body: include_bytes!("../../public/dev-recorder.js"),
        content_type: MIME_JS,
    },
    StaticAsset {
        path: "/recorder-core.js",
        body: include_bytes!("../../public/recorder.js"),
        content_type: MIME_JS,
    },
    StaticAsset {
        path: "/licenses/THIRD-PARTY-NOTICES.txt",
        body: include_bytes!("../../third_party/THIRD-PARTY-NOTICES-DEV.txt"),
        content_type: MIME_TEXT,
    },
];

const ASSETS: [StaticAsset; 15] = [
    StaticAsset {
        path: "/index.html",
        body: include_bytes!("../../public/index.html"),
        content_type: MIME_HTML,
    },
    StaticAsset {
        path: "/app.js",
        body: include_bytes!("../../public/app.js"),
        content_type: MIME_JS,
    },
    StaticAsset {
        path: "/recorder.js",
        body: include_bytes!("../../public/recorder.js"),
        content_type: MIME_JS,
    },
    StaticAsset {
        path: "/pcm-worklet.js",
        body: include_bytes!("../../public/pcm-worklet.js"),
        content_type: MIME_JS,
    },
    StaticAsset {
        path: "/styles.css",
        body: include_bytes!("../../public/styles.css"),
        content_type: MIME_CSS,
    },
    StaticAsset {
        path: "/overlay.html",
        body: include_bytes!("../../public/overlay.html"),
        content_type: MIME_HTML,
    },
    StaticAsset {
        path: "/overlay.js",
        body: include_bytes!("../../public/overlay.js"),
        content_type: MIME_JS,
    },
    StaticAsset {
        path: "/overlay.css",
        body: include_bytes!("../../public/overlay.css"),
        content_type: MIME_CSS,
    },
    // The settings window: the second window the shell opens, served from the
    // same in-memory whitelist as the overlay and the lab.
    StaticAsset {
        path: "/settings.html",
        body: include_bytes!("../../public/settings.html"),
        content_type: MIME_HTML,
    },
    StaticAsset {
        path: "/settings.js",
        body: include_bytes!("../../public/settings.js"),
        content_type: MIME_JS,
    },
    StaticAsset {
        path: "/settings.css",
        body: include_bytes!("../../public/settings.css"),
        content_type: MIME_CSS,
    },
    // The interface message catalog and its WebView loader: the same dictionary
    // the native shell compiles in, served to every window over the loopback.
    StaticAsset {
        path: "/messages.json",
        body: include_bytes!("../../public/messages.json"),
        content_type: "application/json;charset=utf-8",
    },
    StaticAsset {
        path: "/i18n.js",
        body: include_bytes!("../../public/i18n.js"),
        content_type: MIME_JS,
    },
    // The paste transaction is adapted from Handy; its license text ships inside
    // the binary so the distributed EXE stands alone.
    StaticAsset {
        path: "/licenses/Handy.LICENSE",
        body: include_str!("../../third_party/Handy.LICENSE").as_bytes(),
        content_type: MIME_TEXT,
    },
    // The generated third-party notices for everything linked into this EXE.
    // scripts/collect-notices.ps1 derives it from the locked release graph;
    // embedding it keeps the single-file distribution self-contained.
    StaticAsset {
        path: "/licenses/THIRD-PARTY-NOTICES.txt",
        body: include_str!("../../third_party/THIRD-PARTY-NOTICES.txt").as_bytes(),
        content_type: MIME_TEXT,
    },
];

fn find_asset(
    path: &str,
    #[cfg(all(debug_assertions, feature = "dev-diagnostics"))]
    development: bool,
) -> Option<&'static StaticAsset> {
    #[cfg(all(debug_assertions, feature = "dev-diagnostics"))]
    if development {
        if let Some(asset) = DEV_ASSETS.iter().find(|asset| asset.path == path) {
            return Some(asset);
        }
    }
    ASSETS.iter().find(|asset| asset.path == path)
}

fn handle_static(
    method: &Method,
    raw_path: &str,
    normalized: &str,
    #[cfg(all(debug_assertions, feature = "dev-diagnostics"))]
    development: bool,
) -> Result<Response, ApiError> {
    if *method != Method::GET && *method != Method::HEAD {
        return Err(ApiError::new(
            405,
            "METHOD_NOT_ALLOWED",
            UiMessage::new(MessageId::StaticGetHeadOnly),
        ));
    }

    // `decodeURIComponent` is strict: a malformed escape or invalid UTF-8 makes the
    // path unusable instead of silently producing a different file name.
    let Some(decoded) = percent_decode(raw_path, true) else {
        return Err(ApiError::new(400, "BAD_PATH", UiMessage::new(MessageId::MalformedRequestPath)));
    };
    if decoded.contains('\0') || decoded.contains('\\') {
        return Err(ApiError::new(400, "BAD_PATH", UiMessage::new(MessageId::InvalidRequestPath)));
    }

    let mut lookup = normalize_path(&decoded);
    if lookup.ends_with('/') {
        lookup.push_str("index.html");
    }

    let Some(asset) = find_asset(
        &lookup,
        #[cfg(all(debug_assertions, feature = "dev-diagnostics"))]
        development,
    ) else {
        // Every path outside the embedded whitelist is simply absent, so
        // nothing else can be served to the browser.
        return Err(ApiError::new(
            404,
            "NOT_FOUND",
            UiMessage::new(MessageId::NoSuchFile).with_arg("path", json!(normalized)),
        ));
    };

    let mut response = Response::new(if *method == Method::HEAD {
        Body::empty()
    } else {
        Body::from(asset.body)
    });
    *response.status_mut() = StatusCode::OK;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static(asset.content_type),
    );
    headers.insert(
        header::CONTENT_LENGTH,
        HeaderValue::from(asset.body.len() as u64),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    Ok(response)
}

/* -------------------------------------------------------------------------- */
/* Request helpers                                                            */
/* -------------------------------------------------------------------------- */

fn json_response(status: StatusCode, body: Value) -> Response {
    let mut response = Response::new(Body::from(body.to_string()));
    *response.status_mut() = status;
    let headers = response.headers_mut();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json; charset=utf-8"),
    );
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

fn api_error_response(error: ApiError) -> Response {
    json_response(
        status_code(error.status),
        json!({ "error": { "code": error.code, "message": error.message, "ui": error.ui } }),
    )
}

fn status_code(status: u16) -> StatusCode {
    StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
}

/// The only origins allowed to drive the audio endpoints: the three spellings
/// of the loopback host, on the port this backend really serves. Derived from
/// the reservation's port rather than fixed, because the operating system
/// assigns it at every start.
fn loopback_origins(port: u16) -> [String; 3] {
    [
        format!("http://127.0.0.1:{port}"),
        format!("http://localhost:{port}"),
        format!("http://[::1]:{port}"),
    ]
}

/// Browser same-origin guard. Browsers always attach Origin to POST and WebSocket
/// handshakes, so a missing Origin means a non-browser client (curl, health
/// probe) and carries no CSRF risk. A present Origin must be one of the loopback
/// origins of the port this backend serves; the old fixed port, a neighbouring
/// port, a scheme the shell never serves and a lookalike host are all foreign.
fn origin_allowed(headers: &HeaderMap, allowed_origins: &[String]) -> bool {
    match headers
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
    {
        None | Some("") => true,
        Some(origin) => allowed_origins
            .iter()
            .any(|allowed| allowed.as_str() == origin),
    }
}

fn upgrade_requested(headers: &HeaderMap) -> bool {
    headers
        .get(header::UPGRADE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.eq_ignore_ascii_case("websocket"))
}

/// First occurrence wins, like `URLSearchParams.get`, which accepts malformed escapes.
fn query_arg(query: Option<&str>, argument: &str) -> Option<String> {
    for pair in query?.split('&') {
        let (name, value) = match pair.split_once('=') {
            Some((name, value)) => (name, value),
            None => (pair, ""),
        };
        if percent_decode(name, false).as_deref() == Some(argument) {
            return Some(percent_decode(value, false).unwrap_or_default());
        }
    }
    None
}

/// `session` from the query string: exactly one occurrence, holding the decimal
/// spelling of one positive integer a browser can hold exactly.
///
/// `None` means "no tag" and keeps the laboratory contract. Anything the grammar
/// rejects is an error rather than an absent tag: a request that named a session
/// must never be answered from whichever settings happen to be current. Malformed
/// escapes keep their literal text, exactly like `URLSearchParams`, and simply
/// fail the grammar.
fn query_session(query: Option<&str>) -> Result<Option<u64>, ApiError> {
    let Some(query) = query else {
        return Ok(None);
    };
    let mut found: Option<u64> = None;
    for pair in query.split('&') {
        let (name, value) = match pair.split_once('=') {
            Some((name, value)) => (name, value),
            None => (pair, ""),
        };
        if percent_decode(name, false).as_deref() != Some("session") {
            continue;
        }
        // A second `session` makes the tag ambiguous, and guessing which one was
        // meant is the one thing a tagged request must not do.
        if found.is_some() {
            return Err(invalid_session_error());
        }
        found = Some(parse_session_id(
            &percent_decode(value, false).unwrap_or_default(),
        )?);
    }
    Ok(found)
}

/// One `session` value: a positive integer a browser can hold exactly.
fn parse_session_id(text: &str) -> Result<u64, ApiError> {
    if text.is_empty() || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(invalid_session_error());
    }
    match text.parse::<u64>() {
        Ok(generation) if generation > 0 && generation <= MAX_SESSION_ID => Ok(generation),
        // Zero, a value past `Number.MAX_SAFE_INTEGER`, or more digits than a
        // `u64` holds: no browser could have produced this generation.
        _ => Err(invalid_session_error()),
    }
}

/// Percent-decodes one URI component.
///
/// `strict` mirrors `decodeURIComponent`, which refuses malformed escapes and
/// invalid UTF-8; the lenient form mirrors `URLSearchParams`, which keeps such
/// text verbatim. Both keep `+` as written: only form-encoded bodies turn it into
/// a space, and no route reads one.
fn percent_decode(text: &str, strict: bool) -> Option<String> {
    let bytes = text.as_bytes();
    let mut decoded: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            let escape = bytes
                .get(index + 1..index + 3)
                .and_then(|pair| std::str::from_utf8(pair).ok())
                .and_then(|pair| u8::from_str_radix(pair, 16).ok());
            match escape {
                Some(byte) => {
                    decoded.push(byte);
                    index += 3;
                    continue;
                }
                None if strict => return None,
                None => {}
            }
        }
        decoded.push(bytes[index]);
        index += 1;
    }

    if strict {
        String::from_utf8(decoded).ok()
    } else {
        Some(String::from_utf8_lossy(&decoded).into_owned())
    }
}

/// Collapses `.` and `..` segments the way a URL parser does, so `/a/../index.html`
/// names the same file the browser would ask for after normalization.
fn normalize_path(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut segments: Vec<&str> = Vec::new();
    for (index, segment) in path.split('/').enumerate() {
        if index == 0 && absolute {
            continue; // the empty prefix before the root slash
        }
        match segment {
            "." => {}
            ".." => {
                segments.pop();
            }
            other => segments.push(other),
        }
    }

    let mut normalized = String::with_capacity(path.len() + 1);
    if absolute {
        normalized.push('/');
    }
    normalized.push_str(&segments.join("/"));
    // A trailing dot segment resolves to a directory, which the URL form spells
    // with a trailing slash; `/` must not end up as the empty string.
    if (path.ends_with("/.") || path.ends_with("/..")) && !normalized.ends_with('/') {
        normalized.push('/');
    }
    if normalized.is_empty() {
        normalized.push('/');
    }
    normalized
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{SocketAddr, TcpStream};

    #[test]
    fn batch_modes_only_allow_the_pinned_mode_or_live_smart_fallback() {
        assert!(batch_mode_allowed("live", "smart"));
        assert!(!batch_mode_allowed("live", "verbatim"));
        assert!(batch_mode_allowed("smart", "smart"));
        assert!(!batch_mode_allowed("verbatim", "smart"));
    }

    fn test_snapshot(language: Language, revision: u64, keys: crate::secrets::KeyRing) -> Arc<RuntimeSnapshot> {
        Arc::new(RuntimeSnapshot {
            settings: crate::settings::Settings {
                hotkey: "F2".to_owned(),
                mode: "smart".to_owned(),
                provider: "gemini".to_owned(),
                mute_during_recording: false,
                input_device: None,
                language,
                custom_vocabulary: Arc::default(),
                dictation_languages: Arc::default(),
                history_limit: crate::settings::DEFAULT_HISTORY_LIMIT,
            },
            keys: Arc::new(keys),
            connections: Arc::default(),
            revision,
        })
    }

    fn test_state(runtime: Arc<SharedRuntime>, provider: Provider, port: u16) -> AppState {
        AppState {
            runtime,
            provider: Arc::new(provider),
            openai: OpenAiRuntime::new(),
            recognition: Arc::default(),
            emit_progress: Box::new(|_| {}),
            #[cfg(all(debug_assertions, feature = "dev-diagnostics"))]
            diagnostics: Diagnostics::disabled(),
            batches: Arc::new(Semaphore::new(MAX_CONCURRENT_BATCH)),
            allowed_origins: loopback_origins(port),
        }
    }

    const TEST_CONNECTION: &str = "conn:123456abcdef";
    const CONNECTION_KEY: &str = "synthetic-openai-key";

    fn connection(base: &str) -> Connection {
        Connection {
            id: "123456abcdef".to_owned(),
            name: "Fixture".to_owned(),
            transcription_url: openai::Endpoint::parse(&format!("{base}/audio/transcriptions?synthetic=private-path")).unwrap(),
            models_url: None,
            key: SecretKey::new(CONNECTION_KEY.to_owned()),
            model: "fixture-whisper".to_owned(),
            language: None,
            prompt: "private-prompt".to_owned(),
            max_fragment_seconds: None,
            cleanup: crate::secrets::CleanupConfig {
                enabled: false,
                chat_url: Some(openai::Endpoint::parse(&format!("{base}/chat/completions")).unwrap()),
                model: "fixture-chat".to_owned(),
                instruction: "private-instruction".to_owned(),
            },
        }
    }

    fn configured(snapshot: &mut Arc<RuntimeSnapshot>, connection: Connection) {
        let unique = Arc::get_mut(snapshot).unwrap();
        unique.settings.provider = TEST_CONNECTION.to_owned();
        unique.connections = Arc::new([Arc::new(connection)]);
    }

    struct TestServer {
        base: String,
        task: tokio::task::JoinHandle<()>,
    }

    impl TestServer {
        async fn listen(router: impl FnOnce(u16) -> Router) -> Self {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let router = router(port);
            let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
            Self { base: format!("http://127.0.0.1:{port}"), task }
        }
    }

    impl Drop for TestServer {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    fn test_client() -> reqwest::Client {
        reqwest::Client::builder().no_proxy().timeout(Duration::from_secs(5)).build().unwrap()
    }

    async fn batch(client: &reqwest::Client, base: &str, query: &str) -> (StatusCode, Value) {
        let response = client.post(format!("{base}/api/transcribe{query}"))
            .header(header::CONTENT_TYPE, "audio/wav")
            .body(openai::wav_from_pcm(&[0; 320]))
            .send().await.unwrap();
        (response.status(), response.json().await.unwrap())
    }

    #[tokio::test]
    async fn connection_http_matrix_and_generation_keep_the_original_connection_after_removal() {
        let upstream = TestServer::listen(|_| Router::new().route("/audio/transcriptions", axum::routing::post(
            |headers: HeaderMap, body: axum::body::Bytes| async move {
                assert_eq!(headers[header::AUTHORIZATION], format!("Bearer {CONNECTION_KEY}"));
                assert!(String::from_utf8_lossy(&body).contains("fixture-whisper"));
                axum::Json(json!({"text": format!("fixture transcript {CONNECTION_KEY}")}))
            }
        ))).await;
        let mut pinned = test_snapshot(Language::En, 1, crate::secrets::KeyRing::empty());
        let mut fixture = connection(&upstream.base);
        fixture.cleanup.enabled = true;
        configured(&mut pinned, fixture);
        Arc::get_mut(&mut pinned).unwrap().settings.mode = "live".to_owned();
        let runtime = Arc::new(SharedRuntime::new(Arc::clone(&pinned)));
        runtime.pin(77, pinned);
        let server = TestServer::listen(|port| {
            let state = Arc::new(test_state(Arc::clone(&runtime), Provider::new(), port));
            state.recognition.pin(77);
            router(state)
        }).await;
        let client = test_client();
        let settings: Value = client.get(format!("{}/api/settings", server.base)).send().await.unwrap().json().await.unwrap();
        assert_eq!(settings["provider"], TEST_CONNECTION);
        assert_eq!(settings["providers"], json!([
            {"id":"gemini","kind":"gemini","name":"Gemini","available":false},
            {"id":TEST_CONNECTION,"kind":"openai","name":"Fixture","available":true,"cleanup":true,
             "model":"fixture-whisper","cleanupModel":"fixture-chat"}
        ]));
        for (query, expected_status, code) in [
            ("?provider=conn:123456abcdef&mode=smart", 400, "INVALID_MODE"),
            ("?provider=conn:123456abcdef&mode=smart&session=77", 400, "INVALID_MODE"),
            ("?provider=nonsense", 400, "UNKNOWN_PROVIDER"),
            ("?provider=conn:111111111111", 400, "UNKNOWN_PROVIDER"),
            ("?provider=gemini", 400, "INVALID_MODE"),
            ("?provider=gemini&session=77", 409, "PROVIDER_MISMATCH"),
            ("?provider=conn:111111111111&session=77", 409, "PROVIDER_MISMATCH"),
            ("?mode=smart&session=77", 409, "MODE_MISMATCH"),
            ("?mode=verbatim&session=77", 409, "MODE_MISMATCH"),
            ("?provider=conn:123456abcdef&session=78", 409, "STALE_SESSION"),
            ("?mode=smart", 503, "MISSING_API_KEY"),
        ] {
            let (status, body) = batch(&client, &server.base, query).await;
            assert_eq!(status.as_u16(), expected_status, "{query}: {body}");
            assert_eq!(body["error"]["code"], code, "{query}");
        }
        let live = client.get(format!("{}/api/live?session=77", server.base))
            .header(header::UPGRADE, "websocket")
            .header(header::CONNECTION, "Upgrade")
            .header("sec-websocket-version", "13")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
            .send().await.unwrap();
        assert_eq!(live.status(), StatusCode::CONFLICT);
        assert_eq!(live.json::<Value>().await.unwrap()["error"]["code"], "MODE_MISMATCH");

        let mut edited = test_snapshot(Language::En, 2, crate::secrets::KeyRing::empty());
        let mut changed = connection(&upstream.base);
        changed.model = "changed-after-pin".to_owned();
        changed.key = SecretKey::new("changed-after-pin-key".to_owned());
        configured(&mut edited, changed);
        runtime.publish(edited);
        let (status, body) = batch(&client, &server.base, "?provider=conn%3A123456abcdef&session=77").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["text"], "fixture transcript [redacted]");
        assert_eq!(body["raw"], body["text"]);
        assert_eq!(body["cleanupError"]["code"], "UPSTREAM_NOT_FOUND");
        assert_eq!(body["cleanupError"]["ui"]["args"]["name"], "Fixture");

        let mut removed = test_snapshot(Language::En, 3, crate::secrets::KeyRing::empty());
        Arc::get_mut(&mut removed).unwrap().settings.provider = TEST_CONNECTION.to_owned();
        runtime.publish(removed);
        let (_, body) = batch(&client, &server.base, "?provider=conn:123456abcdef&session=77").await;
        assert_eq!(body["text"], "fixture transcript [redacted]");
        let (status, body) = batch(&client, &server.base, "?provider=conn:123456abcdef").await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
        assert_eq!(body["error"]["code"], "PROVIDER_UNAVAILABLE");
    }

    #[tokio::test]
    async fn retiring_a_generation_interrupts_an_in_flight_fragment_before_another_send() {
        let entered = Arc::new(Semaphore::new(0));
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let upstream = TestServer::listen(|_| {
            let entered = Arc::clone(&entered);
            let hits = Arc::clone(&hits);
            Router::new().route("/audio/transcriptions", axum::routing::post(move || {
                let entered = Arc::clone(&entered);
                let hits = Arc::clone(&hits);
                async move {
                    hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    entered.add_permits(1);
                    std::future::pending::<axum::Json<Value>>().await
                }
            }))
        }).await;
        let mut snapshot = test_snapshot(Language::En, 1, crate::secrets::KeyRing::empty());
        let mut fragmented = connection(&upstream.base);
        fragmented.max_fragment_seconds = Some(10);
        configured(&mut snapshot, fragmented);
        let runtime = Arc::new(SharedRuntime::new(Arc::clone(&snapshot)));
        runtime.pin(77, snapshot);
        let recognition = Arc::new(RecognitionSessions::default());
        recognition.pin(77);
        let (progress_tx, mut progress_rx) = tokio::sync::mpsc::unbounded_channel();
        let server = TestServer::listen(|port| {
            let mut state = test_state(Arc::clone(&runtime), Provider::new(), port);
            state.recognition = Arc::clone(&recognition);
            state.emit_progress = Box::new(move |progress| { let _ = progress_tx.send(progress); });
            router(Arc::new(state))
        }).await;
        let url = format!("{}/api/transcribe?provider=conn:123456abcdef&session=77", server.base);
        let request = tokio::spawn(async move {
            test_client().post(url)
                .header(header::CONTENT_TYPE, "audio/wav")
                .body(openai::wav_from_pcm(&vec![0; 11 * SAMPLE_RATE as usize * 2]))
                .send().await.unwrap()
        });
        tokio::time::timeout(Duration::from_secs(3), entered.acquire()).await.unwrap().unwrap().forget();
        let progress = progress_rx.try_recv().expect("progress for the first fragment precedes HTTP");
        assert_eq!((progress.generation, progress.stage, progress.done, progress.total), (77, "fragment", 0, 2));
        recognition.retire(77);
        runtime.retire(77);
        let response = tokio::time::timeout(Duration::from_secs(3), request).await.unwrap().unwrap();
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(response.json::<Value>().await.unwrap()["error"]["code"], "STALE_SESSION");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert!(progress_rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn connection_rejections_add_the_auto_hint_only_when_language_was_sent() {
        let upstream = TestServer::listen(|_| Router::new().route(
            "/audio/transcriptions", axum::routing::post(|| async { (StatusCode::BAD_REQUEST, CONNECTION_KEY) }),
        )).await;
        let mut snapshot = test_snapshot(Language::En, 1, crate::secrets::KeyRing::empty());
        configured(&mut snapshot, connection(&upstream.base));
        let runtime = Arc::new(SharedRuntime::new(snapshot));
        let server = TestServer::listen(|port| router(Arc::new(test_state(Arc::clone(&runtime), Provider::new(), port)))).await;
        let client = test_client();
        let query = "?provider=conn:123456abcdef";
        let (status, body) = batch(&client, &server.base, query).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY);
        assert_eq!(body["error"]["ui"]["key"], "UpstreamConnectionRejected");
        let mut snapshot = test_snapshot(Language::En, 2, crate::secrets::KeyRing::empty());
        let mut endpoint = connection(&upstream.base);
        endpoint.language = Some("ru".to_owned());
        configured(&mut snapshot, endpoint);
        runtime.publish(snapshot);
        let (_, body) = batch(&client, &server.base, query).await;
        assert_eq!(body["error"]["code"], "UPSTREAM_REJECTED");
        assert_eq!(body["error"]["ui"]["key"], "UpstreamConnectionRejectedLanguage");
        assert_eq!(body["error"]["ui"]["args"]["name"], "Fixture");
        assert!(!body.to_string().contains(CONNECTION_KEY));
    }

    #[tokio::test]
    async fn fifth_connection_is_rejected_when_the_shared_admission_limit_is_full() {
        let upstream = TestServer::listen(|_| Router::new().route("/audio/transcriptions", axum::routing::post(|| async {
            axum::Json(json!({"text":"Connection transcript"}))
        }))).await;
        let mut snapshot = test_snapshot(Language::En, 1, crate::secrets::KeyRing::empty());
        configured(&mut snapshot, connection(&upstream.base));
        let mut state = test_state(Arc::new(SharedRuntime::new(snapshot)), Provider::new(), 0);
        let transport = state.openai.clone();
        let permits = [(); 4].map(|()| transport.try_admit().unwrap());
        let server = TestServer::listen(|port| {
            state.allowed_origins = loopback_origins(port);
            router(Arc::new(state))
        }).await;
        let client = test_client();
        let query = "?provider=conn:123456abcdef";
        let (status, body) = batch(&client, &server.base, query).await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(body["error"]["code"], "SERVER_BUSY");
        drop(permits);
        let (status, body) = batch(&client, &server.base, query).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["text"], "Connection transcript");
    }

    #[cfg(all(debug_assertions, feature = "test-provider"))]
    #[tokio::test]
    async fn laboratory_connection_can_run_with_both_gemini_batch_slots_occupied() {
        let admitted = Arc::new(Semaphore::new(0));
        let release = Arc::new(Semaphore::new(0));
        let upstream = TestServer::listen(|port| {
            let admitted = Arc::clone(&admitted);
            let release = Arc::clone(&release);
            Router::new()
                .route("/upload/v1beta/files", axum::routing::post(move || {
                    let admitted = Arc::clone(&admitted);
                    let release = Arc::clone(&release);
                    async move {
                        admitted.add_permits(1);
                        release.acquire().await.unwrap().forget();
                        [("x-goog-upload-url", format!("http://127.0.0.1:{port}/fixture-finalize"))]
                    }
                }))
                .route("/fixture-finalize", axum::routing::post(move || async move {
                    axum::Json(json!({"file":{"name":"files/fake","uri":format!("http://127.0.0.1:{port}/v1beta/files/fake")}}))
                }))
                .route("/v1beta/interactions", axum::routing::post(|| async {
                    axum::Json(json!({"output_text":"Gemini transcript"}))
                }))
                .route("/v1beta/files/fake", axum::routing::delete(|| async { StatusCode::NO_CONTENT }))
                .route("/audio/transcriptions", axum::routing::post(|| async {
                    axum::Json(json!({"text":"Connection transcript"}))
                }))
        }).await;
        let mut snapshot = test_snapshot(Language::En, 1, crate::secrets::KeyRing::new(vec![
            Arc::new(SecretKey::new("synthetic-gemini-key".to_owned())),
        ]));
        configured(&mut snapshot, connection(&upstream.base));
        let runtime = Arc::new(SharedRuntime::new(snapshot));
        let server = TestServer::listen(|port| router(Arc::new(test_state(
            runtime, Provider::for_test(&upstream.base, "ws://127.0.0.1:1"), port,
        )))).await;
        let client = test_client();
        let gemini = ["?mode=smart", "?mode=verbatim"].map(|mode| {
            let client = client.clone();
            let base = server.base.clone();
            tokio::spawn(async move { batch(&client, &base, mode).await })
        });
        tokio::time::timeout(Duration::from_secs(3), admitted.acquire_many(2)).await.unwrap().unwrap().forget();
        let (status, body) = batch(&client, &server.base, "?mode=smart").await;
        assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
        assert_eq!(body["error"]["code"], "SERVER_BUSY");
        let (status, body) = batch(&client, &server.base, "?provider=conn:123456abcdef").await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body, json!({"text":"Connection transcript"}));
        release.add_permits(2);
        for task in gemini {
            let (status, body) = task.await.unwrap();
            assert_eq!(status, StatusCode::OK, "{body}");
            assert_eq!(body["text"], "Gemini transcript");
        }
    }

    #[test]
    fn nested_ui_arguments_cannot_leak_synthetic_keys() {
        let key = Arc::new(SecretKey::new("synthetic-nested-key".to_owned()));
        let nested = UiMessage::new(MessageId::UpstreamUnreachable)
            .with_arg("detail", json!("synthetic-nested-key / synthetic-nested-key"));
        let mut ui = UiMessage::new(MessageId::GoogleRequestFailed)
            .with_arg("detail", json!(nested))
            .with_arg("diagnostics", json!([
                {"values": ["prefix synthetic-nested-key suffix", {"raw": "synthetic-nested-key"}]},
                429, null, true
            ]));
        let unchanged = ui.clone();
        redact_ui(&mut ui, &[]);
        assert_eq!(ui, unchanged);
        redact_ui(&mut ui, std::slice::from_ref(&key));
        let wire = serde_json::to_value(&ui).expect("descriptor serialization");
        assert!(!wire.to_string().contains(key.as_str()));
        assert_eq!(wire["args"]["detail"]["key"], "UpstreamUnreachable");
        assert_eq!(wire["args"]["detail"]["args"]["detail"], "[redacted] / [redacted]");
        assert_eq!(wire["args"]["diagnostics"][1], 429);
        assert_eq!(wire["args"]["diagnostics"][2], Value::Null);
        assert_eq!(wire["args"]["diagnostics"][3], true);
    }

    #[test]
    fn response_redaction_retains_the_selected_request_ring_after_publish_and_retire() {
        let pinned_key = Arc::new(SecretKey::new("synthetic-pinned-key".to_owned()));
        let newer_key = Arc::new(SecretKey::new("synthetic-current-key".to_owned()));
        let initial = test_snapshot(Language::En, 1,
            crate::secrets::KeyRing::new(vec![Arc::clone(&pinned_key)]));
        let runtime = Arc::new(SharedRuntime::new(Arc::clone(&initial)));
        runtime.pin(77, initial);
        let state = test_state(Arc::clone(&runtime), Provider::new(), 4175);
        let selected = select_request_snapshot(&state,
            &"/api/transcribe?mode=smart&session=77".parse().expect("request URI"))
            .expect("pinned request revision");
        runtime.publish(test_snapshot(Language::Ru, 2,
            crate::secrets::KeyRing::new(vec![Arc::clone(&newer_key)])));
        runtime.retire(77);
        assert!(runtime.resolve(Some(77)).is_none());
        let cause = UiMessage::new(MessageId::UpstreamUnreachable)
            .with_arg("detail", json!("synthetic-pinned-key / synthetic-current-key"));
        let error = ApiError::new(502, "UPSTREAM_ERROR",
            UiMessage::new(MessageId::GoogleRequestFailed).with_arg("detail", json!(cause)));
        let response = request_error_response(error, Some(&selected), &runtime);
        assert_eq!(response.status(), StatusCode::BAD_GATEWAY);
        let bytes = tokio::runtime::Runtime::new().expect("test runtime").block_on(
            axum::body::to_bytes(response.into_body(), 16 * 1024))
            .expect("error response body");
        let body: Value = serde_json::from_slice(&bytes).expect("error JSON");
        assert_eq!(body["error"]["code"], "UPSTREAM_ERROR");
        let diagnostic = body["error"]["message"].as_str().expect("diagnostic");
        let ui = &body["error"]["ui"];
        assert!(!diagnostic.contains(pinned_key.as_str()));
        assert!(!ui.to_string().contains(pinned_key.as_str()));
        // A current-ring-only sentinel is deliberately retained: consulting the
        // newer ring instead would redact it while leaking the pinned key.
        assert!(diagnostic.contains(newer_key.as_str()));
        assert!(ui.to_string().contains(newer_key.as_str()));
        assert_eq!(ui["args"]["detail"]["args"]["detail"],
            "[redacted] / synthetic-current-key");
    }

    /// Whether a connection to `port` on the loopback succeeds, which a bound
    /// listening socket answers even before the backend's accept loop runs.
    fn accepts(port: u16) -> bool {
        TcpStream::connect_timeout(
            &SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)),
            Duration::from_millis(500),
        )
        .is_ok()
    }

    /// A reservation holds the exclusive ephemeral socket until it is dropped:
    /// the port is nonzero, the socket really listens, and after the drop the
    /// same port can be bound again by this process.
    #[test]
    fn an_ephemeral_reservation_listens_and_releases_its_port() {
        let reserved = reserve().expect("an ephemeral port is reserved");
        let port = reserved.port();
        assert_ne!(port, 0, "the OS assigned a nonzero port");
        assert!(accepts(port), "the reserved socket accepts connections");
        drop(reserved);
        let again = bind_exclusive(port).expect("dropping the reservation releases its port");
        assert_eq!(again.local_addr().expect("the rebound address").port(), port);
    }

    fn origin_header(origin: &'static str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert(header::ORIGIN, HeaderValue::from_static(origin));
        headers
    }

    /// The audio endpoints answer loopback origins on the port the reservation
    /// really claimed and nothing else: the three loopback host spellings are
    /// accepted for that port, while another port, a scheme the shell never
    /// serves, a lookalike host and a path are foreign.
    #[test]
    fn origins_are_allowed_only_on_the_bound_port() {
        let allowed = loopback_origins(43117);

        for origin in [
            "http://127.0.0.1:43117",
            "http://localhost:43117",
            "http://[::1]:43117",
        ] {
            assert!(
                origin_allowed(&origin_header(origin), &allowed),
                "{origin} is a loopback origin of the served port"
            );
        }

        for origin in [
            "http://127.0.0.1:4173",
            "http://localhost:4173",
            "http://[::1]:4173",
            "http://127.0.0.1:43118",
            "https://127.0.0.1:43117",
            "http://localhost.evil.test:43117",
            "http://127.0.0.1:43117/",
        ] {
            assert!(
                !origin_allowed(&origin_header(origin), &allowed),
                "{origin} is not an origin this backend serves"
            );
        }

        assert!(
            origin_allowed(&HeaderMap::new(), &allowed),
            "a client that sends no Origin (curl, probe) is not cross-origin"
        );
    }

    #[tokio::test]
    async fn a_disabled_backend_does_not_expose_diagnostic_routes_or_audio_files() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let runtime = Arc::new(SharedRuntime::new(test_snapshot(
            Language::En, 1, crate::secrets::KeyRing::new(Vec::new()),
        )));
        let state = Arc::new(test_state(runtime, Provider::new(), port));
        let server = tokio::spawn(async move {
            axum::serve(listener, router(state)).await.unwrap();
        });
        let client = reqwest::Client::builder().timeout(Duration::from_secs(5)).build().unwrap();
        for path in ["/api/dev-diagnostics", "/recorder-core.js", "/logs/audio.flac"] {
            let response = client.get(format!("http://127.0.0.1:{port}{path}"))
                .send().await.unwrap();
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        }
        let response = client.post(format!("http://127.0.0.1:{port}/api/dev-diagnostics"))
            .header(header::ORIGIN, format!("http://127.0.0.1:{port}"))
            .header(header::CONTENT_TYPE, "application/json")
            .body("{}")
            .send().await.unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND);
        server.abort();
        let _ = server.await;
    }
}
