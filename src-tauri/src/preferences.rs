//! The native side of the settings window: the draft the user edits, the
//! commands the page calls, and the transactions that apply a new
//! configuration without a restart.
//!
//! The page never sees a key unless the user asks for one. The draft lives here,
//! in the shell's own memory: the WebView receives what it needs to draw the
//! window - counts, statuses, fixed error text - and a full key list only from
//! [`settings_reveal_keys`], which the page calls for exactly that purpose.
//! Nothing in this module writes a key into a log, an event or an HTTP route.
//!
//! A draft is native state, not page state: hiding the tab or the window keeps
//! it, closing the window or the process drops it, and a failure while
//! publishing (`partial_persistence`) outlives both, because it is a fact about
//! the files on disk rather than about the editing session.
//!
//! One internal writer applies configuration to the disk and the runtime. It
//! serializes on the same session lock the dictation state machine uses,
//! validates everything before it touches the disk, keeps an undo record of the
//! bytes it is about to replace, and publishes exactly one runtime revision once
//! both files have been read back. A failure that could not be rolled back
//! completely is reported as `SAVE_PARTIAL` and makes every following apply
//! rewrite and read back the roles it names before it may succeed again.
//!
//! What an apply owns is its scope. The general form - including `mode`,
//! `mute_during_recording` and `history_limit` - is applied at once on every accepted change;
//! the chord the page typed is validated, registered and read back before it is
//! reported as accepted; and the key list changes only through the page's
//! explicit apply, never as a side effect of a mode or a chord change.
//!
//! Every command runs its body on a blocking worker. A body takes the draft
//! lock, reads the settings document behind the window's statuses and may touch
//! the key container; none of that belongs on the thread that drives the
//! WebView, and none of it may run while a UI callback waits.

use std::borrow::Cow;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use cpal::traits::{DeviceTrait as _, HostTrait as _};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter as _, Manager as _, WebviewWindow};
use zeroize::Zeroizing;

use crate::provider::{KeyCheckOutcome, Provider};
use crate::openai::{self, Origin, TransportError};
use crate::secrets::{self, CardError, Connection, ConnectionCard, KeyRing, SecretKey, SecretStoreError};
use crate::settings::{self, RuntimeSnapshot, Settings, SharedRuntime};
use crate::i18n::{self, Language, MessageId, UiMessage};

/* -------------------------------------------------------------------------- */
/* Names, codes and fixed wording                                             */
/* -------------------------------------------------------------------------- */

/// The settings webview's label. Exported so the shell's window work and this
/// module cannot disagree about it.
pub(crate) const SETTINGS_LABEL: &str = "settings";

/// The sections the page can be opened on, as the native request spells them.
const SECTION_GENERAL: &str = "general";
const SECTION_PROVIDERS: &str = "providers";
const SECTION_RECOGNITION: &str = "recognition";
const SECTION_HISTORY: &str = "history";
const SECTION_LAST: &str = "last";

/// Sent to the overlay once an apply has published a new revision, so a caption
/// that shows the launcher chord stops showing the old one. Carries no key.
const EVENT_SETTINGS_CHANGED: &str = "speechek:settings-changed";

/// Modes the launcher understands, in the order the page shows them.
const MODES: &[&str] = &["live", "smart", "verbatim"];


/* -------------------------------------------------------------------------- */
/* Command failure                                                            */
/* -------------------------------------------------------------------------- */

/// A settings-command failure: a stable machine-readable code, the English
/// diagnostic derived from its descriptor, that descriptor itself - what the
/// page renders in the current language - and, where the page can point at
/// something, the field or the physical line it belongs to.
#[derive(Clone, Debug, Serialize)]
pub struct SettingsUiError {
    code: String,
    message: String,
    /// The reason as a catalog descriptor: the page renders it in the current
    /// language and never matches the diagnostic text. Reasons keep distinct
    /// keys even where an older caller would have read the same `code`.
    pub ui: UiMessage,
    #[serde(skip_serializing_if = "Option::is_none")]
    field: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    line: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    host: Option<String>,
    #[serde(rename = "confirmationToken", skip_serializing_if = "Option::is_none")]
    confirmation_token: Option<String>,
}

impl SettingsUiError {
    /// A failure from its semantic descriptor. The English diagnostic is
    /// rendered from that descriptor, not kept as a second source of copy.
    pub fn new(code: &str, ui: UiMessage) -> Self {
        Self {
            code: code.to_owned(),
            message: i18n::render(Language::En, &ui).into_owned(),
            ui,
            field: None,
            line: None,
            name: None,
            host: None,
            confirmation_token: None,
        }
    }

    /// The same failure, naming the form field it belongs to.
    fn field(code: &str, ui: UiMessage, field: &str) -> Self {
        Self {
            field: Some(field.to_owned()),
            ..Self::new(code, ui)
        }
    }

    /// The same failure, naming the physical line of the list it belongs to.
    fn line(code: &str, ui: UiMessage, line: u64) -> Self {
        Self {
            line: Some(line),
            ..Self::new(code, ui)
        }
    }

    /// Only the settings page may call the settings commands.
    fn forbidden() -> Self {
        Self::new("FORBIDDEN", UiMessage::new(MessageId::SettingsForbidden))
    }

    /// The draft is gone, or the caller names a revision that is not the one
    /// the draft is on.
    fn stale_draft() -> Self {
        Self::new("STALE_DRAFT", UiMessage::new(MessageId::SettingsStaleDraft))
    }

    /// A destructive step needs its own confirmation.
    fn confirm_required(ui: UiMessage) -> Self {
        Self::new("CONFIRM_REQUIRED", ui)
    }
}

impl std::fmt::Display for SettingsUiError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for SettingsUiError {}

/* -------------------------------------------------------------------------- */
/* DTOs                                                                       */
/* -------------------------------------------------------------------------- */

/// What the settings page draws, for one draft revision. The nested `settings`
/// keeps the document's own names: `hotkey`, `mode`, `mute_during_recording`,
/// `input_device`, `language`, `custom_vocabulary` and `dictation_languages`.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SettingsView {
    /// Identifies the draft every later command has to name.
    pub draft_id: u64,
    /// Monotonic revision of this draft; a command that changes the draft
    /// carries the revision it expects, so a late answer cannot overwrite a
    /// newer one.
    pub revision: u64,

    /// The runtime revision this view was drawn from. The draft's own
    /// `revision` moves on every edit; this one names the published
    /// configuration the language and the chord really come from, so a late
    /// answer can never make a stale language look newer.
    pub runtime_revision: u64,
    /// The values the page shows for the two form sections.
    pub settings: Settings,
    pub provider: String,
    providers: ProvidersView,
    connection_languages: &'static [crate::dictation_language::DictationLanguage],
    default_cleanup_instruction: Cow<'static, str>,
    /// Whether any provider draft needs a decision before the window closes.
    pub dirty: bool,
    /// Number of keys the displayed list holds.
    pub key_count: usize,
    /// Whether the key section differs from the saved key list: a normalized
    /// list equal to the saved one does not count, while an unusable list - and
    /// any list typed while the container cannot be read - does.
    pub keys_changed: bool,
    /// The line and fixed text of an unusable key list, when the draft has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub key_error: Option<KeyError>,
    /// `ready`, `missing` or `unavailable`: what the page may say about the key
    /// store without claiming that a list it cannot read is empty.
    pub secrets_status: String,
    /// Why the launcher chord is not registered, when it is not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hotkey_error: Option<String>,

    /// The same reason as a semantic descriptor: what the banner really says,
    /// rendered by the page in the current language. The string above stays as
    /// its English diagnostic for logs and older callers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hotkey_error_ui: Option<UiMessage>,
    /// A dictation is in progress, so the chord cannot be changed right now.
    pub dictation_active: bool,
    /// A previous apply could not be rolled back completely.
    pub partial_persistence: bool,
    /// Which section the window should show first.
    pub selected_section: String,
    /// Whether this executable is registered to start at logon for the current
    /// user: `true` when our own `Run` value points at this executable and
    /// Windows has not disabled it, `false` when it is absent or disabled, and
    /// `null` when the registration cannot be read or the value name belongs to
    /// another program.
    pub autostart_enabled: Option<bool>,
    /// The languages the dictation-language pickers offer, with their catalog keys.
    pub dictation_language_options: &'static [crate::dictation_language::DictationLanguage],
}

#[derive(Clone)]
struct ProvidersView {
    gemini_available: bool,
    connections: Arc<[Arc<Connection>]>,
}

impl std::fmt::Debug for ProvidersView {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("ProvidersView")
            .field("gemini_available", &self.gemini_available)
            .field("connection_count", &self.connections.len())
            .finish()
    }
}

impl Serialize for ProvidersView {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeSeq as _;
        #[derive(Serialize)]
        struct GeminiView {
            id: &'static str,
            kind: &'static str,
            name: &'static str,
            available: bool,
        }
        #[derive(Serialize)]
        struct ConnectionView<'a> {
            id: String,
            kind: &'static str,
            available: bool,
            has_key: bool,
            #[serde(flatten)]
            card: ConnectionCard<&'a str>,
        }
        let mut providers = serializer.serialize_seq(Some(self.connections.len() + 1))?;
        providers.serialize_element(&GeminiView { id: "gemini", kind: "gemini", name: "Gemini", available: self.gemini_available })?;
        for connection in self.connections.iter() {
            providers.serialize_element(&ConnectionView {
                id: format!("conn:{}", connection.id),
                kind: "openai",
                available: true,
                has_key: true,
                card: connection.card(),
            })?;
        }
        providers.end()
    }
}

/// One input device the settings window may choose between. `id` is the
/// `cpal::DeviceId` in its `Display` form - the exact string the settings
/// document stores - and `is_default` marks the device a `null` choice opens
/// as the system default at capture time. Names are what the user sees; two
/// devices may share one, so every entry carries its own id and the page keeps
/// all of them.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct InputDeviceView {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

/// An unusable key list, by physical line; neither the diagnostic nor the
/// descriptor ever holds a key.
#[derive(Clone, Debug, Serialize)]
pub struct KeyError {
    pub line: u64,
    pub message: String,
    /// The reason as a catalog descriptor, rendered by the page in the current
    /// language; `message` stays as its English diagnostic for logs.
    pub ui: UiMessage,
}

/// The outcome of an apply: the new view, whether the new configuration is in
/// effect, and a warning when something outlived the apply that could not be
/// finished (a launcher chord that could not be released, for instance).
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveResult {
    pub view: SettingsView,
    pub applied: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,

    /// The same warning as a semantic descriptor, so the page renders it in
    /// the current language; `warning` stays as its English diagnostic.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning_ui: Option<UiMessage>,
}

/// What one key check found. A report is either about the draft revision it
/// names, with one result per key, or stale: the draft moved on while the
/// checks were running, so the results describe values the page no longer
/// shows, and there are none.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyCheckReport {
    pub draft_id: u64,
    pub revision: u64,
    pub stale: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub results: Vec<KeyCheckEntry>,
}

/// One checked key, named by the physical line it sits on.
#[derive(Clone, Debug, Serialize)]
pub struct KeyCheckEntry {
    pub line: u64,
    pub status: String,
    pub message: String,
    /// The same result as a catalog descriptor, rendered by the page in the
    /// current language; `message` stays as its English diagnostic.
    pub ui: UiMessage,
}

/// The payload of the one event an apply sends: the launcher chord and the
/// interface language the running revision now uses, tagged with that
/// revision so a late delivery cannot move a window back. It never carries a
/// key.
#[derive(Clone, Debug, Serialize)]
struct SettingsChanged {
    hotkey: String,
    language: Language,
    revision: u64,
}

/// The English diagnostic text of a semantic warning, for logs and for
/// callers that predate the descriptor field. The page renders the descriptor
/// itself.
pub(crate) fn diagnostic_text(warning: &Option<UiMessage>) -> Option<String> {
    warning
        .as_ref()
        .map(|ui| i18n::render(Language::En, ui).into_owned())
}

/// One warning out of two: both became true during the same apply and the
/// window shows one line. Each side stays a nested descriptor, so the page
/// renders either cause in the current language.
pub(crate) fn combined_warning(
    first: Option<UiMessage>,
    second: Option<UiMessage>,
) -> Option<UiMessage> {
    match (first, second) {
        (None, None) => None,
        (Some(only), None) | (None, Some(only)) => Some(only),
        (Some(first), Some(second)) => Some(
            UiMessage::new(MessageId::CombinedWarnings)
                .with_arg(
                    "first",
                    serde_json::json!({ "key": first.key, "args": first.args }),
                )
                .with_arg(
                    "second",
                    serde_json::json!({ "key": second.key, "args": second.args }),
                ),
        ),
    }
}

/* -------------------------------------------------------------------------- */
/* Draft and file state                                                       */
/* -------------------------------------------------------------------------- */

/// What the page may say about the key container: `ready` when a container is
/// there and this process can read it, `missing` when none exists yet (a normal
/// first run, not a failure), `unavailable` when one exists but cannot be used.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SecretsState {
    Ready,
    Missing,
    Unavailable,
}

impl SecretsState {
    /// The state as the page sees it.
    fn name(self) -> &'static str {
        match self {
            SecretsState::Ready => "ready",
            SecretsState::Missing => "missing",
            SecretsState::Unavailable => "unavailable",
        }
    }

    /// The state the shell started in: an error that says the container is not
    /// there is a first run, any other error is a container this process cannot
    /// use.
    fn from_error(error: Option<SecretStoreError>) -> Self {
        match error {
            None => SecretsState::Ready,
            Some(error) if error.is_missing() => SecretsState::Missing,
            Some(_) => SecretsState::Unavailable,
        }
    }
}

/// What the key container looked like before the apply that failed. Only the
/// bytes matter: guessing a list for a container this process could not decrypt
/// is not a repair.
#[derive(Clone, Debug)]
enum VaultBefore {
    /// There was no container.
    Absent,
    /// There was a readable container, whose list the running ring holds.
    Usable,
    /// There was a container this process could not decrypt.
    Opaque(Vec<u8>),
}

/// A failure that left the files potentially different from the running
/// configuration. It survives a Close and a hidden window, because it is a fact
/// about the disk; only an apply that rewrites and reads back every role named
/// here clears it.
#[derive(Debug)]
struct PartialPersistence {
    /// The settings document may not hold what the running configuration says.
    settings: bool,
    /// The key container may hold a different list.
    secrets: bool,
    /// What the container looked like before the first unresolved failure that
    /// owed the container role. `Some` exactly while `secrets` is set: a failure
    /// that never touched the container has no before-image to record, and none
    /// to lend to a later one that does.
    vault_before: Option<VaultBefore>,
}

/// The bytes one apply is about to replace, so exactly the roles that were
/// really written can be put back in the opposite order. Both halves are
/// ciphertext or document bytes, never a key decoded from them.
struct PersistUndo {
    settings_before: Vec<u8>,
    vault_before: Option<Vec<u8>>,
    settings_replaced: bool,
    secrets_replaced: bool,
}

/// What an apply will do with the key container.
enum KeyPlan {
    /// The saved list stands: nothing to write for this role.
    Keep,
    /// Write both roles of a readable container.
    Replace(Vec<Arc<SecretKey>>, Arc<[Arc<Connection>]>),
    /// Put back the ciphertext the container had while it was still unreadable.
    RestoreOpaque(Vec<u8>),
    /// Make sure no container exists, because there was none.
    RestoreAbsent,
}

impl KeyPlan {
    /// Whether this plan touches the container at all.
    fn writes_container(&self) -> bool {
        !matches!(self, KeyPlan::Keep)
    }

    fn encode(&self) -> Result<Option<Option<Vec<u8>>>, SettingsUiError> {
        Ok(match self {
            Self::Replace(keys, connections) => Some(Some(secrets::encode_secret_store(keys, connections).map_err(|_| {
                SettingsUiError::new("SAVE_FAILED", UiMessage::new(MessageId::SaveEncryptFailed))
            })?)),
            Self::RestoreOpaque(bytes) => Some(Some(bytes.clone())),
            Self::RestoreAbsent => Some(None),
            Self::Keep => None,
        })
    }
}

/// Which slice of the configuration one apply owns. Internal: a command's
/// contract fixes it, and the page never passes it.
#[derive(Clone, Copy)]
enum ApplyScope<'a> {
    /// The general form: mode, mute, device, language, dictation languages.
    General,
    /// The chord the page typed in the hotkey field.
    Hotkey,
    /// The key list the page typed, through its explicit apply only.
    Keys,
    /// The custom vocabulary the page typed in its vocabulary field.
    Vocabulary,
    /// Replace the connections and update the provider only on a selected deletion.
    Connections(&'a Arc<[Arc<Connection>]>, Option<ConnectionApply<'a>>),
}

/// The exact card and opaque bytes the user was asked to replace. Unlike origin
/// permission, this decision is a one-shot challenge and is never remembered as consent.
struct VaultReplacement {
    token: String,
    revision: u64,
    existing: bool,
    connection: Arc<Connection>,
    before: Vec<u8>,
}

#[derive(Clone, Copy)]
struct ConnectionApply<'a> {
    existing: bool,
    connection: &'a Arc<Connection>,
    token: Option<&'a str>,
    challenge: Option<&'a VaultReplacement>,
}

/// The page's editing session. Owned by [`PreferencesState`]; every command
/// works on it under that state's draft lock, and a command that changes it
/// holds that lock for the whole transition.
struct SettingsDraft {
    /// Identity of this editing session; a new one gets a new id, so a late
    /// answer of a closed draft can never touch its successor.
    id: u64,
    /// Monotonic revision, raised by every change the commands accept.
    revision: u64,
    /// Replacement key list from the page, exactly as typed and never logged.
    /// `None` means the saved list is untouched.
    raw_keys: Option<Zeroizing<String>>,
    /// The user confirmed that an empty list is meant to clear the saved keys.
    clear_confirmed: bool,
    connections_dirty: bool,
    /// Pending and approved confirmations for this window's full origins.
    origin_confirmations: HashMap<(String, Origin), bool>,
    vault_replacement: Option<VaultReplacement>,
}

impl SettingsDraft {
    fn new(id: u64) -> Self {
        Self {
            id,
            revision: 1,
            raw_keys: None,
            clear_confirmed: false,
            connections_dirty: false,
            origin_confirmations: HashMap::new(),
            vault_replacement: None,
        }
    }
}

/// How a typed key list reads against the list that is saved: the count to
/// show, whether it still needs a decision, and the fixed reason it cannot be
/// used when it cannot. The rule lives here in one place, so the view and both
/// close decisions cannot disagree about what counts as an unapplied change.
struct KeyDraftReading {
    /// The typed list's own count when it can be used, the saved one otherwise.
    count: usize,
    /// Whether the typed list has to be applied or discarded before the window
    /// may be dropped.
    changed: bool,
    /// Why the typed list cannot be used, when it cannot.
    error: Option<KeyError>,
}

/// Reads a typed key list against the saved one. A usable list that normalizes
/// to exactly the saved keys is not a change: a revealed list that was only
/// viewed, hidden again, or retyped as it is leaves nothing to decide. An
/// unusable list always needs a decision, and so does any list typed while the
/// container cannot be read, because the saved list is unknown then and the
/// typed one would replace it.
fn read_key_draft(
    raw: Option<&str>,
    saved: &[Arc<SecretKey>],
    store_unreadable: bool,
) -> KeyDraftReading {
    let Some(raw) = raw else {
        return KeyDraftReading {
            count: saved.len(),
            changed: false,
            error: None,
        };
    };
    match secrets::normalize_key_text(raw) {
        Ok(normalized) => KeyDraftReading {
            count: normalized.len(),
            changed: store_unreadable || !secrets::list_equal(normalized.keys(), saved),
            error: None,
        },
        Err(error) => KeyDraftReading {
            // An unusable list keeps the saved count visible and says why the
            // typed list cannot be used; it is never dropped.
            count: saved.len(),
            changed: true,
            error: Some(KeyError {
                line: error.line() as u64,
                message: error.message().to_owned(),
                ui: error.ui(),
            }),
        },
    }
}

/* -------------------------------------------------------------------------- */
/* State                                                                      */
/* -------------------------------------------------------------------------- */

/// Everything the settings commands share. Handed to Tauri as managed state
/// beside the shell's own.
pub struct PreferencesState {
    /// The configuration the shell runs on; an apply publishes into it.
    pub(crate) runtime: Arc<SharedRuntime>,
    /// The one provider instance, used by the key check only.
    pub(crate) provider: Arc<Provider>,
    /// The resolved `settings.json` this draft edits.
    pub(crate) config_path: PathBuf,
    /// The container beside it.
    pub(crate) secrets_path: PathBuf,
    /// Why the launcher chord is not registered, for the banner in the window.
    /// The descriptor is the statement; the view derives its diagnostic text.
    pub(crate) hotkey_error: Mutex<Option<UiMessage>>,
    /// The section a pending open (tray activation, startup) asked for.
    pub(crate) pending_section: Mutex<String>,
    /// Set while the shell is leaving. The quit path latches it before its
    /// checks and every command that would change the draft or the files
    /// refuses while it is set, so nothing can slip in between the decision to
    /// leave and the exit.
    closing: AtomicBool,
    /// Set when the installer asked this shell to leave. Monotone, unlike
    /// [`Self::closing`]: no refusal on another path may ever clear it, so a
    /// late interactive quit cannot re-open the shell to a writer behind the
    /// installer's decision.
    installer_closing: AtomicBool,
    /// The editing session, or `None` while the window has no draft.
    draft: Mutex<Option<SettingsDraft>>,
    /// Whether the key container can be used, as the window shows it.
    secrets: Mutex<SecretsState>,
    /// A previous apply that could not be rolled back completely, if there was
    /// one.
    partial: Mutex<Option<PartialPersistence>>,
    /// One key check at a time. An atomic rather than a lock, because the check
    /// awaits the network and a `parking_lot` guard may not cross an await.
    check_busy: AtomicBool,
    /// Monotonic draft identifiers.
    next_id: AtomicU64,
}

impl PreferencesState {
    pub fn new(
        config_path: PathBuf,
        runtime: Arc<SharedRuntime>,
        provider: Arc<Provider>,
        secret_error: Option<SecretStoreError>,
    ) -> Self {
        Self {
            secrets_path: secrets::secrets_path(&config_path),
            config_path,
            runtime,
            provider,
            hotkey_error: Mutex::new(None),
            pending_section: Mutex::new(SECTION_LAST.to_owned()),
            closing: AtomicBool::new(false),
            installer_closing: AtomicBool::new(false),
            draft: Mutex::new(None),
            secrets: Mutex::new(SecretsState::from_error(secret_error)),
            partial: Mutex::new(None),
            check_busy: AtomicBool::new(false),
            next_id: AtomicU64::new(1),
        }
    }

    /// Drops the editing session. Called when the window is destroyed or the
    /// process leaves: the draft is not carried into the next open, while the
    /// key store's real state and a partial persistence flag are, because
    /// neither is about the window.
    pub fn invalidate(&self) {
        let mut slot = self.draft.lock();
        *slot = None;
    }

    /// Whether a previous apply left the files in an unknown state.
    pub fn partial_persistence(&self) -> bool {
        self.partial.lock().is_some()
    }

    /// Whether an apply still owes the key container a reconciliation: the file
    /// may hold something other than what the runtime is using.
    fn secrets_reconciliation_owed(&self) -> bool {
        self.partial
            .lock()
            .as_ref()
            .is_some_and(|flag| flag.secrets)
    }

    /// What the page may say about the key store, without claiming that a list
    /// it cannot read is empty.
    fn secrets_status(&self) -> &'static str {
        self.secrets.lock().name()
    }

    /// Whether the container exists but this process cannot read it, so the
    /// list that is saved is unknown.
    fn secrets_unreadable(&self) -> bool {
        self.secrets_status() == "unavailable"
    }

    /// How the draft's key list reads against the ring in `snapshot`: the saved
    /// list is the ring that is running, and the store's readability decides
    /// whether a typed list has to stay a decision of its own.
    fn key_reading(&self, draft: &SettingsDraft, snapshot: &RuntimeSnapshot) -> KeyDraftReading {
        read_key_draft(
            draft.raw_keys.as_deref().map(String::as_str),
            snapshot.keys.keys(),
            self.secrets_unreadable(),
        )
    }

    /// Whether any provider draft needs a close or quit decision.
    fn providers_need_decision(&self, draft: &SettingsDraft) -> bool {
        draft.connections_dirty || self.key_reading(draft, &self.runtime.snapshot()).changed
    }

    /// Which section a fresh draft should open on: the section a pending open
    /// asked for, otherwise the key section on a first run without usable keys.
    fn section_for_new_draft(&self) -> String {
        let mut pending = self.pending_section.lock();
        let requested = pending.clone();
        *pending = SECTION_LAST.to_owned();
        if requested == "keys" {
            return SECTION_PROVIDERS.to_owned();
        }
        if matches!(requested.as_str(), SECTION_GENERAL | SECTION_RECOGNITION | SECTION_PROVIDERS | SECTION_HISTORY) {
            return requested;
        }
        let snapshot = self.runtime.snapshot();
        if snapshot.keys.is_empty() && snapshot.connections.is_empty() {
            return SECTION_PROVIDERS.to_owned();
        }
        SECTION_LAST.to_owned()
    }

    /// What the page draws for one draft: the running document's values, never
    /// a copy the shell could fall behind.
    fn view(
        &self,
        app: &AppHandle,
        draft: &SettingsDraft,
        selected_section: String,
    ) -> SettingsView {
        let snapshot = self.runtime.snapshot();
        // The typed list is read once, under the same rule the close decisions
        // use: the same answer decides what the page shows and whether a close
        // still has to ask about it.
        let reading = self.key_reading(draft, &snapshot);
        let hotkey_error = self.hotkey_error.lock().clone();
        let language = snapshot.settings.language;
        SettingsView {
            draft_id: draft.id,
            revision: draft.revision,
            runtime_revision: snapshot.revision,
            settings: snapshot.settings.clone(),
            provider: snapshot.settings.provider.clone(),
            providers: ProvidersView { gemini_available: !snapshot.keys.is_empty(), connections: Arc::clone(&snapshot.connections) },
            connection_languages: crate::dictation_language::connection_language_options(language),
            default_cleanup_instruction: i18n::render(language, &UiMessage::new(MessageId::ConnectionDefaultCleanupInstruction)),
            dirty: reading.changed || draft.connections_dirty,
            key_count: reading.count,
            keys_changed: reading.changed,
            key_error: reading.error,
            secrets_status: self.secrets_status().to_owned(),
            hotkey_error: diagnostic_text(&hotkey_error),
            hotkey_error_ui: hotkey_error,
            dictation_active: crate::phase_of(&crate::inner(app)).is_active(),
            partial_persistence: self.partial_persistence(),
            autostart_enabled: crate::autostart::state(),
            dictation_language_options: crate::dictation_language::DICTATION_LANGUAGES,
            selected_section,
        }
    }
}

/* -------------------------------------------------------------------------- */
/* Guards and the blocking worker                                             */
/* -------------------------------------------------------------------------- */

/// The page a settings command may be called from. Both halves are checked: the
/// window label, and the exact document URL — derived from the running dev URL,
/// without a query or a fragment — the settings window was really opened on.
pub(crate) fn check_window(window: &WebviewWindow) -> Result<(), SettingsUiError> {
    if crate::is_app_page(window, SETTINGS_LABEL, crate::SETTINGS_PAGE_PATH) {
        Ok(())
    } else {
        Err(SettingsUiError::forbidden())
    }
}

/// Runs one command body off the UI thread. The body takes locks, reads the
/// document and may touch the key container; the answer is the only thing that
/// comes back.
async fn run_blocking<T, F>(body: F) -> Result<T, SettingsUiError>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T, SettingsUiError> + Send + 'static,
{
    match tauri::async_runtime::spawn_blocking(body).await {
        Ok(result) => result,
        Err(_) => Err(SettingsUiError::new(
            "INTERNAL",
            UiMessage::new(MessageId::SettingsWorkerUnavailable),
        )),
    }
}

/// Refuses a command that would change the draft or the files once the shell
/// has begun to leave: an edit accepted after the quit decision could neither
/// be saved nor reported, and the exit path must not race a writer. Both
/// latches count — the ordinary closing one and the installer's monotone one,
/// which no refusal may ever clear.
fn ensure_running(state: &PreferencesState) -> Result<(), SettingsUiError> {
    if state.closing.load(Ordering::SeqCst) || state.installer_closing.load(Ordering::SeqCst) {
        return Err(SettingsUiError::new(
            "CLOSING",
            UiMessage::new(MessageId::SettingsClosing),
        ));
    }
    Ok(())
}

/* -------------------------------------------------------------------------- */
/* Command table: the draft                                                   */
/* -------------------------------------------------------------------------- */

/// Opens the window's draft, or answers with the live one. The window is
/// idempotent about it: a second open of a visible window never replaces a
/// draft the user is still editing, and a new draft is created only after the
/// previous one was closed.
#[tauri::command]
pub async fn settings_open(
    window: WebviewWindow,
    app: AppHandle,
) -> Result<SettingsView, SettingsUiError> {
    check_window(&window)?;
    run_blocking(move || open_blocking(&app)).await
}

fn open_blocking(app: &AppHandle) -> Result<SettingsView, SettingsUiError> {
    let state = app.state::<PreferencesState>();
    let view = {
        let mut slot = state.draft.lock();
        match slot.as_ref() {
            Some(draft) => state.view(app, draft, SECTION_LAST.to_owned()),
            None => {
                let section = state.section_for_new_draft();
                let id = state.next_id.fetch_add(1, Ordering::SeqCst);
                let draft = SettingsDraft::new(id);
                let view = state.view(app, &draft, section);
                *slot = Some(draft);
                view
            }
        }
    };
    // The page registers its listeners before it calls this command, so this is
    // the moment the shell may deliver what was waiting for a listener: a
    // section a tray activation asked for, or a close the user asked for while
    // the page was still loading. The call is outside the draft lock and the
    // shell does the emitting itself.
    crate::settings_ui_ready(app);
    Ok(view)
}

/// The slice of the general form the page may change. The chord is absent on
/// purpose: it is taken from the running configuration, so a window left open
/// across a chord change cannot put the old one back. The retired `compare_all`
/// is absent too - a payload that still carries it is read as an unknown field
/// and ignored. Every managed value the general section owns is part of the
/// page's contract: the command refuses a payload that omits the mute switch or
/// the chosen device instead of reading a value the page never sent as `false`
/// or as "system default".
#[derive(Deserialize)]
pub struct GeneralSettings {
    pub mode: String,
    /// Older callers may omit this field without changing the saved selection.
    #[serde(default, deserialize_with = "provider_choice")]
    pub provider: Option<String>,
    pub mute_during_recording: bool,
    /// Required retention choice; unsupported values are refused before saving.
    pub history_limit: u32,
    /// The chosen input device id, or `null` for the system default device.
    /// `null` is a value of the contract; an omitted field is refused.
    #[serde(deserialize_with = "input_device_choice")]
    pub input_device: Option<String>,
    /// The interface language this change asks for, in its lowercase wire
    /// spelling. Required: a payload that omits it is refused, so an old page
    /// can never write a language it never showed.
    pub language: Language,
    /// The dictation-language hints the page shows, in its order; `[]` is
    /// Auto-detect. Required like the other general values.
    pub dictation_languages: Vec<String>,
}

fn provider_choice<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Option<String>, D::Error> {
    String::deserialize(deserializer).map(Some)
}

/// Reads the general form's `input_device`: `null` is the system default
/// device, a string is the chosen id. The field has to be there - with the
/// custom reader serde treats it as required - so a payload that drops it is
/// refused rather than read as the system device, which would silently undo a
/// choice the user made.
fn input_device_choice<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    struct ChoiceVisitor;

    impl<'de> serde::de::Visitor<'de> for ChoiceVisitor {
        type Value = Option<String>;

        fn expecting(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            formatter.write_str("null or an input device id string")
        }

        fn visit_none<E>(self) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(None)
        }

        fn visit_unit<E>(self) -> Result<Self::Value, E>
        where
            E: serde::de::Error,
        {
            Ok(None)
        }

        fn visit_some<D>(self, deserializer: D) -> Result<Self::Value, D::Error>
        where
            D: serde::Deserializer<'de>,
        {
            String::deserialize(deserializer).map(Some)
        }
    }

    deserializer.deserialize_option(ChoiceVisitor)
}

/// The vocabulary field's text as the document will carry it: one term per
/// line, trimmed, without blank lines or exact repeats. A list longer than the
/// API accepts is refused with its count, never cut short.
fn usable_vocabulary(text: &str) -> Result<Arc<[String]>, SettingsUiError> {
    settings::vocabulary_from_text(text).map_err(|count| {
        SettingsUiError::field(
            "VOCABULARY_TOO_LARGE",
            UiMessage::new(MessageId::VocabularyTooLarge)
                .with_arg("count", serde_json::json!(count))
                .with_arg("max", serde_json::json!(settings::MAX_CUSTOM_VOCABULARY)),
            "custom_vocabulary",
        )
    })
}

/// The general form's dictation languages, checked with the rule the document
/// is read with: at most two different supported codes, in the page's order.
fn usable_dictation_languages(codes: Vec<String>) -> Result<Arc<[String]>, SettingsUiError> {
    if crate::dictation_language::is_valid_list(&codes) {
        return Ok(codes.into());
    }
    Err(SettingsUiError::field(
        "DICTATION_LANGUAGES_INVALID",
        UiMessage::new(MessageId::DictationLanguagesInvalid),
        "dictation_languages",
    ))
}

/// The general form's device, checked with the same rule the settings document
/// is read with: `None` is the system default device, and an id has to be one
/// `cpal::DeviceId` can parse back. A choice the next read would refuse can
/// never be written.
fn usable_input_device(device: Option<String>) -> Result<Option<String>, SettingsUiError> {
    match device {
        None => Ok(None),
        Some(id) => settings::usable_device_id(&id).map(Some).ok_or_else(|| {
            SettingsUiError::field(
                "INPUT_DEVICE_INVALID",
                UiMessage::new(MessageId::InputDeviceInvalid),
                "input_device",
            )
        }),
    }
}

/// Applies the general form at once. The revision the page worked on has to be
/// the current one, so an answer that raced a clear or a chord change is
/// refused instead of overwriting what came after it.
#[tauri::command]
pub async fn settings_update_general(
    window: WebviewWindow,
    app: AppHandle,
    draft_id: u64,
    revision: u64,
    settings: GeneralSettings,
) -> Result<SaveResult, SettingsUiError> {
    check_window(&window)?;
    let handle = app.clone();
    let result =
        run_blocking(move || update_general_blocking(&app, draft_id, revision, settings)).await?;
    Ok(crate::finish_ui_apply(&handle, result).await)
}

fn update_general_blocking(
    app: &AppHandle,
    draft_id: u64,
    revision: u64,
    request: GeneralSettings,
) -> Result<SaveResult, SettingsUiError> {
    let state = app.state::<PreferencesState>();
    let inner = crate::inner(app);
    // The same lock order every apply uses: a mode change is a write, and it
    // must not run beside a dictation that is pinning the configuration.
    let _session = inner.session.lock();
    ensure_running(&state)?;
    // The page's values are checked before anything is planned for the draft:
    // a device the document would refuse never reaches the draft, the files or
    // the runtime.
    let history_limit = request.history_limit;
    if !settings::HISTORY_LIMITS.contains(&history_limit) {
        return Err(SettingsUiError::new(
            "INVALID_HISTORY_LIMIT",
            UiMessage::new(MessageId::ConfigHistoryLimitRequirement),
        ));
    }
    let input_device = usable_input_device(request.input_device)?;
    let dictation_languages = usable_dictation_languages(request.dictation_languages)?;
    let snapshot = inner.runtime.snapshot();
    // What the limit was before this apply, so a lower one can be brought into
    // effect on the store the moment the document holds it.
    let previous_limit = snapshot.settings.history_limit;
    let planned = Settings {
        hotkey: snapshot.settings.hotkey.clone(),
        mode: request.mode,
        provider: request.provider.unwrap_or_else(|| snapshot.settings.provider.clone()),
        mute_during_recording: request.mute_during_recording,
        history_limit,
        input_device,
        language: request.language,
        custom_vocabulary: Arc::clone(&snapshot.settings.custom_vocabulary),
        dictation_languages,
    };
    let mut slot = state.draft.lock();
    let draft = slot.as_mut().ok_or_else(SettingsUiError::stale_draft)?;
    if draft.id != draft_id || draft.revision != revision {
        return Err(SettingsUiError::stale_draft());
    }
    let result = apply_locked(app, &state, draft, planned, ApplyScope::General, false)?;
    // A lower limit deletes recordings the user can still see, so the store is
    // brought down to it as soon as the new document is in effect; the pruning
    // itself is what tells the settings window the list has moved.
    if history_limit < previous_limit {
        crate::history::prune_to_limit(app);
    }
    Ok(result)
}

/* -------------------------------------------------------------------------- */
/* Command table: input devices                                               */
/* -------------------------------------------------------------------------- */

/// The input devices the host offers, for the general form's picker. This is
/// the only command that reads hardware, it is reachable only from the settings
/// window, and it is never served over HTTP. The saved choice is not written
/// here: a device that is gone shows up as an entry the page marks unavailable,
/// and the document keeps the id until the user picks another one.
#[tauri::command]
pub async fn settings_list_input_devices(
    window: WebviewWindow,
    app: AppHandle,
) -> Result<Vec<InputDeviceView>, SettingsUiError> {
    check_window(&window)?;
    run_blocking(move || list_input_devices(&app)).await
}

/// Reads the host's input devices for the settings window. A quit that has
/// already closed over the shell refuses the read instead of handing a window a
/// list it can no longer act on.
fn list_input_devices(app: &AppHandle) -> Result<Vec<InputDeviceView>, SettingsUiError> {
    let state = app.state::<PreferencesState>();
    ensure_running(&state)?;
    let host = cpal::default_host();
    let default_id = host
        .default_input_device()
        .and_then(|device| device.id().ok())
        .map(|id| id.to_string());
    let devices = host.input_devices().map_err(|_| list_failure())?;
    let mut enumerated = Vec::new();
    for device in devices {
        let id = device.id().map_err(|_| list_failure())?.to_string();
        let name = device
            .description()
            .map_err(|_| list_failure())?
            .name()
            .to_owned();
        enumerated.push((id, name));
    }
    Ok(describe_input_devices(enumerated, default_id.as_deref()))
}

/// A fixed failure for an enumeration the host refused. The operating system's
/// own text may name endpoints, so it never reaches the page.
fn list_failure() -> SettingsUiError {
    SettingsUiError::new(
        "INPUT_DEVICES_UNAVAILABLE",
        UiMessage::new(MessageId::InputDevicesUnavailable),
    )
}

/// Turns enumerated `(id, name)` pairs into the window's list: the default
/// device is flagged by id, and the list is sorted by display name with the id
/// as a tie-breaker, so two devices that share a name keep both entries in one
/// deterministic order instead of one overwriting the other. An empty
/// enumeration is an empty list, not a failure.
fn describe_input_devices(
    devices: Vec<(String, String)>,
    default_id: Option<&str>,
) -> Vec<InputDeviceView> {
    let mut listed: Vec<InputDeviceView> = devices
        .into_iter()
        .map(|(id, name)| InputDeviceView {
            is_default: default_id == Some(id.as_str()),
            id,
            name,
        })
        .collect();
    listed.sort_by(|a, b| a.name.cmp(&b.name).then_with(|| a.id.cmp(&b.id)));
    listed
}

/// Applies the chord the page typed into its hotkey field: validates the text
/// against the document's own grammar, registers the chord with its gate still
/// closed, writes the document and reads it back, and only then publishes the
/// runtime revision and opens the new gate. The mode, the mute switch and the
/// key list are the running ones, never a page's copy; a typed key draft is
/// neither applied nor cleared, and the launcher slot is repaired even when the
/// chord is the one that is already saved.
#[tauri::command]
pub async fn settings_update_hotkey(
    window: WebviewWindow,
    app: AppHandle,
    draft_id: u64,
    revision: u64,
    hotkey: String,
) -> Result<SaveResult, SettingsUiError> {
    check_window(&window)?;
    run_blocking(move || update_hotkey_blocking(&app, draft_id, revision, hotkey)).await
}

fn update_hotkey_blocking(
    app: &AppHandle,
    draft_id: u64,
    revision: u64,
    hotkey: String,
) -> Result<SaveResult, SettingsUiError> {
    let state = app.state::<PreferencesState>();
    let inner = crate::inner(app);
    // The same lock order every apply uses: a chord change is a write, and it
    // must not run beside a dictation that is pinning the configuration.
    let _session = inner.session.lock();
    ensure_running(&state)?;
    let snapshot = inner.runtime.snapshot();
    let planned = Settings { hotkey, ..snapshot.settings.clone() };
    let mut slot = state.draft.lock();
    let draft = slot.as_mut().ok_or_else(SettingsUiError::stale_draft)?;
    if draft.id != draft_id || draft.revision != revision {
        return Err(SettingsUiError::stale_draft());
    }
    apply_locked(app, &state, draft, planned, ApplyScope::Hotkey, false)
}

/// Applies the text the page typed into its vocabulary field: normalizes and
/// checks it before anything is planned, writes the document and reads it
/// back, and publishes the runtime revision the next recording resolves. Every
/// other value is the running one. A dictation already under way keeps its
/// pinned snapshot, so the change is served during a take.
#[tauri::command]
pub async fn settings_update_vocabulary(
    window: WebviewWindow,
    app: AppHandle,
    draft_id: u64,
    revision: u64,
    text: String,
) -> Result<SaveResult, SettingsUiError> {
    check_window(&window)?;
    run_blocking(move || update_vocabulary_blocking(&app, draft_id, revision, &text)).await
}

fn update_vocabulary_blocking(
    app: &AppHandle,
    draft_id: u64,
    revision: u64,
    text: &str,
) -> Result<SaveResult, SettingsUiError> {
    let state = app.state::<PreferencesState>();
    let inner = crate::inner(app);
    let _session = inner.session.lock();
    ensure_running(&state)?;
    let custom_vocabulary = usable_vocabulary(text)?;
    let snapshot = inner.runtime.snapshot();
    let planned = Settings {
        custom_vocabulary,
        ..snapshot.settings.clone()
    };
    let mut slot = state.draft.lock();
    let draft = slot.as_mut().ok_or_else(SettingsUiError::stale_draft)?;
    if draft.id != draft_id || draft.revision != revision {
        return Err(SettingsUiError::stale_draft());
    }
    apply_locked(app, &state, draft, planned, ApplyScope::Vocabulary, false)
}

/// Turns this executable's launch-at-logon registration on or off. The change
/// is immediate and lives only in the current user's registry: no settings
/// document is written, and the answer is the fresh view the page should
/// render. The revision the page worked on has to be the current one, so an
/// answer that raced another change cannot move the registration of a draft the
/// page no longer shows.
#[tauri::command]
pub async fn settings_set_autostart(
    window: WebviewWindow,
    app: AppHandle,
    draft_id: u64,
    revision: u64,
    enabled: bool,
) -> Result<SettingsView, SettingsUiError> {
    check_window(&window)?;
    run_blocking(move || set_autostart_blocking(&app, draft_id, revision, enabled)).await
}

fn set_autostart_blocking(
    app: &AppHandle,
    draft_id: u64,
    revision: u64,
    enabled: bool,
) -> Result<SettingsView, SettingsUiError> {
    let state = app.state::<PreferencesState>();
    let inner = crate::inner(app);
    // The same lock order every apply uses: the write must not run beside a
    // dictation that is pinning the configuration.
    let _session = inner.session.lock();
    ensure_running(&state)?;
    let mut slot = state.draft.lock();
    let draft = slot.as_mut().ok_or_else(SettingsUiError::stale_draft)?;
    if draft.id != draft_id || draft.revision != revision {
        return Err(SettingsUiError::stale_draft());
    }
    // The registry is written before the draft revision moves, so a refusal
    // leaves the draft and its revision exactly as they were.
    let changed = crate::autostart::set_enabled(enabled).map_err(autostart_error)?;
    if changed {
        draft.revision += 1;
    }
    Ok(state.view(app, draft, SECTION_LAST.to_owned()))
}

/// Maps a launch-at-logon failure to the fixed text the page shows. The
/// registry's own text may name a path, so it never reaches the page.
fn autostart_error(error: crate::autostart::AutostartError) -> SettingsUiError {
    match error {
        crate::autostart::AutostartError::Unavailable => {
            SettingsUiError::new("AUTOSTART_UNAVAILABLE", UiMessage::new(MessageId::AutostartUnavailable))
        }
        crate::autostart::AutostartError::Failed => {
            SettingsUiError::new("AUTOSTART_FAILED", UiMessage::new(MessageId::AutostartFailed))
        }
    }
}

/// Records whether the settings window's chord field holds the keyboard.
///
/// The page reports when the field gains or loses the focus, when its window
/// comes back in front and when it goes away. Every report carries the identity
/// of the document that sent it — read from the shell with a handshake before
/// the first report — and a number of its own, so two fire-and-forget reports
/// that arrive in either order can only ever write the newer state, and a
/// signal that was still in flight when the page reloaded cannot move the field
/// of the document that replaced it. The command answers with that identity:
/// it is what the page tags its following reports with.
///
/// The flag only gates a new take, so a release is always taken. A signal that
/// arrives late — after the window was hidden or destroyed — has to be able to
/// clear it, and a report of a window that is not visible can only release:
/// nothing off screen holds a keyboard, and a stale `true` must not silence the
/// launcher it no longer owns.
#[tauri::command]
pub async fn settings_hotkey_capture(
    window: WebviewWindow,
    app: AppHandle,
    document: u64,
    sequence: u64,
    active: bool,
) -> Result<u64, SettingsUiError> {
    check_window(&window)?;
    // Read before any lock of the report stream: the window getter talks to the
    // main thread, and no lock may be held while it does. The stream itself is
    // guarded by its own leaf lock, not the session lock — the window's events
    // run on the main thread a save worker may be waiting for while it holds
    // the session lock.
    let visible = window.is_visible().unwrap_or(false);
    let inner = crate::inner(&app);
    Ok(crate::record_hotkey_field_report(
        &inner, document, sequence, active, visible,
    ))
}

/// Takes the replacement key list from the page, exactly as typed. The text is
/// moved into a zeroizing buffer at once; an unusable list stays in the draft
/// so the user can repair it, and the view reports the line it failed on.
#[tauri::command]
pub async fn settings_set_keys(
    window: WebviewWindow,
    app: AppHandle,
    draft_id: u64,
    revision: u64,
    text: String,
) -> Result<SettingsView, SettingsUiError> {
    // The text is a key list before anything else is decided about it, so even
    // a refused command clears it from memory.
    let text = Zeroizing::new(text);
    check_window(&window)?;
    run_blocking(move || set_keys_blocking(&app, draft_id, revision, text)).await
}

fn set_keys_blocking(
    app: &AppHandle,
    draft_id: u64,
    revision: u64,
    text: Zeroizing<String>,
) -> Result<SettingsView, SettingsUiError> {
    let state = app.state::<PreferencesState>();
    let mut slot = state.draft.lock();
    ensure_running(&state)?;
    let draft = slot.as_mut().ok_or_else(SettingsUiError::stale_draft)?;
    if draft.id != draft_id || draft.revision != revision {
        return Err(SettingsUiError::stale_draft());
    }
    // An empty edit is not a clear: clearing has its own confirmation.
    if !text.trim().is_empty() {
        draft.clear_confirmed = false;
    }
    draft.raw_keys = Some(text);
    draft.revision += 1;
    Ok(state.view(app, draft, SECTION_LAST.to_owned()))
}

/// Reveals the full key list - the draft's replacement if it has one, otherwise
/// the saved one. This is the only command that returns key values, and it
/// answers the key section alone. A store that cannot be decrypted is refused
/// rather than shown as an empty list.
#[tauri::command]
pub async fn settings_reveal_keys(
    window: WebviewWindow,
    app: AppHandle,
    draft_id: u64,
) -> Result<String, SettingsUiError> {
    check_window(&window)?;
    run_blocking(move || reveal_keys_blocking(&app, draft_id)).await
}

fn reveal_keys_blocking(app: &AppHandle, draft_id: u64) -> Result<String, SettingsUiError> {
    let state = app.state::<PreferencesState>();
    let draft_keys = {
        let slot = state.draft.lock();
        let draft = slot.as_ref().ok_or_else(SettingsUiError::stale_draft)?;
        if draft.id != draft_id {
            return Err(SettingsUiError::stale_draft());
        }
        draft
            .raw_keys
            .as_deref()
            .map(|text| Zeroizing::new(text.to_owned()))
    };
    if let Some(raw) = draft_keys {
        // The only copy that leaves this module is the answer itself, which the
        // page asked for by name.
        return Ok(raw.as_str().to_owned());
    }
    if state.secrets_status() == "unavailable" {
        return Err(SettingsUiError::new(
            "SECRETS_UNAVAILABLE",
            UiMessage::new(MessageId::SecretsUnavailable),
        ));
    }
    // An apply that could not be rolled back may have left the container
    // holding something the runtime is not using; until the next apply
    // reconciles them, the list in effect is the only true answer to "which
    // keys are saved".
    let keys: Vec<Arc<SecretKey>> = if state.secrets_reconciliation_owed() {
        state.runtime.snapshot().keys.keys().to_vec()
    } else {
        match secrets::load_secret_store(&state.secrets_path) {
            Ok(store) => store.keys.keys().to_vec(),
            Err(error) if error.is_missing() => Vec::new(),
            Err(_) => {
                return Err(SettingsUiError::new(
                    "SECRETS_UNAVAILABLE",
                    UiMessage::new(MessageId::SecretsUnavailable),
                ));
            }
        }
    };
    let capacity =
        keys.iter().map(|key| key.as_str().len()).sum::<usize>() + keys.len().saturating_sub(1);
    let mut text = Zeroizing::new(String::with_capacity(capacity));
    for (index, key) in keys.iter().enumerate() {
        if index > 0 {
            text.push('\n');
        }
        text.push_str(key.as_str());
    }
    Ok(text.as_str().to_owned())
}

/// Clears the draft's key list, but only against the confirmation that turns
/// dictation off until new keys are applied. The saved list is untouched until
/// the draft is applied.
#[tauri::command]
pub async fn settings_clear_keys(
    window: WebviewWindow,
    app: AppHandle,
    draft_id: u64,
    confirmed: bool,
) -> Result<SettingsView, SettingsUiError> {
    check_window(&window)?;
    run_blocking(move || clear_keys_blocking(&app, draft_id, confirmed)).await
}

fn clear_keys_blocking(
    app: &AppHandle,
    draft_id: u64,
    confirmed: bool,
) -> Result<SettingsView, SettingsUiError> {
    if !confirmed {
        return Err(SettingsUiError::confirm_required(UiMessage::new(
            MessageId::ConfirmClearKeys,
        )));
    }
    let state = app.state::<PreferencesState>();
    let mut slot = state.draft.lock();
    ensure_running(&state)?;
    let draft = slot.as_mut().ok_or_else(SettingsUiError::stale_draft)?;
    if draft.id != draft_id {
        return Err(SettingsUiError::stale_draft());
    }
    draft.raw_keys = Some(Zeroizing::new(String::new()));
    draft.clear_confirmed = true;
    draft.revision += 1;
    Ok(state.view(app, draft, SECTION_LAST.to_owned()))
}

/// Closes the window. A key list that really differs from the saved one is not
/// thrown away by a close that did not say so: viewing the saved keys, or
/// retyping them, never blocks a close. The close is one transition: the draft
/// is taken out of the state before the decision is made, so no command can
/// slip in between.
#[tauri::command]
pub async fn settings_close(
    window: WebviewWindow,
    app: AppHandle,
    draft_id: u64,
    discard: bool,
    for_quit: bool,
) -> Result<(), SettingsUiError> {
    check_window(&window)?;
    run_blocking(move || close_blocking(&app, draft_id, discard, for_quit)).await
}

fn close_blocking(
    app: &AppHandle,
    draft_id: u64,
    discard: bool,
    for_quit: bool,
) -> Result<(), SettingsUiError> {
    let state = app.state::<PreferencesState>();
    {
        // One critical section: the draft is only taken out when the close is
        // really going through, so a concurrent open cannot create a second
        // draft behind a refusal.
        let mut slot = state.draft.lock();
        let draft = slot.as_ref().ok_or_else(SettingsUiError::stale_draft)?;
        if draft.id != draft_id {
            return Err(SettingsUiError::stale_draft());
        }
        if state.providers_need_decision(draft) && !discard {
            return Err(SettingsUiError::new(
                "UNSAVED_CHANGES",
                UiMessage::new(MessageId::ConnectionUnsavedProviders),
            ));
        }
        slot.take();
    }
    if !for_quit {
        // A close hides the window. A quit leaves it visible until the native
        // action really leaves, so a refusal can still put its warning in front
        // of the user instead of into a hidden WebView.
        crate::request_settings(app, "close");
    }
    Ok(())
}

/// The window's two actions: opening the comparison window, and leaving the
/// application. Neither bypasses the draft: leaving refuses an unapplied key
/// draft, and an apply that could not be rolled back needs its own
/// acknowledgement.
#[tauri::command]
pub async fn settings_action(
    window: WebviewWindow,
    app: AppHandle,
    action: String,
    acknowledged_partial: Option<bool>,
) -> Result<(), SettingsUiError> {
    check_window(&window)?;
    run_blocking(move || action_blocking(&app, action, acknowledged_partial)).await
}

fn action_blocking(
    app: &AppHandle,
    action: String,
    acknowledged_partial: Option<bool>,
) -> Result<(), SettingsUiError> {
    let acknowledged = acknowledged_partial.unwrap_or(false);
    match action.as_str() {
        "lab" => {
            crate::open_lab(app);
            Ok(())
        }
        "quit" => quit_guarded(app, acknowledged),
        _ => Err(SettingsUiError::field(
            "INVALID_ACTION",
            UiMessage::new(MessageId::UnknownAction),
            "action",
        )),
    }
}

/// The one way the shell leaves, whichever side asked for it.
///
/// The decision is taken under the same locks an apply uses: the latch goes up
/// first, the session lock is the barrier that waits for an apply that is
/// already running, and the key draft and a pending partial persistence are read
/// while it is held. Nothing can start an apply after this point, so the answer
/// cannot go stale.
///
/// The latch has exactly one owner: the call that takes it is the only one that
/// may clear it again on a refusal. A second quit that arrives meanwhile is
/// refused instead, because two callers clearing each other's latch would open a
/// window between a validation and the exit it approved.
fn quit_guarded(app: &AppHandle, acknowledged: bool) -> Result<(), SettingsUiError> {
    let state = app.state::<PreferencesState>();
    if state
        .closing
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err(SettingsUiError::new(
            "CLOSING",
            UiMessage::new(MessageId::QuitInProgress),
        ));
    }
    {
        let inner = crate::inner(app);
        let _session = inner.session.lock();
        let unsaved_providers = {
            let slot = state.draft.lock();
            slot.as_ref()
                .is_some_and(|draft| state.providers_need_decision(draft))
        };
        if unsaved_providers {
            state.closing.store(false, Ordering::SeqCst);
            // The window is asked back before the refusal is answered: a quit
            // that comes from outside the window must not leave its answer with
            // no visible window to show it in.
            crate::request_settings(app, "last");
            return Err(SettingsUiError::new(
                "UNSAVED_CHANGES",
                UiMessage::new(MessageId::ConnectionUnsavedProviders),
            ));
        }
        if state.partial_persistence() && !acknowledged {
            state.closing.store(false, Ordering::SeqCst);
            crate::request_settings(app, "last");
            return Err(SettingsUiError::new(
                "SAVE_PARTIAL",
                UiMessage::new(MessageId::SavePartial),
            ));
        }
    }
    // The latch stays up across the gap, and the session lock is released before
    // the exit path takes it itself; the latch is what keeps an apply out of the
    // window between the two.
    crate::quit_from_settings(app);
    Ok(())
}

/// Leaves the application from outside the settings window: the tray's "Выход".
///
/// A window or a key draft that exists is always sent through the page, because
/// the page may hold text the native draft has not seen yet - a draft with no
/// unapplied change of its own still owes the page that chance. Only a shell
/// with no draft at all and nothing owed to the disk leaves immediately, through
/// the same barrier the command uses.
pub(crate) fn request_quit(app: &AppHandle) {
    let state = app.state::<PreferencesState>();
    {
        let inner = crate::inner(app);
        // The same lock order every apply uses: the session first, then the
        // draft. Nothing can create a draft or start an apply under this read.
        let _session = inner.session.lock();
        if state.draft.lock().is_some() || state.partial_persistence() {
            drop(_session);
            crate::request_settings_quit(app);
            return;
        }
    }
    if let Err(error) = quit_guarded(app, false) {
        eprintln!("speechek: quit refused: {error}");
    }
}

/// The two latch writes of an exit the installer asked for, in one step: the
/// ordinary closing latch and the installer's own monotone companion go up
/// before the exit does anything else, because every command that could write
/// has to see them from the first moment.
fn installer_quit_latch(state: &PreferencesState) {
    state.installer_closing.store(true, Ordering::SeqCst);
    state.closing.store(true, Ordering::SeqCst);
}

/// Latches the installer's exit and then waits for the session lock, in that
/// order: an apply that already runs finishes under the lock — the same barrier
/// every writer takes — while one that arrives after the latch is refused by
/// [`ensure_running`] instead of queueing behind this wait. The caller holds
/// the returned guard for the whole bounded cleanup.
fn installer_exit_guard<'a>(
    state: &PreferencesState,
    inner: &'a crate::Inner,
) -> parking_lot::MutexGuard<'a, ()> {
    installer_quit_latch(state);
    inner.session.lock()
}

/// Leaves the application on the installer's request.
///
/// This is not [`request_quit`]: the installer has already confirmed that an
/// unapplied draft and an unfinished hand-over may be lost, and it waits with a
/// deadline of its own. So this path shows no window, asks no page, keeps no
/// draft and never waits on a capture that may be winding down; it latches the
/// shell first (nothing can write after that), waits for an apply that is
/// already running — the session lock is the same barrier every writer takes —
/// cancels whatever dictation exists without waiting for its renderer or its
/// driver, drops the draft in the same session-then-draft order every writer
/// uses, and only then requests the exit.
///
/// Monotonic on purpose: a late interactive quit may refuse and clear its own
/// latch, but never the installer's, so no apply can slip in behind this
/// decision. A repeated request is idempotent beyond repeating the same
/// bounded cleanup; it still reaches the exit even when the tray already took
/// the other latch.
pub(crate) fn request_installer_quit(app: &AppHandle) {
    let state = app.state::<PreferencesState>();
    let inner = crate::inner(app);
    installer_quit_latch(&state);
    inner.installer_quit.store(true, Ordering::SeqCst);
    inner.shutdown.store(true, Ordering::SeqCst);
    {
        // The latch above is up before this lock is even attempted: an apply
        // that is already running finishes under the lock, while one that
        // arrives later is refused by the latch instead of queueing here.
        let _session = installer_exit_guard(&state, &inner);
        crate::installer_exit_cleanup(app, &inner);
        // The unapplied draft goes in the order every writer reads it: session
        // first, draft second. It is discarded, not offered back — the
        // installer's warning already named this loss, and no second modal is
        // shown for it. `partial` is deliberately not cleared: a failure that
        // could not be rolled back is a fact about the files, not about the
        // window, and this exit must not claim it was reconciled.
        *state.draft.lock() = None;
    }
    app.exit(0);
}

/* -------------------------------------------------------------------------- */
/* Command table: the key check                                               */
/* -------------------------------------------------------------------------- */

/// Checks the draft's keys against the service, one at a time. Nothing is
/// saved and the rotation is not touched: the snapshot is taken from the draft
/// and each key is asked about exactly once, with the draft's identity checked
/// again before every request, so an answer that arrives after the list moved
/// on is dropped instead of reported.
#[tauri::command]
pub async fn settings_check_keys(
    window: WebviewWindow,
    app: AppHandle,
    draft_id: u64,
    revision: u64,
) -> Result<KeyCheckReport, SettingsUiError> {
    check_window(&window)?;
    let state = app.state::<PreferencesState>();
    if state.check_busy.swap(true, Ordering::SeqCst) {
        return Err(SettingsUiError::new(
            "CHECK_IN_PROGRESS",
            UiMessage::new(MessageId::KeyCheckInProgress),
        ));
    }
    let _ticket = CheckTicket(&state.check_busy);

    let keys = check_keys(&state, draft_id, revision)?;
    let mut results = Vec::with_capacity(keys.len());
    for (key, line) in keys {
        // The list may have been edited, cleared, saved or closed while earlier
        // checks were in flight; those answers are no longer about this draft.
        if !draft_matches(&state, draft_id, revision) {
            return Ok(stale_report(draft_id, revision));
        }
        let (status, ui) = match state.provider.check_key(key.as_ref()).await {
            KeyCheckOutcome::Ok => ("ok", UiMessage::new(MessageId::KeyCheckOk)),
            KeyCheckOutcome::Denied => ("denied", UiMessage::new(MessageId::KeyCheckDenied)),
            KeyCheckOutcome::Indeterminate(reason) => ("indeterminate", reason.ui()),
        };
        let message = i18n::render(Language::En, &ui).into_owned();
        results.push(KeyCheckEntry {
            line: line as u64,
            status: status.to_owned(),
            message,
            ui,
        });
    }
    if !draft_matches(&state, draft_id, revision) {
        return Ok(stale_report(draft_id, revision));
    }
    Ok(KeyCheckReport {
        draft_id,
        revision,
        stale: false,
        results,
    })
}

/// Holds the one-check-at-a-time marker for as long as the check runs and
/// releases it on every path out, including an early return and a panic-free
/// drop.
struct CheckTicket<'a>(&'a AtomicBool);

impl Drop for CheckTicket<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

fn stale_report(draft_id: u64, revision: u64) -> KeyCheckReport {
    KeyCheckReport {
        draft_id,
        revision,
        stale: true,
        results: Vec::new(),
    }
}

/// The keys this draft would be checked against: the typed list when it has
/// one, otherwise the saved ring. The physical lines travel with the keys, so a
/// result points at the line the page shows. An unreadable container is an
/// error rather than an empty list.
fn check_keys(
    state: &PreferencesState,
    draft_id: u64,
    revision: u64,
) -> Result<Vec<(Arc<SecretKey>, usize)>, SettingsUiError> {
    let slot = state.draft.lock();
    let draft = slot.as_ref().ok_or_else(SettingsUiError::stale_draft)?;
    if draft.id != draft_id || draft.revision != revision {
        return Err(SettingsUiError::stale_draft());
    }
    match draft.raw_keys.as_deref() {
        Some(raw) => {
            let normalized = secrets::normalize_key_text(raw).map_err(|error| {
                SettingsUiError::line("KEY_LIST_INVALID", error.ui(), error.line() as u64)
            })?;
            Ok(normalized
                .keys()
                .iter()
                .cloned()
                .zip(normalized.lines().iter().copied())
                .collect())
        }
        None => {
            if state.secrets_status() == "unavailable" {
                return Err(SettingsUiError::new(
                    "SECRETS_UNAVAILABLE",
                    UiMessage::new(MessageId::SecretsUnavailable),
                ));
            }
            // The saved list is compact by construction, so its lines are the
            // positions the container holds.
            let snapshot = state.runtime.snapshot();
            Ok(snapshot
                .keys
                .keys()
                .iter()
                .cloned()
                .enumerate()
                .map(|(index, key)| (key, index + 1))
                .collect())
        }
    }
}

/// Whether the draft the caller names is still the one the state holds, on the
/// revision the check started with.
fn draft_matches(state: &PreferencesState, draft_id: u64, revision: u64) -> bool {
    let slot = state.draft.lock();
    slot.as_ref()
        .is_some_and(|draft| draft.id == draft_id && draft.revision == revision)
}

/* -------------------------------------------------------------------------- */
/* Command table: applying configuration                                        */
/* -------------------------------------------------------------------------- */

/// Applies the page's key list: validates it, writes the container, reads it
/// back, and publishes exactly one runtime revision. Only this explicit apply
/// can change the keys; the general form never applies a list.
#[tauri::command]
pub async fn settings_apply_keys(
    window: WebviewWindow,
    app: AppHandle,
    draft_id: u64,
    revision: u64,
    confirmed_replace: bool,
) -> Result<SaveResult, SettingsUiError> {
    check_window(&window)?;
    run_blocking(move || apply_keys_blocking(&app, draft_id, revision, confirmed_replace)).await
}

fn apply_keys_blocking(
    app: &AppHandle,
    draft_id: u64,
    revision: u64,
    confirmed_replace: bool,
) -> Result<SaveResult, SettingsUiError> {
    let state = app.state::<PreferencesState>();
    let inner = crate::inner(app);
    // The apply runs with the session lock held: a dictation that starts while
    // the key ring is being replaced would pin the very list this apply is
    // about to publish.
    let _session = inner.session.lock();
    // The quit path takes this same lock to read the draft, and latches the
    // state before it lets go again: an apply that was already waiting here
    // must not write after that decision.
    ensure_running(&state)?;
    let snapshot = inner.runtime.snapshot();
    let mut slot = state.draft.lock();
    let draft = slot.as_mut().ok_or_else(SettingsUiError::stale_draft)?;
    if draft.id != draft_id || draft.revision != revision {
        return Err(SettingsUiError::stale_draft());
    }
    apply_locked(
        app,
        &state,
        draft,
        snapshot.settings.clone(),
        ApplyScope::Keys,
        confirmed_replace,
    )
}

fn card_error(error: CardError) -> SettingsUiError {
    SettingsUiError::field("INVALID_CONNECTION", UiMessage::new(error.message), error.field)
}

fn find_connection<'a>(snapshot: &'a RuntimeSnapshot, id: &str) -> Result<&'a Arc<Connection>, SettingsUiError> {
    if !secrets::valid_connection_id(id) {
        return Err(card_error(CardError::new("id", MessageId::ConnectionIdInvalid)));
    }
    snapshot.connections.iter().find(|entry| entry.id == id).ok_or_else(|| {
        SettingsUiError::new("CONNECTION_NOT_FOUND", UiMessage::new(MessageId::ConnectionNotFound))
    })
}

fn validate_provider_choice(snapshot: &RuntimeSnapshot, provider: &str) -> Result<(), SettingsUiError> {
    if !settings::valid_provider(provider) {
        return Err(SettingsUiError::field("INVALID_PROVIDER", UiMessage::new(MessageId::ConnectionProviderRequirement), "provider"));
    }
    if provider != snapshot.settings.provider && !(if provider == "gemini" {
        !snapshot.keys.is_empty()
    } else {
        snapshot.connection(provider).is_some()
    }) {
        return Err(SettingsUiError::field("PROVIDER_UNAVAILABLE", UiMessage::new(MessageId::ConnectionProviderUnavailable), "provider"));
    }
    Ok(())
}

fn replace_confirmation(connection: bool) -> SettingsUiError {
    SettingsUiError::confirm_required(UiMessage::new(if connection {
        MessageId::ConnectionConfirmReplace
    } else {
        MessageId::ConfirmReplaceKeys
    }))
}

fn preserve_key_rotation(current: &Arc<KeyRing>, keys: Vec<Arc<SecretKey>>) -> Arc<KeyRing> {
    if secrets::list_equal(current.keys(), &keys) {
        Arc::clone(current)
    } else {
        Arc::new(KeyRing::new(keys))
    }
}

fn random_hex<const N: usize>() -> Result<String, SettingsUiError> {
    use std::fmt::Write as _;
    use windows::Win32::Security::Cryptography::{BCryptGenRandom, BCRYPT_USE_SYSTEM_PREFERRED_RNG};
    let mut bytes = [0u8; N];
    // SAFETY: this borrows an initialized output buffer for the synchronous
    // system RNG; the system-preferred mode requires no algorithm handle.
    // https://learn.microsoft.com/en-us/windows/win32/api/bcrypt/nf-bcrypt-bcryptgenrandom
    unsafe { BCryptGenRandom(None, &mut bytes, BCRYPT_USE_SYSTEM_PREFERRED_RNG) }
        .ok().map_err(|_| SettingsUiError::new("CONNECTION_ID_FAILED", UiMessage::new(MessageId::ConnectionIdFailed)))?;
    let mut value = String::with_capacity(2 * N);
    for byte in bytes {
        let _ = write!(value, "{byte:02x}");
    }
    Ok(value)
}

fn new_connection_id(applied: &[Arc<Connection>]) -> Result<String, SettingsUiError> {
    loop {
        let id = random_hex::<6>()?;
        if !applied.iter().any(|entry| entry.id == id) {
            return Ok(id);
        }
    }
}

enum ConnectionCredential {
    New(SecretKey),
    Saved(Arc<Connection>),
}

impl ConnectionCredential {
    fn as_str(&self) -> &str {
        match self {
            Self::New(key) => key.as_str(),
            Self::Saved(connection) => connection.key.as_str(),
        }
    }

    fn into_key(self) -> SecretKey {
        match self {
            Self::New(key) => key,
            Self::Saved(connection) => SecretKey::new(connection.key.as_str().to_owned()),
        }
    }
}

/// The same origin check guards every use of a saved connection key. A bare
/// confirmation without a matching challenge does not approve any new origin.
fn connection_credential(
    draft: &mut SettingsDraft,
    saved: Option<&Arc<Connection>>,
    key: Option<Zeroizing<String>>,
    origin: Origin,
    confirm: bool,
) -> Result<ConnectionCredential, SettingsUiError> {
    if let Some(key) = key {
        secrets::validate_connection_key(&key).map_err(card_error)?;
        return Ok(ConnectionCredential::New(SecretKey::from_zeroizing(key)));
    }
    let saved = saved.ok_or_else(|| card_error(CardError::new("key", MessageId::ConnectionKeyInvalid)))?;
    if saved.transcription_url.origin() != origin {
        let host = origin.to_string();
        let entry = draft.origin_confirmations.entry((saved.id.clone(), origin));
        use std::collections::hash_map::Entry;
        match entry {
            Entry::Occupied(mut permission) if confirm || *permission.get() => {
                permission.insert(true);
            }
            Entry::Occupied(_) => return Err(origin_confirmation(&saved.name, host)),
            Entry::Vacant(pending) => {
                pending.insert(false);
                return Err(origin_confirmation(&saved.name, host));
            }
        }
    }
    Ok(ConnectionCredential::Saved(Arc::clone(saved)))
}

fn origin_confirmation(name: &str, host: String) -> SettingsUiError {
    SettingsUiError {
        name: Some(name.to_owned()),
        host: Some(host.clone()),
        ..SettingsUiError::confirm_required(UiMessage::new(MessageId::ConnectionConfirmOrigin)
            .with_arg("name", name.into())
            .with_arg("host", host.into()))
    }
}

#[derive(Serialize)]
pub struct ConnectionApplied {
    id: String,
    view: SettingsView,
}

#[derive(Serialize)]
pub struct ConnectionDeleted {
    view: SettingsView,
}

#[tauri::command]
pub async fn settings_apply_connection(
    window: WebviewWindow,
    app: AppHandle,
    id: Option<String>,
    card: ConnectionCard,
    key: Option<String>,
    confirm: bool,
    replace_token: Option<String>,
) -> Result<ConnectionApplied, SettingsUiError> {
    let key = key.map(Zeroizing::new);
    check_window(&window)?;
    let handle = app.clone();
    let (id, result) = run_blocking(move || {
        let state = app.state::<PreferencesState>();
        let inner = crate::inner(&app);
        let _session = inner.session.lock();
        let mut slot = state.draft.lock();
        ensure_running(&state)?;
        let draft = slot.as_mut().ok_or_else(SettingsUiError::stale_draft)?;
        let snapshot = inner.runtime.snapshot();
        let challenge = draft.vault_replacement.take();
        let existing = id.is_some();
        let (connection, connections) = plan_connection_apply(&snapshot, draft, id, card, key, confirm)?;
        let attempt = ConnectionApply {
            existing,
            connection: &connection,
            token: replace_token.as_deref(),
            challenge: challenge.as_ref(),
        };
        let result = apply_locked(
            &app, &state, draft, snapshot.settings.clone(),
            ApplyScope::Connections(&connections, Some(attempt)), false,
        )?;
        Ok((connection.id.clone(), result))
    }).await?;
    let result = crate::finish_ui_apply(&handle, result).await;
    Ok(ConnectionApplied { id, view: result.view })
}

fn plan_connection_apply(
    snapshot: &RuntimeSnapshot,
    draft: &mut SettingsDraft,
    id: Option<String>,
    card: ConnectionCard,
    key: Option<Zeroizing<String>>,
    confirm: bool,
) -> Result<(Arc<Connection>, Arc<[Arc<Connection>]>), SettingsUiError> {
    let saved = id.as_deref().map(|id| find_connection(snapshot, id)).transpose()?;
    let endpoints = card.endpoints().map_err(card_error)?;
    let credential = connection_credential(draft, saved, key, endpoints.transcription.origin(), confirm)?;
    let mut connection = card.validate(id.unwrap_or_default(), credential.into_key(), endpoints, &snapshot.connections)
        .map_err(card_error)?;
    if connection.id.is_empty() {
        connection.id = new_connection_id(&snapshot.connections)?;
    }
    let mut connections = snapshot.connections.to_vec();
    let connection = Arc::new(connection);
    if let Some(entry) = connections.iter_mut().find(|entry| entry.id == connection.id) {
        *entry = Arc::clone(&connection);
    } else {
        connections.push(Arc::clone(&connection));
    }
    Ok((connection, connections.into()))
}

fn plan_connection_deletion(snapshot: &RuntimeSnapshot, id: &str) -> Result<(Settings, Arc<[Arc<Connection>]>), SettingsUiError> {
    find_connection(snapshot, id)?;
    let connections = snapshot.connections.iter().filter(|entry| entry.id != id).cloned().collect();
    let mut planned = snapshot.settings.clone();
    if planned.provider.strip_prefix("conn:") == Some(id) {
        planned.provider = "gemini".to_owned();
    }
    Ok((planned, connections))
}

#[tauri::command]
pub async fn settings_delete_connection(
    window: WebviewWindow,
    app: AppHandle,
    id: String,
) -> Result<ConnectionDeleted, SettingsUiError> {
    check_window(&window)?;
    let handle = app.clone();
    let result = run_blocking(move || {
        let state = app.state::<PreferencesState>();
        let inner = crate::inner(&app);
        let _session = inner.session.lock();
        let mut slot = state.draft.lock();
        ensure_running(&state)?;
        let draft = slot.as_mut().ok_or_else(SettingsUiError::stale_draft)?;
        let snapshot = inner.runtime.snapshot();
        let (planned, connections) = plan_connection_deletion(&snapshot, &id)?;
        let result = apply_locked(&app, &state, draft, planned, ApplyScope::Connections(&connections, None), false)?;
        draft.origin_confirmations.retain(|(approved_id, _), _| approved_id != &id);
        Ok(result)
    }).await?;
    Ok(ConnectionDeleted { view: crate::finish_ui_apply(&handle, result).await.view })
}

struct ModelsRequest {
    endpoint: openai::Endpoint,
    credential: ConnectionCredential,
    snapshot: Arc<RuntimeSnapshot>,
}

impl ModelsRequest {
    async fn fetch(
        self,
        connections: &crate::backend::OpenAiRuntime,
    ) -> Result<Result<Vec<openai::ModelEntry>, TransportError>, SettingsUiError> {
        // Discovery shares admission with recognition but does not serialize
        // on the origin lock: it can run alongside transcription on this host.
        let _permit = connections.try_admit().map_err(|error| SettingsUiError::new(error.code, error.ui))?;
        let key = self.credential.as_str();
        let mut models = match openai::list_models(&connections.client, &self.endpoint, key).await {
            Ok(models) => models,
            Err(error) => return Ok(Err(error)),
        };
        let stored_keys = crate::backend::snapshot_keys(&self.snapshot);
        let echoes_key = |text: &str| text.contains(key) || stored_keys.clone().any(|key| text.contains(key));
        // A server can echo credentials in any field. Omit those IDs and
        // strip those labels before the response reaches the renderer.
        models.retain_mut(|model| {
            if echoes_key(&model.id) {
                return false;
            }
            for label in [&mut model.kind, &mut model.subtype] {
                if label.as_deref().is_some_and(echoes_key) {
                    *label = None;
                }
            }
            true
        });
        Ok(Ok(models))
    }
}

/// Resolves the ephemeral draft with the exact same key/origin boundary as
/// apply. No draft lock is held while a model request is in flight.
fn prepare_models(
    state: &PreferencesState,
    id: Option<&str>,
    card: &ConnectionCard,
    key: Option<Zeroizing<String>>,
    confirm: bool,
) -> Result<ModelsRequest, SettingsUiError> {
    let mut slot = state.draft.lock();
    ensure_running(state)?;
    let draft = slot.as_mut().ok_or_else(SettingsUiError::stale_draft)?;
    let snapshot = state.runtime.snapshot();
    let saved = id.map(|id| find_connection(&snapshot, id)).transpose()?;
    let endpoints = card.endpoints().map_err(card_error)?;
    let models = endpoints.models.ok_or_else(|| card_error(CardError::new("models_url", MessageId::ConnectionUrlInvalid)))?;
    let credential = connection_credential(draft, saved, key, endpoints.transcription.origin(), confirm)?;
    Ok(ModelsRequest { endpoint: models, credential, snapshot })
}

#[derive(Serialize)]
pub struct ConnectionCheck {
    status: &'static str,
    missing: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    category: Option<UiMessage>,
}

#[tauri::command]
pub async fn settings_check_connection(
    window: WebviewWindow,
    app: AppHandle,
    id: Option<String>,
    card: ConnectionCard,
    key: Option<String>,
    confirm: bool,
) -> Result<ConnectionCheck, SettingsUiError> {
    let key = key.map(Zeroizing::new);
    check_window(&window)?;
    let (card, models) = models_for_draft(&app, id, card, key, confirm).await?;
    Ok(connection_check(card, models))
}

fn connection_check(card: ConnectionCard, models: Result<Vec<openai::ModelEntry>, TransportError>) -> ConnectionCheck {
    let mut missing = Vec::new();
    let mut category = None;
    let status = match models {
        Ok(models) => {
            let contains_id = |id: &str| models.binary_search_by(|model| model.id.as_str().cmp(id)).is_ok();
            if !contains_id(&card.model) {
                missing.push(card.model);
            }
            if card.cleanup.enabled && !contains_id(&card.cleanup.model) && !missing.contains(&card.cleanup.model) {
                missing.push(card.cleanup.model);
            }
            if missing.is_empty() { "ok" } else { "model_missing" }
        }
        Err(TransportError::Key) => "denied",
        Err(TransportError::Access) => "forbidden",
        Err(error) => {
            category = Some(crate::backend::upstream_error(error, "OpenAI", false).ui);
            "failed"
        }
    };
    ConnectionCheck { status, missing, category }
}

#[derive(Serialize)]
pub struct ConnectionModels {
    models: Vec<openai::ModelEntry>,
}

#[tauri::command]
pub async fn settings_list_connection_models(
    window: WebviewWindow,
    app: AppHandle,
    id: Option<String>,
    card: ConnectionCard,
    key: Option<String>,
    confirm: bool,
) -> Result<ConnectionModels, SettingsUiError> {
    let key = key.map(Zeroizing::new);
    check_window(&window)?;
    let (_, models) = models_for_draft(&app, id, card, key, confirm).await?;
    let models = models.map_err(|_| {
        SettingsUiError::new("MODELS_UNAVAILABLE", UiMessage::new(MessageId::ConnectionModelsUnavailable))
    })?;
    Ok(ConnectionModels { models })
}

async fn models_for_draft(
    app: &AppHandle,
    id: Option<String>,
    card: ConnectionCard,
    key: Option<Zeroizing<String>>,
    confirm: bool,
) -> Result<(ConnectionCard, Result<Vec<openai::ModelEntry>, TransportError>), SettingsUiError> {
    let handle = app.clone();
    let (card, request) = run_blocking(move || {
        let state = handle.state::<PreferencesState>();
        let request = prepare_models(&state, id.as_deref(), &card, key, confirm)?;
        Ok((card, request))
    }).await?;
    let connections = app.state::<crate::backend::OpenAiRuntime>();
    let models = request.fetch(&connections).await?;
    Ok((card, models))
}

pub struct RevealedConnectionKey(Arc<Connection>);

impl Serialize for RevealedConnectionKey {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap as _;
        let mut map = serializer.serialize_map(Some(1))?;
        map.serialize_entry("key", self.0.key.as_str())?;
        map.end()
    }
}

#[tauri::command]
pub async fn settings_reveal_connection_key(
    window: WebviewWindow,
    app: AppHandle,
    id: String,
) -> Result<RevealedConnectionKey, SettingsUiError> {
    check_window(&window)?;
    run_blocking(move || {
        let state = app.state::<PreferencesState>();
        let slot = state.draft.lock();
        ensure_running(&state)?;
        slot.as_ref().ok_or_else(SettingsUiError::stale_draft)?;
        let snapshot = state.runtime.snapshot();
        Ok(RevealedConnectionKey(Arc::clone(find_connection(&snapshot, &id)?)))
    }).await
}

#[tauri::command]
pub async fn settings_set_connections_dirty(
    window: WebviewWindow,
    app: AppHandle,
    dirty: bool,
) -> Result<(), SettingsUiError> {
    check_window(&window)?;
    run_blocking(move || {
        let state = app.state::<PreferencesState>();
        let mut slot = state.draft.lock();
        ensure_running(&state)?;
        slot.as_mut().ok_or_else(SettingsUiError::stale_draft)?.connections_dirty = dirty;
        Ok(())
    }).await
}

/// The configuration one scope is about to apply: each scope owns its slice and
/// takes every other value from the running revision, never from a page that
/// may have gone stale. The chord is validated here as well, because a chord
/// that only the hotkey scope may change still has to be one the grammar can
/// express.
///
/// The chosen device is an ordinary value of this rule: a general change
/// carries it from the page, while a chord or key change keeps the one that is
/// running, so no other form can silently undo the microphone the user chose.
fn planned_for_scope(
    scope: ApplyScope<'_>,
    planned: Settings,
    snapshot: &Settings,
    config_path: &Path,
) -> Result<Settings, SettingsUiError> {
    Ok(match scope {
        ApplyScope::General => {
            let switching_provider = planned.provider != snapshot.provider;
            Settings {
                hotkey: snapshot.hotkey.clone(),
                mode: if switching_provider { snapshot.mode.clone() } else { planned.mode },
                provider: planned.provider,
                mute_during_recording: planned.mute_during_recording,
                history_limit: planned.history_limit,
                input_device: planned.input_device,
                language: planned.language,
                custom_vocabulary: Arc::clone(&snapshot.custom_vocabulary),
                dictation_languages: if switching_provider { Arc::clone(&snapshot.dictation_languages) } else { planned.dictation_languages },
            }
        },
        ApplyScope::Keys => snapshot.clone(),
        ApplyScope::Connections(..) => Settings { provider: planned.provider, ..snapshot.clone() },
        ApplyScope::Vocabulary => Settings {
            custom_vocabulary: planned.custom_vocabulary,
            ..snapshot.clone()
        },
        ApplyScope::Hotkey => Settings {
            hotkey: settings::validate_hotkey(&planned.hotkey, config_path).map_err(|_| {
                SettingsUiError::field(
                    "HOTKEY_INVALID",
                    UiMessage::new(MessageId::HotkeyInvalid),
                    "hotkey",
                )
            })?,
            ..snapshot.clone()
        },
    })
}

/// The one writer: applies one scope of the configuration - validates what that
/// scope owns against the running revision, writes the key container and then
/// the settings document, reads both back, and publishes exactly one runtime
/// revision. A failure that could not be rolled back becomes
/// `partial_persistence` rather than a silent half-state.
///
/// The caller holds the session lock and the draft lock, so a dictation cannot
/// start, no other writer can interleave, and the chord a hotkey change is
/// replacing cannot be given away underneath it.
fn apply_locked(
    app: &AppHandle,
    state: &PreferencesState,
    draft: &mut SettingsDraft,
    planned: Settings,
    scope: ApplyScope<'_>,
    confirmed_replace: bool,
) -> Result<SaveResult, SettingsUiError> {
    ensure_running(state)?;
    let inner = crate::inner(app);
    let snapshot = inner.runtime.snapshot();

    // Everything that can be decided without touching anything is decided here:
    // the mode, the chord grammar, the key list, and the confirmations a
    // destructive step needs. Each scope owns one slice and takes the rest from
    // the running revision, never from a page that may have gone stale.
    let planned = planned_for_scope(scope, planned, &snapshot.settings, &state.config_path)?;
    if matches!(scope, ApplyScope::General) {
        validate_provider_choice(&snapshot, &planned.provider)?;
    }
    if !MODES.contains(&planned.mode.as_str()) {
        return Err(SettingsUiError::field(
            "INVALID_MODE",
            UiMessage::new(MessageId::InvalidMode),
            "mode",
        ));
    }

    // Whether the wanted chord still has to be registered. A chord is compared
    // by what it registers, not by how it is spelled, so choosing the running
    // chord again is not work - unless the launcher slot is empty, which a
    // hotkey change is allowed to repair even for the same key. A mode or key
    // change never touches the chord, so it never takes this path.
    let registration_needed =
        matches!(scope, ApplyScope::Hotkey) && !crate::settings_hotkey_is_current(app, &planned.hotkey);
    // A chord change is refused whole while a dictation is running: nothing is
    // half-applied and the take keeps the configuration it started with. Every
    // other scope - a mode, a key list, a close - is served during a take.
    if registration_needed && crate::phase_of(&inner).is_active() {
        return Err(SettingsUiError::new(
            "DICTATION_ACTIVE",
            UiMessage::new(MessageId::DictationActive),
        ));
    }

    let (previous_vault, reconcile_secrets) = {
        let partial = state.partial.lock();
        match partial.as_ref() {
            // The before-image belongs to the container role: an obligation that
            // does not owe the container carries none, so a settings-only
            // failure cannot hand this transaction a container state it never
            // observed.
            Some(flag) => (flag.vault_before.clone(), flag.secrets),
            None => (None, false),
        }
    };
    let plan = plan_container(&snapshot, draft, scope, state.secrets_unreadable(),
        &previous_vault, reconcile_secrets, confirmed_replace)?;

    // No disk write, registration or reconciliation is needed for an ordinary
    // setting that already matches the running configuration.
    let same_config = planned == snapshot.settings
        || (matches!(scope, ApplyScope::Hotkey)
            && !registration_needed
            && planned.mode == snapshot.settings.mode
            && planned.mute_during_recording == snapshot.settings.mute_during_recording);
    if !plan.writes_container()
        && !state.partial_persistence()
        && same_config
        && !registration_needed
    {
        let view = state.view(app, draft, SECTION_LAST.to_owned());
        return Ok(SaveResult {
            view,
            applied: true,
            warning: None,
            warning_ui: None,
        });
    }

    // The document is read and patched, and the container encoded, before
    // anything is written. Each failure is one of this module's fixed lines:
    // the library's own text names paths and property names, and the window
    // shows neither.
    let before_settings = settings::read_settings_text(&state.config_path, MessageId::SettingsFileRole)
        .map_err(|_| {
            SettingsUiError::new(
                "SAVE_FAILED",
                UiMessage::new(MessageId::SaveReadFailed),
            )
        })?;
    let patched = settings::patch_settings_document(&before_settings, &planned)
        .map_err(|_| {
            SettingsUiError::new(
                "SAVE_FAILED",
                UiMessage::new(MessageId::SaveDocumentUnmanaged),
            )
        })?;
    let mut secrets_unreadable = state.secrets_unreadable();
    let before_container = if plan.writes_container() {
        match secrets::read_secret_container(&state.secrets_path) {
            Ok(bytes) => Some(guard_vault_write(
                &state.secrets_path, bytes, draft, scope, &mut secrets_unreadable,
                reconcile_secrets, confirmed_replace,
            )?),
            Err(error) if error.is_missing() => {
                reject_unused_replacement_token(scope)?;
                secrets_unreadable = false;
                None
            }
            Err(_) => {
                return Err(SettingsUiError::new(
                    "SAVE_FAILED",
                    UiMessage::new(MessageId::SaveKeysReadFailed),
                ));
            }
        }
    } else {
        None
    };
    let new_container = plan.encode()?;
    let undo = PersistUndo {
        settings_before: before_settings.into_bytes(),
        vault_before: before_container,
        settings_replaced: false,
        secrets_replaced: false,
    };

    // A free candidate is registered only now, after every decision has been
    // made and before the first write: a chord another program owns leaves the
    // current registration, the files and the draft exactly as they were. Only
    // a hotkey change registers anything; a mode or key change leaves the
    // launcher exactly as it is, including one that could not start.
    let mut candidate = match scope {
        ApplyScope::Hotkey => crate::prepare_settings_hotkey(app, &planned.hotkey)?,
        _ => None,
    };

    // The file transaction itself: container first, then the document, both
    // read back, and only the roles that were really written put back on a
    // failure. It takes no shell, so the regression tests drive it directly.
    let writes = FileWrites {
        settings: patched,
        container: new_container,
    };
    let context = FileContext {
        config_path: &state.config_path,
        secrets_path: &state.secrets_path,
        previous_vault: previous_vault.as_ref(),
        secrets_unreadable,
    };
    let outcome = match transact_files(&context, &writes, &plan, &planned, undo) {
        Ok(outcome) => outcome,
        Err(failure) => return Err(abandon_save(app, &state, failure, candidate.take())),
    };
    let store_state = if outcome.container_verified {
        Some(SecretsState::Ready)
    } else {
        match &plan {
            KeyPlan::RestoreOpaque(_) => Some(SecretsState::Unavailable),
            KeyPlan::RestoreAbsent => Some(SecretsState::Missing),
            _ => None,
        }
    };
    // One publish, after both files are known good. The same Gemini key list
    // holds on to the old Arc and the cursor any pinned take is still using.
    let (keys, connections) = match plan {
        KeyPlan::Replace(keys, connections) => (preserve_key_rotation(&snapshot.keys, keys), connections),
        _ => (Arc::clone(&snapshot.keys), Arc::clone(&snapshot.connections)),
    };
    let revision = snapshot.revision + 1;
    inner.runtime.publish(Arc::new(RuntimeSnapshot {
        settings: planned,
        keys,
        connections,
        revision,
    }));

    // The runtime is on the new revision; only now may the old chord go.
    let mut warning = crate::commit_settings_hotkey(app, candidate.take());

    // The store's state is now a fact about the file that was just verified.
    if let Some(store_state) = store_state {
        *state.secrets.lock() = store_state;
    }
    // Only the key scope consumes the page's draft; a mode or chord change
    // leaves whatever the page typed exactly where it was.
    if matches!(scope, ApplyScope::Keys) {
        draft.raw_keys = None;
        draft.clear_confirmed = false;
    }
    draft.revision += 1;
    // Whatever a previous apply owed the disk has been rewritten and read back.
    *state.partial.lock() = None;

    let view = state.view(app, draft, SECTION_LAST.to_owned());
    let event = SettingsChanged {
        hotkey: view.settings.hotkey.clone(),
        language: view.settings.language,
        revision: view.runtime_revision,
    };
    // The caller's draft lock is still held here, and the events are queued to
    // the windows' webviews rather than dispatched from this thread: a listener
    // cannot re-enter a settings command under this lock. A window that is not
    // there has nothing to miss - its creation reads the current snapshot - so
    // only a window that exists and cannot be reached is a warning.
    let mut propagation_failed = false;
    for label in [SETTINGS_LABEL, crate::LAB_LABEL, crate::OVERLAY_LABEL] {
        if app.get_webview_window(label).is_none() {
            continue;
        }
        if let Err(error) = app.emit_to(label, EVENT_SETTINGS_CHANGED, &event) {
            eprintln!("speechek: cannot reach the {label} window about new settings: {error}.");
            propagation_failed = true;
        }
    }
    if propagation_failed {
        warning = combined_warning(
            warning,
            Some(UiMessage::new(MessageId::UiPropagationFailed)),
        );
    }
    Ok(SaveResult {
        view,
        applied: true,
        warning: diagnostic_text(&warning),
        warning_ui: warning,
    })
}

/// Check the exact bytes that the transaction will keep as its before-image.
/// A connection's origin acknowledgement never flows into this decision.
fn guard_vault_write(
    path: &Path,
    before: Vec<u8>,
    draft: &mut SettingsDraft,
    scope: ApplyScope<'_>,
    unreadable: &mut bool,
    reconcile: bool,
    gemini_confirmed: bool,
) -> Result<Vec<u8>, SettingsUiError> {
    if let ApplyScope::Connections(_, attempt) = scope {
        if secrets::decode_container(path, &before).is_ok() {
            reject_unused_replacement_token(scope)?;
            *unreadable = false;
            return Ok(before);
        }
        *unreadable = true;
        let attempt = attempt.ok_or_else(|| SettingsUiError::new(
            "SECRETS_UNAVAILABLE", UiMessage::new(MessageId::SecretsUnavailable),
        ))?;
        let accepted = attempt.challenge.is_some_and(|challenge| {
            attempt.token == Some(challenge.token.as_str())
                && challenge.revision == draft.revision
                && challenge.existing == attempt.existing
                && (!attempt.existing || challenge.connection.id == attempt.connection.id)
                && challenge.connection.card() == attempt.connection.card()
                && challenge.connection.key.as_str() == attempt.connection.key.as_str()
                && challenge.before == before
        });
        if accepted {
            return Ok(before);
        }
        let token = random_hex::<16>()?;
        draft.vault_replacement = Some(VaultReplacement {
            token: token.clone(), revision: draft.revision, existing: attempt.existing,
            connection: Arc::clone(attempt.connection), before,
        });
        return Err(SettingsUiError { confirmation_token: Some(token), ..replace_confirmation(true) });
    }
    if !reconcile && !*unreadable {
        *unreadable = secrets::decode_container(path, &before).is_err();
        if *unreadable && !gemini_confirmed {
            return Err(replace_confirmation(false));
        }
    }
    Ok(before)
}

/// A confirmed recovery is not authority to replace a different, usable
/// vault or to recreate one that disappeared since the confirmation prompt.
fn reject_unused_replacement_token(scope: ApplyScope<'_>) -> Result<(), SettingsUiError> {
    if matches!(scope, ApplyScope::Connections(_, Some(attempt)) if attempt.token.is_some()) {
        return Err(SettingsUiError::stale_draft());
    }
    Ok(())
}

/// Selects the complete vault for an apply; only the Gemini scope reads the key draft.
fn plan_container(
    snapshot: &RuntimeSnapshot,
    draft: &SettingsDraft,
    scope: ApplyScope<'_>,
    unreadable: bool,
    previous_vault: &Option<VaultBefore>,
    reconcile: bool,
    confirmed_replace: bool,
) -> Result<KeyPlan, SettingsUiError> {
    let repair = || repair_plan(previous_vault, snapshot.keys.keys().to_vec(), Arc::clone(&snapshot.connections));
    Ok(match scope {
        ApplyScope::Keys => {
            let typed_keys = draft.raw_keys.as_deref().map(|raw| {
                secrets::normalize_key_text(raw).map_err(|error| SettingsUiError::line(
                    "KEY_LIST_INVALID", error.ui(), error.line() as u64,
                ))
            }).transpose()?;
            if unreadable {
                if typed_keys.is_none() {
                    return if reconcile { Ok(repair()) } else {
                        Err(SettingsUiError::new("SECRETS_UNAVAILABLE", UiMessage::new(MessageId::SecretsUnavailable)))
                    };
                }
                if !confirmed_replace {
                    return Err(replace_confirmation(false));
                }
            }
            let keys = typed_keys.as_ref().map_or_else(|| snapshot.keys.keys(), |typed| typed.keys());
            if keys.is_empty() && !snapshot.keys.is_empty() && !(draft.clear_confirmed || confirmed_replace) {
                return Err(SettingsUiError::confirm_required(UiMessage::new(MessageId::ConfirmClearKeys)));
            }
            KeyPlan::Replace(keys.to_vec(), Arc::clone(&snapshot.connections))
        }
        ApplyScope::Connections(connections, _) => {
            KeyPlan::Replace(snapshot.keys.keys().to_vec(), Arc::clone(connections))
        }
        _ if reconcile => repair(),
        _ => KeyPlan::Keep,
    })
}

/// The container write a reconciliation owes the running ring: the list has to
/// end up on disk as the ring says, but a container that could not be read may
/// only be put back exactly as it was.
fn repair_plan(before: &Option<VaultBefore>, ring: Vec<Arc<SecretKey>>, connections: Arc<[Arc<Connection>]>) -> KeyPlan {
    match before {
        Some(VaultBefore::Absent) => KeyPlan::RestoreAbsent,
        Some(VaultBefore::Opaque(bytes)) => KeyPlan::RestoreOpaque(bytes.clone()),
        Some(VaultBefore::Usable) | None => KeyPlan::Replace(ring, connections),
    }
}

/// Gives up an apply that could not finish: the transaction has already put
/// back what it could, and what it could not becomes the state's problem.
///
/// An obligation that was already recorded stays recorded until an apply reads
/// the role back, so a failure that happened before the reconciliation ran does
/// not look like a repair.
fn abandon_save(
    app: &AppHandle,
    state: &PreferencesState,
    failure: FileFailure,
    candidate: Option<crate::RegisteredHotkey>,
) -> SettingsUiError {
    let chord = crate::rollback_settings_hotkey(app, candidate);
    let base = match failure.obligation {
        Some(_) => UiMessage::new(MessageId::SavePartial),
        None => failure.kind.ui(),
    };
    let ui = match chord {
        Some(chord) => combined_warning(Some(base), Some(chord))
            .expect("two causes always combine into one warning"),
        None => base,
    };
    let Some(obligation) = failure.obligation else {
        return SettingsUiError::new("SAVE_FAILED", ui);
    };
    // What an earlier failed apply owed is still owed: this transaction did not
    // read those roles back, whatever it managed to put back itself.
    let mut slot = state.partial.lock();
    let merged = fold_obligation(slot.as_ref(), obligation);
    *slot = Some(merged);
    SettingsUiError::new("SAVE_PARTIAL", ui)
}

/* -------------------------------------------------------------------------- */
/* The file transaction                                                       */
/* -------------------------------------------------------------------------- */

/// The two files an apply owns, and what it knew about them before it started.
struct FileContext<'a> {
    config_path: &'a Path,
    secrets_path: &'a Path,
    /// The container state a previous, unresolved failure left behind.
    previous_vault: Option<&'a VaultBefore>,
    /// Whether the container could not be read before this transaction.
    secrets_unreadable: bool,
}

/// Everything a transaction will write, already encoded.
struct FileWrites {
    /// The document to publish.
    settings: String,
    /// The container role: `Some(Some(bytes))` writes those bytes,
    /// `Some(None)` removes the container, `None` leaves it alone.
    container: Option<Option<Vec<u8>>>,
}

/// What the files hold once the transaction is over.
#[derive(Debug)]
struct FileOutcome {
    /// The container was written and read back as the list that was intended.
    container_verified: bool,
}

/// Why a transaction stopped, in the wording the window uses. The library's own
/// text names paths and the operating system's reason; the page gets neither, so
/// every failure is reported as one of these fixed categories.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FileFailureKind {
    /// The key container could not be written.
    ContainerWrite,
    /// The container could not be removed.
    ContainerRemove,
    /// The settings document could not be written.
    DocumentWrite,
    /// The container is not the one that was written.
    ContainerVerify,
    /// The document is not the one that was written.
    DocumentVerify,
}

impl FileFailureKind {
    /// The reason as a catalog descriptor. No path, no key and no system
    /// message: the window only needs to know which half of the apply failed
    /// and that the previous configuration is still in effect.
    fn ui(self) -> UiMessage {
        UiMessage::new(match self {
            FileFailureKind::ContainerWrite => MessageId::FileContainerWrite,
            FileFailureKind::ContainerRemove => MessageId::FileContainerRemove,
            FileFailureKind::DocumentWrite => MessageId::FileDocumentWrite,
            FileFailureKind::ContainerVerify => MessageId::FileContainerVerify,
            FileFailureKind::DocumentVerify => MessageId::FileDocumentVerify,
        })
    }
}

/// Why a transaction stopped. `obligation` is `None` when both files hold
/// exactly what they held before; otherwise it is what the next apply has to
/// reconcile.
#[derive(Debug)]
struct FileFailure {
    kind: FileFailureKind,
    obligation: Option<PartialPersistence>,
}

/// The file half of an apply: the container first, then the document, both read
/// back, and only the roles that were really written put back when anything
/// fails.
///
/// This is the whole transaction, and it takes no shell: [`apply_locked`] is
/// only its caller, and the regression tests drive it with real files, real
/// DPAPI and a temporary directory of their own.
fn transact_files(
    context: &FileContext<'_>,
    writes: &FileWrites,
    plan: &KeyPlan,
    planned: &Settings,
    mut undo: PersistUndo,
) -> Result<FileOutcome, FileFailure> {
    // A crash between the two writes leaves a document that explains the list
    // it names, so the container goes first.
    match &writes.container {
        Some(Some(bytes)) => match settings::atomic_replace(context.secrets_path, bytes, true) {
            Ok(()) => undo.secrets_replaced = true,
            Err(error) => {
                undo.secrets_replaced = error.replaced();
                return Err(failed_files(
                    context,
                    &undo,
                    FileFailureKind::ContainerWrite,
                ));
            }
        },
        Some(None) => {
            // A reconciliation owes the disk the absence of a container.
            match std::fs::remove_file(context.secrets_path) {
                Ok(()) => undo.secrets_replaced = true,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(_) => {
                    return Err(failed_files(
                        context,
                        &undo,
                        FileFailureKind::ContainerRemove,
                    ))
                }
            }
        }
        None => {}
    }
    match settings::atomic_replace(context.config_path, writes.settings.as_bytes(), false) {
        Ok(()) => {
            undo.settings_replaced = true;
        }
        Err(error) => {
            undo.settings_replaced = error.replaced();
            return Err(failed_files(context, &undo, FileFailureKind::DocumentWrite));
        }
    }

    // Both files are read back before anything believes them, and only the
    // roles this transaction wrote are read at all.
    let container_verified = match plan {
        KeyPlan::Keep => false,
        KeyPlan::RestoreAbsent => {
            if context.secrets_path.exists() {
                return Err(failed_files(
                    context,
                    &undo,
                    FileFailureKind::ContainerVerify,
                ));
            }
            false
        }
        KeyPlan::RestoreOpaque(bytes) => {
            let current = std::fs::read(context.secrets_path).unwrap_or_default();
            if current != *bytes {
                return Err(failed_files(
                    context,
                    &undo,
                    FileFailureKind::ContainerVerify,
                ));
            }
            false
        }
        KeyPlan::Replace(keys, connections) => match secrets::load_secret_store(context.secrets_path) {
            Ok(store) if secrets::list_equal(store.keys.keys(), keys)
                && secrets::connections_equal(&store.connections, connections) => true,
            _ => {
                return Err(failed_files(
                    context,
                    &undo,
                    FileFailureKind::ContainerVerify,
                ));
            }
        },
    };
    if undo.settings_replaced {
        match settings::read_settings_document(context.config_path, MessageId::SettingsFileRole) {
            Ok(saved) if saved == *planned => {}
            _ => {
                return Err(failed_files(
                    context,
                    &undo,
                    FileFailureKind::DocumentVerify,
                ));
            }
        }
    }
    Ok(FileOutcome { container_verified })
}

/// Rolls a stopped transaction back and describes what is left of it: `None`
/// when both files hold exactly what they held before this transaction ran.
fn failed_files(
    context: &FileContext<'_>,
    undo: &PersistUndo,
    kind: FileFailureKind,
) -> FileFailure {
    let (settings_ok, secrets_ok) =
        rollback_writes(context.config_path, context.secrets_path, undo);
    if settings_ok && secrets_ok {
        return FileFailure {
            kind,
            obligation: None,
        };
    }
    // Only a role that is really owed gets a before-image, and it comes from
    // whoever really saw the container: the obligation this transaction
    // inherited, or - when this failure is the first one to owe the container -
    // this transaction's own undo. An apply that never wrote the container has
    // no before-image to lend.
    let vault_before = if secrets_ok {
        None
    } else {
        Some(match context.previous_vault {
            Some(previous) => previous.clone(),
            None => match undo.vault_before.as_deref() {
                Some(bytes) if context.secrets_unreadable => VaultBefore::Opaque(bytes.to_vec()),
                Some(_) => VaultBefore::Usable,
                None => VaultBefore::Absent,
            },
        })
    };
    FileFailure {
        kind,
        obligation: Some(PartialPersistence {
            settings: !settings_ok,
            secrets: !secrets_ok,
            vault_before,
        }),
    }
}

/// Folds a new obligation into the one already recorded.
///
/// The before-image of the container is the one the *first* unresolved failure
/// that owed the container recorded, and a later failure's own bytes only say
/// what that unfinished write left behind - so they are taken only when the
/// recorded obligation did not owe the container at all. Keeping the first one
/// is also what makes an unreadable container restorable to the bytes it had
/// before anything was written to it.
fn fold_obligation(
    prior: Option<&PartialPersistence>,
    obligation: PartialPersistence,
) -> PartialPersistence {
    let mut settings = obligation.settings;
    let mut secrets = obligation.secrets;
    let mut vault_before = obligation.vault_before;
    if let Some(prior) = prior {
        settings |= prior.settings;
        if prior.secrets {
            vault_before = prior.vault_before.clone();
        }
        secrets |= prior.secrets;
    }
    PartialPersistence {
        settings,
        secrets,
        vault_before,
    }
}

/// Puts back only the roles this transaction replaced, in the opposite order. A
/// role whose write reported no replacement is left alone - and not even read,
/// because a destination that cannot be read is still one this transaction never
/// wrote.
fn rollback_writes(config_path: &Path, secrets_path: &Path, undo: &PersistUndo) -> (bool, bool) {
    let settings_ok = restore_role(
        config_path,
        &undo.settings_before,
        false,
        undo.settings_replaced,
    );
    let secrets_ok = match undo.vault_before.as_deref() {
        Some(bytes) => restore_role(secrets_path, bytes, true, undo.secrets_replaced),
        None => remove_role(secrets_path, undo.secrets_replaced),
    };
    (settings_ok, secrets_ok)
}

/// Puts one file back to `before` when this transaction replaced it, and reports
/// whether the file now holds the previous bytes.
///
/// `replaced` is the writer's own answer and the only thing consulted:
/// `atomic_replace` reports true exactly when the destination was already
/// replaced - including the case where its access list failed its check after
/// the move - and false when nothing was written at all, whether the write never
/// started or the destination was locked or unreadable. A destination is
/// therefore never *read* to guess whether it was touched: a file that cannot be
/// read is a file this transaction did not write, and the previous bytes it
/// still holds are the previous bytes.
///
/// A restore that fails is a failure the next apply has to reconcile, so a role
/// this transaction could not put back - or could not prove it put back - is
/// never reported as clean.
fn restore_role(path: &Path, before: &[u8], secret: bool, replaced: bool) -> bool {
    if !replaced {
        return true;
    }
    settings::atomic_replace(path, before, secret).is_ok()
}

/// Removes a container this apply created where there was none before.
fn remove_role(path: &Path, replaced: bool) -> bool {
    if !replaced {
        return true;
    }
    match std::fs::remove_file(path) {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(_) => false,
    }
}

/* -------------------------------------------------------------------------- */
/* Tests                                                                      */
/* -------------------------------------------------------------------------- */

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, File};
    use std::os::windows::fs::OpenOptionsExt as _;

    use crate::i18n::Language;

    /// A directory of its own for one test, removed with everything in it. The
    /// user's `%APPDATA%` is never touched.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "speechek-preferences-{name}-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::SeqCst)
            ));
            fs::create_dir_all(&path).expect("a scratch directory");
            Self(path)
        }

        fn config(&self) -> PathBuf {
            self.0.join("settings.json")
        }

        fn secrets(&self) -> PathBuf {
            self.0.join("secrets.bin")
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    /// A document with the byte order mark, a comment and CRLF, the way a
    /// hand-edited file may look, still carrying the retired root `compare_all`
    /// that the next save has to migrate away, so the patch runs on a real
    /// document.
    fn document(mode: &str) -> String {
        format!(
            "\u{feff}{{\r\n  // режим\r\n  \"hotkey\": \"F2\",\r\n  \"mode\": \"{mode}\",\r\n  \"compare_all\": false\r\n}}\r\n"
        )
    }

    fn settings_of(mode: &str) -> Settings {
        Settings {
            hotkey: "F2".to_owned(),
            mode: mode.to_owned(),
            provider: "gemini".to_owned(),
            mute_during_recording: false,
            history_limit: settings::DEFAULT_HISTORY_LIMIT,
            input_device: None,
            language: Language::En,
            custom_vocabulary: Arc::default(),
            dictation_languages: Arc::default(),
        }
    }

    fn fake_keys(list: &str) -> Vec<Arc<SecretKey>> {
        secrets::normalize_key_text(list)
            .expect("a valid fake list")
            .keys()
            .to_vec()
    }

    /// A real container for a list of fake credentials, sealed for this user.
    fn container_of(list: &str) -> Vec<u8> {
        secrets::encode_secret_store(&fake_keys(list), &[]).expect("a container")
    }

    /// The undo record a transaction gets from the bytes on disk.
    fn undo_for(config: &Path, secrets_path: &Path) -> PersistUndo {
        PersistUndo {
            settings_before: fs::read(config).expect("the document bytes"),
            vault_before: fs::read(secrets_path).ok(),
            settings_replaced: false,
            secrets_replaced: false,
        }
    }

    /// Holds the document so that no replacement can be moved onto it.
    fn hold_document(config: &Path) -> File {
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(config)
            .expect("the document to hold")
    }

    fn connection_card(base: &str) -> ConnectionCard {
        ConnectionCard {
            name: "Fixture".to_owned(),
            transcription_url: format!("{base}/audio/transcriptions"),
            models_url: Some(format!("{base}/models?private=parameter")),
            model: "asr".to_owned(),
            language: None,
            prompt: String::new(),
            max_fragment_seconds: None,
            cleanup: secrets::CleanupCard { enabled: false, chat_url: None, model: String::new(), instruction: String::new() },
        }
    }

    fn connection_snapshot() -> Arc<RuntimeSnapshot> {
        let mut settings = settings_of("live");
        let id = "aabbcc112233";
        settings.provider = format!("conn:{id}");
        let card = connection_card("http://127.0.0.1:7777");
        let endpoints = card.endpoints().unwrap();
        let connection = card.validate(id.to_owned(), SecretKey::new("FAKE_SAVED_CONNECTION_KEY".to_owned()), endpoints, &[]).unwrap();
        Arc::new(RuntimeSnapshot {
            settings,
            keys: Arc::new(KeyRing::new(fake_keys("FAKE_KEY_ONE\nFAKE_KEY_TWO"))),
            connections: Arc::from([Arc::new(connection)]),
            revision: 1,
        })
    }

    fn persist_plan(scratch: &Scratch, document: &Settings, plan: &KeyPlan) -> secrets::SecretStore {
        let config = scratch.config();
        let vault = scratch.secrets();
        let context = FileContext { config_path: &config, secrets_path: &vault, previous_vault: None, secrets_unreadable: false };
        let raw = fs::read_to_string(&config).unwrap();
        let writes = FileWrites { settings: settings::patch_settings_document(&raw, document).unwrap(), container: plan.encode().unwrap() };
        let outcome = transact_files(&context, &writes, plan, document, undo_for(&config, &vault)).unwrap();
        assert!(outcome.container_verified);
        secrets::load_secret_store(&vault).unwrap()
    }

    #[test]
    fn legacy_store_read_is_non_mutating_and_gemini_apply_migrates_even_if_unchanged() {
        let scratch = Scratch::new("v1-v2");
        let legacy = [b"SPK1".as_slice(), &secrets::protect_bytes(br#"{"version":1,"keys":["FAKE_OLD"]}"#).unwrap()].concat();
        fs::write(scratch.config(), document("live")).unwrap();
        fs::write(scratch.secrets(), &legacy).unwrap();
        let loaded = secrets::load_secret_store(&scratch.secrets()).unwrap();
        assert_eq!(fs::read(scratch.secrets()).unwrap(), legacy);
        assert_eq!(loaded.keys.keys()[0].as_str(), "FAKE_OLD");
        assert!(loaded.connections.is_empty());

        let snapshot = RuntimeSnapshot { settings: settings_of("live"), keys: loaded.keys, connections: loaded.connections, revision: 1 };
        let mut draft = SettingsDraft::new(1);
        draft.raw_keys = Some(Zeroizing::new("FAKE_OLD".to_owned()));
        let plan = plan_container(&snapshot, &draft, ApplyScope::Keys, false, &None, false, false).unwrap();
        persist_plan(&scratch, &snapshot.settings, &plan);
        let bytes = fs::read(scratch.secrets()).unwrap();
        let decoded = secrets::unprotect_bytes(&bytes[4..]).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&decoded).unwrap();
        assert_eq!(json, serde_json::json!({"version":2,"gemini_keys":["FAKE_OLD"],"connections":[]}));
    }

    #[test]
    fn both_provider_applies_keep_the_other_role_and_selected_deletion_is_atomic() {
        let scratch = Scratch::new("full-vault");
        fs::write(scratch.config(), document("live")).unwrap();
        let snapshot = connection_snapshot();
        let mut draft = SettingsDraft::new(1);
        draft.raw_keys = Some(Zeroizing::new("FAKE_THREE\nFAKE_FOUR".to_owned()));
        let plan = plan_container(&snapshot, &draft, ApplyScope::Keys, false, &None, false, false).unwrap();
        let store = persist_plan(&scratch, &snapshot.settings, &plan);
        assert_eq!(store.keys.keys()[0].as_str(), "FAKE_THREE");
        assert!(secrets::connections_equal(&store.connections, &snapshot.connections));
        let snapshot = RuntimeSnapshot {
            settings: snapshot.settings.clone(), keys: store.keys, connections: store.connections, revision: 2,
        };
        draft.raw_keys = Some(Zeroizing::new("FAKE_NOT_APPLIED".to_owned()));
        let mut renamed = connection_card("http://127.0.0.1:7777");
        renamed.name = "Renamed".to_owned();
        let id = snapshot.connections[0].id.clone();
        let (_, updated) = plan_connection_apply(&snapshot, &mut draft, Some(id.clone()), renamed, None, false).unwrap();
        let plan = plan_container(&snapshot, &draft, ApplyScope::Connections(&updated, None), false, &None, false, false).unwrap();
        let store = persist_plan(&scratch, &snapshot.settings, &plan);
        assert_eq!(store.connections[0].id, id);
        assert_eq!(store.connections[0].name, "Renamed");
        assert!(secrets::list_equal(store.keys.keys(), snapshot.keys.keys()));
        assert_eq!(snapshot.keys.next_key().unwrap().as_str(), "FAKE_THREE");
        let KeyPlan::Replace(keys, _) = plan else { panic!("container was not written") };
        let same_ring = preserve_key_rotation(&snapshot.keys, keys);
        assert!(Arc::ptr_eq(&same_ring, &snapshot.keys));
        assert_eq!(same_ring.next_key().unwrap().as_str(), "FAKE_FOUR");

        let (planned, remaining) = plan_connection_deletion(&snapshot, &id).unwrap();
        let plan = plan_container(&snapshot, &draft, ApplyScope::Connections(&remaining, None), false, &None, false, false).unwrap();
        let store = persist_plan(&scratch, &planned, &plan);
        assert!(store.connections.is_empty());
        assert!(secrets::list_equal(store.keys.keys(), snapshot.keys.keys()));
        assert_eq!(settings::load_settings(&scratch.config()).unwrap().provider, "gemini");
        assert_eq!(snapshot.connection(&snapshot.settings.provider).unwrap().name, "Fixture");
    }

    #[test]
    fn damaged_vault_requires_explicit_replacement_confirmation() {
        let scratch = Scratch::new("damaged-vault");
        let bytes = b"SPK1-invalid";
        fs::write(scratch.secrets(), bytes).unwrap();
        assert!(secrets::load_secret_store(&scratch.secrets()).is_err());
        let snapshot = connection_snapshot();
        let mut draft = SettingsDraft::new(1);
        draft.raw_keys = Some(Zeroizing::new("FAKE_REPLACEMENT".to_owned()));
        let error = plan_container(&snapshot, &draft, ApplyScope::Keys, true, &None, false, false).err().unwrap();
        assert_eq!(error.code, "CONFIRM_REQUIRED");
        assert_eq!(fs::read(scratch.secrets()).unwrap(), bytes);
    }

    #[test]
    fn origin_consent_cannot_reuse_a_declined_vault_replacement() {
        let scratch = Scratch::new("separate-confirmations");
        fs::write(scratch.config(), document("live")).unwrap();
        let first = b"SPK1-corrupt-before-question";
        let second = b"SPK1-changed-before-answer";
        fs::write(scratch.secrets(), first).unwrap();
        let snapshot = connection_snapshot();
        let id = snapshot.connections[0].id.clone();
        let mut draft = SettingsDraft::new(1);
        let attempt = |draft: &mut SettingsDraft, origin: &str, confirm, token: Option<&str>| {
            let challenge = draft.vault_replacement.take();
            let (connection, connections) = plan_connection_apply(
                &snapshot, draft, Some(id.clone()), connection_card(origin), None, confirm,
            )?;
            let scope = ApplyScope::Connections(&connections, Some(ConnectionApply {
                existing: true, connection: &connection, token, challenge: challenge.as_ref(),
            }));
            let path = scratch.secrets();
            guard_vault_write(&path, fs::read(&path).unwrap(), draft, scope, &mut false, false, false)?;
            let plan = plan_container(&snapshot, draft, scope, true, &None, false, false)?;
            Ok::<_, SettingsUiError>(persist_plan(&scratch, &snapshot.settings, &plan))
        };
        let old_origin = "http://127.0.0.1:7777";
        let moved_origin = "http://127.0.0.1:8888";
        let initial = attempt(&mut draft, old_origin, false, None).unwrap_err();
        let declined_token = initial.confirmation_token.unwrap();
        let moved = attempt(&mut draft, moved_origin, false, None).unwrap_err();
        assert!(moved.host.is_some());
        assert!(moved.confirmation_token.is_none());
        let still_blocked = attempt(&mut draft, moved_origin, true, None).unwrap_err();
        assert_eq!(still_blocked.code, "CONFIRM_REQUIRED");
        assert_eq!(fs::read(scratch.secrets()).unwrap(), first);

        let still_blocked = attempt(&mut draft, moved_origin, true, Some(&declined_token)).unwrap_err();
        let token_for_first = still_blocked.confirmation_token.unwrap();
        assert_eq!(fs::read(scratch.secrets()).unwrap(), first);
        fs::write(scratch.secrets(), second).unwrap();
        let changed = attempt(&mut draft, moved_origin, true, Some(&token_for_first)).unwrap_err();
        let token_for_second = changed.confirmation_token.unwrap();
        assert_eq!(fs::read(scratch.secrets()).unwrap(), second);
        let restored = container_of("FAKE_MANUALLY_RESTORED");
        fs::write(scratch.secrets(), &restored).unwrap();
        assert_eq!(attempt(&mut draft, moved_origin, true, Some(&token_for_second)).unwrap_err().code, "STALE_DRAFT");
        assert_eq!(fs::read(scratch.secrets()).unwrap(), restored);

        fs::write(scratch.secrets(), second).unwrap();
        let new_challenge = attempt(&mut draft, moved_origin, true, None).unwrap_err();
        let token_for_second = new_challenge.confirmation_token.unwrap();
        let applied = attempt(&mut draft, moved_origin, true, Some(&token_for_second)).unwrap();
        assert_eq!(applied.connections[0].transcription_url.as_str(), format!("{moved_origin}/audio/transcriptions"));

        fs::write(scratch.secrets(), second).unwrap();
        assert!(attempt(&mut draft, moved_origin, true, Some(&token_for_second)).is_err());
        assert_eq!(fs::read(scratch.secrets()).unwrap(), second);
    }

    #[tokio::test]
    async fn stored_key_requires_confirmation_for_the_specific_origin_for_apply_and_models() {
        use axum::{routing::get, Json, Router};
        use std::sync::atomic::AtomicUsize;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(AtomicUsize::new(0));
        let hits = Arc::clone(&requests);
        let fixture = Router::new().route("/models", get(move |headers: axum::http::HeaderMap| {
            let hits = Arc::clone(&hits);
            async move {
                assert_eq!(headers["authorization"].to_str().unwrap(), format!("Bearer {}", "FAKE_SAVED_CONNECTION_KEY"));
                hits.fetch_add(1, Ordering::SeqCst);
                Json(serde_json::json!({"data": [
                    {"id": "asr", "type": "audio", "subtype": "transcription"},
                    {"id": "untyped", "type": "echo-FAKE_KEY_ONE", "subtype": "echo-FAKE_SAVED_CONNECTION_KEY"},
                    {"id": "leaked-FAKE_SAVED_CONNECTION_KEY"},
                    {"id": "leaked-FAKE_KEY_ONE"}
                ]}))
            }
        }));
        let server = tokio::spawn(async move { axum::serve(listener, fixture).await.unwrap() });
        let snapshot = connection_snapshot();
        let id = &snapshot.connections[0].id;
        let mut draft = SettingsDraft::new(1);
        let refused = plan_connection_apply(&snapshot, &mut draft, Some(id.clone()), connection_card(&base), None, false).err().unwrap();
        assert_eq!(refused.code, "CONFIRM_REQUIRED");
        assert_eq!(refused.host.as_deref(), Some(&base[7..]));
        assert!(!refused.message.contains("private"));
        assert!(!refused.message.contains("FAKE_SAVED_CONNECTION_KEY"));
        assert!(plan_connection_apply(&snapshot, &mut draft, Some(id.clone()), connection_card("http://localhost:7777"), None, true).is_err());
        let (_, approved) = plan_connection_apply(&snapshot, &mut draft, Some(id.clone()), connection_card(&base), None, true).unwrap();
        assert_eq!(approved[0].key.as_str(), "FAKE_SAVED_CONNECTION_KEY");
        assert_eq!(requests.load(Ordering::SeqCst), 0);

        let state = PreferencesState::new(PathBuf::from("fixture/settings.json"), Arc::new(SharedRuntime::new(Arc::clone(&snapshot))), Arc::new(Provider::new()), None);
        // Both discovery commands call the same preparation path. A new draft
        // must not inherit the authorization granted while planning the apply.
        *state.draft.lock() = Some(SettingsDraft::new(2));
        let draft_card = connection_card(&base);
        for _ in 0..2 {
            assert_eq!(prepare_models(&state, Some(id), &draft_card, None, false).err().unwrap().code, "CONFIRM_REQUIRED");
        }
        assert_eq!(requests.load(Ordering::SeqCst), 0);
        let runtime = crate::backend::OpenAiRuntime::new();
        let mut permits: Vec<_> = (0..4).map(|_| runtime.try_admit().unwrap()).collect();
        let request = prepare_models(&state, Some(id), &draft_card, None, true).unwrap();
        assert_eq!(request.fetch(&runtime).await.unwrap_err().code, "SERVER_BUSY");
        assert_eq!(requests.load(Ordering::SeqCst), 0);
        drop(permits.pop());
        let origin = draft_card.endpoints().unwrap().transcription.origin();
        let cancel = openai::CancelToken::default();
        let _origin_guard = runtime.locks.acquire(&origin, &cancel).await.unwrap();
        for _ in 0..2 {
            let request = prepare_models(&state, Some(id), &draft_card, None, false).unwrap();
            let models = tokio::time::timeout(std::time::Duration::from_secs(2), request.fetch(&runtime))
                .await.expect("discovery does not take the origin lock").unwrap().unwrap();
            assert_eq!(serde_json::to_value(ConnectionModels { models }).unwrap(), serde_json::json!({"models": [
                {"id": "asr", "type": "audio", "subtype": "transcription"},
                {"id": "untyped"}
            ]}));
        }
        assert_eq!(requests.load(Ordering::SeqCst), 2);
        state.invalidate();
        *state.draft.lock() = Some(SettingsDraft::new(3));
        assert!(prepare_models(&state, Some(id), &draft_card, None, false).is_err());
        server.abort();
    }

    #[test]
    fn connection_access_checks_ids_without_filtering_by_capability() {
        let mut card = connection_card("http://localhost:7777");
        card.model = "asr".into();
        card.cleanup.enabled = true;
        card.cleanup.model = "asr".into();
        let models = vec![openai::ModelEntry {
            id: "asr".into(), kind: Some("audio".into()), subtype: Some("transcription".into()),
        }];
        let report = connection_check(card, Ok(models));
        assert_eq!(serde_json::to_value(report).unwrap(), serde_json::json!({"status": "ok", "missing": []}));
    }

    /// The key draft is a difference, not the presence of text. A list that was
    /// only viewed and hidden, or retyped exactly as it is saved, is not an
    /// unapplied change; a different list - including the clear of a non-empty
    /// one - is, and so is a list that cannot be used at all. The rule answers
    /// with a count and fixed text, so no key is ever printed here.
    #[test]
    fn a_key_draft_is_only_a_change_against_the_saved_list() {
        let saved = fake_keys("FAKE_KEY_ONE\nFAKE_KEY_TWO");

        // No field was opened: there is nothing to decide, readable store or
        // not.
        assert!(!read_key_draft(None, &saved, false).changed);
        assert!(!read_key_draft(None, &saved, true).changed);

        // The saved list revealed and hidden again, and the same list as it may
        // be retyped: CRLF, blank lines, surrounding blanks and a duplicate the
        // normal form drops.
        assert!(!read_key_draft(Some("FAKE_KEY_ONE\nFAKE_KEY_TWO"), &saved, false).changed);
        assert!(
            !read_key_draft(
                Some("\r\nFAKE_KEY_ONE\r\n\r\n  FAKE_KEY_TWO  \r\nFAKE_KEY_ONE\r\n"),
                &saved,
                false
            )
            .changed
        );

        // A different list, a reordering, and the clear of a non-empty list.
        assert!(read_key_draft(Some("FAKE_KEY_THREE"), &saved, false).changed);
        assert!(read_key_draft(Some("FAKE_KEY_TWO\nFAKE_KEY_ONE"), &saved, false).changed);
        assert!(read_key_draft(Some(""), &saved, false).changed);

        // Clearing a list that is already empty is not a change; the first key
        // of a first run is.
        assert!(!read_key_draft(Some(" \n"), &[], false).changed);
        assert!(read_key_draft(Some("FAKE_KEY_ONE"), &[], false).changed);

        // A container that cannot be read leaves the saved list unknown, so any
        // typed list would replace it and has to stay a decision.
        assert!(read_key_draft(Some("FAKE_KEY_ONE\nFAKE_KEY_TWO"), &saved, true).changed);
        assert!(read_key_draft(Some(""), &saved, true).changed);

        // An unusable list always needs a decision, keeps the saved count and
        // names its line without any part of the key.
        let broken = read_key_draft(Some("FAKE_KEY_ONE\nFAKE KEY TWO"), &saved, false);
        assert!(broken.changed);
        assert_eq!(broken.count, saved.len());
        let error = broken.error.expect("the line that failed");
        assert_eq!(error.line, 2);
        assert!(
            !error.message.contains("FAKE KEY TWO"),
            "the message never quotes a key"
        );

        // A usable list shows its own count rather than the saved one.
        let replacement = read_key_draft(Some("FAKE_KEY_THREE"), &saved, false);
        assert_eq!(replacement.count, 1);
        assert!(replacement.error.is_none());
    }

    /// The general form's own values are checked against the rule the settings
    /// document is read with, before anything is planned or written: a device id
    /// is either the system default, an id `cpal::DeviceId` can parse, or a
    /// refusal that names the field and quotes nothing. A refused value
    /// therefore leaves the stored device and the files exactly as they were.
    #[test]
    fn the_general_form_refuses_a_device_it_cannot_store() {
        // Required fields are not silently replaced by defaults.
        for payload in [
            r#"{"mode":"smart","language":"en"}"#,
            r#"{"mode":"smart","mute_during_recording":true,"language":"en"}"#,
            r#"{"mode":"smart","mute_during_recording":true,"input_device":null,"language":"en"}"#,
        ] {
            assert!(serde_json::from_str::<GeneralSettings>(payload).is_err());
        }

        assert_eq!(usable_input_device(None).expect("the system device"), None);
        assert_eq!(
            usable_input_device(Some("wasapi:card-one".to_owned()))
                .expect("a device id")
                .as_deref(),
            Some("wasapi:card-one")
        );
        assert!(
            usable_input_device(Some(String::new())).is_err(),
            "an empty id is not a device"
        );
        for refused in ["not-a-device-id", "wasapi:"] {
            let error = usable_input_device(Some(refused.to_owned()))
                .expect_err("an id the document reader would refuse");
            assert_eq!(error.code, "INPUT_DEVICE_INVALID");
            assert_eq!(error.field.as_deref(), Some("input_device"));
            assert!(
                !error.message.contains(refused),
                "the message names the field, not the value"
            );
        }
    }

    /// A general change owns the device the page shows, so saving a new
    /// microphone is exactly what travels; a chord or a key change keeps the
    /// one that is running, so no other form can put back an old microphone
    /// behind the user's back.
    #[test]
    fn choosing_a_chord_or_keys_keeps_the_running_device() {
        let running = Settings {
            hotkey: "F2".to_owned(),
            mode: "smart".to_owned(),
            provider: "gemini".to_owned(),
            mute_during_recording: false,
            history_limit: settings::DEFAULT_HISTORY_LIMIT,
            input_device: Some("wasapi:card-one".to_owned()),
            language: Language::En,
            custom_vocabulary: Arc::default(),
            dictation_languages: Arc::default(),
        };
        let path = Path::new("settings.json");

        let general = planned_for_scope(
            ApplyScope::General,
            Settings {
                hotkey: "stale".to_owned(),
                mode: "verbatim".to_owned(),
                provider: "gemini".to_owned(),
                mute_during_recording: true,
                history_limit: settings::DEFAULT_HISTORY_LIMIT,
                input_device: None,
                language: Language::Ru,
                custom_vocabulary: Arc::default(),
                dictation_languages: Arc::default(),
            },
            &running,
            path,
        )
        .expect("a general plan");
        assert_eq!(
            general.hotkey, "F2",
            "the chord still comes from the running revision"
        );
        assert_eq!(general.input_device, None);
        assert_eq!(
            general.language,
            Language::Ru,
            "the general scope owns the planned language"
        );

        // A key change takes the whole running revision: a device a page might
        // still be holding is not part of its business.
        let page_copy = Settings {
            hotkey: "stale".to_owned(),
            mode: "verbatim".to_owned(),
            provider: "gemini".to_owned(),
            mute_during_recording: true,
            history_limit: settings::DEFAULT_HISTORY_LIMIT,
            input_device: None,
            language: Language::En,
            custom_vocabulary: Arc::default(),
            dictation_languages: Arc::default(),
        };
        let keys = planned_for_scope(ApplyScope::Keys, page_copy.clone(), &running, path)
            .expect("a keys plan");
        assert_eq!(keys, running);

        // A chord change repairs the chord and keeps the running device, even
        // when the page sent something else.
        let hotkey = planned_for_scope(
            ApplyScope::Hotkey,
            Settings {
                hotkey: "Ctrl+Shift+F9".to_owned(),
                ..page_copy
            },
            &running,
            path,
        )
        .expect("a hotkey plan");
        assert_eq!(hotkey.hotkey, "Ctrl+Shift+F9");
        assert_eq!(hotkey.mode, "smart");
        assert_eq!(hotkey.input_device.as_deref(), Some("wasapi:card-one"));
        assert_eq!(
            hotkey.language,
            Language::En,
            "a chord change keeps the running language"
        );
    }

    /// Only the vocabulary command owns the vocabulary: a general, chord or key
    /// change keeps the running list whatever the page holds, and a vocabulary
    /// change keeps every running value except the list. A list over the API
    /// limit is refused on the vocabulary field before anything is planned.
    #[test]
    fn only_the_vocabulary_scope_changes_the_vocabulary() {
        let running = Settings {
            custom_vocabulary: Arc::from(vec!["Speechek".to_owned()]),
            ..settings_of("smart")
        };
        let page_copy = Settings {
            custom_vocabulary: Arc::from(vec!["Other".to_owned()]),
            hotkey: "Ctrl+Shift+F9".to_owned(),
            ..settings_of("verbatim")
        };
        let path = Path::new("settings.json");

        for scope in [ApplyScope::General, ApplyScope::Hotkey, ApplyScope::Keys] {
            let plan = planned_for_scope(scope, page_copy.clone(), &running, path).expect("a plan");
            assert_eq!(&*plan.custom_vocabulary, ["Speechek"]);
        }

        let vocabulary = planned_for_scope(ApplyScope::Vocabulary, page_copy, &running, path)
            .expect("a vocabulary plan");
        assert_eq!(&*vocabulary.custom_vocabulary, ["Other"]);
        assert_eq!(vocabulary.mode, "smart", "the running mode stays");
        assert_eq!(vocabulary.hotkey, running.hotkey, "the running chord stays");

        let over = (0..=settings::MAX_CUSTOM_VOCABULARY)
            .map(|n| format!("term{n}"))
            .collect::<Vec<_>>()
            .join("\n");
        let error = usable_vocabulary(&over).expect_err("one term too many");
        assert_eq!(error.code, "VOCABULARY_TOO_LARGE");
        assert_eq!(error.field.as_deref(), Some("custom_vocabulary"));
    }

    /// Only the general command owns the dictation languages: a chord, key or
    /// vocabulary change keeps the running list whatever the page holds. The
    /// general form's list is required and checked with the document's rule
    /// before anything is planned.
    #[test]
    fn only_the_general_scope_changes_the_dictation_languages() {
        let running = Settings {
            dictation_languages: Arc::from(vec!["ru-RU".to_owned()]),
            ..settings_of("smart")
        };
        let page_copy = Settings {
            dictation_languages: Arc::from(vec!["de-DE".to_owned(), "en-US".to_owned()]),
            ..settings_of("verbatim")
        };
        let path = Path::new("settings.json");

        for scope in [ApplyScope::Hotkey, ApplyScope::Keys, ApplyScope::Vocabulary] {
            let plan = planned_for_scope(scope, page_copy.clone(), &running, path).expect("a plan");
            assert_eq!(&*plan.dictation_languages, ["ru-RU"]);
        }
        let general = planned_for_scope(ApplyScope::General, page_copy, &running, path)
            .expect("a general plan");
        assert_eq!(&*general.dictation_languages, ["de-DE", "en-US"]);

        assert_eq!(
            &*usable_dictation_languages(vec!["ru-RU".to_owned(), "en-US".to_owned()])
                .expect("two different supported codes"),
            ["ru-RU", "en-US"]
        );
        for refused in [
            vec!["xx-XX"],
            vec!["ru-ru"],
            vec!["ru-RU", "ru-RU"],
            vec!["ru-RU", "en-US", "de-DE"],
        ] {
            let error = usable_dictation_languages(refused.iter().map(|code| (*code).to_owned()).collect())
                .expect_err("a list the document reader would refuse");
            assert_eq!(error.code, "DICTATION_LANGUAGES_INVALID");
            assert_eq!(error.field.as_deref(), Some("dictation_languages"));
        }

        let without = r#"{"mode":"smart","mute_during_recording":false,"input_device":null,"language":"ru","history_limit":10}"#;
        assert!(
            serde_json::from_str::<GeneralSettings>(without).is_err(),
            "an omitted list is refused, not read as Auto-detect"
        );
    }

    /// The general form's payload is a contract: the language is required, and
    /// a payload that omits it, spells one the interface does not ship or
    /// repeats it is refused before anything is planned.
    #[test]
    fn general_requests_require_a_supported_language() {
        let complete: GeneralSettings = serde_json::from_value(serde_json::json!({
            "mode": "smart",
            "mute_during_recording": false,
            "input_device": null,
            "language": "ru",
            "dictation_languages": [],
            "history_limit": settings::DEFAULT_HISTORY_LIMIT,
        }))
        .expect("a complete general payload");
        assert_eq!(complete.language, Language::Ru);

        let missing =
            r#"{"mode":"smart","mute_during_recording":false,"input_device":null,"dictation_languages":[],"history_limit":10}"#;
        assert!(
            serde_json::from_str::<GeneralSettings>(missing).is_err(),
            "an omitted language is refused, not defaulted"
        );

        let unsupported = r#"{"mode":"smart","mute_during_recording":false,"input_device":null,"language":"de","dictation_languages":[],"history_limit":10}"#;
        assert!(
            serde_json::from_str::<GeneralSettings>(unsupported).is_err(),
            "a language the interface does not ship is refused"
        );

        let duplicate = r#"{"mode":"smart","mute_during_recording":false,"input_device":null,"language":"ru","language":"en","dictation_languages":[],"history_limit":10}"#;
        assert!(
            serde_json::from_str::<GeneralSettings>(duplicate).is_err(),
            "a duplicated language is refused, not coerced"
        );
    }

    /// The picker's list is a pure function of what the host enumerated: the
    /// default device is flagged by its id, the order follows the display name
    /// with the id as a tie-breaker, and two devices that share a name stay two
    /// entries with their own ids. The page reads `isDefault`, so the
    /// serialized shape is part of this contract too.
    #[test]
    fn the_input_device_list_marks_the_default_and_keeps_every_id() {
        let listed = describe_input_devices(
            vec![
                ("wasapi:beta".to_owned(), "Bravo".to_owned()),
                ("wasapi:alpha".to_owned(), "Alpha".to_owned()),
                ("wasapi:gamma".to_owned(), "Alpha".to_owned()),
            ],
            Some("wasapi:gamma"),
        );
        assert_eq!(
            listed
                .iter()
                .map(|device| device.id.as_str())
                .collect::<Vec<_>>(),
            ["wasapi:alpha", "wasapi:gamma", "wasapi:beta"],
            "same names are ordered by id, and every id survives"
        );
        assert!(!listed[0].is_default);
        assert!(listed[1].is_default, "the default is flagged by its id");
        assert!(!listed[2].is_default);
        assert_eq!(
            serde_json::to_value(&listed[1]).expect("a serialized device")["isDefault"],
            serde_json::Value::Bool(true),
            "the page reads camelCase"
        );

        // No default device, or a default that is not among the inputs: nothing
        // is flagged, and the enumerated device is still offered.
        let one = describe_input_devices(vec![("wasapi:one".to_owned(), "One".to_owned())], None);
        assert!(!one[0].is_default);
        let elsewhere = describe_input_devices(
            vec![("wasapi:one".to_owned(), "One".to_owned())],
            Some("wasapi:elsewhere"),
        );
        assert!(!elsewhere[0].is_default);

        // An empty enumeration is an empty list, not a failure.
        assert!(describe_input_devices(Vec::new(), Some("wasapi:one")).is_empty());
    }

    /// The real write path migrates a document that still carries the retired
    /// `compare_all`: the property is gone from the bytes on disk, the mute
    /// switch a page chose is written, and the mark, the comment and the rest of
    /// the document survive byte for byte.
    #[test]
    fn a_save_migrates_the_retired_compare_all_away() {
        let scratch = Scratch::new("compare-migration");
        let config = scratch.config();
        let secrets_path = scratch.secrets();
        let original = document("live");
        fs::write(&config, &original).expect("the document");

        let planned = Settings {
            hotkey: "F2".to_owned(),
            mode: "verbatim".to_owned(),
            provider: "gemini".to_owned(),
            mute_during_recording: true,
            history_limit: settings::DEFAULT_HISTORY_LIMIT,
            input_device: None,
            language: Language::En,
            custom_vocabulary: Arc::default(),
            dictation_languages: Arc::default(),
        };
        let context = FileContext {
            config_path: &config,
            secrets_path: &secrets_path,
            previous_vault: None,
            secrets_unreadable: false,
        };
        let writes = FileWrites {
            settings: settings::patch_settings_document(&original, &planned)
                .expect("a patch"),
            container: None,
        };
        let outcome = transact_files(
            &context,
            &writes,
            &KeyPlan::Keep,
            &planned,
            undo_for(&config, &secrets_path),
        )
        .expect("the save");

        assert!(
            !outcome.container_verified,
            "a keep writes nothing to the container"
        );
        assert_eq!(
            fs::read_to_string(&config).expect("the written document"),
            "\u{feff}{\r\n  // режим\r\n  \"mute_during_recording\": true,\r\n  \"input_device\": null,\r\n  \"language\": \"en\",\r\n  \"custom_vocabulary\": [],\r\n  \"dictation_languages\": [],\r\n  \"history_limit\": 10,\r\n  \"hotkey\": \"F2\",\r\n  \"mode\": \"verbatim\"\r\n  \r\n}\r\n",
            "the retired property is gone and every other byte survived"
        );
    }

    /// An apply the document refuses puts the container back, so the running
    /// configuration and the files still agree.
    #[test]
    fn a_failed_document_write_leaves_the_previous_files() {
        let scratch = Scratch::new("rollback");
        let config = scratch.config();
        let secrets_path = scratch.secrets();
        let original = document("live");
        fs::write(&config, &original).expect("the document");
        fs::write(&secrets_path, container_of("FAKE_KEY_ONE")).expect("the container");
        let original_container = fs::read(&secrets_path).expect("the container bytes");
        let undo = undo_for(&config, &secrets_path);

        // The document is held from here: the transaction can write its
        // container, and its move onto the document has to fail.
        let held = hold_document(&config);
        let context = FileContext {
            config_path: &config,
            secrets_path: &secrets_path,
            previous_vault: None,
            secrets_unreadable: false,
        };
        let writes = FileWrites {
            settings: settings::patch_settings_document(&original, &settings_of("smart"))
                .expect("a patch"),
            container: Some(Some(container_of("FAKE_KEY_ONE\nFAKE_KEY_TWO"))),
        };
        let plan = KeyPlan::Replace(fake_keys("FAKE_KEY_ONE\nFAKE_KEY_TWO"), Arc::default());
        let failure = transact_files(&context, &writes, &plan, &settings_of("smart"), undo)
            .expect_err("a held document must stop the transaction");

        assert_eq!(failure.kind, FileFailureKind::DocumentWrite);
        assert!(
            failure.obligation.is_none(),
            "a clean rollback owes nothing"
        );
        drop(held);
        assert_eq!(
            fs::read(&config).expect("the document"),
            original.as_bytes(),
            "the document was never rewritten"
        );
        assert_eq!(
            fs::read(&secrets_path).expect("the container"),
            original_container,
            "the container holds its previous bytes again"
        );
        assert!(
            secrets::list_equal(
                secrets::load_secret_store(&secrets_path).map(|store| store.keys)
                    .expect("the restored container")
                    .keys(),
                &fake_keys("FAKE_KEY_ONE")
            ),
            "the restored container decrypts to the list that was running"
        );
    }

    /// A rollback that could not be completed leaves an obligation, and the
    /// next apply discharges it: a store that was readable gets the running list
    /// back, a store that could not be read gets its own bytes back.
    #[test]
    fn a_failed_rollback_is_reconciled_by_the_next_save() {
        let scratch = Scratch::new("reconcile");
        let config = scratch.config();
        let secrets_path = scratch.secrets();
        let original = document("live");
        fs::write(&config, &original).expect("the document");
        let running = container_of("FAKE_KEY_ONE");

        // The restore cannot succeed: the container's name is a directory, so
        // the bytes the transaction wrote cannot be put back.
        fs::write(&secrets_path, &running).expect("the container");
        fs::remove_file(&secrets_path).expect("the container");
        fs::create_dir(&secrets_path).expect("a directory in its place");
        let undo = PersistUndo {
            settings_before: original.as_bytes().to_vec(),
            vault_before: Some(running.clone()),
            settings_replaced: false,
            secrets_replaced: true,
        };
        let context = FileContext {
            config_path: &config,
            secrets_path: &secrets_path,
            previous_vault: None,
            secrets_unreadable: false,
        };
        let failure = failed_files(&context, &undo, FileFailureKind::ContainerWrite);
        let owed = failure
            .obligation
            .expect("the container could not be put back");
        assert!(owed.secrets && !owed.settings);
        assert!(matches!(owed.vault_before, Some(VaultBefore::Usable)));

        // The obstruction goes, and the running list is written and verified.
        fs::remove_dir(&secrets_path).expect("the obstruction");
        let plan = repair_plan(&Some(VaultBefore::Usable), fake_keys("FAKE_KEY_ONE"), Arc::default());
        assert!(matches!(plan, KeyPlan::Replace(..)));
        let context = FileContext {
            config_path: &config,
            secrets_path: &secrets_path,
            previous_vault: Some(&VaultBefore::Usable),
            secrets_unreadable: false,
        };
        let writes = FileWrites {
            settings: settings::patch_settings_document(&original, &settings_of("live"))
                .expect("a patch"),
            container: Some(Some(running.clone())),
        };
        let outcome = transact_files(
            &context,
            &writes,
            &plan,
            &settings_of("live"),
            undo_for(&config, &secrets_path),
        )
        .expect("the reconciliation");
        assert!(
            outcome.container_verified,
            "the store holds the list the runtime is using again"
        );

        // A store that could not be read is put back exactly as it was, and is
        // not reported as a list this process wrote.
        let opaque = b"SPK1\x00\x01 not a container this process wrote".to_vec();
        fs::write(&secrets_path, b"something else entirely").expect("a foreign container");
        let plan = repair_plan(
            &Some(VaultBefore::Opaque(opaque.clone())),
            fake_keys("FAKE_KEY_ONE"),
            Arc::default(),
        );
        assert!(matches!(plan, KeyPlan::RestoreOpaque(_)));
        let writes = FileWrites {
            settings: settings::patch_settings_document(&original, &settings_of("live"))
                .expect("a patch"),
            container: Some(Some(opaque.clone())),
        };
        let outcome = transact_files(
            &context,
            &writes,
            &plan,
            &settings_of("live"),
            undo_for(&config, &secrets_path),
        )
        .expect("the opaque restore");
        assert!(
            !outcome.container_verified,
            "an unreadable store is not a verified list"
        );
        assert_eq!(
            fs::read(&secrets_path).expect("the container"),
            opaque,
            "the bytes that were there before are back, byte for byte"
        );
    }

    /// A settings-only obligation is a fact about the document alone. A
    /// container failure that follows it has to keep its own before-image, so
    /// the reconciliation writes the running list back instead of deleting a
    /// container that was there all along.
    #[test]
    fn a_settings_only_obligation_does_not_lend_its_container_state() {
        let scratch = Scratch::new("vault-provenance");
        let config = scratch.config();
        let secrets_path = scratch.secrets();
        let original = document("live");
        fs::write(&config, &original).expect("the document");
        let running = container_of("FAKE_KEY_ONE\nFAKE_KEY_TWO");
        fs::write(&secrets_path, &running).expect("the container");

        // A general apply never reads the container, and its document rollback
        // fails. What it owes must say nothing about a container.
        fs::remove_file(&config).expect("the document");
        fs::create_dir(&config).expect("a directory in its place");
        let settings_only = failed_files(
            &FileContext {
                config_path: &config,
                secrets_path: &secrets_path,
                previous_vault: None,
                secrets_unreadable: false,
            },
            &PersistUndo {
                settings_before: original.as_bytes().to_vec(),
                vault_before: None,
                settings_replaced: true,
                secrets_replaced: false,
            },
            FileFailureKind::DocumentWrite,
        )
        .obligation
        .expect("the document could not be put back");
        assert!(settings_only.settings && !settings_only.secrets);
        assert!(
            settings_only.vault_before.is_none(),
            "an apply that never read the container has no container state to record"
        );
        assert!(
            matches!(
                repair_plan(&settings_only.vault_before, fake_keys("FAKE_KEY_ONE"), Arc::default()),
                KeyPlan::Replace(..)
            ),
            "a settings-only obligation must not describe the container as absent"
        );

        // A keys apply then fails while writing the container and cannot put
        // the bytes back either. Its before-image is the container this process
        // really read.
        fs::remove_dir(&config).expect("the obstruction");
        fs::write(&config, &original).expect("the document again");
        fs::remove_file(&secrets_path).expect("the container");
        fs::create_dir(&secrets_path).expect("a directory in its place");
        let keys_failed = failed_files(
            &FileContext {
                config_path: &config,
                secrets_path: &secrets_path,
                previous_vault: None,
                secrets_unreadable: false,
            },
            &PersistUndo {
                settings_before: original.as_bytes().to_vec(),
                vault_before: Some(running.clone()),
                settings_replaced: false,
                secrets_replaced: true,
            },
            FileFailureKind::ContainerWrite,
        )
        .obligation
        .expect("the container could not be put back");
        assert!(keys_failed.secrets);
        assert!(matches!(
            keys_failed.vault_before,
            Some(VaultBefore::Usable)
        ));

        // The merge keeps the container state of the failure that really saw
        // it: the settings-only obligation must not overwrite it with nothing.
        let merged = fold_obligation(Some(&settings_only), keys_failed);
        assert!(merged.settings && merged.secrets);
        assert!(matches!(merged.vault_before, Some(VaultBefore::Usable)));

        // Reconciling therefore rewrites the list that was running, and leaves a
        // readable, non-empty container behind.
        let plan = repair_plan(
            &merged.vault_before,
            fake_keys("FAKE_KEY_ONE\nFAKE_KEY_TWO"),
            Arc::default(),
        );
        assert!(
            matches!(plan, KeyPlan::Replace(..)),
            "a usable container is rewritten, never removed"
        );
        fs::remove_dir(&secrets_path).expect("the obstruction");
        let context = FileContext {
            config_path: &config,
            secrets_path: &secrets_path,
            previous_vault: merged.vault_before.as_ref(),
            secrets_unreadable: false,
        };
        let outcome = transact_files(
            &context,
            &FileWrites {
                settings: settings::patch_settings_document(&original, &settings_of("smart"))
                    .expect("a patch"),
                container: Some(Some(running.clone())),
            },
            &plan,
            &settings_of("smart"),
            undo_for(&config, &secrets_path),
        )
        .expect("the reconciliation");
        assert!(outcome.container_verified);
        let restored = secrets::load_secret_store(&secrets_path).expect("the container is there").keys;
        assert!(
            secrets::list_equal(restored.keys(), &fake_keys("FAKE_KEY_ONE\nFAKE_KEY_TWO")),
            "the ring that was running is on disk again"
        );
        assert!(
            !restored.is_empty(),
            "the container was not emptied by the reconciliation"
        );
    }

    /// A settings state of its own, with the scratch directory that holds the
    /// document it edits. No window and no runtime is started.
    fn preferences_state(name: &str) -> (Scratch, PreferencesState) {
        let scratch = Scratch::new(name);
        let runtime = Arc::new(SharedRuntime::new(Arc::new(RuntimeSnapshot {
            settings: settings_of("live"),
            keys: Arc::new(KeyRing::empty()),
            connections: Arc::default(),
            revision: 1,
        })));
        let state = PreferencesState::new(
            scratch.config(),
            runtime,
            Arc::new(Provider::new()),
            None,
        );
        (scratch, state)
    }

    /// The installer's exit latches before it does anything else, and its own
    /// latch is monotone: a late interactive quit may clear its own `closing`,
    /// but never this one, so no apply can begin behind the installer's
    /// decision.
    #[test]
    fn an_installer_quit_latches_every_writer_out() {
        let (_scratch, state) = preferences_state("installer-latch");

        // Before the exit, a command that would write is allowed.
        assert!(ensure_running(&state).is_ok());

        // The installer's latch and the ordinary closing one go up together,
        // before the exit waits for anything.
        installer_quit_latch(&state);
        assert!(
            ensure_running(&state).is_err(),
            "a late apply is refused once the installer latched the exit"
        );

        // A late interactive quit refuses and clears only its own latch; the
        // installer's stays up, so that refusal cannot re-open the shell.
        state.closing.store(false, Ordering::SeqCst);
        assert!(
            ensure_running(&state).is_err(),
            "the installer's latch is not cleared by another refusal"
        );
    }

    /// The installer's exit latches before it waits: an apply that is already
    /// running holds the session lock and finishes, while an apply that arrives
    /// after the exit decision is refused by the latch rather than waiting
    /// behind it.
    #[test]
    fn an_installer_exit_latches_before_it_waits_for_a_running_apply() {
        let (_scratch, state) = preferences_state("installer-barrier");
        let runtime = Arc::new(SharedRuntime::new(Arc::new(RuntimeSnapshot {
            settings: settings_of("live"),
            keys: Arc::new(KeyRing::empty()),
            connections: Arc::default(),
            revision: 1,
        })));
        let inner = crate::Shell::new(runtime, None).0;
        let (locked_tx, locked_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let entered = AtomicBool::new(false);

        std::thread::scope(|scope| {
            // An apply that is already running holds the session lock.
            let holder_inner = Arc::clone(&inner);
            let holder = scope.spawn(move || {
                let _guard = holder_inner.session.lock();
                let _ = locked_tx.send(());
                let _ = release_rx.recv();
            });
            let _ = locked_rx.recv();

            let waiter = scope.spawn(|| {
                let _guard = installer_exit_guard(&state, &inner);
                entered.store(true, Ordering::SeqCst);
            });

            // The latch is up while the exit is still waiting for the lock.
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
            while !state.installer_closing.load(Ordering::SeqCst)
                && std::time::Instant::now() < deadline
            {
                std::thread::yield_now();
            }
            assert!(
                state.installer_closing.load(Ordering::SeqCst),
                "the exit latches before it waits for the lock"
            );
            assert!(
                !entered.load(Ordering::SeqCst),
                "the exit waits for the apply it found running"
            );

            // The running apply finishes; only then does the exit proceed.
            let _ = release_tx.send(());
            holder.join().expect("the running apply ends");
            waiter.join().expect("the exit proceeds");
            assert!(
                entered.load(Ordering::SeqCst),
                "the exit proceeds once the apply finished"
            );
        });
    }
}
