//! Encrypted API-key storage (`secrets.bin`) for the Speechek shell.
//!
//! The key list lives in one container beside `settings.json`: the four ASCII
//! bytes `SPK1` followed by a `CryptProtectData` blob. The blob belongs to the
//! current Windows user; there is no machine scope, no entropy, no password
//! and no environment fallback, and a container that is not exactly what this
//! module wrote is an error rather than an empty list. A store that does not
//! exist yet stays distinct from one that exists but cannot be used
//! ([`SecretStoreKind`]).
//!
//! Key material is held in [`Zeroizing`] buffers. A key leaves this module only
//! through [`SecretKey::as_str`], which the provider calls exactly where the
//! value has to be copied into a request header; there is no `Debug`,
//! `Display`, `Serialize` or safe `Clone` on the secret types, and no
//! diagnostic ever quotes a key. Copies made by the network stack, the Tauri
//! IPC layer or the operating system are outside this module's reach.
//!
//! The key list rules: one key per line (`\r\n`, `\n` or `\r`), ECMAScript
//! `String.prototype.trim` on every line, blank lines skipped, duplicates
//! collapsed to their first occurrence, and an interior whitespace character or
//! NUL byte refused with the physical line number a text editor would show.
//!
//! Decoding never lets `serde_json` hold key material. The deserializer keeps
//! the strings it unescapes in a scratch buffer of its own that it does not
//! clear, so every escaped string is decoded here into a [`Zeroizing`] buffer
//! first and replaced by an escape-free reference token; a string that still
//! carries an escape is refused rather than routed through that buffer.

use std::fmt::{self, Write as _};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::str;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use zeroize::{Zeroize, Zeroizing};

use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};

use serde::de::{self, Deserializer, MapAccess, Visitor};
use serde::Deserialize;

use crate::openai::{Endpoint, Origin, MIN_FRAGMENT_SECONDS, MAX_FRAGMENT_SECONDS};
use crate::settings::{is_ts_whitespace, ts_trim};

use crate::i18n::{self, Language, MessageId, UiMessage};

/// Name of the encrypted container written beside the settings file.
const SECRETS_FILE_NAME: &str = "secrets.bin";

/// Container magic: exactly four ASCII bytes in front of the DPAPI blob.
const CONTAINER_MAGIC: &[u8; 4] = b"SPK1";

/// Payload version this module writes. Version 1 remains readable.
const CONTAINER_VERSION: u64 = 2;


/* -------------------------------------------------------------------------- */
/* Secret types                                                               */
/* -------------------------------------------------------------------------- */

/// One API key. The value lives in a [`Zeroizing`] buffer, and `as_str` is the
/// only way out, so a key cannot reach a log line, an IPC payload or a second
/// long-lived copy by accident.
pub struct SecretKey(Zeroizing<String>);

/// One applied OpenAI-compatible provider. Its key is never serializable.
pub struct Connection {
    pub id: String,
    pub name: String,
    pub transcription_url: crate::openai::Endpoint,
    pub models_url: Option<crate::openai::Endpoint>,
    pub key: SecretKey,
    pub model: String,
    pub language: Option<String>,
    pub prompt: String,
    pub max_fragment_seconds: Option<u32>,
    pub cleanup: CleanupConfig,
}

/// The cleanup configuration, retained even when cleanup is disabled.
pub struct CleanupConfig {
    pub enabled: bool,
    pub chat_url: Option<crate::openai::Endpoint>,
    pub model: String,
    pub instruction: String,
}

impl Connection {
    pub fn recognize_params(&self) -> crate::openai::RecognizeParams<'_> {
        crate::openai::RecognizeParams {
            transcription_url: &self.transcription_url,
            key: self.key.as_str(),
            model: &self.model,
            language: self.language.as_deref(),
            prompt: Some(&self.prompt).filter(|prompt| !prompt.is_empty()).map(String::as_str),
            max_fragment_seconds: self.max_fragment_seconds,
            cleanup: self.cleanup.enabled.then(|| crate::openai::CleanupParams {
                chat_url: self.cleanup.chat_url.as_ref().expect("enabled cleanup has an endpoint"),
                model: &self.cleanup.model,
                instruction: &self.cleanup.instruction,
            }),
        }
    }
}

pub(crate) fn valid_connection_id(id: &str) -> bool {
    id.len() == 12 && id.bytes().all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Non-secret fields of the settings card and container connection.
#[derive(Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ConnectionCard<S = String> {
    pub name: S,
    pub transcription_url: S,
    pub models_url: Option<S>,
    pub model: S,
    pub language: Option<S>,
    pub prompt: S,
    pub max_fragment_seconds: Option<u32>,
    pub cleanup: CleanupCard<S>,
}

#[derive(Deserialize, serde::Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct CleanupCard<S> {
    pub enabled: bool,
    pub chat_url: Option<S>,
    pub model: S,
    pub instruction: S,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct CardError {
    pub field: &'static str,
    pub message: MessageId,
}

impl CardError {
    pub(crate) fn new(field: &'static str, message: MessageId) -> Self {
        Self { field, message }
    }
}

pub(crate) struct CardEndpoints {
    pub transcription: Endpoint,
    pub models: Option<Endpoint>,
    pub chat: Option<Endpoint>,
}

impl ConnectionCard {
    /// Both model discovery and apply check origins before using a key.
    pub(crate) fn endpoints(&self) -> Result<CardEndpoints, CardError> {
        let transcription = Endpoint::parse(ts_trim(&self.transcription_url)).map_err(|_| {
            CardError::new("transcription_url", MessageId::ConnectionUrlInvalid)
        })?;
        let origin = transcription.origin();
        let models = optional_endpoint(self.models_url.as_deref(), "models_url", &origin)?;
        let chat = optional_endpoint(self.cleanup.chat_url.as_deref(), "cleanup.chat_url", &origin)?;
        Ok(CardEndpoints { transcription, models, chat })
    }

    pub(crate) fn validate(
        mut self,
        id: String,
        key: SecretKey,
        endpoints: CardEndpoints,
        applied: &[Arc<Connection>],
    ) -> Result<Connection, CardError> {
        trim_owned(&mut self.name);
        if !valid_text(&self.name, 1, 40) || self.name.eq_ignore_ascii_case("gemini") {
            return Err(CardError::new("name", MessageId::ConnectionNameInvalid));
        }
        let folded = self.name.to_lowercase();
        if applied.iter().any(|entry| entry.id != id && entry.name.to_lowercase() == folded) {
            return Err(CardError::new("name", MessageId::ConnectionDuplicateName));
        }
        validate_connection_key(key.as_str())?;
        if !valid_text(&self.model, 1, 200) || ts_trim(&self.model).is_empty() {
            return Err(CardError::new("model", MessageId::ConnectionModelInvalid));
        }
        if self.language.as_deref().is_some_and(|code| !crate::dictation_language::connection_language_supported(code)) {
            return Err(CardError::new("language", MessageId::ConnectionLanguageInvalid));
        }
        if self.prompt.chars().count() > 4000 {
            return Err(CardError::new("prompt", MessageId::ConnectionPromptInvalid));
        }
        if self.max_fragment_seconds.is_some_and(|seconds| !(MIN_FRAGMENT_SECONDS..=MAX_FRAGMENT_SECONDS).contains(&seconds)) {
            return Err(CardError::new("max_fragment_seconds", MessageId::ConnectionFragmentInvalid));
        }
        if self.cleanup.enabled && endpoints.chat.is_none() {
            return Err(CardError::new("cleanup.chat_url", MessageId::ConnectionUrlInvalid));
        }
        if !valid_text(&self.cleanup.model, 0, 200)
            || (self.cleanup.enabled && ts_trim(&self.cleanup.model).is_empty())
        {
            return Err(CardError::new("cleanup.model", MessageId::ConnectionModelInvalid));
        }
        if !(usize::from(self.cleanup.enabled)..=8000).contains(&ts_trim(&self.cleanup.instruction).chars().count()) {
            return Err(CardError::new("cleanup.instruction", MessageId::ConnectionInstructionInvalid));
        }
        Ok(Connection {
            id,
            name: self.name,
            transcription_url: endpoints.transcription,
            models_url: endpoints.models,
            key,
            model: self.model,
            language: self.language,
            prompt: self.prompt,
            max_fragment_seconds: self.max_fragment_seconds,
            cleanup: CleanupConfig {
                enabled: self.cleanup.enabled,
                chat_url: endpoints.chat,
                model: self.cleanup.model,
                instruction: self.cleanup.instruction,
            },
        })
    }
}

impl Connection {
    pub(crate) fn card(&self) -> ConnectionCard<&str> {
        ConnectionCard {
            name: &self.name,
            transcription_url: self.transcription_url.as_str(),
            models_url: self.models_url.as_ref().map(Endpoint::as_str),
            model: &self.model,
            language: self.language.as_deref(),
            prompt: &self.prompt,
            max_fragment_seconds: self.max_fragment_seconds,
            cleanup: CleanupCard {
                enabled: self.cleanup.enabled,
                chat_url: self.cleanup.chat_url.as_ref().map(Endpoint::as_str),
                model: &self.cleanup.model,
                instruction: &self.cleanup.instruction,
            },
        }
    }
}

pub(crate) fn validate_connection_key(key: &str) -> Result<(), CardError> {
    if !(1..=4096).contains(&key.chars().count())
        || key.chars().any(|ch| ch.is_control() || ch.is_whitespace() || is_ts_whitespace(ch))
    {
        return Err(CardError::new("key", MessageId::ConnectionKeyInvalid));
    }
    Ok(())
}

fn valid_text(value: &str, min: usize, max: usize) -> bool {
    (min..=max).contains(&value.chars().count()) && !value.chars().any(char::is_control)
}

fn trim_owned(value: &mut String) {
    let trimmed_start = value.trim_start_matches(is_ts_whitespace);
    let start = value.len() - trimmed_start.len();
    let len = trimmed_start.trim_end_matches(is_ts_whitespace).len();
    value.truncate(start + len);
    value.drain(..start);
}

fn optional_endpoint(raw: Option<&str>, field: &'static str, origin: &Origin) -> Result<Option<Endpoint>, CardError> {
    let Some(value) = raw.map(ts_trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let endpoint = Endpoint::parse(value).map_err(|_| CardError::new(field, MessageId::ConnectionUrlInvalid))?;
    if endpoint.origin() != *origin {
        return Err(CardError::new(field, MessageId::ConnectionOriginMismatch));
    }
    Ok(Some(endpoint))
}

impl SecretKey {
    /// Takes ownership of `value` without copying it. Callers must hand over
    /// the last existing `String`; a copy left behind is plaintext this module
    /// cannot clear.
    pub(crate) fn new(value: String) -> Self {
        Self(Zeroizing::new(value))
    }

    pub(crate) fn from_zeroizing(value: Zeroizing<String>) -> Self {
        Self(value)
    }

    /// The key material, borrowed for the one place that has to use it.
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

/// A validated key list: unique keys in first-occurrence order, each paired
/// with the 1-based physical line it was first seen on. Blank lines, CRLF and
/// collapsed duplicates therefore never shift the line a diagnostic reports.
pub struct NormalizedKeys {
    pub(crate) keys: Vec<Arc<SecretKey>>,
    pub(crate) lines: Vec<usize>,
}

impl fmt::Debug for NormalizedKeys {
    /// Counts and line numbers only: the keys themselves never reach a log
    /// line, even though the value is otherwise an ordinary container.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("NormalizedKeys")
            .field("keys", &self.keys.len())
            .field("lines", &self.lines)
            .finish()
    }
}

impl NormalizedKeys {
    /// The keys, in round-robin order.
    pub fn keys(&self) -> &[Arc<SecretKey>] {
        &self.keys
    }

    /// The physical line of each key, one entry per key in the same order.
    pub fn lines(&self) -> &[usize] {
        &self.lines
    }

    /// Number of distinct keys.
    pub fn len(&self) -> usize {
        self.keys.len()
    }
}

/// A key list that cannot be used, reported by physical line. The reason is a
/// catalog key rendered in the current language, and neither the reason nor the
/// line ever contains any part of a key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyListError {
    line: usize,
    reason: MessageId,
}

impl KeyListError {
    fn new(line: usize, reason: MessageId) -> Self {
        Self { line, reason }
    }

    /// The 1-based physical line the offending key was found on.
    pub fn line(&self) -> usize {
        self.line
    }

    /// The English diagnostic, rendered from the descriptor so the catalog
    /// stays the only copy of the wording.
    pub fn message(&self) -> String {
        i18n::render(Language::En, &self.ui()).into_owned()
    }

    /// The reason and the line as a semantic descriptor, safe to show in the
    /// settings window and rendered in the current language.
    pub fn ui(&self) -> UiMessage {
        UiMessage::new(self.reason).with_arg("line", (self.line as u64).into())
    }
}

impl fmt::Display for KeyListError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message())
    }
}

impl std::error::Error for KeyListError {}

/// Splits a key list on `/\r\n|\n|\r/`: CRLF counts as one break, so the 1-based
/// line number in a diagnostic points at the line a text editor shows.
fn split_key_lines(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        let byte = bytes[index];
        if byte == b'\n' || byte == b'\r' {
            lines.push(&text[start..index]);
            if byte == b'\r' && bytes.get(index + 1) == Some(&b'\n') {
                index += 1;
            }
            start = index + 1;
        }
        index += 1;
    }
    lines.push(&text[start..]);
    lines
}

/// Splits a key list (one key per line, CRLF/LF/CR) into unique keys in
/// first-occurrence order, keeping the 1-based physical line of each first
/// occurrence. Blank lines are skipped; a key holding interior whitespace or a
/// NUL byte is refused with its line number. No key value is echoed, logged or
/// returned anywhere but in the resulting list.
pub fn normalize_key_text(text: &str) -> Result<NormalizedKeys, KeyListError> {
    let mut keys: Vec<Arc<SecretKey>> = Vec::new();
    let mut lines: Vec<usize> = Vec::new();
    for (index, line) in split_key_lines(text).into_iter().enumerate() {
        let key = ts_trim(line);
        if key.is_empty() {
            continue;
        }
        if key.chars().any(is_ts_whitespace) {
            return Err(KeyListError::new(index + 1, MessageId::KeyWhitespace));
        }
        if key.contains('\0') {
            return Err(KeyListError::new(index + 1, MessageId::KeyNul));
        }
        if !keys.iter().any(|existing| existing.as_str() == key) {
            keys.push(Arc::new(SecretKey::new(key.to_owned())));
            lines.push(index + 1);
        }
    }
    Ok(NormalizedKeys { keys, lines })
}

/// The round-robin key ring shared by the native backend. `next_key` hands out
/// `Arc` clones so one request keeps its key alive without copying the string;
/// the cursor is atomic, and a ring is shared as `Arc<KeyRing>`.
pub struct KeyRing {
    keys: Vec<Arc<SecretKey>>,
    cursor: AtomicUsize,
}

impl fmt::Debug for KeyRing {
    /// The size and the rotation position are safe to log; the keys are not,
    /// so they are left out even though a ring is otherwise a plain container.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("KeyRing")
            .field("keys", &self.keys.len())
            .field("cursor", &self.cursor.load(Ordering::Relaxed))
            .finish()
    }
}

impl KeyRing {
    /// Wraps an already-normalized list. `normalize_key_text` and
    /// [`load_secret_store`] are the sources of such a list; `encode_secret_store`
    /// re-checks the rules before anything reaches the disk.
    pub(crate) fn new(keys: Vec<Arc<SecretKey>>) -> Self {
        Self {
            keys,
            cursor: AtomicUsize::new(0),
        }
    }

    /// A ring with no keys: the state to run with while the user has saved
    /// none, so the launcher reports a missing key instead of failing to start.
    pub const fn empty() -> Self {
        Self {
            keys: Vec::new(),
            cursor: AtomicUsize::new(0),
        }
    }

    /// Every key, in rotation order.
    pub fn keys(&self) -> &[Arc<SecretKey>] {
        &self.keys
    }

    /// Whether the ring holds no key.
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// The next key in rotation, or `None` when the ring is empty. A request
    /// that received a key keeps it even if the ring is later replaced.
    pub fn next_key(&self) -> Option<Arc<SecretKey>> {
        if self.keys.is_empty() {
            return None;
        }
        let index = self.cursor.fetch_add(1, Ordering::Relaxed) % self.keys.len();
        Some(Arc::clone(&self.keys[index]))
    }
}

/// Whether two key lists hold the same values in the same order. A Save that
/// rewrote an identical list uses this to keep the existing ring and its
/// cursor instead of restarting the rotation.
pub fn list_equal(left: &[Arc<SecretKey>], right: &[Arc<SecretKey>]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right.iter())
            .all(|(left, right)| left.as_str() == right.as_str())
}

/* -------------------------------------------------------------------------- */
/* Store errors                                                               */
/* -------------------------------------------------------------------------- */

/// Why a secret store could not be used. `Missing` is the normal first-run
/// state, `Unavailable` means the file exists but this process cannot use it,
/// `Corrupt` means the container is not one this module wrote (foreign header,
/// truncation, failed decryption) and `Invalid` means a well-formed container
/// whose key list breaks the format rules.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecretStoreKind {
    Missing,
    Unavailable,
    Corrupt,
    Invalid,
}

/// A secret-store failure that names the path and the problem, never a key
/// value or any byte read from the file. The statement is semantic: the shell
/// renders it in the current language, and the English diagnostic is rendered
/// from the same descriptor.
#[derive(Clone, Debug)]
pub struct SecretStoreError {
    kind: SecretStoreKind,
    /// The reason and its raw arguments - the path, a line number, an authored
    /// nested cause - and nothing read from the file.
    pub ui: UiMessage,
}

impl SecretStoreError {
    fn new(kind: SecretStoreKind, ui: UiMessage) -> Self {
        Self { kind, ui }
    }

    /// Whether no store exists yet, which is not a failure to report as one.
    pub fn is_missing(&self) -> bool {
        self.kind == SecretStoreKind::Missing
    }

    /// The store has never been written.
    fn missing(path: &Path) -> Self {
        Self::new(
            SecretStoreKind::Missing,
            UiMessage::new(MessageId::SecretStoreMissing).with_arg("path", path_arg(path)),
        )
    }

    /// The store exists but cannot be read or used by this process.
    fn unavailable(path: &Path, reason: UiMessage) -> Self {
        Self::problem(SecretStoreKind::Unavailable, path, reason)
    }

    /// The store is not a valid Speechek container.
    fn corrupt(path: &Path, reason: UiMessage) -> Self {
        Self::problem(SecretStoreKind::Corrupt, path, reason)
    }

    /// A store problem named by the file it belongs to.
    fn problem(kind: SecretStoreKind, path: &Path, reason: UiMessage) -> Self {
        Self::new(
            kind,
            UiMessage::new(MessageId::SecretStoreProblem)
                .with_arg("path", path_arg(path))
                .with_arg("reason", message_arg(reason)),
        )
    }

    /// The container decrypted, but its key list breaks the format rules.
    fn invalid(path: &Path, line: usize, reason: MessageId) -> Self {
        Self::new(
            SecretStoreKind::Invalid,
            UiMessage::new(MessageId::SecretKeysInvalid)
                .with_arg("path", path_arg(path))
                .with_arg("reason", message_arg(line_reason(line, reason))),
        )
    }

    /// The same list failure for a caller that supplied the list in memory and
    /// has no file to name.
    fn invalid_at(line: usize, reason: MessageId) -> Self {
        Self::new(SecretStoreKind::Invalid, line_reason(line, reason))
    }

    fn from_io(path: &Path, error: &io::Error) -> Self {
        if error.kind() == io::ErrorKind::NotFound {
            Self::missing(path)
        } else {
            Self::unavailable(path, UiMessage::new(MessageId::SecretStoreUnreadable))
        }
    }
}

impl fmt::Display for SecretStoreError {
    /// The English diagnostic, rendered from the descriptor so the catalog
    /// stays the only copy of the wording.
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&i18n::render(Language::En, &self.ui))
    }
}

impl std::error::Error for SecretStoreError {}

/// A path as a diagnostic argument: raw text, substituted as-is.
fn path_arg(path: &Path) -> serde_json::Value {
    serde_json::Value::String(path.display().to_string())
}

/// An authored reason as the argument of another message: a nested descriptor
/// renders in the same language as the message that names it.
fn message_arg(message: UiMessage) -> serde_json::Value {
    serde_json::to_value(message).unwrap_or(serde_json::Value::Null)
}

/// A key-list reason at one physical line, as the settings window shows it.
fn line_reason(line: usize, reason: MessageId) -> UiMessage {
    UiMessage::new(reason).with_arg("line", (line as u64).into())
}

/* -------------------------------------------------------------------------- */
/* Store files                                                                */
/* -------------------------------------------------------------------------- */

/// The container beside the resolved settings file: Production and Test use
/// their own profile locations, and Development uses its executable directory.
/// The caller supplies the path; this function never chooses a profile.
pub fn secrets_path(config_path: &Path) -> PathBuf {
    config_path.with_file_name(SECRETS_FILE_NAME)
}

/// Reads the container exactly as it is on disk. A caller about to replace the
/// file keeps these bytes as its undo record; they are ciphertext, so they
/// need no `Zeroizing` buffer. A file that does not exist is `Missing`;
/// anything else that prevents the read is `Unavailable`.
pub fn read_secret_container(path: &Path) -> Result<Vec<u8>, SecretStoreError> {
    if path.is_dir() {
        return Err(SecretStoreError::unavailable(
            path,
            UiMessage::new(MessageId::SecretStoreIsDirectory),
        ));
    }
    fs::read(path).map_err(|error| SecretStoreError::from_io(path, &error))
}

/// The complete applied configuration held by the DPAPI container.
pub struct SecretStore {
    pub keys: Arc<KeyRing>,
    pub connections: Arc<[Arc<Connection>]>,
}

impl Default for SecretStore {
    fn default() -> Self {
        Self { keys: Arc::new(KeyRing::empty()), connections: Arc::default() }
    }
}

pub(crate) fn connections_equal(left: &[Arc<Connection>], right: &[Arc<Connection>]) -> bool {
    left.len() == right.len() && left.iter().zip(right).all(|(left, right)| {
        left.id == right.id && left.card() == right.card() && left.key.as_str() == right.key.as_str()
    })
}

impl fmt::Debug for SecretStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.debug_struct("SecretStore")
            .field("keys", &self.keys)
            .field("connection_count", &self.connections.len())
            .finish()
    }
}

/// Loads both roles from one DPAPI payload without rewriting it.
pub fn load_secret_store(path: &Path) -> Result<SecretStore, SecretStoreError> {
    decode_container(path, &read_secret_container(path)?)
}

/// Encrypts both roles as one version 2 payload. The plaintext is cleared
/// after DPAPI consumes it.
pub(crate) fn encode_secret_store(
    keys: &[Arc<SecretKey>],
    connections: &[Arc<Connection>],
) -> Result<Vec<u8>, SecretStoreError> {
    for (index, key) in keys.iter().enumerate() {
        let line = index + 1;
        let value = key.as_str();
        if value.is_empty() {
            return Err(SecretStoreError::invalid_at(line, MessageId::KeyEmpty));
        }
        if value.chars().any(is_ts_whitespace) {
            return Err(SecretStoreError::invalid_at(line, MessageId::KeyWhitespace));
        }
        if value.contains('\0') {
            return Err(SecretStoreError::invalid_at(line, MessageId::KeyNul));
        }
        if keys[..index]
            .iter()
            .any(|existing| existing.as_str() == value)
        {
            return Err(SecretStoreError::invalid_at(line, MessageId::KeyDuplicate));
        }
    }

    // Worst case every key byte becomes a six-byte `\u00xx` escape, so the
    // buffer is sized once and never grows: a reallocation would leave a
    // plaintext copy in freed memory that `Zeroizing` cannot reach.
    let capacity = keys.iter().fold(64usize, |total, key| total + key.as_str().len() * 6 + 3)
        + connections.iter().map(|connection| {
            let card = connection.card();
            let sizes = [connection.id.as_str(), card.name, card.transcription_url,
                card.models_url.unwrap_or_default(), connection.key.as_str(), card.model,
                card.language.unwrap_or_default(), card.prompt, card.cleanup.chat_url.unwrap_or_default(),
                card.cleanup.model, card.cleanup.instruction];
            256 + sizes.iter().map(|value| value.len() * 6).sum::<usize>()
        }).sum::<usize>();
    let mut json = Zeroizing::new(String::with_capacity(capacity));
    let _ = write!(json, "{{\"version\":{CONTAINER_VERSION},\"gemini_keys\":[");
    for (index, key) in keys.iter().enumerate() {
        if index > 0 {
            json.push(',');
        }
        push_json_string(&mut json, key.as_str());
    }
    json.push_str("],\"connections\":[");
    for (index, connection) in connections.iter().enumerate() {
        if index != 0 {
            json.push(',');
        }
        let card = connection.card();
        json.push('{');
        for (field, value) in [
            ("id", Some(connection.id.as_str())), ("name", Some(card.name)),
            ("transcription_url", Some(card.transcription_url)), ("models_url", card.models_url),
            ("key", Some(connection.key.as_str())), ("model", Some(card.model)),
            ("language", card.language), ("prompt", Some(card.prompt)),
        ] {
            push_json_field(&mut json, field, value);
        }
        json.push_str("\"max_fragment_seconds\":");
        match card.max_fragment_seconds {
            Some(seconds) => { let _ = write!(json, "{seconds}"); }
            None => json.push_str("null"),
        }
        let _ = write!(json, ",\"cleanup\":{{\"enabled\":{},", card.cleanup.enabled);
        push_json_field(&mut json, "chat_url", card.cleanup.chat_url);
        push_json_field(&mut json, "model", Some(card.cleanup.model));
        json.push_str("\"instruction\":");
        push_json_string(&mut json, card.cleanup.instruction);
        json.push_str("}}");
    }
    json.push_str("]}");

    let blob = protect(json.as_bytes())?;
    let mut container = Vec::with_capacity(CONTAINER_MAGIC.len() + blob.len());
    container.extend_from_slice(CONTAINER_MAGIC);
    container.extend_from_slice(&blob);
    Ok(container)
}

/* -------------------------------------------------------------------------- */
/* Container payload                                                          */
/* -------------------------------------------------------------------------- */

/// Splits the header from the blob, decrypts it, repairs the escaped strings
/// and deserializes the document through the typed visitor below. A foreign
/// header, a truncated blob, a payload that is not UTF-8 text or a document that
/// breaks the format is damage, never an empty list.
pub(crate) fn decode_container(path: &Path, container: &[u8]) -> Result<SecretStore, SecretStoreError> {
    if container.len() < CONTAINER_MAGIC.len()
        || &container[..CONTAINER_MAGIC.len()] != CONTAINER_MAGIC
    {
        return Err(SecretStoreError::corrupt(
            path,
            UiMessage::new(MessageId::SecretContainerHeader),
        ));
    }
    let plaintext = unprotect(path, &container[CONTAINER_MAGIC.len()..])?;
    let text = str::from_utf8(&plaintext).map_err(|_| {
        SecretStoreError::corrupt(path, UiMessage::new(MessageId::SecretContainerNotText))
    })?;

    // The repaired document - a copy of the plaintext, cleared on drop - is
    // what `serde_json` reads: no string it receives carries an escape, so its
    // own never-cleared scratch buffer never holds a key.
    let (repaired, repaired_values) = repair_escaped_strings(path, text)?;
    let mut deserializer = serde_json::Deserializer::from_str(&repaired);
    let document = (&mut deserializer)
        .deserialize_map(DocumentVisitor {
            table: &repaired_values,
        })
        .map_err(|error| SecretStoreError::corrupt(path, describe_json_failure(&error)))?;
    deserializer
        .end()
        .map_err(|_| {
            SecretStoreError::corrupt(path, UiMessage::new(MessageId::SecretContainerTrailing))
        })?;
    let mut repaired_values: Vec<_> = repaired_values.into_iter().map(Some).collect();
    let keys = materialize_keys(path, &mut repaired_values, document.keys)?;
    let mut connections = Vec::with_capacity(document.connections.len());
    let invalid = |message| SecretStoreError::problem(
        SecretStoreKind::Invalid, path, UiMessage::new(message),
    );
    for entry in document.connections {
        let mut resolve = |value| resolve_string(path, &mut repaired_values, value);
        let id = take_string(resolve(entry.id)?);
        if !valid_connection_id(&id) || connections.iter().any(|entry: &Arc<Connection>| entry.id == id) {
            return Err(invalid(MessageId::ConnectionIdInvalid));
        }
        let key = SecretKey::from_zeroizing(resolve(entry.key)?);
        let card = ConnectionCard {
            name: take_string(resolve(entry.name)?),
            transcription_url: take_string(resolve(entry.transcription_url)?),
            models_url: entry.models_url.map(&mut resolve).transpose()?.map(take_string),
            model: take_string(resolve(entry.model)?),
            language: entry.language.map(&mut resolve).transpose()?.map(take_string),
            prompt: take_string(resolve(entry.prompt)?),
            max_fragment_seconds: entry.max_fragment_seconds,
            cleanup: CleanupCard {
                enabled: entry.cleanup.enabled,
                chat_url: entry.cleanup.chat_url.map(&mut resolve).transpose()?.map(take_string),
                model: take_string(resolve(entry.cleanup.model)?),
                instruction: take_string(resolve(entry.cleanup.instruction)?),
            },
        };
        let endpoints = card.endpoints().map_err(|error| invalid(error.message))?;
        let validated = card.validate(id, key, endpoints, &connections)
            .map_err(|error| invalid(error.message))?;
        connections.push(Arc::new(validated));
    }
    Ok(SecretStore { keys: Arc::new(KeyRing::new(keys)), connections: connections.into() })
}

fn take_string(mut value: Zeroizing<String>) -> String {
    std::mem::take(&mut *value)
}

fn resolve_string(
    path: &Path,
    repaired_values: &mut [Option<Zeroizing<String>>],
    value: DocumentString<'_>,
) -> Result<Zeroizing<String>, SecretStoreError> {
    match document_token(value.text) {
        DocumentToken::Literal(text) => Ok(Zeroizing::new(text.to_owned())),
        DocumentToken::Repaired(reference) => {
            let slot = repaired_values.get_mut(reference - 1).ok_or_else(|| {
                SecretStoreError::corrupt(path, UiMessage::new(MessageId::SecretContainerReferenceOutside))
            })?;
            slot.take().ok_or_else(|| {
                SecretStoreError::corrupt(path, UiMessage::new(MessageId::SecretContainerReferenceRepeat))
            })
        }
    }
}

/// Applies the key-list rules to the resolved strings and moves each one into a
/// [`SecretKey`]: unique keys in document order, with a bad entry refused by its
/// 1-based position. No value is echoed, logged or returned.
fn materialize_keys(
    path: &Path,
    repaired_values: &mut [Option<Zeroizing<String>>],
    values: Vec<DocumentString<'_>>,
) -> Result<Vec<Arc<SecretKey>>, SecretStoreError> {
    let mut keys: Vec<Arc<SecretKey>> = Vec::with_capacity(values.len());
    for (index, value) in values.into_iter().enumerate() {
        let line = index + 1;
        let key = resolve_string(path, repaired_values, value)?;
        let text = key.as_str();
        if text.is_empty() {
            return Err(SecretStoreError::invalid(path, line, MessageId::KeyEmpty));
        }
        if text.chars().any(is_ts_whitespace) {
            return Err(SecretStoreError::invalid(path, line, MessageId::KeyWhitespace));
        }
        if text.contains('\0') {
            return Err(SecretStoreError::invalid(path, line, MessageId::KeyNul));
        }
        if keys.iter().any(|existing| existing.as_str() == text) {
            return Err(SecretStoreError::invalid(path, line, MessageId::KeyDuplicate));
        }

        keys.push(Arc::new(SecretKey::from_zeroizing(key)));
    }
    Ok(keys)
}

/// Maps a `serde_json` failure to a catalog reason. serde's own message can
/// quote the value it refused - including a key - so only the failure class is
/// used.
fn describe_json_failure(error: &serde_json::Error) -> UiMessage {
    let key = match error.classify() {
        serde_json::error::Category::Syntax | serde_json::error::Category::Eof => {
            MessageId::SecretContainerDamaged
        }
        serde_json::error::Category::Data => MessageId::SecretContainerDocumentFormat,
        serde_json::error::Category::Io => MessageId::SecretContainerUnreadable,
    };
    UiMessage::new(key)
}

/// A malformed escape sequence inside a container string.
fn escape_error(path: &Path) -> SecretStoreError {
    SecretStoreError::corrupt(
        path,
        UiMessage::new(MessageId::SecretContainerBadEscape),
    )
}

/// An incomplete surrogate pair inside a container string.
fn surrogate_error(path: &Path) -> SecretStoreError {
    SecretStoreError::corrupt(
        path,
        UiMessage::new(MessageId::SecretContainerSurrogate),
    )
}

/* -------------------------------------------------------------------------- */
/* Repaired document strings                                                  */
/* -------------------------------------------------------------------------- */

/// Rewrites the document so `serde_json` never has to unescape a string: the
/// deserializer keeps the strings it does decode in a scratch buffer of its own
/// that it never clears, so every string holding an escape sequence is decoded
/// here into a [`Zeroizing`] buffer and replaced by a reference token. What the
/// deserializer then sees is escape-free text - and a string that still carries
/// an escape is refused by the visitor rather than accepted through that buffer.
///
/// Three shapes keep a reference unambiguous: a decoded string becomes `{n}`, a
/// literal string that looks like a reference or already starts with `~` gains
/// one leading `~`, and everything else is copied byte for byte.
fn repair_escaped_strings(
    path: &Path,
    text: &str,
) -> Result<(Zeroizing<String>, Vec<Zeroizing<String>>), SecretStoreError> {
    let bytes = text.as_bytes();
    // Every escaped string grows by at most its reference token minus its
    // (never shorter than two byte) body plus the digits of the reference, and
    // those strings cost at least four bytes each, so five times the input plus
    // a fixed headroom is a proven upper bound: the buffer is allocated once and
    // never reallocates, because a reallocation would leave a plaintext copy
    // behind in freed memory that `Zeroizing` cannot reach.
    let mut repaired = Zeroizing::new(String::with_capacity(
        text.len().saturating_mul(5).saturating_add(64),
    ));
    let mut repaired_values: Vec<Zeroizing<String>> = Vec::new();
    let mut cursor = 0usize;
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] != b'"' {
            index += 1;
            continue;
        }
        let end = string_end(path, text, index + 1)?;
        let body = &text[index + 1..end];
        repaired.push_str(&text[cursor..index]);
        repaired.push('"');
        if body.contains('\\') {
            let decoded = decode_json_string(path, body)?;
            if decoded.contains('\0') {
                return Err(SecretStoreError::corrupt(
                    path,
                    UiMessage::new(MessageId::SecretContainerStringNul),
                ));
            }
            repaired_values.push(decoded);
            let _ = write!(repaired, "{{{}}}", repaired_values.len());
        } else {
            if body.starts_with('~') || is_placeholder_shape(body) {
                repaired.push('~');
            }
            repaired.push_str(body);
        }
        repaired.push('"');
        index = end + 1;
        cursor = index;
    }
    repaired.push_str(&text[cursor..]);
    Ok((repaired, repaired_values))
}

/// The index of the quote closing the string that starts at `start`, honouring
/// escape sequences so an escaped quote does not end it early.
fn string_end(path: &Path, text: &str, start: usize) -> Result<usize, SecretStoreError> {
    let bytes = text.as_bytes();
    let mut index = start;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'"' => return Ok(index),
            _ => index += 1,
        }
    }
    Err(SecretStoreError::corrupt(
        path,
        UiMessage::new(MessageId::SecretContainerStringUnclosed),
    ))
}

/// Decodes one JSON string body into a buffer that is cleared on every path,
/// including a failure. The result can never be longer than the body, so the
/// buffer is allocated once and never grows.
fn decode_json_string(path: &Path, body: &str) -> Result<Zeroizing<String>, SecretStoreError> {
    let mut decoded = Zeroizing::new(String::with_capacity(body.len()));
    let mut characters = body.chars();
    while let Some(character) = characters.next() {
        match character {
            '\\' => {
                let escape = characters
                    .next()
                    .ok_or_else(|| escape_error(path))?;
                match escape {
                    '"' => decoded.push('"'),
                    '\\' => decoded.push('\\'),
                    '/' => decoded.push('/'),
                    'b' => decoded.push('\u{8}'),
                    'f' => decoded.push('\u{c}'),
                    'n' => decoded.push('\n'),
                    'r' => decoded.push('\r'),
                    't' => decoded.push('\t'),
                    'u' => {
                        let unit = read_hex4(path, &mut characters)?;
                        let character = if (0xd800..=0xdbff).contains(&unit) {
                            if characters.next() != Some('\\') || characters.next() != Some('u') {
                                return Err(surrogate_error(path));
                            }
                            let low = read_hex4(path, &mut characters)?;
                            if !(0xdc00..=0xdfff).contains(&low) {
                                return Err(surrogate_error(path));
                            }
                            let combined =
                                0x1_0000 + ((unit as u32 - 0xd800) << 10) + (low as u32 - 0xdc00);
                            char::from_u32(combined)
                                .ok_or_else(|| surrogate_error(path))?
                        } else if (0xdc00..=0xdfff).contains(&unit) {
                            return Err(surrogate_error(path));
                        } else {
                            char::from_u32(unit as u32)
                                .ok_or_else(|| surrogate_error(path))?
                        };
                        decoded.push(character);
                    }
                    _ => return Err(escape_error(path)),
                }
            }
            character if (character as u32) < 0x20 => {
                return Err(SecretStoreError::corrupt(
                    path,
                    UiMessage::new(MessageId::SecretContainerControlCharacter),
                ));
            }
            character => decoded.push(character),
        }
    }
    Ok(decoded)
}

/// Four hexadecimal digits of one `\u` escape.
fn read_hex4(path: &Path, characters: &mut str::Chars<'_>) -> Result<u16, SecretStoreError> {
    let mut value: u16 = 0;
    for _ in 0..4 {
        let digit = characters
            .next()
            .and_then(|character| character.to_digit(16))
            .ok_or_else(|| escape_error(path))?;
        value = (value << 4) | digit as u16;
    }
    Ok(value)
}

/// Whether a literal string has the shape the repair pass uses for a reference:
/// a brace, at least one digit, and digits only.
fn is_placeholder_shape(text: &str) -> bool {
    let Some(digits) = text
        .strip_prefix('{')
        .and_then(|rest| rest.strip_suffix('}'))
    else {
        return false;
    };
    let mut bytes = digits.bytes();
    bytes.next().is_some_and(|byte| byte.is_ascii_digit())
        && bytes.all(|byte| byte.is_ascii_digit())
}

/// What one token of the repaired document means: a string the repair pass
/// decoded, or the literal text the document held.
enum DocumentToken<'a> {
    Repaired(usize),
    Literal(&'a str),
}

/// Reads one token of the repaired document. A leading `~` marks literal text,
/// a valid `{n}` is a reference to repaired string `n`, and anything else is the
/// literal text itself.
fn document_token(text: &str) -> DocumentToken<'_> {
    if let Some(literal) = text.strip_prefix('~') {
        return DocumentToken::Literal(literal);
    }
    if is_placeholder_shape(text) {
        let digits = &text[1..text.len() - 1];
        if let Ok(reference) = digits.parse::<usize>() {
            if reference > 0 {
                return DocumentToken::Repaired(reference);
            }
        }
    }
    DocumentToken::Literal(text)
}

/* -------------------------------------------------------------------------- */
/* Typed document                                                              */
/* -------------------------------------------------------------------------- */

/// One string taken from the repaired document: either the literal text the
/// document held, or a reference to a string the repair pass decoded.
struct DocumentString<'de> {
    text: &'de str,
}

impl<'de: 'a, 'a> Deserialize<'de> for DocumentString<'a> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        struct StringVisitor;

        impl<'de> Visitor<'de> for StringVisitor {
            type Value = DocumentString<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("строка")
            }

            fn visit_borrowed_str<E>(self, value: &'de str) -> Result<DocumentString<'de>, E>
            where
                E: de::Error,
            {
                Ok(DocumentString {
                    text: value,
                })
            }

            /// The repaired document holds no escape sequences, so serde
            /// reaching for its scratch buffer means a string still carried
            /// one: that is refused instead of being copied there.
            fn visit_str<E>(self, _value: &str) -> Result<DocumentString<'de>, E>
            where
                E: de::Error,
            {
                Err(de::Error::custom("escaped container string"))
            }
        }

        Ok(deserializer.deserialize_str(StringVisitor)?)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredConnection<'a> {
    #[serde(borrow)]
    id: DocumentString<'a>,
    #[serde(borrow)]
    name: DocumentString<'a>,
    #[serde(borrow)]
    transcription_url: DocumentString<'a>,
    #[serde(borrow)]
    models_url: Option<DocumentString<'a>>,
    #[serde(borrow)]
    key: DocumentString<'a>,
    #[serde(borrow)]
    model: DocumentString<'a>,
    #[serde(borrow)]
    language: Option<DocumentString<'a>>,
    #[serde(borrow)]
    prompt: DocumentString<'a>,
    max_fragment_seconds: Option<u32>,
    #[serde(borrow)]
    cleanup: CleanupCard<DocumentString<'a>>,
}

struct StoredDocument<'a> {
    keys: Vec<DocumentString<'a>>,
    connections: Vec<StoredConnection<'a>>,
}

/// Reads both allowed schemas from text whose strings carry no JSON escapes.
struct DocumentVisitor<'a> {
    table: &'a [Zeroizing<String>],
}

impl<'de> Visitor<'de> for DocumentVisitor<'_> {
    type Value = StoredDocument<'de>;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a versioned secret container")
    }

    fn visit_map<A>(self, mut map: A) -> Result<Self::Value, A::Error>
    where
        A: MapAccess<'de>,
    {
        let mut version: Option<u64> = None;
        let mut keys = None;
        let mut gemini_keys = None;
        let mut connections = None;
        while let Some(field) = map.next_key::<DocumentString<'de>>()? {
            let name = match document_token(field.text) {
                DocumentToken::Literal(text) => text,
                DocumentToken::Repaired(reference) => self.table.get(reference - 1)
                    .map(|value| value.as_str())
                    .ok_or_else(|| de::Error::custom("string reference out of range"))?,
            };
            match name {
                "version" if version.is_none() => version = Some(map.next_value()?),
                "keys" if keys.is_none() => keys = Some(map.next_value()?),
                "gemini_keys" if gemini_keys.is_none() => gemini_keys = Some(map.next_value()?),
                "connections" if connections.is_none() => connections = Some(map.next_value()?),
                _ => return Err(de::Error::custom("unexpected or repeated container field")),
            }
        }
        match (version, keys, gemini_keys, connections) {
            (Some(1), Some(keys), None, None) => Ok(StoredDocument { keys, connections: Vec::new() }),
            (Some(CONTAINER_VERSION), None, Some(keys), Some(connections)) => Ok(StoredDocument { keys, connections }),
            _ => Err(de::Error::custom("unsupported container document")),
        }
    }
}

fn push_json_field(out: &mut String, field: &str, value: Option<&str>) {
    let _ = write!(out, "\"{field}\":");
    match value {
        Some(value) => push_json_string(out, value),
        None => out.push_str("null"),
    }
    out.push(',');
}

/// Writes one JSON string, escaping exactly what the format requires; a key
/// never travels through a serializer that could hold onto it.
fn push_json_string(out: &mut String, value: &str) {
    out.push('"');
    for character in value.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            character if (character as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", character as u32);
            }
            character => out.push(character),
        }
    }
    out.push('"');
}

/* -------------------------------------------------------------------------- */
/* DPAPI                                                                      */
/* -------------------------------------------------------------------------- */

/// Owns a DPAPI output blob: the memory is cleared with [`Zeroize`] and then
/// released with `LocalFree`, on every path including a later error.
struct OutputBlob(CRYPT_INTEGER_BLOB);

impl OutputBlob {
    fn as_slice(&self) -> &[u8] {
        if self.0.pbData.is_null() || self.0.cbData == 0 {
            return &[];
        }
        // SAFETY: DPAPI reports the length of its own allocation in `cbData`,
        // and `self` owns that allocation until it is freed in `Drop`.
        unsafe { std::slice::from_raw_parts(self.0.pbData, self.0.cbData as usize) }
    }
}

impl Drop for OutputBlob {
    fn drop(&mut self) {
        if self.0.pbData.is_null() {
            return;
        }
        // SAFETY: the buffer and its reported length are the ones DPAPI
        // allocated for this value, still alive and untouched since then, so
        // clearing it and returning it to `LocalFree` happens exactly once.
        unsafe {
            std::slice::from_raw_parts_mut(self.0.pbData, self.0.cbData as usize).zeroize();
            let _ = LocalFree(Some(HLOCAL(self.0.pbData as *mut std::ffi::c_void)));
        }
    }
}

/// Encrypts for the current Windows user only: no entropy, no password, no
/// machine scope, and no UI prompt even when the key material has to be
/// re-generated.
fn protect(plaintext: &[u8]) -> Result<Vec<u8>, SecretStoreError> {
    if u32::try_from(plaintext.len()).is_err() {
        return Err(SecretStoreError::new(
            SecretStoreKind::Invalid,
            UiMessage::new(MessageId::SecretStoreTooLarge),
        ));
    }
    protect_bytes(plaintext).map_err(|_| {
        SecretStoreError::new(
            SecretStoreKind::Unavailable,
            UiMessage::new(MessageId::SecretStoreEncryptFailed),
        )
    })
}

/// Encrypts bytes for the current Windows user without a UI prompt.
pub(crate) fn protect_bytes(plaintext: &[u8]) -> windows::core::Result<Vec<u8>> {
    let length = u32::try_from(plaintext.len())
        .map_err(|_| windows::core::Error::from(windows::Win32::Foundation::E_INVALIDARG))?;
    let input = CRYPT_INTEGER_BLOB {
        cbData: length,
        pbData: plaintext.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: `input` borrows the plaintext for the duration of the call, the
    // description, entropy, reserved and prompt arguments are absent, and
    // `output` is a live local DPAPI fills in with a `LocalFree` allocation
    // that `OutputBlob` takes over immediately afterwards.
    unsafe {
        CryptProtectData(
            &input,
            windows::core::PCWSTR::null(),
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )?;
    }
    let output = OutputBlob(output);
    Ok(output.as_slice().to_vec())
}

/// Decrypts a blob written for the current Windows user. The DPAPI buffer is
/// cleared before it is released, and the plaintext is copied into a
/// [`Zeroizing`] buffer so it is cleared again when the caller is done with it.
fn unprotect(path: &Path, ciphertext: &[u8]) -> Result<Zeroizing<Vec<u8>>, SecretStoreError> {
    if ciphertext.is_empty() {
        return Err(SecretStoreError::corrupt(
            path,
            UiMessage::new(MessageId::SecretContainerEmpty),
        ));
    }
    if u32::try_from(ciphertext.len()).is_err() {
        return Err(SecretStoreError::corrupt(
            path,
            UiMessage::new(MessageId::SecretContainerDamaged),
        ));
    }
    unprotect_bytes(ciphertext).map_err(|_| {
        SecretStoreError::corrupt(
            path,
            UiMessage::new(MessageId::SecretContainerNotDecrypted),
        )
    })
}

/// Decrypts bytes into a buffer that clears its plaintext on drop.
pub(crate) fn unprotect_bytes(ciphertext: &[u8]) -> windows::core::Result<Zeroizing<Vec<u8>>> {
    if ciphertext.is_empty() {
        return Err(windows::core::Error::from(windows::Win32::Foundation::E_INVALIDARG));
    }
    let length = u32::try_from(ciphertext.len())
        .map_err(|_| windows::core::Error::from(windows::Win32::Foundation::E_INVALIDARG))?;
    let input = CRYPT_INTEGER_BLOB {
        cbData: length,
        pbData: ciphertext.as_ptr() as *mut u8,
    };
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: `input` borrows the ciphertext read from the container for the
    // duration of the call, the description, entropy, reserved and prompt
    // arguments are absent, and `output` is a live local DPAPI fills in with a
    // `LocalFree` allocation that `OutputBlob` takes over immediately after.
    unsafe {
        CryptUnprotectData(
            &input,
            None,
            None,
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )?;
    }
    let output = OutputBlob(output);
    Ok(Zeroizing::new(output.as_slice().to_vec()))
}

#[cfg(test)]
mod connection_tests {
    use super::*;

    fn card() -> ConnectionCard {
        ConnectionCard {
            name: " Provider ".to_owned(),
            transcription_url: "https://example.test/v1/audio/transcriptions?client=one".to_owned(),
            models_url: Some("https://EXAMPLE.test:443/v1/models".to_owned()),
            model: "asr".to_owned(),
            language: Some("ru".to_owned()),
            prompt: "context".to_owned(),
            max_fragment_seconds: Some(10),
            cleanup: CleanupCard {
                enabled: true,
                chat_url: Some("https://example.test/v1/chat/completions".to_owned()),
                model: "clean".to_owned(),
                instruction: " edit \n  ".to_owned(),
            },
        }
    }

    fn validate(card: ConnectionCard, key: &str, applied: &[Arc<Connection>]) -> Result<Connection, CardError> {
        let endpoints = card.endpoints()?;
        card.validate("aabb1234ccdd".to_owned(), SecretKey::new(key.to_owned()), endpoints, applied)
    }

    #[test]
    fn connection_cards_reject_each_invalid_field() {
        type Case = (&'static str, fn(&mut ConnectionCard));
        let cases: &[Case] = &[
            ("name", |card| card.name = "  ".to_owned()),
            ("name", |card| card.name = "a".repeat(41)),
            ("name", |card| card.name = "GeMiNi".to_owned()),
            ("name", |card| card.name = "bad\u{7f}name".to_owned()),
            ("transcription_url", |card| card.transcription_url.clear()),
            ("transcription_url", |card| card.transcription_url = "/v1/audio/transcriptions".to_owned()),
            ("transcription_url", |card| card.transcription_url = "http://example.test/stt".to_owned()),
            ("transcription_url", |card| card.transcription_url = "ftp://example.test/stt".to_owned()),
            ("transcription_url", |card| card.transcription_url = "https://user:pass@example.test/stt".to_owned()),
            ("transcription_url", |card| card.transcription_url.push_str("#fragment")),
            ("models_url", |card| card.models_url = Some("https://example.test:444/models".to_owned())),
            ("model", |card| card.model.clear()),
            ("model", |card| card.model = "a".repeat(201)),
            ("model", |card| card.model.push('\t')),
            ("language", |card| card.language = Some("ru-RU".to_owned())),
            ("language", |card| card.language = Some("zz".to_owned())),
            ("prompt", |card| card.prompt = "a".repeat(4001)),
            ("max_fragment_seconds", |card| card.max_fragment_seconds = Some(9)),
            ("max_fragment_seconds", |card| card.max_fragment_seconds = Some(601)),
            ("cleanup.chat_url", |card| card.cleanup.chat_url = None),
            ("cleanup.chat_url", |card| card.cleanup.chat_url = Some("https://other.example.test/chat".to_owned())),
            ("cleanup.model", |card| card.cleanup.model.clear()),
            ("cleanup.model", |card| card.cleanup.model = "a".repeat(201)),
            ("cleanup.model", |card| card.cleanup.model.push('\t')),
            ("cleanup.instruction", |card| card.cleanup.instruction = " \n ".to_owned()),
            ("cleanup.instruction", |card| card.cleanup.instruction = "a".repeat(8001)),
        ];
        for (field, change) in cases {
            let mut input = card();
            change(&mut input);
            assert_eq!(validate(input, "fixture", &[]).err().unwrap().field, *field);
        }
        for key in ["", "a b", "a\u{7f}b", "a\u{0085}b", "a\0b", &"a".repeat(4097)] {
            assert_eq!(validate(card(), key, &[]).err().unwrap().field, "key");
        }
        let mut existing = validate(card(), "fixture", &[]).unwrap();
        assert_eq!(existing.name, "Provider");
        assert_eq!(existing.recognize_params().language, Some("ru"));
        existing.id = "111111111111".to_owned();
        let mut duplicate = card();
        duplicate.name = "provider".to_owned();
        assert_eq!(validate(duplicate, "fixture", &[Arc::new(existing)]).err().unwrap().message, MessageId::ConnectionDuplicateName);
    }

    #[test]
    fn version_two_round_trips_escaped_credentials_and_disabled_cleanup() {
        let mut card = card();
        card.name = "{17}".to_owned();
        card.prompt = "quoted \"context\"\nsecond line".to_owned();
        card.cleanup.enabled = false;
        card.cleanup.instruction = "~quote \"first\" then 😀".to_owned();
        card.max_fragment_seconds = Some(600);
        let connection = Arc::new(validate(card, "fake-\\\"-key", &[]).unwrap());
        let keys = normalize_key_text("fake-gemini").unwrap();
        let bytes = encode_secret_store(keys.keys(), std::slice::from_ref(&connection)).unwrap();
        let read = decode_container(Path::new("fixture.bin"), &bytes).unwrap();
        assert!(list_equal(keys.keys(), read.keys.keys()));
        assert!(connections_equal(std::slice::from_ref(&connection), &read.connections));
        assert!(read.connections[0].recognize_params().cleanup.is_none());

        let bogus = [CONTAINER_MAGIC.as_slice(), &bytes[4..12]].concat();
        assert!(decode_container(Path::new("fixture.bin"), &bogus).is_err());
    }
}
