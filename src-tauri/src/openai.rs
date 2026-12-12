//! OpenAI-compatible speech recognition for user connections
//! (`POST …/audio/transcriptions`, optional `POST …/chat/completions` cleanup,
//! `GET …/models`).
//!
//! The module is free of settings, secrets and i18n: callers map
//! [`TransportError`] to UI messages and own key storage. A key passed in is
//! copied only into the `Authorization` header and never appears in an error,
//! a log line or a URL. URLs never appear in errors either (`without_url`).

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::future::Future;
use std::hash::{BuildHasher, RandomState};
use std::io::Write;
use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use reqwest::{RequestBuilder, StatusCode, Url};
use serde::Serialize;
use serde_json::Value;
use tokio::sync::{Mutex, Notify};

/// PCM sample rate of every recording Speechek produces (mono, 16-bit LE).
pub const SAMPLE_RATE: u32 = 16_000;

/// Per-fragment request timeout for transcription.
pub const TRANSCRIBE_TIMEOUT_SECS: u64 = 120;
/// Request timeout for the cleanup chat completion.
pub const CLEANUP_TIMEOUT_SECS: u64 = 60;
/// Request timeout for `GET models` (access check and model list).
pub const MODELS_TIMEOUT_SECS: u64 = 10;
/// TCP/TLS connect timeout for every request.
pub const CONNECT_TIMEOUT_SECS: u64 = 15;
/// Bounds for `max_fragment_seconds`.
pub const MIN_FRAGMENT_SECONDS: u32 = 10;
pub const MAX_FRAGMENT_SECONDS: u32 = 600;

/// Maximum JSON body size for a successful transcription, cleanup, or models response.
const MAX_JSON_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const MAX_MODEL_IDS: usize = 1000;
const MAX_MODEL_ID_CHARS: usize = 200;
const MAX_MODEL_METADATA_CHARS: usize = 64;

/// A validated absolute endpoint URL (spec §3.3): `https`, or `http` only for
/// `localhost`, `127.0.0.1`, `[::1]`; no userinfo, no fragment; query allowed.
#[derive(Clone, PartialEq, Eq)]
pub struct Endpoint {
    url: Url,
}

/// Scheme + lowercase host + effective port. `Display` renders `host` or
/// `host:port` (non-default port) for confirmation dialogs; never the path or
/// query.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Origin {
    pub scheme: String,
    pub host: String,
    pub port: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UrlError {
    Empty,
    Invalid,
    /// Not http/https.
    Scheme,
    /// `http` to a non-loopback host.
    InsecureHttp,
    Userinfo,
    Fragment,
}

impl Endpoint {
    /// Parses and validates a user-entered endpoint (trimmed by the caller).
    pub fn parse(raw: &str) -> Result<Self, UrlError> {
        if raw.is_empty() {
            return Err(UrlError::Empty);
        }
        let url = Url::parse(raw).map_err(|_| UrlError::Invalid)?;
        if !matches!(url.scheme(), "https" | "http") {
            return Err(UrlError::Scheme);
        }
        // WHATWG parsing repairs missing slashes and drops empty userinfo.
        // Validate the written authority too, before trusting the canonical URL.
        let authority = raw
            .split_once(':')
            .and_then(|(_, rest)| rest.strip_prefix("//"))
            .and_then(|rest| rest.split(['/', '?', '#', '\\']).next())
            .filter(|authority| !authority.is_empty())
            .ok_or(UrlError::Invalid)?;
        if authority.contains('@') || !url.username().is_empty() || url.password().is_some() {
            return Err(UrlError::Userinfo);
        }
        if url.fragment().is_some() {
            return Err(UrlError::Fragment);
        }
        let host = url.host_str().ok_or(UrlError::Invalid)?;
        if url.scheme() == "http" && !matches!(host, "localhost" | "127.0.0.1" | "[::1]") {
            return Err(UrlError::InsecureHttp);
        }
        Ok(Self { url })
    }

    pub fn origin(&self) -> Origin {
        Origin {
            scheme: self.url.scheme().to_owned(),
            host: self
                .url
                .host_str()
                .expect("validated endpoint host")
                .to_owned(),
            port: self
                .url
                .port_or_known_default()
                .expect("validated endpoint scheme"),
        }
    }

    /// Canonical URL for storage and the settings window only.
    pub fn as_str(&self) -> &str {
        self.url.as_str()
    }

    /// When the path ends with `/audio/transcriptions`, the same URL with that
    /// suffix replaced by `suffix` (`/models`, `/chat/completions`); else `None`.
    #[cfg(test)]
    pub fn derive_sibling(&self, suffix: &str) -> Option<Endpoint> {
        let prefix = self.url.path().strip_suffix("/audio/transcriptions")?;
        let mut url = self.url.clone();
        url.set_path(&format!("{prefix}{suffix}"));
        Some(Self { url })
    }
}

impl fmt::Display for Origin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let default = matches!((self.scheme.as_str(), self.port), ("https", 443) | ("http", 80));
        if default {
            f.write_str(&self.host)
        } else {
            write!(f, "{}:{}", self.host, self.port)
        }
    }
}

/// Failure category of a connection request (spec §6.5). Carries no body,
/// URL or key. `Cancelled` is the generation cancel signal, not an HTTP
/// outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportError {
    /// 401
    Key,
    /// 403
    Access,
    /// 404
    NotFound,
    /// 400 / 422
    Rejected,
    /// 413
    TooLarge,
    /// 429
    Limit,
    /// 3xx (redirects are never followed)
    Redirect,
    /// 5xx, timeout, connect/TLS/network failure
    Unavailable,
    /// 2xx whose body is not the expected JSON shape
    BadResponse,
    Cancelled,
}

/// Cooperative cancellation for one dictation generation (or one lab/history
/// request). `cancel` is idempotent; F2 never calls it, Escape/cancel does.
#[derive(Clone, Default)]
pub struct CancelToken {
    inner: Arc<CancelInner>,
}

#[derive(Default)]
struct CancelInner {
    cancelled: AtomicBool,
    notify: Notify,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn cancel(&self) {
        if !self.inner.cancelled.swap(true, Ordering::AcqRel) {
            self.inner.notify.notify_waiters();
        }
    }
    pub fn is_cancelled(&self) -> bool {
        self.inner.cancelled.load(Ordering::Acquire)
    }
    /// Resolves once `cancel` has been called (immediately if it already was).
    pub async fn cancelled(&self) {
        // `notify_waiters` reaches a `Notified` created before it, even if it
        // has not yet been polled. Create it before checking the flag.
        // https://docs.rs/tokio/1.53.1/tokio/sync/struct.Notify.html#method.notified
        let notified = self.inner.notify.notified();
        if !self.is_cancelled() {
            notified.await;
        }
    }

    fn check(&self) -> Result<(), TransportError> {
        if self.is_cancelled() {
            Err(TransportError::Cancelled)
        } else {
            Ok(())
        }
    }
}

/// Process-wide serialization of recognition/cleanup requests per origin
/// (spec §6.1). Cheap to clone; one instance lives in the server state.
#[derive(Clone, Default)]
pub struct OriginLocks {
    inner: Arc<parking_lot::Mutex<HashMap<Origin, Arc<Mutex<()>>>>>,
}

/// Held while a request to the origin is in flight.
pub struct OriginGuard {
    _guard: tokio::sync::OwnedMutexGuard<()>,
}

impl OriginLocks {
    /// Waits for the origin; returns `Err(TransportError::Cancelled)` if
    /// `cancel` fires first.
    pub async fn acquire(
        &self,
        origin: &Origin,
        cancel: &CancelToken,
    ) -> Result<OriginGuard, TransportError> {
        cancel.check()?;
        let lock = {
            let mut origins = self.inner.lock();
            if let Some(lock) = origins.get(origin) {
                Arc::clone(lock)
            } else {
                // Forget idle locks when configuration changes introduce new origins.
                origins.retain(|_, lock| Arc::strong_count(lock) > 1);
                let lock = Arc::new(Mutex::new(()));
                origins.insert(origin.clone(), Arc::clone(&lock));
                lock
            }
        };
        let guard = tokio::select! {
            biased;
            () = cancel.cancelled() => return Err(TransportError::Cancelled),
            guard = lock.lock_owned() => guard,
        };
        cancel.check()?;
        Ok(OriginGuard { _guard: guard })
    }
}

/// Builds the shared HTTP client: redirects disabled, connect timeout
/// [`CONNECT_TIMEOUT_SECS`], rustls.
pub fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .use_rustls_tls()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .retry(reqwest::retry::never())
        .connect_timeout(Duration::from_secs(CONNECT_TIMEOUT_SECS))
        .build()
        .expect("OpenAI-compatible HTTP client")
}

/// Cleanup step parameters.
pub struct CleanupParams<'a> {
    pub chat_url: &'a Endpoint,
    pub model: &'a str,
    pub instruction: &'a str,
}

/// Everything one recognition needs; borrowed from the caller's pinned
/// snapshot. `language`/`prompt` are sent only when `Some` and non-empty.
pub struct RecognizeParams<'a> {
    pub transcription_url: &'a Endpoint,
    pub key: &'a str,
    pub model: &'a str,
    pub language: Option<&'a str>,
    pub prompt: Option<&'a str>,
    pub max_fragment_seconds: Option<u32>,
    pub cleanup: Option<CleanupParams<'a>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stage {
    Fragment,
    Cleanup,
}

/// Result of a successful recognition. `raw` is `Some` only when cleanup ran
/// (successfully or not); `cleanup_error` is `Some` when cleanup was attempted
/// and failed, in which case `text == raw`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Recognition {
    pub text: String,
    pub raw: Option<String>,
    pub cleanup_error: Option<TransportError>,
}

/// Full pipeline: split `pcm` (16 kHz mono PCM16 LE bytes) by
/// `max_fragment_seconds` at pauses (spec §6.2), transcribe fragments one by
/// one under the origin lock, join texts, then run cleanup if configured.
/// `progress(stage, done, total)` is called before each fragment
/// (`done` = fragments finished so far) and before cleanup (`0, 1`).
/// Checks `cancel` before every request and races every wait against it.
/// Any fragment failure fails the whole recognition (no partial text).
pub async fn recognize(
    client: &reqwest::Client,
    locks: &OriginLocks,
    params: &RecognizeParams<'_>,
    pcm: &[u8],
    cancel: &CancelToken,
    progress: &(dyn Fn(Stage, usize, usize) + Send + Sync),
) -> Result<Recognition, TransportError> {
    cancel.check()?;
    let whole = 0..pcm.len() / 2;
    let points = split_with(whole.end, params.max_fragment_seconds, |index| {
        i16::from_le_bytes([pcm[index * 2], pcm[index * 2 + 1]])
    });
    let ranges = points.as_deref().unwrap_or(std::slice::from_ref(&whole));
    let origin = params.transcription_url.origin();
    let mut raw = String::new();
    let total = ranges.len();
    for (done, range) in ranges.iter().enumerate() {
        cancel.check()?;
        progress(Stage::Fragment, done, total);
        let _guard = locks.acquire(&origin, cancel).await?;
        let fragment = &pcm[range.start * 2..range.end * 2];
        let mut response = cancellable_request(cancel, async {
            let (content_type, body) = multipart(params, fragment);
            cancel.check()?;
            request_json(
                client
                    .post(params.transcription_url.url.clone())
                    .header(reqwest::header::CONTENT_TYPE, content_type)
                    .body(body),
                params.key,
                TRANSCRIBE_TIMEOUT_SECS,
            )
            .await
        })
        .await?;
        let text = string_field(response.get_mut("text"))?;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            continue;
        }
        if raw.is_empty() && trimmed.len() == text.len() {
            raw = text;
        } else {
            if !raw.is_empty() {
                raw.push(' ');
            }
            raw.push_str(trimmed);
        }
    }

    cancel.check()?;
    let Some(cleanup) = params.cleanup.as_ref().filter(|_| !raw.is_empty()) else {
        return Ok(Recognition {
            text: raw,
            raw: None,
            cleanup_error: None,
        });
    };
    progress(Stage::Cleanup, 0, 1);
    let _guard = locks.acquire(&cleanup.chat_url.origin(), cancel).await?;
    let result = cancellable_request(cancel, cleanup_text(client, cleanup, params.key, &raw)).await;
    match result {
        Ok(text) => Ok(Recognition {
            text,
            raw: Some(raw),
            cleanup_error: None,
        }),
        Err(TransportError::Cancelled) => Err(TransportError::Cancelled),
        Err(error) => Ok(Recognition {
            text: raw.clone(),
            raw: Some(raw),
            cleanup_error: Some(error),
        }),
    }
}

async fn cancellable_request<T>(
    cancel: &CancelToken,
    request: impl Future<Output = Result<T, TransportError>>,
) -> Result<T, TransportError> {
    let result = tokio::select! {
        biased;
        () = cancel.cancelled() => return Err(TransportError::Cancelled),
        result = request => result,
    };
    cancel.check()?;
    result
}

/// Fragment boundaries in samples (spec §6.2). Returns one range covering
/// everything when `max_seconds` is `None` or the recording fits.
#[cfg(test)]
pub fn split_points(samples: &[i16], max_seconds: Option<u32>) -> Vec<Range<usize>> {
    split_with(samples.len(), max_seconds, |index| samples[index])
        .unwrap_or_else(|| std::iter::once(0..samples.len()).collect())
}

fn split_with(
    len: usize,
    max_seconds: Option<u32>,
    sample: impl Fn(usize) -> i16,
) -> Option<Vec<Range<usize>>> {
    const RATE: usize = SAMPLE_RATE as usize;
    const FRAME: usize = RATE / 50; // 20 ms

    let seconds = max_seconds.filter(|&seconds| seconds > 0)?;
    let limit = (seconds as usize).saturating_mul(RATE);
    if len <= limit {
        return None;
    }
    let window = (10 * RATE).min(limit / 4);
    let mut ranges = Vec::new();
    let mut start = 0;
    while len - start > limit {
        let boundary = start + limit;
        let mut cut = boundary - FRAME / 2;
        let mut min_energy = u64::MAX;
        // Equal-length frames have the same ordering by sum of squares as by
        // RMS. Search backwards so equal energies prefer the latest frame.
        for offset in (FRAME..=window).step_by(FRAME) {
            let frame = boundary - offset;
            let energy: u64 = (frame..frame + FRAME)
                .map(|index| i64::from(sample(index)).pow(2) as u64)
                .sum();
            if energy < min_energy {
                min_energy = energy;
                cut = frame + FRAME / 2;
                if energy == 0 {
                    break;
                }
            }
        }
        ranges.push(start..cut);
        start = cut;
    }
    if len - start < RATE {
        if let Some(previous) = ranges
            .last_mut()
            .filter(|previous| len - previous.start <= limit)
        {
            previous.end = len;
            return Some(ranges);
        }
    }
    ranges.push(start..len);
    Some(ranges)
}

fn wav_header(data_len: usize) -> [u8; 44] {
    let data_len = u32::try_from(data_len).expect("bounded PCM length");
    let mut header = *b"RIFF\0\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\0\0\0\0\0\0\0\0\x02\0\x10\0data\0\0\0\0";
    header[4..8].copy_from_slice(&(36 + data_len).to_le_bytes());
    header[24..28].copy_from_slice(&SAMPLE_RATE.to_le_bytes());
    header[28..32].copy_from_slice(&(2 * SAMPLE_RATE).to_le_bytes());
    header[40..44].copy_from_slice(&data_len.to_le_bytes());
    header
}

/// Wraps 16 kHz mono PCM16 LE bytes in a canonical RIFF/WAVE container.
pub(crate) fn wav_from_pcm(pcm_le: &[u8]) -> Vec<u8> {
    let header = wav_header(pcm_le.len());
    let mut wav = Vec::with_capacity(header.len() + pcm_le.len());
    wav.extend_from_slice(&header);
    wav.extend_from_slice(pcm_le);
    wav
}

fn multipart(params: &RecognizeParams<'_>, pcm: &[u8]) -> (String, Vec<u8>) {
    let fields = [
        ("model", Some(params.model)),
        ("response_format", Some("json")),
        ("language", params.language.filter(|value| !value.is_empty())),
        ("prompt", params.prompt.filter(|value| !value.is_empty())),
    ];
    // Avoid interpreting any line in the input as a multipart delimiter.
    let seed = RandomState::new();
    let marker = (0_u64..)
        .map(|attempt| format!("--speechek-{:016x}", seed.hash_one(attempt)))
        .find(|marker| {
            let collides = |bytes: &[u8]| {
                bytes.split(|&byte| byte == b'\n')
                    .any(|line| line.starts_with(marker.as_bytes()))
            };
            !collides(pcm)
                && !fields
                    .iter()
                    .filter_map(|(_, value)| *value)
                    .any(|value| collides(value.as_bytes()))
        })
        .expect("multipart boundary");
    let disposition = "Content-Disposition: form-data; name=\"";
    let file_headers = "file\"; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n";
    let field_syntax_len = marker.len() + disposition.len() + "\r\n\r\n\"\r\n\r\n".len();
    let fields_len: usize = fields
        .iter()
        .filter_map(|(name, value)| value.map(|value| field_syntax_len + name.len() + value.len()))
        .sum();
    let header = wav_header(pcm.len());
    let mut body = Vec::with_capacity(
        2 * marker.len()
            + disposition.len()
            + file_headers.len()
            + header.len()
            + pcm.len()
            + fields_len
            + "\r\n\r\n--\r\n".len(),
    );
    write!(body, "{marker}\r\n{disposition}{file_headers}").expect("writing to memory");
    body.extend_from_slice(&header);
    body.extend_from_slice(pcm);
    for (name, value) in fields {
        if let Some(value) = value {
            write!(body, "\r\n{marker}\r\n{disposition}{name}\"\r\n\r\n{value}")
                .expect("writing to memory");
        }
    }
    write!(body, "\r\n{marker}--\r\n").expect("writing to memory");
    (format!("multipart/form-data; boundary={}", &marker[2..]), body)
}

async fn cleanup_text(
    client: &reqwest::Client,
    cleanup: &CleanupParams<'_>,
    key: &str,
    raw: &str,
) -> Result<String, TransportError> {
    #[derive(Serialize)]
    struct Message<'a> {
        role: &'static str,
        content: &'a str,
    }
    #[derive(Serialize)]
    struct Chat<'a> {
        model: &'a str,
        messages: [Message<'a>; 2],
        stream: bool,
    }
    let chat = Chat {
        model: cleanup.model,
        messages: [
            Message {
                role: "system",
                content: cleanup.instruction,
            },
            Message {
                role: "user",
                content: raw,
            },
        ],
        stream: false,
    };
    let mut response = request_json(
        client.post(cleanup.chat_url.url.clone()).json(&chat),
        key,
        CLEANUP_TIMEOUT_SECS,
    )
    .await?;
    let content = response
        .get_mut("choices")
        .and_then(|choices| choices.get_mut(0))
        .and_then(|choice| choice.pointer_mut("/message/content"));
    let text = string_field(content)?;
    if text.trim().is_empty() {
        return Err(TransportError::BadResponse);
    }
    Ok(text)
}

fn string_field(value: Option<&mut Value>) -> Result<String, TransportError> {
    match value.map(Value::take) {
        Some(Value::String(text)) => Ok(text),
        _ => Err(TransportError::BadResponse),
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct ModelEntry {
    pub id: String,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subtype: Option<String>,
}

fn model_metadata(value: Option<&mut Value>) -> Option<String> {
    string_field(value).ok().filter(|text| text.chars().nth(MAX_MODEL_METADATA_CHARS).is_none())
}

/// `GET models_url` with the key; returns up to 1000 models sorted by distinct
/// id, with optional capability labels. Oversized labels are treated as absent.
pub async fn list_models(
    client: &reqwest::Client,
    models_url: &Endpoint,
    key: &str,
) -> Result<Vec<ModelEntry>, TransportError> {
    let mut response = request_json(client.get(models_url.url.clone()), key, MODELS_TIMEOUT_SECS).await?;
    let data = response
        .get_mut("data")
        .and_then(Value::as_array_mut)
        .ok_or(TransportError::BadResponse)?;
    let mut models = BTreeMap::new();
    for model in data {
        let id = string_field(model.get_mut("id"))?;
        if id.chars().nth(MAX_MODEL_ID_CHARS).is_some() {
            continue;
        }
        if models.len() == MAX_MODEL_IDS && models.last_key_value().is_some_and(|(last, _)| &id >= last) {
            continue;
        }
        models.entry(id).or_insert_with(|| {
            (model_metadata(model.get_mut("type")), model_metadata(model.get_mut("subtype")))
        });
        if models.len() > MAX_MODEL_IDS {
            models.pop_last();
        }
    }
    Ok(models.into_iter().map(|(id, (kind, subtype))| ModelEntry { id, kind, subtype }).collect())
}

async fn request_json(
    request: RequestBuilder,
    key: &str,
    timeout_secs: u64,
) -> Result<Value, TransportError> {
    let mut response = request
        .bearer_auth(key)
        .timeout(Duration::from_secs(timeout_secs))
        .send()
        .await
        .map_err(reqwest_error)?;
    let status = response.status();
    if !status.is_success() {
        return Err(match status {
            StatusCode::UNAUTHORIZED => TransportError::Key,
            StatusCode::FORBIDDEN => TransportError::Access,
            StatusCode::NOT_FOUND => TransportError::NotFound,
            StatusCode::PAYLOAD_TOO_LARGE => TransportError::TooLarge,
            StatusCode::TOO_MANY_REQUESTS => TransportError::Limit,
            status if status.is_redirection() => TransportError::Redirect,
            status if status.is_client_error() => TransportError::Rejected,
            _ => TransportError::Unavailable,
        });
    }
    let content_length = response
        .headers()
        .get(reqwest::header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    if content_length.is_some_and(|len| len > MAX_JSON_RESPONSE_BYTES as u64) {
        return Err(TransportError::BadResponse);
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(reqwest_error)? {
        if chunk.len() > MAX_JSON_RESPONSE_BYTES - bytes.len() {
            return Err(TransportError::BadResponse);
        }
        bytes.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&bytes).map_err(|_| TransportError::BadResponse)
}

fn reqwest_error(error: reqwest::Error) -> TransportError {
    let error = error.without_url();
    if error.is_decode() {
        TransportError::BadResponse
    } else {
        TransportError::Unavailable
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::task::Poll;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::time::{sleep, timeout};

    const KEY: &str = "fixture-secret-test-key";
    const PCM: &[u8] = &[1, 0, 0xff, 0xff];
    const TRANSCRIBE: &str = "/v1/audio/transcriptions";
    const CHAT: &str = "/v1/chat/completions";
    const MODELS: &str = "/v1/models";
    const TEST_TIMEOUT: Duration = Duration::from_secs(3);
    const QUIET_WAIT: Duration = Duration::from_millis(40);

    struct Fixture(TcpListener);

    impl Fixture {
        async fn bind() -> Self {
            Self(TcpListener::bind("127.0.0.1:0").await.unwrap())
        }

        fn endpoint(&self, path: &str) -> Endpoint {
            Endpoint::parse(&format!("http://{}{path}", self.0.local_addr().unwrap())).unwrap()
        }

        async fn next(&self) -> Request {
            timeout(TEST_TIMEOUT, async {
                let (mut stream, _) = self.0.accept().await.unwrap();
                let mut bytes = Vec::new();
                let mut chunk = [0; 4096];
                let body_start = loop {
                    let read = stream.read(&mut chunk).await.unwrap();
                    assert!(read > 0, "client closed before HTTP headers");
                    bytes.extend_from_slice(&chunk[..read]);
                    if let Some(end) = bytes.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
                        break end + 4;
                    }
                };
                let headers = std::str::from_utf8(&bytes[..body_start]).unwrap().to_owned();
                let len = header(&headers, "content-length")
                    .map_or(0, |value| value.parse::<usize>().unwrap());
                while bytes.len() < body_start + len {
                    let read = stream.read(&mut chunk).await.unwrap();
                    assert!(read > 0, "client closed before HTTP body");
                    bytes.extend_from_slice(&chunk[..read]);
                }
                Request { stream, headers, body: bytes.split_off(body_start) }
            }).await.expect("expected HTTP request")
        }

        async fn assert_idle(&self) {
            assert!(timeout(QUIET_WAIT, self.0.accept()).await.is_err(), "unexpected request");
        }
    }

    fn header<'a>(headers: &'a str, name: &str) -> Option<&'a str> {
        headers.lines().filter_map(|line| line.split_once(':')).find_map(|(key, value)| {
            key.eq_ignore_ascii_case(name).then(|| value.trim())
        })
    }

    struct Request {
        stream: TcpStream,
        headers: String,
        body: Vec<u8>,
    }

    impl Request {
        fn check(&self, method: &str, path: &str) {
            assert_eq!(self.headers.lines().next().unwrap(), format!("{method} {path} HTTP/1.1"));
            assert_eq!(header(&self.headers, "authorization").unwrap(), format!("Bearer {KEY}"));
        }

        fn wav(&self) -> &[u8] {
            let start = self.body.windows(4).position(|bytes| bytes == b"\r\n\r\n").unwrap() + 4;
            let len = u32::from_le_bytes(self.body[start + 40..start + 44].try_into().unwrap()) as usize;
            &self.body[start..start + 44 + len]
        }

        async fn respond(mut self, status: u16, extra_headers: &str, body: &str) {
            let response = format!(
                "HTTP/1.1 {status} Fixture\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n{extra_headers}\r\n{body}",
                body.len(),
            );
            self.stream.write_all(response.as_bytes()).await.unwrap();
        }
    }

    fn params(endpoint: &Endpoint) -> RecognizeParams<'_> {
        RecognizeParams {
            transcription_url: endpoint,
            key: KEY,
            model: "some/asr-model",
            language: None,
            prompt: None,
            max_fragment_seconds: None,
            cleanup: None,
        }
    }

    fn cleanup(endpoint: &Endpoint) -> CleanupParams<'_> {
        CleanupParams { chat_url: endpoint, model: "some/chat-model", instruction: "Clean up speech." }
    }

    fn ignore(_: Stage, _: usize, _: usize) {}

    #[test]
    fn endpoint_rules_and_origin() {
        for (raw, expected) in [
            ("", UrlError::Empty),
            ("/v1/models", UrlError::Invalid),
            ("https:/example.com/models", UrlError::Invalid),
            ("https:/example.com/models?next=https://example.com", UrlError::Invalid),
            ("https:///example.com/models", UrlError::Invalid),
            ("ftp://example.com/models", UrlError::Scheme),
            ("http://example.com/models", UrlError::InsecureHttp),
            ("http://127.0.0.2/models", UrlError::InsecureHttp),
            ("http://localhost.example.com/models", UrlError::InsecureHttp),
            ("http://[::2]/models", UrlError::InsecureHttp),
            ("https://user:pass@example.com/models", UrlError::Userinfo),
            ("https://user@example.com/models", UrlError::Userinfo),
            ("https://@example.com/models", UrlError::Userinfo),
            ("https://example.com/models#", UrlError::Fragment),
        ] {
            assert_eq!(Endpoint::parse(raw).err(), Some(expected), "{raw}");
        }
        for raw in ["http://localhost", "http://127.0.0.1", "http://[::1]"] {
            assert_eq!(Endpoint::parse(raw).unwrap().origin().port, 80);
        }
        let endpoint = Endpoint::parse("https://EXAMPLE.com:443/a%20b/audio/transcriptions?x=%23&y=@").unwrap();
        let models = endpoint.derive_sibling("/models").unwrap();
        assert_eq!(models.as_str(), "https://example.com/a%20b/models?x=%23&y=@");
        assert!(models.derive_sibling("/models").is_none());
        let chat = endpoint.derive_sibling("/chat/completions").unwrap();
        assert_eq!(chat.as_str(), "https://example.com/a%20b/chat/completions?x=%23&y=@");
        assert_eq!(models.origin(), endpoint.origin());
        assert_eq!(chat.origin().to_string(), "example.com");
        assert_ne!(Endpoint::parse("https://example.com:8443/models").unwrap().origin(), models.origin());
        assert_ne!(Endpoint::parse("http://localhost/models").unwrap().origin(), Endpoint::parse("https://localhost/models").unwrap().origin());
        assert_eq!(Endpoint::parse("http://[::1]:8080/models").unwrap().origin().to_string(), "[::1]:8080");
    }

    #[tokio::test]
    async fn multipart_encodes_wav_and_only_nonempty_optional_fields() {
        let fixture = Fixture::bind().await;
        let endpoint = fixture.endpoint(TRANSCRIBE);
        let client = client();
        let locks = OriginLocks::default();
        let cancel = CancelToken::new();
        // Independent expected header: 44-byte WAV, 4 bytes of PCM, 32,000 B/s.
        let expected_wav = b"RIFF\x28\0\0\0WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\x3e\0\0\x00\x7d\0\0\x02\0\x10\0data\x04\0\0\0\x01\0\xff\xff";
        for (language, prompt) in [(None, None), (Some(""), Some("")), (Some("ru"), Some("Термин\nNext"))] {
            let params = RecognizeParams { language, prompt, ..params(&endpoint) };
            let server = async {
                let request = fixture.next().await;
                request.check("POST", TRANSCRIBE);
                let boundary = header(&request.headers, "content-type").unwrap()
                    .strip_prefix("multipart/form-data; boundary=").unwrap();
                let prefix = format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"audio.wav\"\r\nContent-Type: audio/wav\r\n\r\n");
                assert!(request.body.starts_with(prefix.as_bytes()));
                assert_eq!(request.wav(), expected_wav);
                let mut tail = format!("\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\nsome/asr-model\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"response_format\"\r\n\r\njson");
                if let Some(language) = language.filter(|value| !value.is_empty()) {
                    tail += &format!("\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\n{language}");
                }
                if let Some(prompt) = prompt.filter(|value| !value.is_empty()) {
                    tail += &format!("\r\n--{boundary}\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\n{prompt}");
                }
                tail += &format!("\r\n--{boundary}--\r\n");
                assert_eq!(&request.body[prefix.len() + expected_wav.len()..], tail.as_bytes());
                request.respond(201, "", r#"{"text":"  transcript  "}"#).await;
            };
            let (result, ()) = tokio::join!(recognize(&client, &locks, &params, PCM, &cancel, &ignore), server);
            assert_eq!(result.unwrap(), Recognition { text: "transcript".into(), raw: None, cleanup_error: None });
        }
        assert_eq!(wav_from_pcm(PCM), expected_wav);
        fixture.assert_idle().await;
    }

    #[test]
    fn split_latest_equal_frame_and_keeps_short_tail_within_cap() {
        let rate = SAMPLE_RATE as usize;
        let samples = vec![i16::MIN; 20 * rate + rate / 4];
        let cut = 20 * rate - rate / 100;
        assert_eq!(split_points(&samples, Some(20)), [0..cut, cut..samples.len()]);
        assert_eq!(split_points(&samples[..20 * rate], Some(20)).as_slice(), &[0..20 * rate]);
        assert_eq!(split_points(&samples, None).as_slice(), &[0..samples.len()]);
    }

    #[tokio::test]
    async fn fragments_cut_at_pause_join_text_and_stop_on_failure() {
        let rate = SAMPLE_RATE as usize;
        let mut pcm = [1_u8, 1].repeat(25 * rate);
        let pause = 18 * rate * 2;
        pcm[pause..pause + 2 * (rate / 50)].fill(0);
        let cut = pause + rate / 50;
        let fixture = Fixture::bind().await;
        let client = client();
        let locks = OriginLocks::default();
        let endpoint = fixture.endpoint(TRANSCRIBE);
        let params = RecognizeParams { max_fragment_seconds: Some(20), ..params(&endpoint) };
        let cancel = CancelToken::new();
        for (status, body, expected) in [
            (200, r#"{"text":"  second\n"}"#, Ok("first second")),
            (200, r#"{"text":" \t "}"#, Ok("first")),
            (400, r#"{"error":"rejected"}"#, Err(TransportError::Rejected)),
        ] {
            let steps = parking_lot::Mutex::new(Vec::new());
            let progress = |stage, done, total| steps.lock().push((stage, done, total));
            let server = async {
                for (bytes, status, body) in [(&pcm[..cut], 200, r#"{"text":"  first  "}"#), (&pcm[cut..], status, body)] {
                    let request = fixture.next().await;
                    request.check("POST", TRANSCRIBE);
                    let wav = request.wav();
                    assert_eq!(&wav[..4], b"RIFF");
                    assert_eq!(&wav[44..], bytes);
                    request.respond(status, "", body).await;
                }
            };
            let (result, ()) = tokio::join!(recognize(&client, &locks, &params, &pcm, &cancel, &progress), server);
            assert_eq!(result.as_ref().map(|value| value.text.as_str()).map_err(|error| *error), expected);
            assert_eq!(*steps.lock(), [(Stage::Fragment, 0, 2), (Stage::Fragment, 1, 2)]);
        }
        fixture.assert_idle().await;
    }

    #[tokio::test]
    async fn cleanup_success_failure_and_empty_transcript() {
        let fixture = Fixture::bind().await;
        let client = client();
        let locks = OriginLocks::default();
        let transcription = fixture.endpoint(TRANSCRIBE);
        let chat = fixture.endpoint(CHAT);
        let params = RecognizeParams { cleanup: Some(cleanup(&chat)), ..params(&transcription) };
        let cancel = CancelToken::new();
        for (status, body, text, error) in [
            (200, r#"{"choices":[{"message":{"content":"Clean."}}]}"#, "Clean.", None),
            (503, "fixture-secret-test-key", "raw", Some(TransportError::Unavailable)),
            (200, r#"{"choices":[]}"#, "raw", Some(TransportError::BadResponse)),
            (200, r#"{"choices":[{"message":{"content":""}}]}"#, "raw", Some(TransportError::BadResponse)),
            (200, r#"{"choices":[{"message":{"content":" \t\n\u00a0"}}]}"#, "raw", Some(TransportError::BadResponse)),
            (200, r#"{"choices":{"0":{"message":{"content":"not an array"}}}}"#, "raw", Some(TransportError::BadResponse)),
        ] {
            let steps = parking_lot::Mutex::new(Vec::new());
            let progress = |stage, done, total| steps.lock().push((stage, done, total));
            let server = async {
                let request = fixture.next().await;
                request.check("POST", TRANSCRIBE);
                request.respond(200, "", r#"{"text":"  raw  "}"#).await;
                let request = fixture.next().await;
                request.check("POST", CHAT);
                assert_eq!(header(&request.headers, "content-type"), Some("application/json"));
                assert_eq!(serde_json::from_slice::<Value>(&request.body).unwrap(), json!({
                    "model": "some/chat-model",
                    "messages": [
                        {"role":"system", "content":"Clean up speech."},
                        {"role":"user", "content":"raw"}
                    ],
                    "stream": false
                }));
                request.respond(status, "", body).await;
            };
            let (result, ()) = tokio::join!(recognize(&client, &locks, &params, PCM, &cancel, &progress), server);
            assert_eq!(result.unwrap(), Recognition { text: text.into(), raw: Some("raw".into()), cleanup_error: error });
            assert_eq!(*steps.lock(), [(Stage::Fragment, 0, 1), (Stage::Cleanup, 0, 1)]);
        }
        let server = async {
            let request = fixture.next().await;
            request.check("POST", TRANSCRIBE);
            request.respond(200, "", r#"{"text":" "}"#).await;
            fixture.assert_idle().await;
        };
        let (result, ()) = tokio::join!(recognize(&client, &locks, &params, PCM, &cancel, &ignore), server);
        assert_eq!(result.unwrap(), Recognition { text: String::new(), raw: None, cleanup_error: None });
    }

    #[tokio::test]
    async fn oversized_content_length_is_rejected_without_waiting_for_body() {
        let fixture = Fixture::bind().await;
        let endpoint = fixture.endpoint(MODELS);
        let client = client();
        let server = async {
            let mut request = fixture.next().await;
            request.check("GET", MODELS);
            let headers = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
                MAX_JSON_RESPONSE_BYTES + 1,
            );
            request.stream.write_all(headers.as_bytes()).await.unwrap();
            // Hold the response open without sending the declared body.
            request
        };
        let (result, _open_request) = tokio::join!(
            timeout(TEST_TIMEOUT, list_models(&client, &endpoint, KEY)),
            server,
        );
        assert_eq!(result.unwrap(), Err(TransportError::BadResponse));
    }

    #[tokio::test]
    async fn chunked_body_allows_exact_limit_and_rejects_one_byte_over() {
        let fixture = Fixture::bind().await;
        let endpoint = fixture.endpoint(TRANSCRIBE);
        let client = client();
        let locks = OriginLocks::default();
        let cancel = CancelToken::new();
        let params = params(&endpoint);
        let mut body = br#"{"text":"recognition"}"#.to_vec();
        body.resize(MAX_JSON_RESPONSE_BYTES, b' ');
        for oversize in [false, true] {
            let server = async {
                let mut request = fixture.next().await;
                request.check("POST", TRANSCRIBE);
                let headers = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n{:x}\r\n",
                    body.len(),
                );
                request.stream.write_all(headers.as_bytes()).await.unwrap();
                request.stream.write_all(&body).await.unwrap();
                let tail: &[u8] = if oversize { b"\r\n1\r\n \r\n0\r\n\r\n" } else { b"\r\n0\r\n\r\n" };
                request.stream.write_all(tail).await.unwrap();
            };
            let (result, ()) = tokio::join!(
                timeout(TEST_TIMEOUT, recognize(&client, &locks, &params, PCM, &cancel, &ignore)),
                server,
            );
            let result = result.unwrap();
            if oversize {
                assert_eq!(result, Err(TransportError::BadResponse));
            } else {
                assert_eq!(result.unwrap().text, "recognition");
            }
        }
    }

    #[tokio::test]
    async fn models_limit_counts_distinct_ids_and_unicode_characters() {
        let fixture = Fixture::bind().await;
        let endpoint = fixture.endpoint(MODELS);
        let client = client();
        let longest_valid = format!("a{}", "é".repeat(MAX_MODEL_ID_CHARS - 1));
        let too_long = format!("b{}", "é".repeat(MAX_MODEL_ID_CHARS));
        let mut models = vec![json!({"id": too_long})];
        models.extend((0..MAX_MODEL_IDS).rev().map(|n| json!({"id": format!("id-{n:04}")})));
        models.push(json!({"id": longest_valid}));
        models.push(json!({"id": "id-0000"}));
        let payload = json!({"data": models}).to_string();
        let server = async {
            let request = fixture.next().await;
            request.check("GET", MODELS);
            request.respond(200, "", &payload).await;
        };
        let (result, ()) = tokio::join!(list_models(&client, &endpoint, KEY), server);
        let expected = std::iter::once(longest_valid)
            .chain((0..MAX_MODEL_IDS - 1).map(|n| format!("id-{n:04}")))
            .collect::<Vec<_>>();
        assert_eq!(result.unwrap().into_iter().map(|model| model.id).collect::<Vec<_>>(), expected);
    }

    #[tokio::test]
    async fn models_keep_optional_capability_labels_within_character_limit() {
        let fixture = Fixture::bind().await;
        let endpoint = fixture.endpoint(MODELS);
        let client = client();
        let longest_valid = "é".repeat(64);
        let too_long = "é".repeat(65);
        let payload = json!({"data": [
            {"id": "untyped"},
            {"id": "asr", "type": "audio", "subtype": "transcription"},
            {"id": "asr", "type": "audio", "subtype": "speech"},
            {"id": "bounded", "type": longest_valid, "subtype": too_long},
            {"id": "invalid", "type": too_long, "subtype": 123}
        ]}).to_string();
        let server = async {
            let request = fixture.next().await;
            request.check("GET", MODELS);
            request.respond(200, "", &payload).await;
        };
        let (result, ()) = tokio::join!(list_models(&client, &endpoint, KEY), server);
        assert_eq!(result.unwrap(), [
            ModelEntry { id: "asr".into(), kind: Some("audio".into()), subtype: Some("transcription".into()) },
            ModelEntry { id: "bounded".into(), kind: Some(longest_valid), subtype: None },
            ModelEntry { id: "invalid".into(), kind: None, subtype: None },
            ModelEntry { id: "untyped".into(), kind: None, subtype: None },
        ]);
    }

    #[tokio::test]
    async fn transport_errors_hide_key_url_and_body_and_never_redirect() {
        let fixture = Fixture::bind().await;
        let redirect_target = Fixture::bind().await;
        let client = client();
        let locks = OriginLocks::default();
        let endpoint = fixture.endpoint("/v1/audio/transcriptions?secret=fixture-private-query");
        let params = params(&endpoint);
        let cancel = CancelToken::new();
        let redirect_header = format!("Location: {}\r\n", redirect_target.endpoint(TRANSCRIBE).as_str());
        for (status, expected) in [
            (401, TransportError::Key),
            (403, TransportError::Access),
            (404, TransportError::NotFound),
            (400, TransportError::Rejected),
            (422, TransportError::Rejected),
            (413, TransportError::TooLarge),
            (429, TransportError::Limit),
            (302, TransportError::Redirect),
            (500, TransportError::Unavailable),
            (200, TransportError::BadResponse),
        ] {
            let server = async {
                let request = fixture.next().await;
                request.check("POST", "/v1/audio/transcriptions?secret=fixture-private-query");
                request.respond(status, &redirect_header, KEY).await;
                if status == 302 {
                    redirect_target.assert_idle().await;
                }
            };
            let (result, ()) = tokio::join!(recognize(&client, &locks, &params, PCM, &cancel, &ignore), server);
            let error = result.unwrap_err();
            assert_eq!(error, expected);
            let debug = format!("{error:?}");
            assert!(!debug.contains(KEY));
            assert!(!debug.contains("fixture-private-query"));
        }
        let server = async { drop(fixture.next().await) };
        let (result, ()) = tokio::join!(recognize(&client, &locks, &params, PCM, &cancel, &ignore), server);
        let error = result.unwrap_err();
        assert_eq!(error, TransportError::Unavailable);
        assert!(!format!("{error:?}").contains(KEY));
    }

    #[tokio::test]
    async fn origin_queues_recognition_but_not_models_and_cancels_waiter() {
        let fixture = Fixture::bind().await;
        let client = client();
        let locks = OriginLocks::default();
        let endpoint = fixture.endpoint(TRANSCRIBE);
        let models = fixture.endpoint(MODELS);
        let params = params(&endpoint);
        let cancel = CancelToken::new();
        let waiting_cancel = CancelToken::new();
        let server = async {
            let first = fixture.next().await;
            first.check("POST", TRANSCRIBE);
            let cancelled = recognize(&client, &locks, &params, PCM, &waiting_cancel, &ignore);
            tokio::pin!(cancelled);
            assert!(futures_util::poll!(cancelled.as_mut()).is_pending());
            waiting_cancel.cancel();
            assert_eq!(timeout(TEST_TIMEOUT, cancelled).await.unwrap(), Err(TransportError::Cancelled));

            let next = recognize(&client, &locks, &params, PCM, &cancel, &ignore);
            tokio::pin!(next);
            // Keep polling the second recognition while the first has not replied.
            tokio::select! {
                _ = &mut next => panic!("queued recognition finished too soon"),
                _ = fixture.0.accept() => panic!("overlapping requests to one origin"),
                _ = sleep(QUIET_WAIT) => {},
            }
            let models_server = async {
                let request = fixture.next().await;
                request.check("GET", MODELS);
                request.respond(200, "", r#"{"data":[{"id":"z"},{"id":"a"},{"id":"z"}]}"#).await;
            };
            let (entries, ()) = tokio::join!(list_models(&client, &models, KEY), models_server);
            assert_eq!(entries.unwrap().into_iter().map(|model| model.id).collect::<Vec<_>>(), ["a", "z"]);
            first.respond(200, "", r#"{"text":"first"}"#).await;
            let next_server = async {
                let request = fixture.next().await;
                request.check("POST", TRANSCRIBE);
                request.respond(200, "", r#"{"text":"second"}"#).await;
            };
            let (result, ()) = tokio::join!(next, next_server);
            assert_eq!(result.unwrap().text, "second");
        };
        let (result, ()) = tokio::join!(recognize(&client, &locks, &params, PCM, &cancel, &ignore), server);
        assert_eq!(result.unwrap().text, "first");
        fixture.assert_idle().await;
    }

    #[tokio::test]
    async fn cancellation_stops_inflight_fragment_or_cleanup_without_more_requests() {
        let fixture = Fixture::bind().await;
        let client = client();
        let locks = OriginLocks::default();
        let endpoint = fixture.endpoint(TRANSCRIBE);
        let chat = fixture.endpoint(CHAT);
        let pcm = PCM.repeat(SAMPLE_RATE as usize * 6);
        for stage in [Stage::Fragment, Stage::Cleanup] {
            let cancel = CancelToken::new();
            let params = RecognizeParams {
                cleanup: Some(cleanup(&chat)),
                max_fragment_seconds: (stage == Stage::Fragment).then_some(10),
                ..params(&endpoint)
            };
            let server = async {
                let request = fixture.next().await;
                request.check("POST", TRANSCRIBE);
                // Leave the active step's response pending until after recognition exits.
                let inflight = if stage == Stage::Cleanup {
                    request.respond(200, "", r#"{"text":"raw"}"#).await;
                    let request = fixture.next().await;
                    request.check("POST", CHAT);
                    request
                } else {
                    request
                };
                cancel.cancel();
                inflight
            };
            let (result, inflight) = timeout(TEST_TIMEOUT, async {
                tokio::join!(recognize(&client, &locks, &params, &pcm, &cancel, &ignore), server)
            }).await.unwrap();
            assert_eq!(result, Err(TransportError::Cancelled));
            drop(inflight);
            fixture.assert_idle().await;
        }
    }

    #[tokio::test]
    async fn cancellation_between_transcription_and_cleanup_sends_no_chat_request() {
        let fixture = Fixture::bind().await;
        let transcription = fixture.endpoint(TRANSCRIBE);
        let chat = fixture.endpoint(CHAT);
        let params = RecognizeParams { cleanup: Some(cleanup(&chat)), ..params(&transcription) };
        let client = client();
        let locks = OriginLocks::default();
        let cancel = CancelToken::new();
        let progress = |stage, _, _| {
            if stage == Stage::Cleanup {
                cancel.cancel();
            }
        };
        let server = async {
            let request = fixture.next().await;
            request.check("POST", TRANSCRIBE);
            request.respond(200, "", r#"{"text":"raw"}"#).await;
            fixture.assert_idle().await;
        };
        let (result, ()) = tokio::join!(recognize(&client, &locks, &params, PCM, &cancel, &progress), server);
        assert_eq!(result, Err(TransportError::Cancelled));
    }

    #[tokio::test]
    async fn cancel_wakes_all_waiters_and_future_waiters() {
        let cancel = CancelToken::new();
        let (first, second) = (cancel.cancelled(), cancel.cancelled());
        tokio::pin!(first, second);
        assert_eq!(futures_util::poll!(first.as_mut()), Poll::Pending);
        assert_eq!(futures_util::poll!(second.as_mut()), Poll::Pending);
        cancel.clone().cancel();
        assert_eq!(futures_util::poll!(first.as_mut()), Poll::Ready(()));
        assert_eq!(futures_util::poll!(second.as_mut()), Poll::Ready(()));
        timeout(TEST_TIMEOUT, cancel.cancelled()).await.unwrap();
    }
}
