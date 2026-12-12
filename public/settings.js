/*
 * Speechek's settings window.
 *
 * Four sections — Recognition, Providers, General and History — over the
 * native commands of `preferences.rs`. This page is a view of a native draft:
 * every keystroke in the Gemini key field travels to the shell as a
 * revision-checked compare-and-set, and nothing here keeps a secret after the
 * field is hidden.
 *
 * Invariants worth knowing before editing:
 *
 *  - Listeners are registered before the first `settings_open`, because the
 *    shell may hand over a section request the moment the page is ready.
 *  - Views are accepted only for the draft they name, and commands carry the
 *    revision of the last accepted view, so a late answer can never overwrite
 *    a newer draft.
 *  - The ordinary settings apply themselves: a mode change is sent at once,
 *    and it never carries the launcher chord, so an old view cannot
 *    put a stale hotkey back. The key list is different — it stays a draft
 *    until «Применить ключи», and only that action writes the key store.
 *  - The launcher chord is typed, never captured: the field only holds text,
 *    Enter and leaving it send the completed string through the same serial
 *    queue, and no reply may repaint text typed after the snapshot it answers.
 *    A press of the running chord while the field is focused is written into
 *    the field by the shell, which Windows hands the key to instead of the
 *    page; the field's own state is reported back tagged with this document's
 *    identity and a sequence, so reordered or leftover signals cannot move it.
 *  - A revealed list lives in one textarea and nowhere else. `revealEpoch`
 *    grows synchronously before anything hides it, and a reveal answer that
 *    lost its epoch is dropped instead of drawn.
 *  - Text typed into the editor survives an IPC failure: the field stays
 *    visible with its text and an error, never silently cleared.
 *  - A close request is merged, not queued: a quit that arrives behind a close
 *    upgrades the one flow, and the flow re-reads the reason after each await.
 *  - Text from the shell and from the settings file is untrusted: it reaches
 *    the document through textContent or textarea.value only.
 *  - An OpenAI-compatible connection card is a draft of this page alone: it is
 *    sent whole by «Применить», the shell validates it again and is the one
 *    that decides whether a saved key may travel to a new address. A typed or
 *    revealed connection key leaves the DOM after an apply, when the Providers
 *    section is left and when the window closes; the shell hears only whether
 *    some card is unapplied, so its own close and quit can ask about it.
 */

/** The runtime language snapshot every accepted view carries goes to here. */
import { acceptLanguageSnapshot, initI18n, onLanguageChange, applyTranslations, formatMessage, formatError, keyCountText, refreshLanguageSnapshot } from './i18n.js';

/** The shell asks for a section; it is sent after the window is shown. */
const EVENT_OPEN_REQUEST = 'speechek:settings-open-request';
/** The window was asked to close (its own close button, or the app quitting). */
const EVENT_CLOSE_REQUEST = 'speechek:settings-close-request';
/** A dictation started or ended, so the hotkey must not be changed now. */
const EVENT_DICTATION_STATE = 'speechek:dictation-state';
/**
 * The launcher chord was pressed while the chord field holds the keyboard.
 * Windows hands such a press to the shell rather than to the page, so the
 * field cannot see the keys: the payload names the chord the shell is running,
 * and writing it here is the same gesture as typing it.
 */
const EVENT_HOTKEY_KEY = 'speechek:settings-hotkey-key';
/** The history store changed: the list is a read of it, not of a draft. */
const EVENT_HISTORY_CHANGED = 'speechek:history-changed';


const CMD = {
  open: 'settings_open',
  updateGeneral: 'settings_update_general',
  listInputDevices: 'settings_list_input_devices',
  updateHotkey: 'settings_update_hotkey',
  updateVocabulary: 'settings_update_vocabulary',
  hotkeyCapture: 'settings_hotkey_capture',
  setKeys: 'settings_set_keys',
  reveal: 'settings_reveal_keys',
  clear: 'settings_clear_keys',
  check: 'settings_check_keys',
  applyKeys: 'settings_apply_keys',
  close: 'settings_close',
  action: 'settings_action',
  setAutostart: 'settings_set_autostart',
  historyList: 'history_list',
  historyAudio: 'history_audio',
  historyRetry: 'history_retry',
  historyDelete: 'history_delete',
  historyClear: 'history_clear',
  historySaveAudio: 'history_save_audio',
  applyConnection: 'settings_apply_connection',
  deleteConnection: 'settings_delete_connection',
  checkConnection: 'settings_check_connection',
  listConnectionModels: 'settings_list_connection_models',
  revealConnectionKey: 'settings_reveal_connection_key',
  setConnectionsDirty: 'settings_set_connections_dirty',
};

const SECTIONS = ['recognition', 'providers', 'general', 'history'];
/** Section names the shell may still send from before the Providers section existed. */
const LEGACY_SECTIONS = Object.freeze({ keys: 'providers' });
const MODES = ['live', 'smart', 'verbatim'];
/** The catalog names of the Gemini modes, for labels this page writes itself. */
const MODE_LABEL_KEYS = Object.freeze({ live: 'ModeLiveLabel', smart: 'ModeSmartLabel', verbatim: 'ModeVerbatimLabel' });
/** How long typing may rest before the draft is told about it. */
const TYPING_IDLE_MS = 350;
/**
 * Why the chord field is locked while a dictation runs; native
 * `DICTATION_ACTIVE` stays the backstop against the race.
 */
const DICTATION_HINT = msg('SettingsDictationHint');
/**
 * Why the autostart switch is mixed and disabled; the shell could not read the
 * registration it would have to change.
 */
const AUTOSTART_UNKNOWN = msg('SettingsAutostartUnknown');
/**
 * The term count above which Google's own guidance says a vocabulary stops
 * helping: the field still accepts it, the notice just recommends less.
 */
const VOCABULARY_RECOMMENDED = 100;


const tauri = globalThis.__TAURI__;
let shell = Boolean(tauri?.core?.invoke && tauri?.event?.listen);

const el = (id) => document.getElementById(id);

const notice = el('preview-notice');
const tabs = Object.fromEntries(SECTIONS.map((name) => [name, el(`tab-${name}`)]));
const panels = Object.fromEntries(SECTIONS.map((name) => [name, el(`panel-${name}`)]));
const providerPicker = el('provider-picker');
const configureProvider = el('configure-provider');
const providerNotice = el('provider-notice');
const geminiRecognition = el('gemini-recognition');
const connectionRecognition = el('connection-recognition');
const providerSummaryTitle = el('provider-summary-title');
const providerSummary = el('provider-summary');
const providersEmpty = el('providers-empty');
const geminiCard = el('gemini-card');
const geminiStatus = el('gemini-status');
const connectionList = el('connection-list');
const connectionAdd = el('connection-add');
const connectionTemplate = el('connection-template');
const modePicker = el('mode-picker');
const muteToggle = el('mute-during-recording');
const autostartToggle = el('autostart-enabled');
const autostartNotice = el('autostart-notice');
const autostartError = el('autostart-error');
const generalError = el('general-error');
const hotkeyInput = el('hotkey-input');
const hotkeyState = el('hotkey-state');
const hotkeyError = el('hotkey-error');
const deviceSelect = el('input-device');
const deviceNotice = el('device-notice');
const deviceError = el('device-error');
const dictationPrimary = el('dictation-language-primary');
const dictationSecondary = el('dictation-language-secondary');
const vocabularyText = el('vocabulary-text');
const vocabularyNotice = el('vocabulary-notice');
const vocabularyError = el('vocabulary-error');
const keysSummary = el('keys-summary');
const keysError = el('keys-error');
const keyReveal = el('keys-reveal');
const keyApply = el('keys-apply');
const keyClear = el('keys-clear');
const keyCheck = el('keys-check');
const keysEditor = el('keys-editor');
const keysEditorLabel = el('keys-editor-label');
const keysEditorHelp = el('keys-editor-help');
const keysText = el('keys-text');
const keysCheckSummary = el('keys-check-summary');
const keysResults = el('keys-check-results');
const statusLine = el('status');
const partialWarning = el('partial-warning');
const actionLab = el('action-lab');
const dialogClose = el('dialog-close');
const dialogCloseTitle = el('dialog-close-title');
const dialogCloseText = el('dialog-close-text');
const dialogCloseSave = el('dialog-close-save');
const dialogCloseDiscard = el('dialog-close-discard');
const dialogCloseReturn = el('dialog-close-return');
const dialogConfirm = el('dialog-confirm');
const dialogConfirmText = el('dialog-confirm-text');
const dialogConfirmOk = el('dialog-confirm-ok');
const dialogConfirmCancel = el('dialog-confirm-cancel');
const historyError = el('history-error');
const historyList = el('history-list');
const historyEmpty = el('history-empty');
const historyLimit = el('history-limit');
const historyClear = el('history-clear');

// Translation-only display state: never stores editor values or changes controls.
const retainedText = new Map();
let catalogReady = false;
let runtimeLanguage = null;
const languageSelect = el('ui-language');
const titleSuffix = document.title.match(/\s(?:\[(?:Dev|Test)\]|\((?:Dev|Test)\)|— (?:Dev|Test)|(?:Dev|Test))$/)?.[0] ?? '';
document.querySelector('title')?.removeAttribute('data-i18n');

function msg(key, args = {}) {
  return { key, args };
}

function displayText(value) {
  if (value === '' || value == null) return '';
  if (typeof value === 'string' || typeof value === 'number') return String(value);
  if (Object.hasOwn(value, 'keyCount')) return keyCountText(value.keyCount);
  if (typeof value.key === 'string') {
    const args = {};
    for (const [name, arg] of Object.entries(value.args || {})) {
      args[name] = arg && typeof arg === 'object' ? displayText(arg) : arg;
    }
    return formatMessage({ key: value.key, args });
  }
  return formatError(value);
}

function setText(node, value, property = 'textContent') {
  let state = retainedText.get(node);
  if (!state) retainedText.set(node, state = {});
  state[property] = value;
  node[property] = displayText(value);
}

function keyErrorMessage(error) {
  return typeof error.line === 'number'
    ? msg('SettingsErrorAtLine', { line: error.line, message: error })
    : messageOf(error);
}

function translateSettings(language) {
  if (language === 'en' || language === 'ru') runtimeLanguage = language;
  // An event may arrive before its command reply, or from another window.
  // Reflect committed language only when no picker intent is outstanding.
  if (pendingLanguage === null && runtimeLanguage !== null) languageSelect.value = runtimeLanguage;
  applyTranslations();
  // The language names sort in the interface language: a switch re-sorts both
  // pickers and keeps the choice on screen.
  if (view !== null) renderDictationLanguages(selectedDictationLanguages());
  // The connection language lists sort the same way, and the provider picker
  // names Gemini without keys in the interface language.
  for (const card of connections) fillConnectionLanguages(card);
  if (view !== null) renderProvider();
  // A repaint in the new language rebuilds the history rows: their times and
  // status words are written by this page, not annotated in the markup.
  if (historyView !== null) renderHistory();
  paintHistoryControls();
  for (const [node, state] of retainedText) {
    if (!node.isConnected) {
      retainedText.delete(node);
      continue;
    }
    for (const [property, value] of Object.entries(state)) node[property] = displayText(value);
  }
  document.title = `${formatMessage(msg('SettingsDocumentTitle'))}${titleSuffix}`;
}

/* -------------------------------------------------------------------------- */
/* State                                                                       */
/* -------------------------------------------------------------------------- */

/** Newest accepted SettingsView, or null before the first open / after close. */
let view = null;
/** Rendered section. Only this page moves it; the shell only requests one. */
let section = 'recognition';
/** Section named by the newest shell request, applied after the next open. */
let pendingSection = null;
/** Describes the editor currently on screen: hidden | revealed | replace. */
let editorMode = 'hidden';
/**
 * Edit generation of the field, and the generation the shell has accepted.
 * Acceptance is bound to the generation, never to a copy of the text: a reply
 * that arrives after the user typed again cannot mark the newer text as sent,
 * and nothing but the field itself ever holds the list.
 */
let editEpoch = 0;
let acceptedEpoch = -1;
/** True once a save in this session ended partially; it needs acknowledging. */
let partialObligation = false;
/** The last key-list failure echoed into the status line, if any. */
let keyErrorEcho = '';
/** True once the user typed into a replacement list, so a blank field is theirs. */
let replaceTouched = false;
/** Grows whenever a revealed list must stop being current. */
let revealEpoch = 0;
/** True while a reveal answer may still be drawn. */
let revealIntent = false;
/** The chord the shell last reported as applied; the fallback an error names. */
let appliedHotkey = '';
/** Grows with every submitted chord: a reply of an older intent reports nothing. */
let hotkeyIntent = 0;
/** True while the field holds text the shell has not taken; a view never erases it. */
let hotkeyDirty = false;
/** The last snapshot handed to the queue: { value, intent, fieldEpoch, pending, ok }. */
let hotkeySubmit = null;
/** Grows on every keystroke in the chord field, so a late answer cannot claim it. */
let hotkeyFieldEpoch = 0;
/** The wording of a refused chord, kept under the field until the user edits. */
let hotkeyFailure = '';
/** The text last handed to the queue; a blur of it is the same gesture. */
let hotkeyChangeBaseline = null;
/** The shell reports an ongoing dictation; the hotkey must not change now. */
let dictationActive = false;
/**
 * The identity of the settings document this page is, as the shell answered
 * it. Every field report is tagged with it, so a report that is still in
 * flight when the page reloads cannot move the field state of the document
 * that replaced it. `null` until the handshake has answered.
 */
let hotkeySignalDoc = null;
/** Grows with every report sent; the shell applies only a newer one. */
let hotkeySignalSeq = 0;
/** The handshake in flight, so a second focus does not start another one. */
let hotkeyHandshake = null;
/** A command that disables the whole form is in flight. */
let busy = false;
/** A close request is being resolved; further ones only merge into it. */
let closePending = false;
/** The close request this page still has to answer: null, 'close' or 'quit'. */
let pendingCloseReason = null;
/** The close reason whose partial-persistence warning was already agreed to. */
let partialConsentedFor = null;
/** Grows with every general interaction: an older answer must not repaint. */
let generalIntent = 0;
/** General sends that have not settled yet; their views must not repaint. */
let generalInFlight = 0;
/**
 * An autostart change that has not settled yet: its own optimistic value stays
 * on the switch until its answer lands, and a refusal rolls it back.
 */
let autostartInFlight = 0;
/** The wording of a refused autostart change, kept under the switch until the
 * next attempt; a repainted view never clears it on its own. */
let autostartFailure = '';
/** Grows with every activation re-read of the registration: only the newest
 * answer may update the value the page took from a focus. */
let autostartRefreshEpoch = 0;
/**
 * The language the user chose but the shell has not confirmed yet. It travels
 * with every general change, so a choice made while another send is in flight
 * cannot put the old language back; until the selector exists it stays null
 * and the running document's language travels instead.
 */
let pendingLanguage = null;
/**
 * The vocabulary field's own state: its own command, its own intent counter and
 * its own snapshot in the queue, like the chord field — but, unlike the chord,
 * it may be edited while a dictation runs, because a session already running
 * keeps the snapshot it began with.
 */
let vocabularyIntent = 0;
/** True while the field holds text the shell has not taken; a view never erases it. */
let vocabularyDirty = false;
/** The last snapshot handed to the queue: { value, intent, fieldEpoch, pending }. */
let vocabularySubmit = null;
/** Grows on every keystroke in the vocabulary field, so a late answer cannot claim it. */
let vocabularyFieldEpoch = 0;
/** The wording of a refused vocabulary, kept under the field until the user edits. */
let vocabularyFailure = '';
/** The text last handed to the queue; a blur of it is the same gesture. */
let vocabularyChangeBaseline = null;
/**
 * The device picker holds a choice the shell has not confirmed yet. It travels
 * with every later general change until an answer reports it; `null` is the
 * system default, and the flag says the value is the user's rather than the
 * draft's.
 */
let deviceDirty = false;
let pendingDevice = null;
/** The newest enumeration answer: null until one lands successfully. */
let deviceList = null;
/** Grows with every request, so an answer for an abandoned draft is dropped. */
let deviceEpoch = 0;
/** True while one enumeration is on its way; focus cannot stack more. */
let deviceLoading = false;
/** The wording of a refused device change, kept under the picker until the
 * user edits it; the enumeration has its own line so a repainted view may
 * clear one without the other. */
let deviceFailure = '';
/** Why the host's device list could not be read; cleared by a later success. */
let deviceListFailure = '';
/**
 * The provider picker holds a choice the shell has not confirmed yet. Like the
 * device, it travels with every later general change until a view names it,
 * and a refused change gives the picker back to the view.
 */
let providerDirty = false;
let pendingProvider = null;
/** Counts dictation events, so an older view cannot undo the newest one. */
let dictationEvents = 0;
/** The page dropped its draft after a successful close. */
let closed = true;

let typingTimer = null;
/** Every state-changing command is serialised through this chain. */
let queue = Promise.resolve();

const unlisteners = [];

/* -------------------------------------------------------------------------- */
/* Small helpers                                                               */
/* -------------------------------------------------------------------------- */

function payloadOf(event) {
  return event && typeof event === 'object' && 'payload' in event ? event.payload : event;
}

function errorOf(cause) {
  if (cause && typeof cause === 'object') return cause;
  if (typeof cause === 'string') {
    try {
      const parsed = JSON.parse(cause);
      if (parsed && typeof parsed === 'object' && !Array.isArray(parsed)) return parsed;
    } catch {
      // The shell answered with a plain string; its text is the only detail.
      return { code: 'INTERNAL', message: cause };
    }
  }
  return { code: 'INTERNAL', message: '' };
}

function messageOf(error) {
  return error;
}

function setStatus(text) {
  setText(statusLine, text);
}

function show(node) {
  node.hidden = false;
}

function hide(node) {
  node.hidden = true;
}

function clearChildren(node) {
  while (node.firstChild) node.removeChild(node.firstChild);
}

function setError(node, text) {
  setText(node, text);
  node.hidden = text === '';
}


function invoke(command, args) {
  return tauri.core.invoke(command, args);
}

/**
 * Tells the shell whether the chord field owns the keyboard. Fire and forget:
 * the flag only gates a new take, so a lost signal is corrected by the next
 * focus, blur or pagehide, and nothing on this page waits for an answer.
 *
 * Each report carries the identity of this document and a number of its own.
 * The shell applies only a report of the document it has loaded and only when
 * that number is newer than the last one it applied, so two `invoke`s that
 * arrive in the wrong order cannot write a focus state that is no longer true,
 * and a report left over from a page that was already replaced is dropped.
 */
function signalHotkeyField(active) {
  if (!shell) return;
  if (hotkeySignalDoc === null) {
    // The identity is not known yet (the handshake is still in flight, or it
    // failed): ask for it again, so a focus that happens meanwhile is reported
    // as soon as the answer arrives instead of being lost.
    void handshakeHotkeyField();
    return;
  }
  hotkeySignalSeq += 1;
  invoke(CMD.hotkeyCapture, {
    document: hotkeySignalDoc,
    sequence: hotkeySignalSeq,
    active: active === true,
  }).catch(() => {});
}

/**
 * Reads the identity of this settings document from the shell and reports the
 * field state that holds at that moment. A handshake, not a report: it changes
 * nothing natively, so a page that was replaced before its handshake arrived
 * cannot move the field of the document that replaced it.
 */
function handshakeHotkeyField() {
  if (!shell || hotkeyHandshake !== null) return hotkeyHandshake;
  hotkeyHandshake = invoke(CMD.hotkeyCapture, { document: 0, sequence: 0, active: false })
    .then((doc) => {
      if (typeof doc !== 'number') return;
      hotkeySignalDoc = doc;
      // What holds right now is what the shell has to have: a focus that
      // happened while the handshake was in flight is not lost.
      signalHotkeyField(hotkeyFieldHoldsKeyboard());
    })
    .catch(() => {
      // The shell keeps the field released until a report gets through; the
      // next focus, blur or pagehide starts this handshake over.
    })
    .finally(() => {
      hotkeyHandshake = null;
    });
  return hotkeyHandshake;
}

/** Whether the chord field is where this window's keystrokes go. */
function hotkeyFieldHoldsKeyboard() {
  return document.activeElement === hotkeyInput && !hotkeyInput.disabled;
}

/** The single writer of `queue`; nothing else may touch it. */
function enqueue(task) {
  const started = queue.then(task, task);
  queue = started.then(
    () => undefined,
    () => undefined,
  );
  return started;
}

/** Waits until every enqueued command has settled. */
async function drainQueue() {
  let seen = null;
  while (seen !== queue) {
    seen = queue;
    await seen;
  }
}

/* -------------------------------------------------------------------------- */
/* Rendering                                                                   */
/* -------------------------------------------------------------------------- */

function selectedMode() {
  const checked = modePicker.querySelector('input[name="transcription-mode"]:checked');
  return checked ? checked.value : 'live';
}

/** The chosen device the general form carries: the user's pick while the shell
 * has not confirmed it, otherwise the stored id, or `null` for the system
 * default. It never reads the select's display, so a list that failed to load
 * cannot turn a saved device into the system default behind the user's back. */
function currentInputDevice() {
  if (deviceDirty) return pendingDevice;
  const device = view?.settings?.input_device;
  return typeof device === 'string' && device !== '' ? device : null;
}

/** The language the general form carries: the picker's choice until the shell
 * confirms it, otherwise the running document's language. */
function generalLanguage() {
  if (pendingLanguage !== null) return pendingLanguage;
  if (runtimeLanguage !== null) return runtimeLanguage;
  const language = view?.settings?.language;
  return language === 'en' || language === 'ru' ? language : 'en';
}

function renderSection() {
  for (const name of SECTIONS) {
    const on = name === section;
    tabs[name].setAttribute('aria-selected', on ? 'true' : 'false');
    tabs[name].tabIndex = on ? 0 : -1;
    panels[name].hidden = !on;
  }
}

/** Whether the page may take a new intent right now: the settings controls and
 * the history list follow the same gate. */
function controlsReady() {
  return catalogReady && !formDisabled && view !== null && !busy && !closed && !closePending;
}

function renderControls() {
  // A close flow in flight freezes the page too: its own settings_close answer
  // must not be raced by a new chord or general intent, and a late answer must
  // not revive the draft the close is dropping.
  const ready = controlsReady();
  // An explicit Apply keys or a close holds the page; a dictation forbids a
  // chord change. Neither one may touch the text already typed in the field.
  const usable = ready;
  keyReveal.disabled = !usable;
  keyApply.disabled = !usable;
  keyClear.disabled = !usable;
  keyCheck.disabled = !usable;
  muteToggle.disabled = !usable;
  // An unreadable registration leaves the switch mixed and disabled: a control
  // that cannot confirm its own state must not look actionable.
  autostartToggle.disabled = !usable || autostartState() === null;
  // The lab is a second window over a running take: it stays closed until the
  // dictation ends, while everything that does not touch the chord stays live.
  actionLab.disabled = !ready || dictationActive;
  modePicker.querySelectorAll('input').forEach((input) => {
    input.disabled = !usable;
  });
  // A field that is being disabled cannot hold the keyboard any more: the
  // shell has to hear about it even when no blur follows the disabling.
  const hotkeyWasHeld = hotkeyFieldHoldsKeyboard();
  hotkeyInput.disabled = !usable || dictationActive;
  if (hotkeyWasHeld && hotkeyInput.disabled) signalHotkeyField(false);
  // The vocabulary is editable even during a dictation: the session that is
  // already running holds the snapshot it began with, so only the next
  // recording can be affected by a change made here.
  vocabularyText.disabled = !usable;
  deviceSelect.disabled = !usable;
  dictationPrimary.disabled = !usable;
  dictationSecondary.disabled = !usable;
  languageSelect.disabled = !usable;
  providerPicker.disabled = !usable;
  connectionAdd.disabled = !usable;
  renderConnections();
  paintHistoryControls();
}

function renderHotkey() {
  const hotkey = view?.settings && typeof view.settings.hotkey === 'string' ? view.settings.hotkey : '';
  // The applied chord is remembered even while the field is mid-edit: an error
  // line about it must name a chord the shell really has.
  appliedHotkey = hotkey;
  // The field belongs to the user the moment it holds text the shell has not
  // taken: a view that paints a general or key answer must not erase it.
  if (!hotkeyDirty && hotkeyInput.value !== hotkey) hotkeyInput.value = hotkey;
  const native = view?.hotkeyErrorUi ? { ui: view.hotkeyErrorUi } : view?.hotkeyError ? { message: view.hotkeyError } : '';
  setError(hotkeyError, native || hotkeyFailure);
}

/**
 * The vocabulary field. Like the chord, it belongs to the user while it holds
 * text the shell has not taken, so a view never erases an edit; and a send
 * that lands repaints it from the reported list, so the user sees the
 * normalization the shell applied — trimmed terms, dropped empty lines and
 * repeats — instead of the text that was typed.
 *
 * The line under the field is its own: the term count, plus Google's
 * recommendation once the list grows past it. An empty vocabulary paints no
 * line at all.
 */
function renderVocabulary() {
  const reported = view?.settings && Array.isArray(view.settings.custom_vocabulary) ? view.settings.custom_vocabulary : null;
  const terms = reported === null ? [] : reported.filter((term) => typeof term === 'string');
  const text = terms.join('\n');
  if (!vocabularyDirty && vocabularyText.value !== text) vocabularyText.value = text;
  if (terms.length === 0) setText(vocabularyNotice, '');
  else if (terms.length <= VOCABULARY_RECOMMENDED) setText(vocabularyNotice, msg('SettingsVocabularyCount', { count: terms.length }));
  else setText(vocabularyNotice, msg('SettingsVocabularyCountOverRecommended', { count: terms.length, recommended: VOCABULARY_RECOMMENDED }));
  setError(vocabularyError, vocabularyFailure);
}

/** The dictation-language hints the pickers show: `[]` is Auto-detect. */
function selectedDictationLanguages() {
  const primary = dictationPrimary.value;
  if (primary === '') return [];
  const secondary = dictationSecondary.value;
  return secondary !== '' && secondary !== primary ? [primary, secondary] : [primary];
}

/**
 * Rebuilds both dictation-language pickers for `chosen`, sorted by the names
 * the interface language gives them. The second picker shows only beside a
 * chosen first language and never offers that language again.
 */
function renderDictationLanguages(chosen) {
  const reported = Array.isArray(view?.dictationLanguageOptions) ? view.dictationLanguageOptions : [];
  const options = reported.filter((option) => typeof option?.code === 'string' && typeof option?.label === 'string');
  const collator = new Intl.Collator(runtimeLanguage ?? 'en', { sensitivity: 'base' });
  options.sort((a, b) => collator.compare(displayText(msg(a.label)), displayText(msg(b.label))));
  const known = new Set(options.map((option) => option.code));
  const codes = Array.isArray(chosen) ? chosen.filter((code) => known.has(code)) : [];
  const [primary = '', secondary = ''] = codes;
  const fill = (select, empty, skip) => {
    clearChildren(select);
    for (const [value, label] of [['', empty], ...options.filter((option) => option.code !== skip).map((option) => [option.code, msg(option.label)])]) {
      const node = document.createElement('option');
      node.value = value;
      setText(node, label);
      select.appendChild(node);
    }
  };
  fill(dictationPrimary, msg('SettingsDictationLanguageAuto'), null);
  fill(dictationSecondary, msg('SettingsDictationLanguageNoSecond'), primary);
  dictationPrimary.value = primary;
  dictationSecondary.value = primary === '' || secondary === primary ? '' : secondary;
  dictationSecondary.hidden = primary === '';
}

function renderGeneral() {
  const mode = view?.settings && MODES.includes(view.settings.mode) ? view.settings.mode : null;
  if (mode !== null) {
    const input = modePicker.querySelector(`input[name="transcription-mode"][value="${mode}"]`);
    if (input) input.checked = true;
  }
  // The mute switch is painted from the same snapshot the mode is: a view that
  // may repaint the general controls is the truth about both of them, and a
  // send in flight keeps this painting away until its own answer lands.
  muteToggle.checked = view?.settings?.mute_during_recording === true;
  // The autostart switch is painted from the same view as the other general
  // controls: a send in flight keeps this painting away until its answer lands.
  renderAutostart();
  if (pendingLanguage === view?.settings?.language) pendingLanguage = null;
  languageSelect.value = generalLanguage();
  renderDictationLanguages(view?.settings?.dictation_languages);
  // The limit select follows the same snapshot as the controls around it, and a
  // value the shell would refuse is never painted onto it.
  const limit = view?.settings?.history_limit;
  if (typeof limit === 'number' && historyLimit.querySelector(`option[value="${limit}"]`) !== null) {
    historyLimit.value = String(limit);
  }
  renderDevices();
  renderProvider();
  // A painted native view is the truth about the controls: a complaint about an
  // earlier attempt has been answered by it.
  setError(generalError, '');
}

/* -------------------------------------------------------------------------- */
/* Provider picker                                                            */
/* -------------------------------------------------------------------------- */

/** The providers the view names: Gemini and every applied connection. */
function providerEntries() {
  const reported = Array.isArray(view?.providers) ? view.providers : [];
  return reported.filter((entry) => entry && typeof entry.id === 'string' && typeof entry.name === 'string');
}

/** The provider the general form carries: the user's pick while the shell has
 * not confirmed it, otherwise the stored one. Never a substitute: a stored
 * provider that is unavailable stays the value until the user picks another. */
function currentProvider() {
  if (providerDirty) return pendingProvider;
  return typeof view?.provider === 'string' && view.provider !== '' ? view.provider : 'gemini';
}

/**
 * The picker, and below it what the chosen provider has: the Gemini fields,
 * or one summary line of a connection. An unavailable choice is named as such
 * and kept, exactly like a saved microphone the host does not have.
 */
function renderProvider() {
  if (view === null) return;
  if (providerDirty && pendingProvider === view.provider) {
    providerDirty = false;
    pendingProvider = null;
  }
  const chosen = currentProvider();
  const entries = providerEntries();
  const selected = entries.find((entry) => entry.id === chosen && entry.available === true) ?? null;
  clearChildren(providerPicker);
  if (selected === null) {
    const option = document.createElement('option');
    option.value = chosen;
    option.disabled = true;
    setText(option, msg('SettingsRecognitionProviderUnavailable'));
    providerPicker.appendChild(option);
  }
  for (const entry of entries) {
    const option = document.createElement('option');
    option.value = entry.id;
    option.disabled = entry.available !== true;
    // A provider's name is data: Gemini's own, or the one the user gave a connection.
    setText(option, entry.kind === 'gemini' && entry.available !== true ? msg('SettingsRecognitionGeminiNoKeys') : entry.name);
    providerPicker.appendChild(option);
  }
  providerPicker.selectedIndex = selected === null ? 0 : Array.from(providerPicker.options).findIndex((option) => option.value === selected.id);

  geminiRecognition.hidden = selected?.kind !== 'gemini';
  const connection = selected?.kind === 'openai' ? selected : null;
  connectionRecognition.hidden = connection === null;
  if (connection !== null) renderProviderSummary(connection);
  if (selected === null) {
    const anyAvailable = entries.some((entry) => entry.available === true);
    setText(providerNotice, msg(anyAvailable ? 'SettingsRecognitionChooseProvider' : 'SettingsRecognitionNoProvider'));
    show(providerNotice);
  } else {
    setText(providerNotice, '');
    hide(providerNotice);
  }
}

/** One line about the chosen connection: everything else lives in its card. */
function renderProviderSummary(entry) {
  setText(providerSummaryTitle, msg('SettingsRecognitionSummaryTitle', { name: entry.name }));
  const parts = [
    ['SettingsRecognitionSummaryHost', hostOf(entry.transcription_url)],
    ['SettingsRecognitionSummaryModel', typeof entry.model === 'string' ? entry.model : ''],
    ['SettingsRecognitionSummaryLanguage', entry.language ? connectionLanguageLabel(entry.language) : msg('SettingsConnectionLanguageAuto')],
  ];
  if (entry.cleanup?.enabled === true) parts.push(['SettingsRecognitionSummaryCleanup', entry.cleanup.model]);
  if (Number.isSafeInteger(entry.max_fragment_seconds)) {
    parts.push(['SettingsRecognitionSummaryFragments', msg('SettingsRecognitionSummaryFragmentsValue', { seconds: entry.max_fragment_seconds })]);
  }
  clearChildren(providerSummary);
  parts.forEach(([label, value], index) => {
    if (index > 0) providerSummary.append(' · ');
    const name = document.createElement('span');
    setText(name, msg(label));
    const strong = document.createElement('b');
    setText(strong, value);
    providerSummary.append(name, ': ', strong);
  });
}

function hostOf(address) {
  try {
    return new URL(address).host;
  } catch {
    return '';
  }
}

/** Opens the card of the provider the picker names. */
async function configureChosenProvider() {
  if (view === null) return;
  const chosen = currentProvider();
  await switchSection('providers');
  const card = chosen.startsWith(CONNECTION_PREFIX) ? connections.find((item) => item.id === chosen.slice(CONNECTION_PREFIX.length)) : null;
  const target = card ? card.el : geminiCard;
  target.scrollIntoView({ block: 'start' });
  target.focus({ preventScroll: true });
}

/* -------------------------------------------------------------------------- */
/* Device picker                                                              */
/* -------------------------------------------------------------------------- */

/** Names the device failure and the enumeration failure, the user's own edit
 * first: the refusal of a change outranks a stale list, and a repainted view
 * clears only the first. */
function paintDeviceError() {
  setError(deviceError, deviceFailure || deviceListFailure);
}

/**
 * The picker's options and its own notice. The list is rebuilt from the newest
 * enumeration plus whatever the general form currently carries, so neither a
 * saved device the host no longer has nor a choice the shell has not confirmed
 * yet can vanish from the control while the document still names it. The
 * stored value itself is never rewritten here.
 */
function renderDevices() {
  if (view === null) return;
  const saved =
    typeof view.settings?.input_device === 'string' && view.settings.input_device !== ''
      ? view.settings.input_device
      : null;
  const listed = Array.isArray(deviceList) ? deviceList : [];
  // The shell's answer to a pending choice: the flag goes away the moment the
  // draft names the same device (or the same system default), and a view may
  // then repaint the picker freely.
  if (deviceDirty && (pendingDevice ?? '') === (saved ?? '')) {
    deviceDirty = false;
    pendingDevice = null;
  }
  const chosen = deviceDirty ? pendingDevice : saved;
  const options = new Map();
  options.set('', msg('SettingsSystemDevice'));
  for (const device of listed) {
    if (!device || typeof device.id !== 'string' || device.id === '') continue;
    const name = typeof device.name === 'string' && device.name !== '' ? device.name : device.id;
    options.set(device.id, device.isDefault === true ? msg('SettingsDeviceDefault', { name }) : name);
  }
  // A device the list does not know - the host's list is unreadable, or the
  // device is gone - stays on screen as its own entry, so the picker never
  // shows the system default for a document that names something else.
  for (const value of [saved, chosen]) {
    if (typeof value !== 'string' || value === '' || options.has(value)) continue;
    options.set(
      value,
      deviceList === null
        ? msg('SettingsDeviceListUnavailable')
        : msg('SettingsDeviceUnavailable'),
    );
  }
  clearChildren(deviceSelect);
  for (const [value, label] of options) {
    const option = document.createElement('option');
    option.value = value;
    setText(option, label);
    deviceSelect.appendChild(option);
  }
  deviceSelect.value = typeof chosen === 'string' ? chosen : '';
  // A painted view is the shell's own answer to the last device change: the
  // refusal of an earlier attempt stops being current.
  if (!deviceDirty) {
    deviceFailure = '';
    paintDeviceError();
  }
  renderDeviceNotice(saved, listed);
}

/** The picker's own line: a saved device the host does not have is named, so
 * the silent fall back to the system microphone is not a surprise. The
 * enumeration failure has its own line under the select and is not repeated
 * here. */
function renderDeviceNotice(saved, listed) {
  const missing = saved !== null && Array.isArray(deviceList) && !listed.some((device) => device && device.id === saved);
  if (!missing) {
    setText(deviceNotice, '');
    return;
  }
  setText(deviceNotice, msg('SettingsDeviceMissingNotice'));
}

/**
 * Re-reads the host's input devices. The request is not part of the command
 * queue: it changes nothing, and queuing it behind an apply would only delay
 * the answer. One read at a time, so a focus event that arrives while one is on
 * its way does not stack a second. A failed read keeps the options on screen
 * and the saved choice untouched, and names the failure under the field.
 */
async function refreshDevices() {
  if (view === null || closed || !shell || deviceLoading) return;
  deviceLoading = true;
  const epoch = ++deviceEpoch;
  try {
    const listed = await invoke(CMD.listInputDevices, {});
    if (epoch === deviceEpoch) {
      deviceList = Array.isArray(listed) ? listed : [];
      deviceListFailure = '';
    }
  } catch (cause) {
    if (epoch === deviceEpoch) deviceListFailure = messageOf(errorOf(cause));
  } finally {
    deviceLoading = false;
    if (epoch === deviceEpoch) {
      paintDeviceError();
      renderDevices();
    }
  }
}

/**
 * Wording of the one control that opens the key field. With the key store
 * unavailable there is nothing to reveal, so the same control opens an empty
 * editor instead of promising a list the shell cannot read.
 */
function revealLabel() {
  if (editorMode === 'revealed') return msg('SettingsHideKeys');
  if (editorMode === 'replace') return msg('SettingsEnterKeys');
  if (view !== null && view.secretsStatus === 'unavailable') return msg('SettingsEnterKeys');
  return msg('SettingsRevealKeys');
}

function keysSummaryText() {
  const count = typeof view?.keyCount === 'number' ? view.keyCount : 0;
  if (view?.keyError) {
    return msg('SettingsKeysInvalidSummary', { count: { keyCount: count } });
  }
  if (view.secretsStatus === 'unavailable') {
    if (view.keysChanged) {
      return msg('SettingsKeysReplacementSummary', { count: { keyCount: count } });
    }
    return msg('SettingsStoreUnavailableSummary');
  }
  if (view.keysChanged) {
    return msg('SettingsKeysChangedSummary', { count: { keyCount: count } });
  }
  if (view.secretsStatus === 'missing') {
    return msg('SettingsNoKeysSummary');
  }
  return msg('SettingsKeysSavedSummary', { count: { keyCount: count } });
}

function renderKeys() {
  if (view === null) return;
  setText(keysSummary, keysSummaryText());
  // The card's own status names what dictation can use now, not the draft.
  const gemini = providerEntries().find((entry) => entry.kind === 'gemini');
  if (gemini?.available === true) {
    const applied = view.keysChanged !== true && typeof view.keyCount === 'number';
    setText(geminiStatus, applied
      ? msg('SettingsProvidersGeminiApplied', { count: { keyCount: view.keyCount } })
      : msg('SettingsConnectionStatusApplied'));
    geminiStatus.dataset.kind = 'ok';
  } else {
    setText(geminiStatus, msg('SettingsProvidersGeminiNoKeys'));
    delete geminiStatus.dataset.kind;
  }
  // Nothing can dictate yet: the section says what to do about it.
  providersEmpty.hidden = providerEntries().some((entry) => entry.available === true);
  if (view.keyError) {
    setError(keysError, keyErrorMessage(view.keyError));
  } else {
    setError(keysError, '');
  }
  // The one control that opens the field carries the wording of what it will
  // do next: reveal the saved list, hide it, or open an empty editor when the
  // store cannot be read.
  setText(keyReveal, revealLabel());
  const partial = view.partialPersistenceUi ? { ui: view.partialPersistenceUi } : typeof view.partialPersistence === 'string' ? { message: view.partialPersistence } : '';
  const flagged = partialObligation || (view.partialPersistence !== false && view.partialPersistence !== undefined);
  if (!flagged) {
    hide(partialWarning);
  } else {
    setText(partialWarning, partial ||
      msg('SettingsPartialNotice'));
    show(partialWarning);
  }
}

/**
 * Adopts a view. A page whose draft is gone is revived only by an explicit
 * open: an answer that arrives late for a draft that no longer exists must
 * never bring it back or repaint the window behind it.
 */
function applyView(next, { reopen = false, repaintGeneral } = {}) {
  if (!next || typeof next !== 'object') return;
  // The language follows the runtime revision, not this draft's revision: a
  // view that loses the draft race may still carry the newest language, and the
  // module itself drops anything older than what it has already applied.
  acceptLanguageSnapshot(next);
  if (closed && !reopen) return;
  if (view !== null && next.draftId === view.draftId && typeof next.revision === 'number' && typeof view.revision === 'number') {
    // A view older than the one on screen says nothing new about the draft.
    if (next.revision < view.revision) return;
  }
  view = next;
  closed = false;
  // A view that names no obligation is the shell's own answer: the local note
  // made by a failed save has been superseded.
  if (next.partialPersistence === false) partialObligation = false;
  // The view may seed the dictation flag only until the first dictation event
  // arrives: an older view must not re-enable a control a newer event disabled.
  if (dictationEvents === 0 && typeof next.dictationActive === 'boolean') dictationActive = next.dictationActive;
  // A window opened while a dictation runs missed the event that started it, so
  // the view alone says why its field is locked. Only the active hint is painted
  // here: the line about the applied chord belongs to the next event to clear.
  if (dictationActive) setText(hotkeyState, DICTATION_HINT);
  renderHotkey();
  renderVocabulary();
  // The decision belongs to this moment, not to the moment a caller's own await
  // began: a predicate is evaluated here, so an interaction that happened while
  // that await was in flight still wins. Without a caller's word, no other view
  // may repaint while a general send is outstanding.
  const repaint = typeof repaintGeneral === 'function' ? Boolean(repaintGeneral()) : repaintGeneral === undefined ? generalInFlight === 0 : repaintGeneral;
  if (repaint) renderGeneral();
  else renderProvider();
  renderKeys();
  reconcileConnections();
  renderControls();
  noteRetryProvider();
}

/** History reads still on their way. */
let historyLoading = 0;

/** True while a Retry button may name a provider that is no longer the one
 * chosen: a general change (the provider among it) is being written, or the
 * list is being read again. */
function retryStale() {
  return generalInFlight > 0 || historyLoading > 0;
}

/** What history's Retry would use. The list names it, so a change of the
 * chosen provider or of what is applied makes the list read again. */
let retrySignature = '';
function noteRetryProvider() {
  const signature = JSON.stringify([view?.provider, providerEntries().map((entry) => [entry.id, entry.name, entry.available, entry.cleanup?.enabled ?? entry.cleanup])]);
  if (signature === retrySignature) return;
  retrySignature = signature;
  if (!historyLoaded) return;
  historyStale = true;
  if (section === 'history') void loadHistory();
}

/* -------------------------------------------------------------------------- */
/* Secret editor                                                               */
/* -------------------------------------------------------------------------- */

function showEditor(mode, label, help) {
  editorMode = mode;
  setText(keysEditorLabel, label);
  setText(keysEditorHelp, help);
  show(keysEditor);
  setText(keyReveal, revealLabel());
}

/**
 * Drops every local copy of a revealed list. Callers run it synchronously
 * before whatever would hide the field, and always before awaiting anything.
 * The acceptance flag goes with it: what the shell knows no longer describes
 * an empty field, so the next edit is always sent.
 */
function invalidateReveal() {
  revealEpoch += 1;
  revealIntent = false;
  editEpoch += 1;
  acceptedEpoch = -1;
  replaceTouched = false;
  editorMode = 'hidden';
  keysText.value = '';
  setText(keysText, '', 'placeholder');
  hide(keysEditor);
  setText(keyReveal, revealLabel());
}

/** True while an answer for this epoch and draft may still be drawn. */
function revealCurrent(epoch, draftId) {
  return (
    revealIntent &&
    !closed &&
    revealEpoch === epoch &&
    view !== null &&
    view.draftId === draftId &&
    section === 'providers'
  );
}

/* -------------------------------------------------------------------------- */
/* Command queue                                                               */
/* -------------------------------------------------------------------------- */

/**
 * Snapshots the editor for a send that may happen after the field is hidden.
 * Returns null when there is nothing to send: the field is hidden, an untouched
 * replacement field is still empty, or its content is exactly what the shell
 * already accepted. The snapshot pairs the text with the generation it was
 * taken at: a send waits in a queue, the field may hold something else by the
 * time it runs, and the text of one generation must never be accepted as
 * another. Nothing but the field itself holds the list once the send is done.
 */
function takeEditor() {
  if (editorMode === 'hidden' || acceptedEpoch === editEpoch) return null;
  const text = keysText.value;
  if (editorMode === 'replace' && text === '' && !replaceTouched) return null;
  return { text, epoch: editEpoch };
}

/**
 * Sends one snapshot and reports whether the shell took it. A refusal never
 * counts as sent: the caller must keep the text and stop what it was about to
 * do, or a failed send would quietly turn into a saved draft of the previous
 * list. The field is marked accepted only when it still holds the very
 * generation this send was taken from — a reply that arrives after the user
 * typed on must not declare the newer text sent.
 */
async function sendKeys(snapshot) {
  if (snapshot === null) return true;
  if (view === null || closed) return false;
  const { text, epoch } = snapshot;
  const draftId = view.draftId;
  const revision = view.revision;
  try {
    const next = await invoke(CMD.setKeys, { draftId, revision, text });
    applyView(next);
    acceptedEpoch = editorMode !== 'hidden' && editEpoch === epoch ? epoch : -1;
    if (keyErrorEcho !== '' && !view?.keyError && retainedText.get(statusLine)?.textContent === keyErrorEcho) {
      setStatus(msg('SettingsDraftUpdated'));
    }
    keyErrorEcho = '';
    return true;
  } catch (cause) {
    acceptedEpoch = -1;
    const error = errorOf(cause);
    if (error.code === 'STALE_DRAFT') {
      // Only a draft that is still on screen is re-read: an answer about a
      // draft that was closed or replaced must not revive it.
      if (draftLive(draftId)) {
        await resync({ keepKeysError: false });
        scheduleTyping();
      }
      return false;
    }
    // The text never reached the shell, and the field may have been hidden
    // since it was taken: bring back both, so a failed send cannot swallow
    // what was typed. The section it lives in decides whether it is on screen.
    if (editorMode === 'hidden') {
      keysText.value = text;
      editEpoch += 1;
      replaceTouched = true;
      setText(keysText, msg('SettingsReplacementPlaceholder'), 'placeholder');
      showEditor('replace', msg('SettingsNewKeysLabel'), msg('SettingsReplacementHelp'));
    }
    // A failure leaves the field and its text alone: nothing is lost to it.
    showKeyError(error);
    return false;
  }
}

/**
 * Depth of read-only locks over the key field. Callers nest freely: a step that
 * flushes and then hides or redraws the field keeps it frozen for its whole
 * body, so no keystroke can slip in between the flush and the change.
 */
let editorLocks = 0;
/** Set when the page is unusable (no shell, forbidden); the field stays locked. */
let formDisabled = false;

function lockEditor() {
  editorLocks += 1;
  keysText.readOnly = true;
}

function unlockEditor() {
  editorLocks = Math.max(0, editorLocks - 1);
  if (editorLocks === 0 && !busy && !closed && !formDisabled) keysText.readOnly = false;
}

/**
 * Flushes the editor with the field frozen and reports whether the shell took
 * the list. A refusal leaves the field exactly as it is and says why: no step
 * in this page may discard text the shell never received.
 */
async function flushOrHold(message) {
  lockEditor();
  try {
    const flushed = await flushEditor();
    if (!flushed) setStatus(message);
    return flushed;
  } finally {
    unlockEditor();
  }
}

/**
 * Sends whatever was typed, then waits for every queued command. Returns false
 * when the draft could not be sent, so a caller that was about to save, check
 * or close stops instead of acting on a draft the shell never received.
 */
async function flushEditor() {
  clearTimeout(typingTimer);
  typingTimer = null;
  // The snapshot is taken before any await: a caller may hide the editor while
  // this is in flight, and the field must not be read after that.
  const snapshot = takeEditor();
  let ok = true;
  if (snapshot !== null) {
    await enqueue(async () => {
      ok = await sendKeys(snapshot);
    });
  }
  await drainQueue();
  return ok;
}

/**
 * Sends a snapshot a section switch took, without letting it delay the switch
 * itself. The snapshot was taken before the field went away, and nothing but
 * that send holds it.
 */
async function pipelineKeys(snapshot) {
  if (snapshot !== null) {
    await enqueue(async () => {
      await sendKeys(snapshot);
    });
  }
  await drainQueue();
}

/** True while an answer may still speak for the draft it was asked about. */
function draftLive(draftId) {
  return view !== null && !closed && view.draftId === draftId;
}

/** Re-reads the native draft; the editor and its text are left untouched. */
async function resync({ keepKeysError = true, repaintGeneral } = {}) {
  try {
    const next = await invoke(CMD.open, {});
    // A caller may pass a predicate: whether the general controls may be
    // repainted is then decided when this view is applied, not before the read
    // that may have taken longer than the next interaction.
    applyView(next, { reopen: true, repaintGeneral });
    return next;
  } catch (cause) {
    const error = errorOf(cause);
    if (!keepKeysError) setError(keysError, messageOf(error));
    setStatus(messageOf(error));
    if (error.code === 'FORBIDDEN') disableForm(messageOf(error));
    return null;
  }
}

/**
 * Queues a send of whatever the field holds right now. The snapshot is taken
 * here, not inside the queued task: a step that clears or replaces the field
 * while this send waits in line must not swallow the edit it was queued for.
 */
function queueEditorSend() {
  const snapshot = takeEditor();
  void enqueue(async () => {
    await sendKeys(snapshot);
  });
}

function scheduleTyping() {
  clearTimeout(typingTimer);
  typingTimer = setTimeout(() => {
    typingTimer = null;
    queueEditorSend();
  }, TYPING_IDLE_MS);
}

/* -------------------------------------------------------------------------- */
/* Errors and dialogs                                                          */
/* -------------------------------------------------------------------------- */

function showKeyError(error) {
  const message = messageOf(error);
  setError(keysError, keyErrorMessage(error));
  // Remembered so a later accepted send can replace the echoed failure text.
  keyErrorEcho = message;
  setStatus(message);
}

/** Questions wait for one another: one dialog, one answer handler at a time. */
let confirmQueue = Promise.resolve();
/** Questions asked and not answered yet, the one on screen included. */
let confirmPending = 0;
/** The question on screen: its liveness test and the way to refuse it. */
let confirmShown = null;

/**
 * Asks one yes/no question. A question waits until every earlier one has been
 * answered; `alive` is asked when its turn comes and whenever a card or the
 * draft goes away, and a question whose subject is gone is answered no without
 * being shown (or taken off the screen).
 */
function askConfirm(title, text, confirmLabel, { alive = () => true } = {}) {
  confirmPending += 1;
  const turn = confirmQueue.then(() => (alive() ? showConfirm(title, text, confirmLabel, alive) : false));
  confirmQueue = turn.then(() => undefined, () => undefined);
  return turn.finally(() => {
    confirmPending -= 1;
    // A close request that arrived while questions were pending is answered
    // now, in one flow; it was merged, not dropped.
    if (confirmPending === 0 && pendingCloseReason !== null && !closePending && !busy) void closeFlow();
  });
}

/** Refuses the question on screen when its card or draft has gone. */
function dropStaleConfirm() {
  if (confirmShown !== null && !confirmShown.alive()) confirmShown.refuse();
}

function showConfirm(title, text, confirmLabel, alive) {
  return new Promise((resolve) => {
    let settled = false;
    const done = (answer) => {
      if (settled) return;
      settled = true;
      confirmShown = null;
      dialogConfirmOk.removeEventListener('click', onOk);
      dialogConfirmCancel.removeEventListener('click', onCancel);
      dialogConfirm.removeEventListener('cancel', onCancel);
      dialogConfirm.removeEventListener('close', onClose);
      dialogConfirm.close();
      resolve(answer);
    };
    const onOk = () => done(true);
    const onCancel = (event) => {
      if (event) event.preventDefault();
      done(false);
    };
    // A dialog closed by something other than these buttons is a refusal.
    const onClose = () => done(false);
    dialogConfirm.dataset.title = displayText(title);
    setText(el('dialog-confirm-title'), title);
    setText(dialogConfirmText, text);
    setText(dialogConfirmOk, confirmLabel || msg('SettingsContinue'));
    dialogConfirmOk.addEventListener('click', onOk);
    dialogConfirmCancel.addEventListener('click', onCancel);
    dialogConfirm.addEventListener('cancel', onCancel);
    dialogConfirm.addEventListener('close', onClose);
    confirmShown = { alive, refuse: () => done(false) };
    dialogConfirm.showModal();
  });
}

/**
 * Apply / Do not apply / Return for unapplied provider changes. The wording
 * names what is about to happen, because closing the window and quitting are
 * different ends; with only the Gemini key draft changed it stays about keys.
 */
function askUnsaved(reason, providers = false) {
  return new Promise((resolve) => {
    let settled = false;
    const done = (answer) => {
      if (settled) return;
      settled = true;
      dialogCloseSave.removeEventListener('click', onSave);
      dialogCloseDiscard.removeEventListener('click', onDiscard);
      dialogCloseReturn.removeEventListener('click', onReturn);
      dialogClose.removeEventListener('cancel', onCancel);
      dialogClose.removeEventListener('close', onClose);
      dialogClose.close();
      resolve(answer);
    };
    const onSave = () => done('apply');
    const onDiscard = () => done('discard');
    const onReturn = () => done('return');
    const onCancel = (event) => {
      if (event) event.preventDefault();
      done('return');
    };
    const onClose = () => done('return');
    const quitting = reason === 'quit';
    setText(dialogCloseTitle, msg(providers ? 'SettingsProvidersUnsavedTitle' : 'SettingsUnsavedKeysTitle'));
    setText(dialogCloseText, providers
      ? msg(quitting ? 'SettingsProvidersUnsavedQuit' : 'SettingsProvidersUnsavedClose')
      : msg(quitting ? 'SettingsUnsavedQuit' : 'SettingsUnsavedClose'));
    setText(dialogCloseSave, msg(providers ? 'SettingsProvidersApply' : 'SettingsApplyKeys'));
    dialogCloseSave.addEventListener('click', onSave);
    dialogCloseDiscard.addEventListener('click', onDiscard);
    dialogCloseReturn.addEventListener('click', onReturn);
    dialogClose.addEventListener('cancel', onCancel);
    dialogClose.addEventListener('close', onClose);
    dialogClose.showModal();
  });
}

/* -------------------------------------------------------------------------- */
/* General settings                                                            */
/* -------------------------------------------------------------------------- */

/** The shell's read of the autostart registration: `true`, `false`, or `null`
 * when it could not be read or a foreign value owns the name. Anything else
 * means no view has answered yet. */
function autostartState() {
  return typeof view?.autostartEnabled === 'boolean' ? view.autostartEnabled : null;
}

/**
 * Paints the autostart switch. A registration the shell could not read stays
 * mixed and disabled instead of claiming a state Windows did not confirm, and
 * a change in flight keeps the user's own value until its answer lands.
 */
function renderAutostart() {
  if (autostartInFlight > 0) return;
  const state = autostartState();
  autostartToggle.checked = state === true;
  autostartToggle.indeterminate = state === null;
  setText(autostartNotice, state === null && view !== null ? AUTOSTART_UNKNOWN : '');
  setError(autostartError, autostartFailure);
}

/**
 * Re-reads the autostart registration when the window is activated: Windows
 * Startup Apps and the registry can change it while the settings window stays
 * open in the background, and the switch would otherwise keep the value the
 * last open painted. The read changes nothing, so it is not queued; its answer
 * is merged into the newest accepted view only when it still speaks for the
 * draft on screen (activation epoch, draft id, revision) and the page is not
 * frozen or leaving. Every other field, every typed draft and every error line
 * stays untouched, and a change in flight keeps its own optimistic value: only
 * the registration this read was made for is adopted, and a failure leaves the
 * last value on screen rather than claiming a state Windows did not answer.
 */
async function refreshAutostartOnActivation() {
  if (view === null || closed || !shell || busy || closePending) return;
  const epoch = ++autostartRefreshEpoch;
  try {
    const next = await invoke(CMD.open, {});
    // A newer activation, a close flow or a frozen page owns the screen now: a
    // read for the state this window was in must not paint over it.
    if (epoch !== autostartRefreshEpoch || view === null || closed || busy || closePending) return;
    // Only an answer about the draft on screen and not older than the view it
    // answers may move the switch: a send that ran while this read was in
    // flight has already reported its own, newer registration.
    if (!next || typeof next !== 'object' || next.draftId !== view.draftId) return;
    acceptLanguageSnapshot(next);
    if (typeof next.revision === 'number' && typeof view.revision === 'number' && next.revision < view.revision) return;
    // The shell answers `true`, `false` or `null`; anything else means this
    // page cannot tell Windows' state and must not invent one.
    if (next.autostartEnabled !== true && next.autostartEnabled !== false && next.autostartEnabled !== null) return;
    if (autostartState() === next.autostartEnabled) return;
    view = { ...view, autostartEnabled: next.autostartEnabled };
    renderAutostart();
    // The switch is disabled while the registration cannot be read: readability
    // may have changed on this read, so the control follows it.
    renderControls();
  } catch {
    // A failed re-read is not a state: the page keeps the value it last
    // accepted and waits for the next activation.
  }
}

/**
 * The autostart interaction, taken synchronously like the other general
 * settings: one change event is one intent and the switch's own value is read
 * here, while the send itself goes through the same serial queue so it cannot
 * race a chord or key command's revision.
 */
function onAutostartChange() {
  if (view === null || closed || busy) return;
  if (autostartState() === null) {
    // The registration cannot be read: the control takes no input and is repainted.
    renderAutostart();
    return;
  }
  const enabled = autostartToggle.checked;
  const draftId = view.draftId;
  autostartFailure = '';
  autostartInFlight += 1;
  setError(autostartError, '');
  setStatus(msg('SettingsApplying'));
  void enqueue(() => sendAutostart(draftId, enabled));
}

/**
 * The general interaction, handled synchronously: the intent and the values are
 * taken here, before anything is queued, so two quick clicks can never share
 * one intent or one snapshot — the queue only decides when the send runs.
 */
function onGeneralChange() {
  if (view === null || closed || busy) return;
  const intent = generalIntent + 1;
  generalIntent = intent;
  // The chord is not part of this command: an old WebView view must not be able
  // to send a launcher key back, and a general change never touches the keys.
  // The mute switch, the chosen device, the language, the dictation languages
  // and the history limit live in this section, so their own current values
  // travel: the change takes effect from the next dictation.
  const settings = {
    mode: selectedMode(),
    mute_during_recording: muteToggle.checked,
    input_device: currentInputDevice(),
    language: generalLanguage(),
    dictation_languages: selectedDictationLanguages(),
    history_limit: historyClearing !== null
      ? view.settings.history_limit : Number(historyLimit.value),
    provider: currentProvider(),
  };
  const draftId = view.draftId;
  // Counted until its answer lands: while a general send is outstanding, no
  // other view may repaint the controls, so a key-field or chord answer can
  // never rewrite what the user just chose and make the next snapshot wrong.
  generalInFlight += 1;
  paintHistoryControls();
  setError(generalError, '');
  setStatus(msg('SettingsApplying'));
  void enqueue(() => sendGeneral(intent, settings, draftId));
}

/**
 * Sends one snapshotted general change. The revision travels from the newest
 * accepted view at the moment this runs: a reply that belongs to an older
 * interaction may land, but it never repaints the choice made since.
 */
async function sendGeneral(intent, settings, draftId) {
  try {
    if (view === null || closed || view.draftId !== draftId) return;
    const revision = view.revision;
    try {
      const result = await invoke(CMD.updateGeneral, { draftId, revision, settings });
      if (intent === generalIntent && result?.applied !== true) forgetPendingGeneral();
      if (result && result.view) applyView(result.view, { repaintGeneral: intent === generalIntent });
      if (intent !== generalIntent) return;
      if (result?.applied !== true) {
        setError(generalError, msg('SettingsSaveNotApplied'));
        setStatus(msg('SettingsSaveNotApplied'));
        return;
      }
      const warning = result?.warningUi ? { ui: result.warningUi } : typeof result?.warning === 'string' && result.warning !== '' ? { message: result.warning } : '';
      if (warning !== '') {
        setStatus(warning);
        show(partialWarning);
        setText(partialWarning, warning);
        return;
      }
      setStatus(msg('SettingsApplied'));
    } catch (cause) {
      const error = errorOf(cause);
      // A stale revision means another answer already moved the draft on; the
      // newest view is the truth about the controls, and nothing failed.
      if (error.code !== 'STALE_DRAFT' && intent === generalIntent) {
        setGeneralFailure(error);
        setStatus(messageOf(error));
      }
      // The draft may have been closed while this answer was on its way: an
      // answer about it must not revive it in a hidden window.
      if (draftLive(draftId)) {
        if (intent === generalIntent) forgetPendingGeneral();
        await resync({ repaintGeneral: () => intent === generalIntent });
        if (error.code !== 'STALE_DRAFT' && intent === generalIntent) {
          setGeneralFailure(error);
        }
      }
    }
  } finally {
    generalInFlight = Math.max(0, generalInFlight - 1);
    paintHistoryControls();
  }
}

/**
 * Sends one autostart change. The revision travels from the newest accepted
 * view: an answer that belongs to an older interaction may land, but the newest
 * view is the truth and a refusal rolls the switch back to it.
 */
async function sendAutostart(draftId, enabled) {
  try {
    if (view === null || closed || view.draftId !== draftId) return;
    const revision = view.revision;
    const next = await invoke(CMD.setAutostart, { draftId, revision, enabled });
    applyView(next);
    setStatus(msg('SettingsApplied'));
  } catch (cause) {
    const error = errorOf(cause);
    if (error.code === 'STALE_DRAFT') {
      // Another answer already moved the draft on; the newest view is the truth.
      if (draftLive(draftId)) await resync();
      return;
    }
    autostartFailure = messageOf(error);
    setStatus(autostartFailure);
    if (error.code === 'FORBIDDEN') disableForm(autostartFailure);
  } finally {
    autostartInFlight = Math.max(0, autostartInFlight - 1);
    // A refused choice is rolled back; an accepted one is already in `view`.
    renderAutostart();
  }
}

/** A refused or unapplied general change gives the language and provider
 * pickers back to the view: neither choice may ride along with the next send. */
function forgetPendingGeneral() {
  pendingLanguage = null;
  providerDirty = false;
  pendingProvider = null;
}

/** Puts a general refusal where the page can point at something: under the
 * device picker, or on the section's own line. */
function setGeneralFailure(error) {
  const message = messageOf(error);
  if (error.field === 'input_device') {
    deviceFailure = message;
    paintDeviceError();
    return;
  }
  setError(generalError, message);
}

/* -------------------------------------------------------------------------- */
/* Hotkey field                                                                */
/* -------------------------------------------------------------------------- */

/**
 * The chord field. Text is typed, never captured: nothing is sent per
 * keystroke, and only a completed string — Enter, or leaving the field —
 * becomes a command. It travels through the same serial queue as every other
 * command, so a chord send cannot overtake a general or a key send.
 *
 * Dedup is by gesture, not by value: Enter and the blur it causes are one
 * intent, but a deliberate repeat is never swallowed. A chord the shell may
 * still owe a reconciliation for — a partial persistence left by a general or
 * key apply, or a chord error the newest view names — is always allowed to
 * travel again, so applying the same F3 can repair what a later answer broke.
 */
function submitHotkey(source) {
  if (view === null || closed || busy || dictationActive) return;
  const value = hotkeyInput.value.trim();
  const fieldEpoch = hotkeyFieldEpoch;
  // The blur that follows Enter carries the text Enter just handed over: that
  // is one gesture, not a second intent. It is dropped only while nothing is
  // owed, because an owed reconciliation must be reachable from the field.
  if (source === 'blur' && value === hotkeyChangeBaseline && !chordOwed()) return;
  // The very same snapshot is already waiting in line.
  if (hotkeySubmit !== null && hotkeySubmit.value === value && hotkeySubmit.fieldEpoch === fieldEpoch && hotkeySubmit.pending) {
    return;
  }
  const intent = hotkeyIntent + 1;
  hotkeyIntent = intent;
  const submit = { value, intent, fieldEpoch, pending: true };
  hotkeySubmit = submit;
  hotkeyChangeBaseline = value;
  hotkeyFailure = '';
  setError(hotkeyError, '');
  setText(hotkeyState, '');
  setStatus(msg('SettingsApplyingHotkey'));
  void enqueue(() => sendHotkey(submit));
}

/**
 * True while the shell may still owe the files a reconciliation a chord send
 * can answer: a partial persistence left by any apply, or a chord error the
 * newest view still names. Only then is a repeated identical chord wanted.
 */
function chordOwed() {
  if (partialObligation) return true;
  if (view === null) return false;
  if (view.partialPersistence !== undefined && view.partialPersistence !== false) return true;
  return typeof view.hotkeyError === 'string' && view.hotkeyError !== '';
}

/**
 * Sends the completed chord the field is holding, when the shell does not have
 * it yet. Lifecycle steps — a tab switch, the comparison lab, a close or a quit
 * — call it before they freeze or hide the page: a native close or menu action
 * may never cause the blur that would otherwise submit the text. An unfinished
 * or invalid string is sent like any other and may be refused; that leaves the
 * previous chord working and never turns the text into a key draft. A value the
 * queue already has is not sent twice.
 */
function flushHotkey() {
  if (view === null || closed || busy || dictationActive) return;
  // A field nobody edited holds exactly what the shell already has; a flush is
  // for text the user completed, not for a fresh paint of the applied chord.
  if (!hotkeyDirty) return;
  const value = hotkeyInput.value.trim();
  if (value === hotkeyChangeBaseline && !chordOwed()) return;
  submitHotkey('flush');
}

/**
 * Sends one snapshotted chord. The revision travels from the newest accepted
 * view at the moment this runs; the answer may only report for the newest
 * intent, and never for text typed after the snapshot was taken.
 */
async function sendHotkey(submit) {
  try {
    if (view === null || closed) return;
    const draftId = view.draftId;
    try {
      const revision = view.revision;
      const result = await invoke(CMD.updateHotkey, { draftId, revision, hotkey: submit.value });
      if (result && result.view) applyView(result.view);
      if (submit.intent !== hotkeyIntent) return;
      // Newer text appeared while the command was in flight: it stays on
      // screen, the applied chord is named, and the newer text is not called
      // sent.
      if (hotkeyFieldEpoch !== submit.fieldEpoch) {
        const applied = result?.applied === true;
        setStatus(
          applied
            ? msg('SettingsHotkeyAppliedNewText')
            : msg('SettingsHotkeyTextChanged'),
        );
        return;
      }
      if (result?.applied !== true) {
        // Nothing was applied, so no gesture of this text is spent: the field
        // keeps the chord and the next Enter or blur may try it again.
        hotkeyChangeBaseline = null;
        if (!draftLive(draftId)) return;
        // The newest view is read first: it names the chord that really works,
        // and the failure line under the field must not name a stale one.
        await resync();
        showHotkeyError(msg('SettingsSaveNotApplied'));
        return;
      }
      // A draft that is gone (closed, or replaced by a newer one) must not be
      // painted from an answer to a question it never asked.
      if (!draftLive(draftId)) return;
      // The field now holds exactly the chord the shell reports, so the blur of
      // this very text is the tail of the gesture that applied it.
      hotkeyDirty = false;
      const applied = typeof view?.settings?.hotkey === 'string' ? view.settings.hotkey : submit.value;
      hotkeyInput.value = applied;
      submit.value = applied;
      hotkeyChangeBaseline = applied;
      appliedHotkey = applied;
      hotkeyFailure = '';
      setError(hotkeyError, '');
      setText(hotkeyState, '');
      const warning = result?.warningUi ? { ui: result.warningUi } : typeof result?.warning === 'string' && result.warning !== '' ? { message: result.warning } : '';
      if (warning !== '') {
        setStatus(warning);
        show(partialWarning);
        setText(partialWarning, warning);
      } else {
        setStatus(msg('SettingsHotkeyApplied'));
      }
    } catch (cause) {
      const error = errorOf(cause);
      if (error.code === 'STALE_DRAFT') {
        hotkeyChangeBaseline = null;
        if (draftLive(draftId)) {
          await resync();
          if (submit.intent === hotkeyIntent && hotkeyFieldEpoch === submit.fieldEpoch) {
            setStatus(msg('SettingsHotkeyStale'));
          }
        }
        return;
      }
      if (submit.intent !== hotkeyIntent) return;
      // A refused chord is not spent: the same text may be sent again.
      hotkeyChangeBaseline = null;
      if (!draftLive(draftId)) return;
      // The newest view is read first: it is what says which chord still works,
      // so the reason and the working chord are never painted from an older
      // answer than the one that refused this send.
      await resync();
      showHotkeyError(messageOf(error));
    }
  } finally {
    if (hotkeySubmit === submit) hotkeySubmit.pending = false;
  }
}

/**
 * Names the reason under the field and the chord that still works meanwhile.
 * The wording is kept until the user edits the field, so a later view that
 * paints a general or key answer does not silently drop it.
 */
function showHotkeyError(message) {
  hotkeyFailure = message;
  setError(hotkeyError, message);
  setText(hotkeyState, appliedHotkey === '' ? '' : msg('SettingsCurrentHotkey', { hotkey: appliedHotkey }));
  setStatus(message);
}

/* -------------------------------------------------------------------------- */
/* Custom vocabulary                                                           */
/* -------------------------------------------------------------------------- */

/**
 * The vocabulary field. Text is typed and never sent per keystroke: only a
 * completed string — Ctrl+Enter, or leaving the field — becomes a command, and
 * it travels through the same serial queue as every other command, so a
 * vocabulary send cannot overtake a general or a key send.
 *
 * A plain Enter is a line break, not a gesture: the list is one term per line.
 * Dedup is by gesture like the chord's: Ctrl+Enter and the blur it causes are
 * one intent, but a deliberate repeat is never swallowed, and the field is not
 * locked by a running dictation — the session that began keeps its own
 * snapshot, so an edit here only affects the next recording.
 */
function submitVocabulary(source) {
  if (view === null || closed || busy) return;
  const value = vocabularyText.value;
  const fieldEpoch = vocabularyFieldEpoch;
  // The blur that follows Ctrl+Enter carries the text Ctrl+Enter just handed
  // over: that is one gesture, not a second intent.
  if (source === 'blur' && value === vocabularyChangeBaseline) return;
  // The very same snapshot is already waiting in line.
  if (vocabularySubmit !== null && vocabularySubmit.value === value && vocabularySubmit.fieldEpoch === fieldEpoch && vocabularySubmit.pending) {
    return;
  }
  const intent = vocabularyIntent + 1;
  vocabularyIntent = intent;
  const submit = { value, intent, fieldEpoch, pending: true };
  vocabularySubmit = submit;
  vocabularyChangeBaseline = value;
  vocabularyFailure = '';
  setError(vocabularyError, '');
  setStatus(msg('SettingsApplyingVocabulary'));
  void enqueue(() => sendVocabulary(submit));
}

/**
 * Sends the completed list the field is holding, when the shell does not have
 * it yet. Lifecycle steps — a tab switch, the comparison lab, a close or a quit
 * — call it before they freeze or hide the page: a native close or menu action
 * may never cause the blur that would otherwise submit the text. A list the
 * queue already has is not sent twice, and a field nobody edited holds exactly
 * what the shell already has.
 */
function flushVocabulary() {
  if (view === null || closed || busy) return;
  if (!vocabularyDirty) return;
  if (vocabularyText.value === vocabularyChangeBaseline) return;
  submitVocabulary('flush');
}

/**
 * Sends one snapshotted list. The revision travels from the newest accepted
 * view at the moment this runs; the answer may only report for the newest
 * intent, and never for text typed after the snapshot was taken. The text is
 * handed over exactly as typed, newlines and all: splitting, trimming, dropping
 * empty lines and repeats is the shell's job, so the field shows the list the
 * shell really stored once an answer lands.
 */
async function sendVocabulary(submit) {
  try {
    if (view === null || closed) return;
    const draftId = view.draftId;
    try {
      const revision = view.revision;
      const result = await invoke(CMD.updateVocabulary, { draftId, revision, text: submit.value });
      if (result && result.view) applyView(result.view);
      if (submit.intent !== vocabularyIntent) return;
      // Newer text appeared while the command was in flight: it stays on
      // screen, the applied list is named, and the newer text is not called
      // sent.
      if (vocabularyFieldEpoch !== submit.fieldEpoch) {
        const applied = result?.applied === true;
        setStatus(
          applied
            ? msg('SettingsVocabularyAppliedNewText')
            : msg('SettingsVocabularyTextChanged'),
        );
        return;
      }
      if (result?.applied !== true) {
        // Nothing was applied, so no gesture of this text is spent: the field
        // keeps the list and the next Ctrl+Enter or blur may try it again.
        vocabularyChangeBaseline = null;
        if (!draftLive(draftId)) return;
        // The newest view is read first: the failure line under the field must
        // never name a list the shell does not have.
        await resync();
        showVocabularyError(msg('SettingsSaveNotApplied'));
        return;
      }
      // A draft that is gone (closed, or replaced by a newer one) must not be
      // painted from an answer to a question it never asked.
      if (!draftLive(draftId)) return;
      // The field now holds exactly what the shell reports, so the blur of this
      // very text is the tail of the gesture that applied it.
      vocabularyDirty = false;
      const applied = view?.settings && Array.isArray(view.settings.custom_vocabulary)
        ? view.settings.custom_vocabulary.join('\n')
        : submit.value;
      vocabularyText.value = applied;
      submit.value = applied;
      vocabularyChangeBaseline = applied;
      vocabularyFailure = '';
      setError(vocabularyError, '');
      const warning = result?.warningUi ? { ui: result.warningUi } : typeof result?.warning === 'string' && result.warning !== '' ? { message: result.warning } : '';
      if (warning !== '') {
        setStatus(warning);
        show(partialWarning);
        setText(partialWarning, warning);
      } else {
        setStatus(msg('SettingsVocabularyApplied'));
      }
    } catch (cause) {
      const error = errorOf(cause);
      if (error.code === 'STALE_DRAFT') {
        vocabularyChangeBaseline = null;
        if (draftLive(draftId)) {
          await resync();
          if (submit.intent === vocabularyIntent && vocabularyFieldEpoch === submit.fieldEpoch) {
            setStatus(msg('SettingsVocabularyStale'));
          }
        }
        return;
      }
      if (submit.intent !== vocabularyIntent) return;
      // A refused list is not spent: the same text may be sent again, and the
      // list the shell already has keeps working meanwhile.
      vocabularyChangeBaseline = null;
      if (!draftLive(draftId)) return;
      // The newest view is read first: it is what says which list still works,
      // so the reason is never painted from an older answer than the one that
      // refused this send.
      await resync();
      showVocabularyError(messageOf(error));
    }
  } finally {
    if (vocabularySubmit === submit) vocabularySubmit.pending = false;
  }
}

/**
 * Names the reason under the field. The wording is kept until the user edits
 * the field, so a later view that paints a general or key answer does not
 * silently drop it; the text stays where it is, because the vocabulary the
 * shell already has keeps working meanwhile.
 */
function showVocabularyError(message) {
  vocabularyFailure = message;
  setError(vocabularyError, message);
  setStatus(message);
}

/* -------------------------------------------------------------------------- */
/* API keys                                                                    */
/* -------------------------------------------------------------------------- */

async function revealKeys() {
  if (view === null || closed) return;
  // The one control both opens and closes the field: it hides a revealed list
  // and it closes the empty editor the unavailable store opened.
  if (editorMode === 'revealed' || editorMode === 'replace') {
    await hideKeys();
    return;
  }
  // With the key store unavailable there is nothing to reveal: the same control
  // opens an empty editor and the unknown saved list is never loaded into it.
  if (view.secretsStatus === 'unavailable') {
    if (!(await flushOrHold(msg('SettingsKeySendRetry')))) return;
    invalidateReveal();
    replaceTouched = false;
    keysText.value = '';
    editEpoch += 1;
    setText(keysText, msg('SettingsConfirmedReplacementPlaceholder'), 'placeholder');
    showEditor('replace', msg('SettingsNewKeysLabel'), msg('SettingsReplacementHelp'));
    keysText.focus();
    setStatus(msg('SettingsReplacementNotice'));
    return;
  }
  // The request is recorded on the click itself, before the first await: a
  // section switch or a close while the editor is flushing withdraws it, and a
  // later answer must not find a fresh reason to draw the keys.
  const epoch = revealEpoch;
  revealIntent = true;
  lockEditor();
  try {
    if (!(await flushOrHold(msg('SettingsKeySendRetry')))) {
      revealIntent = false;
      return;
    }
    if (!revealCurrent(epoch, view.draftId)) return;
    const draftId = view.draftId;
    const drawnEpoch = editEpoch;
    try {
      const text = await invoke(CMD.reveal, { draftId });
      if (!revealCurrent(epoch, draftId)) return;
      // The field is locked for this whole sequence, but its content could
      // still have been replaced from elsewhere: what changed is never
      // overwritten by an answer that was asked for before the change.
      if (editEpoch !== drawnEpoch) {
        revealIntent = false;
        setStatus(msg('SettingsRevealStale'));
        return;
      }
      keysText.value = typeof text === 'string' ? text : '';
      editEpoch += 1;
      // The shell may have answered with the saved list rather than the draft,
      // so what is drawn is not assumed to be what the shell holds: applying it
      // sends the list the user is looking at. A missing or empty saved list is
      // simply an empty editable field.
      acceptedEpoch = -1;
      replaceTouched = false;
      setText(keysText, '', 'placeholder');
      showEditor('revealed', msg('SettingsKeysListLabel'), msg('SettingsRevealedHelp'));
      keysText.focus();
      setStatus(msg('SettingsKeysShown'));
    } catch (cause) {
      if (!revealCurrent(epoch, draftId)) return;
      revealIntent = false;
      const error = errorOf(cause);
      setError(keysError, messageOf(error));
      setStatus(messageOf(error));
    }
  } finally {
    unlockEditor();
  }
}

/**
 * Hides a revealed list. What was typed still goes to the shell first, and a
 * failure keeps the field on screen instead of hiding the error with it.
 */
async function hideKeys() {
  if (!(await flushOrHold(msg('SettingsKeySendRetry')))) return;
  invalidateReveal();
  setStatus(msg('SettingsKeysHidden'));
}

function clearKeys() {
  if (view === null || closed || busy || closePending) return;
  void (async () => {
    if (!(await flushOrHold(msg('SettingsKeySendRetry')))) return;
    const asked = view.draftId;
    const agreed = await askConfirm(
      msg('SettingsClearKeysTitle'),
      msg('SettingsClearKeysQuestion'),
      msg('SettingsClear'),
      { alive: () => draftLive(asked) },
    );
    if (!agreed) return;
    // A close may have started while the question was up, and its own commands
    // are on their way: the clear is spent, not queued behind a hide.
    if (view === null || closed || closePending || busy) return;
    invalidateReveal();
    // The clear is a draft write like any other, so it goes through the same
    // serial queue: no general or key command can slip between the confirmed
    // click and the native call and leave it with a stale revision. The draft
    // is named at the moment it runs, not at the moment the button was clicked.
    busy = true;
    renderControls();
    try {
      await enqueue(async () => {
        if (view === null || closed) return;
        const draftId = view.draftId;
        try {
          const next = await invoke(CMD.clear, { draftId, revision: view.revision, confirmed: true });
          applyView(next);
          // The cleared draft is not the list the last report describes.
          resetCheckReport();
          setStatus(msg('SettingsEmptyDraft'));
        } catch (cause) {
          const error = errorOf(cause);
          if (error.code === 'STALE_DRAFT') {
            // Another answer moved the draft on: the newest view is the truth,
            // and the clear is never reported as done.
            if (draftLive(draftId)) {
              await resync();
              resetCheckReport();
              setStatus(msg('SettingsClearStale'));
            }
            return;
          }
          if (draftLive(draftId)) showKeyError(error);
        }
      });
    } finally {
      busy = false;
      if (!closed) renderControls();
      // A close request that arrived while this held the page is answered now.
      if (pendingCloseReason !== null && !closePending) void closeFlow();
    }
  })();
}

/**
 * Drops a finished check report. It describes one list at one revision; the
 * moment the draft is edited or cleared it says nothing about what is typed,
 * so it goes rather than being read against newer text.
 */
function resetCheckReport() {
  clearChildren(keysResults);
  hide(keysResults);
  setText(keysCheckSummary, '');
}

function renderCheckResults(results) {
  clearChildren(keysResults);
  const counts = { ok: 0, denied: 0, indeterminate: 0 };
  for (const item of results) {
    if (!counts[item.status]) counts[item.status] = 0;
    counts[item.status] += 1;
    const row = document.createElement('li');
    row.className = `settings-result settings-result-${item.status}`;
    const line = document.createElement('span');
    line.className = 'settings-result-line';
    setText(line, msg('SettingsLine', { line: item.line }));
    const text = document.createElement('span');
    text.className = 'settings-result-text';
    setText(text, messageOf(item));
    row.append(line, text);
    keysResults.append(row);
  }
  keysResults.hidden = results.length === 0;
  setText(keysCheckSummary, msg('SettingsCheckFinished', counts));
}

function checkKeys() {
  if (view === null || closed) return;
  void (async () => {
    // Checking a list the shell has not received would report on the old one.
    if (!(await flushOrHold(msg('SettingsKeySendCheckRetry')))) return;
    // A replacement list is a transient field: it is finished once its text
    // has reached the shell, so it is hidden here; a revealed list stays.
    if (editorMode === 'replace') invalidateReveal();
    const draftId = view.draftId;
    const revision = view.revision;
    // The list generation this check was started for: an answer that arrives
    // after the user typed again describes text that is no longer on screen.
    const checkEdit = editEpoch;
    resetCheckReport();
    setText(keysCheckSummary, msg('SettingsCheckingKeys'));
    try {
      const report = await invoke(CMD.check, { draftId, revision });
      // The draft may have been closed, reset or replaced while the keys were
      // being checked: an answer about another draft must not repaint this one,
      // and it must never open a fresh draft in a window that is already gone.
      if (closed || view === null || view.draftId !== draftId) return;
      if (editEpoch !== checkEdit) {
        // The list was edited while it was being checked: the report belongs to
        // the text that was sent, so it is dropped instead of being read as a
        // verdict on what is typed now.
        resetCheckReport();
        setText(keysCheckSummary, msg('SettingsCheckEdited'));
        return;
      }
      if (report.draftId !== draftId || report.stale === true || report.revision !== view.revision) {
        setText(keysCheckSummary, msg('SettingsCheckStale'));
        // Only the same live draft is re-read; a different one is left alone.
        if (report.draftId === draftId) await resync();
        return;
      }
      renderCheckResults(Array.isArray(report.results) ? report.results : []);
    } catch (cause) {
      if (closed || view === null || view.draftId !== draftId) return;
      const error = errorOf(cause);
      if (error.code === 'STALE_DRAFT') {
        setText(keysCheckSummary, msg('SettingsCheckStale'));
        await resync();
        return;
      }
      setText(keysCheckSummary, messageOf(error));
      setStatus(messageOf(error));
    }
  })();
}

/* -------------------------------------------------------------------------- */
/* OpenAI-compatible connections                                               */
/* -------------------------------------------------------------------------- */

/**
 * One card per connection. A card is this page's own draft: the applied values
 * come from the view (`providers`, never a key), and only «Применить» sends the
 * whole card. Checks here mirror the shell's so a mistake is named under its
 * field at once; the shell validates again and its answer is authoritative.
 */

const CONNECTION_PREFIX = 'conn:';
/** Every field of a card, named as the shell names it in a validation error. */
const CONNECTION_FIELDS = Object.freeze([
  'name', 'transcription_url', 'models_url', 'model', 'language', 'prompt', 'max_fragment_seconds',
  'cleanup.enabled', 'cleanup.chat_url', 'cleanup.model', 'cleanup.instruction',
]);
/** The model fields that become comboboxes once the server listed its models. */
const CONNECTION_COMBOS = Object.freeze(['model', 'cleanup.model']);
const AUDIO_MODEL_SUBTYPES = new Set(['transcription', 'translation', 'speech', 'tts']);
/** The addresses filled in from the transcription endpoint until edited. */
const CONNECTION_SIBLINGS = Object.freeze({ models_url: '/models', 'cleanup.chat_url': '/chat/completions' });
const TRANSCRIPTION_SUFFIX = /\/audio\/transcriptions$/i;
const LOOPBACK_HOSTS = new Set(['localhost', '127.0.0.1', '[::1]']);
const CONTROL_CHARS = /[\u0000-\u001f\u007f-\u009f]/u;
const KEY_PATTERN = /^[^\s\u0000-\u001f\u007f-\u009f]+$/u;

/** Cards on screen, in screen order: applied connections first, then drafts. */
const connections = [];
let connectionSerial = 0;
/** What the shell last heard about unapplied cards. */
let connectionsDirtyReported = false;
/** The combobox list on screen: { card, input, list, index }, or null. */
let openCombo = null;
/** Help triggers built at run time, so their moved panels can follow them out. */
const dynamicHelp = new Map();

function connectionEntries() {
  return providerEntries().filter((entry) => entry.kind === 'openai' && entry.id.startsWith(CONNECTION_PREFIX));
}

function cardLive(card) {
  return connections.includes(card) && view !== null && !closed;
}

function defaultInstruction() {
  return typeof view?.defaultCleanupInstruction === 'string' ? view.defaultCleanupInstruction : '';
}

/** The values a card's fields hold for an applied connection, or for a new one. */
function connectionForm(entry) {
  const text = (value) => (typeof value === 'string' ? value : '');
  return {
    name: text(entry?.name),
    transcription_url: text(entry?.transcription_url),
    models_url: text(entry?.models_url),
    model: text(entry?.model),
    language: text(entry?.language),
    prompt: text(entry?.prompt),
    max_fragment_seconds: Number.isSafeInteger(entry?.max_fragment_seconds) ? String(entry.max_fragment_seconds) : '',
    'cleanup.enabled': entry?.cleanup?.enabled === true,
    'cleanup.chat_url': text(entry?.cleanup?.chat_url),
    'cleanup.model': text(entry?.cleanup?.model),
    'cleanup.instruction': entry ? text(entry.cleanup?.instruction) : defaultInstruction(),
  };
}

function readForm(card) {
  const form = {};
  for (const name of CONNECTION_FIELDS) {
    const field = card.fields[name];
    form[name] = field.type === 'checkbox' ? field.checked : field.value;
  }
  return form;
}

function writeForm(card, form) {
  for (const name of CONNECTION_FIELDS) {
    const field = card.fields[name];
    if (field.type === 'checkbox') field.checked = form[name] === true;
    else field.value = form[name];
  }
  // A stored language the list does not offer is still the stored one.
  if (card.fields.language.value !== form.language) fillConnectionLanguages(card, form.language);
}

/** The card as the shell takes it: trimmed names and addresses, empties as null. */
function connectionPayload(form) {
  const fragment = form.max_fragment_seconds.trim();
  return {
    name: form.name.trim(),
    transcription_url: form.transcription_url.trim(),
    models_url: form.models_url.trim() === '' ? null : form.models_url.trim(),
    model: form.model.trim(),
    language: form.language === '' ? null : form.language,
    prompt: form.prompt,
    max_fragment_seconds: fragment === '' ? null : Number(fragment),
    cleanup: {
      enabled: form['cleanup.enabled'] === true,
      chat_url: form['cleanup.chat_url'].trim(),
      model: form['cleanup.model'].trim(),
      instruction: form['cleanup.instruction'],
    },
  };
}

/** What a comparison looks at: the payload, with the fragment as it was typed. */
function formSignature(form) {
  return JSON.stringify({ ...connectionPayload(form), max_fragment_seconds: form.max_fragment_seconds.trim() });
}

/** True while the card holds anything the applied connection (or an empty new
 * card) does not: a field, or a key typed into it. */
function connectionDirty(card) {
  if (card.fields.key.value !== '') return true;
  return formSignature(readForm(card)) !== card.baseline;
}

function connectionTitle(card) {
  if (card.entry) return card.entry.name;
  const typed = card.fields.name.value.trim();
  return typed === '' ? msg('SettingsConnectionUntitled') : typed;
}

function siblingEndpoint(address, suffix) {
  const trimmed = address.trim().replace(/\/+$/, '');
  return TRANSCRIPTION_SUFFIX.test(trimmed) ? trimmed.replace(TRANSCRIPTION_SUFFIX, suffix) : '';
}

/** An address that was empty or still the one derived from the transcription
 * endpoint keeps following it; one the user wrote is left alone. */
function resetAutofill(card) {
  const address = card.fields.transcription_url.value;
  for (const [name, suffix] of Object.entries(CONNECTION_SIBLINGS)) {
    const value = card.fields[name].value.trim();
    card.auto[name] = value === '' || value === siblingEndpoint(address, suffix);
  }
}

function syncAutofill(card) {
  const address = card.fields.transcription_url.value;
  for (const [name, suffix] of Object.entries(CONNECTION_SIBLINGS)) {
    if (card.auto[name]) card.fields[name].value = siblingEndpoint(address, suffix);
  }
}

function connectionLanguageOptions() {
  const reported = Array.isArray(view?.connectionLanguages) ? view.connectionLanguages : [];
  return reported.filter((option) => typeof option?.code === 'string' && option.code !== '' && typeof option?.label === 'string');
}

function connectionLanguageLabel(code) {
  const option = connectionLanguageOptions().find((item) => item.code === code);
  return option ? msg(option.label) : code;
}

/** Fills a card's language list, sorted by the names the interface gives them.
 * The value it held (or `wanted`) is kept, even when the list does not offer it. */
function fillConnectionLanguages(card, wanted = card.fields.language.value) {
  const select = card.fields.language;
  const collator = new Intl.Collator(runtimeLanguage ?? 'en', { sensitivity: 'base' });
  const options = connectionLanguageOptions()
    .map((option) => [option.code, msg(option.label)])
    .sort((a, b) => collator.compare(displayText(a[1]), displayText(b[1])));
  if (wanted !== '' && !options.some(([code]) => code === wanted)) options.push([wanted, wanted]);
  clearChildren(select);
  for (const [value, label] of [['', msg('SettingsConnectionLanguageAuto')], ...options]) {
    const option = document.createElement('option');
    option.value = value;
    setText(option, label);
    select.appendChild(option);
  }
  select.value = wanted;
}

/* ---- help triggers built at run time ---------------------------------- */

/** Wires one trigger and its panel like the static ones, and remembers the
 * pair: an open panel lives in the body, so it is removed with its trigger. */
function wireDynamicHelp(trigger, panel) {
  wireHelpTrigger(trigger, panel);
  dynamicHelp.set(trigger, panel);
}

/** Drops the panels whose triggers have left the document. */
function sweepDynamicHelp() {
  for (const [trigger, panel] of dynamicHelp) {
    if (trigger.isConnected) continue;
    if (helpTrigger === trigger) closeHelp();
    panel.remove();
    dynamicHelp.delete(trigger);
  }
}

/* ---- building a card ---------------------------------------------------- */

function createConnectionCard(entry) {
  connectionSerial += 1;
  const prefix = `connection-${connectionSerial}`;
  const el = connectionTemplate.content.firstElementChild.cloneNode(true);
  const slug = (name) => name.replace(/[^a-z0-9]+/gi, '-');
  const part = (name) => el.querySelector(`[data-part="${name}"]`);
  const card = {
    el,
    id: entry ? entry.id.slice(CONNECTION_PREFIX.length) : null,
    entry: entry ?? null,
    baseline: '',
    fields: {},
    parts: {
      heading: part('heading'), title: part('title'), status: part('status'), keySaved: part('key-saved'),
      keyShown: part('key-shown'), cleanup: part('cleanup'), advanced: part('advanced'),
      modelsState: part('models-state'), state: part('state'), error: part('error'),
    },
    actions: Object.fromEntries(Array.from(el.querySelectorAll('[data-action]'), (node) => [node.dataset.action, node])),
    errors: {},
    // A connection that has no saved key (or a new card) is typed into at once.
    keyMode: entry && entry.has_key !== false ? 'saved' : 'new',
    revealed: '',
    revealEpoch: 0,
    // Grows whenever the key this card means is dropped or swapped.
    keyEpoch: 0,
    models: null,
    auto: {},
    busy: false,
    state: '',
    stateKind: '',
    failure: '',
  };
  el.id = prefix;
  card.parts.heading.id = `${prefix}-title`;
  el.setAttribute('aria-labelledby', card.parts.heading.id);
  for (const node of el.querySelectorAll('[data-field]')) {
    card.fields[node.dataset.field] = node;
    node.id = `${prefix}-${slug(node.dataset.field)}`;
  }
  for (const label of el.querySelectorAll('[data-label]')) {
    const field = card.fields[label.dataset.label];
    if (label.tagName === 'LABEL' && field) label.htmlFor = field.id;
    else label.id = `${prefix}-${slug(label.dataset.label)}-label`;
  }
  // The key has no single control: its label names the group and the field.
  const keyLabel = el.querySelector('[data-label="key"]');
  el.querySelector('[data-part="key-group"]').setAttribute('aria-labelledby', keyLabel.id);
  card.fields.key.setAttribute('aria-labelledby', keyLabel.id);
  for (const error of el.querySelectorAll('[data-error]')) {
    error.id = `${prefix}-${slug(error.dataset.error)}-error`;
    card.fields[error.dataset.error]?.setAttribute('aria-describedby', error.id);
  }
  // The model field is described by its list status as well as by its error.
  card.parts.modelsState.id = `${prefix}-models-state`;
  card.fields.model.setAttribute('aria-describedby', `${card.parts.modelsState.id} ${prefix}-model-error`);
  for (const list of el.querySelectorAll('[data-combo-list]')) list.id = `${prefix}-${slug(list.dataset.comboList)}-list`;
  applyTranslations(el);
  for (const trigger of el.querySelectorAll('[data-help]')) {
    const panel = el.querySelector(`[data-help-panel="${trigger.dataset.help}"]`);
    panel.id = `${prefix}-${slug(trigger.dataset.help)}-help`;
    trigger.setAttribute('aria-controls', panel.id);
    trigger.setAttribute('aria-describedby', panel.id);
    wireDynamicHelp(trigger, panel);
  }
  fillConnectionLanguages(card, '');
  const form = connectionForm(entry);
  writeForm(card, form);
  card.baseline = formSignature(form);
  resetAutofill(card);
  // «Дополнительно» stays folded while it holds nothing the user set.
  card.parts.advanced.open = form.max_fragment_seconds !== ''
    || (form.models_url.trim() !== '' && form.models_url.trim() !== siblingEndpoint(form.transcription_url, CONNECTION_SIBLINGS.models_url));
  wireConnectionCard(card);
  return card;
}

function wireConnectionCard(card) {
  const { el } = card;
  const edited = (event) => {
    const name = event.target?.dataset?.field;
    if (name) onConnectionEdit(card, name);
  };
  el.addEventListener('input', edited);
  // A checkbox and a select report their change once; text fields already did on input.
  el.addEventListener('change', (event) => {
    if (event.target.type === 'checkbox' || event.target.tagName === 'SELECT') edited(event);
  });
  el.addEventListener('click', (event) => {
    const option = event.target.closest('[role="option"]');
    if (option && el.contains(option)) {
      const input = option.closest('.combo-wrap').querySelector('[data-field]');
      pickComboOption(card, input, option.textContent);
      return;
    }
    const toggle = event.target.closest('[data-combo-toggle]');
    if (toggle) {
      const input = card.fields[toggle.dataset.comboToggle];
      if (openCombo?.input === input) closeCombo();
      else openComboFor(card, input);
      input.focus();
      return;
    }
    const action = event.target.closest('[data-action]')?.dataset.action;
    if (!action || !controlsReady() || card.busy) return;
    if (action === 'key-show') void toggleConnectionKey(card);
    else if (action === 'key-replace') replaceConnectionKey(card);
    else if (action === 'key-cancel') cancelConnectionKey(card);
    else if (action === 'models') void listConnectionModels(card);
    else if (action === 'reset-instruction') resetConnectionInstruction(card);
    else if (action === 'check') void checkConnection(card);
    else if (action === 'apply') void applyConnectionCard(card);
    else if (action === 'delete') void deleteConnection(card);
  });
  // A pick from the list must not blur the field it fills.
  el.addEventListener('mousedown', (event) => {
    if (event.target.closest('.combo-list, [data-combo-toggle]')) event.preventDefault();
  });
  el.addEventListener('keydown', (event) => onComboKey(card, event));
  el.addEventListener('focusout', (event) => {
    if (openCombo?.card === card && event.target === openCombo.input && !openCombo.input.closest('.combo-wrap').contains(event.relatedTarget)) closeCombo();
  });
}

/** A new empty card at the end of the list; nothing exists before «Применить». */
function addConnection() {
  if (!controlsReady()) return;
  const card = createConnectionCard(null);
  connections.push(card);
  connectionList.appendChild(card.el);
  renderConnection(card);
  card.el.scrollIntoView({ block: 'nearest' });
  card.fields.name.focus();
}

function removeConnectionCard(card) {
  if (openCombo?.card === card) closeCombo();
  card.el.remove();
  const index = connections.indexOf(card);
  if (index !== -1) connections.splice(index, 1);
  wipeConnectionSecrets(card);
  sweepDynamicHelp();
  // A question about this card that is still waiting or on screen is moot.
  dropStaleConfirm();
}

/**
 * Drops every copy of a card's key the page holds: the revealed value in its
 * state and in its node, the typed replacement, and, for a card that has left
 * the document, the translation records of its whole subtree. The key epoch
 * grows, so a command snapshotted with the typed key before this is void.
 */
function wipeConnectionSecrets(card) {
  card.revealEpoch += 1;
  card.keyEpoch += 1;
  card.revealed = '';
  card.parts.keyShown.textContent = '';
  card.fields.key.value = '';
  if (card.el.isConnected) return;
  for (const node of Array.from(retainedText.keys())) {
    if (card.el.contains(node)) retainedText.delete(node);
  }
}

function clearConnectionCards() {
  for (const card of connections.slice()) removeConnectionCard(card);
}

/**
 * Brings the cards in line with the view: a card for every applied
 * connection, in the view's order and ahead of the drafts. A card the user
 * has not touched follows the applied values; an edited one keeps its edits
 * and only learns the new baseline. A connection that is gone (deleted
 * elsewhere) takes an untouched card with it and leaves an edited one as a
 * new draft, so nothing typed is lost.
 */
function reconcileConnections() {
  if (view === null || closed) return;
  const entries = connectionEntries();
  const firstDraft = () => connections.find((card) => card.id === null) ?? null;
  const ids = new Set();
  for (const entry of entries) {
    const id = entry.id.slice(CONNECTION_PREFIX.length);
    ids.add(id);
    let card = connections.find((item) => item.id === id);
    if (!card) {
      card = createConnectionCard(entry);
      const before = firstDraft();
      connections.splice(before === null ? connections.length : connections.indexOf(before), 0, card);
      connectionList.insertBefore(card.el, before?.el ?? null);
      continue;
    }
    const untouched = !connectionDirty(card);
    card.entry = entry;
    const form = connectionForm(entry);
    if (untouched) {
      writeForm(card, form);
      resetAutofill(card);
    }
    card.baseline = formSignature(form);
    if (entry.has_key === false && card.keyMode === 'saved') card.keyMode = 'new';
  }
  for (const card of connections.slice()) {
    if (card.id === null || ids.has(card.id)) continue;
    if (!connectionDirty(card)) {
      removeConnectionCard(card);
      continue;
    }
    card.id = null;
    card.entry = null;
    card.keyMode = 'new';
    card.revealed = '';
    card.revealEpoch += 1;
    card.baseline = formSignature(connectionForm(null));
  }
  renderConnections();
  void reportConnectionsDirty();
}

/* ---- rendering ------------------------------------------------------------ */

function renderConnections() {
  for (const card of connections) renderConnection(card);
}

function renderConnection(card) {
  const dirty = connectionDirty(card);
  setText(card.parts.title, connectionTitle(card));
  const status = card.entry ? (dirty ? 'SettingsConnectionStatusChanged' : 'SettingsConnectionStatusApplied') : 'SettingsConnectionStatusNew';
  setText(card.parts.status, msg(status));
  card.parts.status.dataset.kind = card.entry && !dirty ? 'ok' : 'draft';
  card.el.dataset.state = card.entry && !dirty ? 'applied' : 'draft';

  // The key: «•••• сохранён», the revealed value, or a field for a new one.
  const saved = card.keyMode === 'saved';
  card.parts.keySaved.hidden = !saved || card.revealed !== '';
  card.parts.keyShown.hidden = !saved || card.revealed === '';
  card.parts.keyShown.textContent = saved ? card.revealed : '';
  card.fields.key.hidden = saved;
  card.actions['key-show'].hidden = !saved;
  setText(card.actions['key-show'], msg(card.revealed === '' ? 'SettingsConnectionKeyShow' : 'SettingsConnectionKeyHide'));
  card.actions['key-replace'].hidden = !saved;
  card.actions['key-cancel'].hidden = saved || !card.entry || card.entry.has_key === false;

  card.parts.cleanup.hidden = !card.fields['cleanup.enabled'].checked;

  for (const node of card.el.querySelectorAll('[data-error]')) {
    const error = card.errors[node.dataset.error] ?? '';
    setError(node, error);
    const field = card.fields[node.dataset.error];
    if (!field) continue;
    if (error === '') field.removeAttribute('aria-invalid');
    else field.setAttribute('aria-invalid', 'true');
  }
  renderCombos(card);
  let modelsState = '';
  if (card.models !== null) {
    const count = card.models.count;
    const recognition = card.models.model.length;
    modelsState = card.parts.cleanup.hidden
      ? msg('SettingsConnectionModelsReceived', { count, recognition })
      : msg('SettingsConnectionModelsReceivedWithCleanup', { count, recognition, cleanup: card.models['cleanup.model'].length });
  }
  setText(card.parts.modelsState, modelsState);
  setText(card.parts.state, card.state);
  if (card.stateKind) card.parts.state.dataset.kind = card.stateKind;
  else delete card.parts.state.dataset.kind;
  setError(card.parts.error, card.failure);

  // While a command runs the card holds still: text is frozen, not disabled,
  // so the field keeps its focus and nothing typed can slip past the send.
  const ready = controlsReady();
  for (const field of Object.values(card.fields)) {
    if (field.type === 'checkbox' || field.tagName === 'SELECT') field.disabled = !ready || card.busy;
    else {
      field.disabled = !ready;
      field.readOnly = card.busy;
    }
  }
  for (const button of card.el.querySelectorAll('button:not(.settings-help)')) button.disabled = !ready || card.busy;
}

function renderCombos(card) {
  for (const name of CONNECTION_COMBOS) {
    const input = card.fields[name];
    const wrap = input.closest('.combo-wrap');
    const list = wrap.querySelector('.combo-list');
    const toggle = wrap.querySelector('[data-combo-toggle]');
    const options = card.models?.[name];
    if (!options?.length) {
      if (openCombo?.input === input) closeCombo();
      for (const attribute of ['role', 'aria-autocomplete', 'aria-controls', 'aria-expanded', 'aria-activedescendant']) input.removeAttribute(attribute);
      toggle.hidden = true;
      list.hidden = true;
      clearChildren(list);
      continue;
    }
    input.setAttribute('role', 'combobox');
    input.setAttribute('aria-autocomplete', 'none');
    input.setAttribute('aria-controls', list.id);
    if (!input.hasAttribute('aria-expanded')) input.setAttribute('aria-expanded', 'false');
    toggle.hidden = false;
    if (list.childElementCount !== options.length || options.some(({ id }, index) => list.children[index].textContent !== id)) {
      clearChildren(list);
      options.forEach(({ id }, index) => {
        const option = document.createElement('li');
        option.id = `${list.id}-${index}`;
        option.setAttribute('role', 'option');
        option.setAttribute('aria-selected', 'false');
        option.textContent = id;
        list.appendChild(option);
      });
    }
  }
  paintCombo();
}

/* ---- combobox ------------------------------------------------------------- */

function comboOptions(input) {
  return Array.from(input.closest('.combo-wrap').querySelectorAll('[role="option"]'));
}

function paintCombo() {
  if (openCombo === null) return;
  const options = comboOptions(openCombo.input);
  options.forEach((option, index) => {
    option.classList.toggle('is-active', index === openCombo.index);
    option.setAttribute('aria-selected', String(option.textContent === openCombo.input.value));
  });
  const active = options[openCombo.index];
  if (active) {
    openCombo.input.setAttribute('aria-activedescendant', active.id);
    active.scrollIntoView({ block: 'nearest' });
  } else {
    openCombo.input.removeAttribute('aria-activedescendant');
  }
}

function openComboFor(card, input, index) {
  if (input.getAttribute('role') !== 'combobox' || input.readOnly || input.disabled) return;
  if (openCombo !== null && openCombo.input !== input) closeCombo();
  const list = input.closest('.combo-wrap').querySelector('.combo-list');
  const current = comboOptions(input).findIndex((option) => option.textContent === input.value);
  openCombo = { card, input, list, index: index ?? current };
  list.hidden = false;
  input.setAttribute('aria-expanded', 'true');
  paintCombo();
}

function closeCombo() {
  if (openCombo === null) return;
  openCombo.list.hidden = true;
  openCombo.input.setAttribute('aria-expanded', 'false');
  openCombo.input.removeAttribute('aria-activedescendant');
  openCombo = null;
}

function pickComboOption(card, input, value) {
  if (input.readOnly || input.disabled) return;
  input.value = value;
  closeCombo();
  input.focus();
  onConnectionEdit(card, input.dataset.field);
}

/** Arrows open the list and move through it, Enter picks, Escape closes it. */
function onComboKey(card, event) {
  const input = event.target;
  if (!(input instanceof HTMLInputElement) || input.getAttribute('role') !== 'combobox') return;
  const count = comboOptions(input).length;
  if ((event.key === 'ArrowDown' || event.key === 'ArrowUp') && count > 0) {
    event.preventDefault();
    if (openCombo?.input !== input) {
      openComboFor(card, input);
      return;
    }
    const step = event.key === 'ArrowDown' ? 1 : -1;
    const from = openCombo.index < 0 ? (step > 0 ? -1 : 0) : openCombo.index;
    openCombo.index = (from + step + count) % count;
    paintCombo();
    return;
  }
  if (event.key === 'Enter' && openCombo?.input === input && openCombo.index >= 0) {
    event.preventDefault();
    pickComboOption(card, input, comboOptions(input)[openCombo.index].textContent);
    return;
  }
  if (event.key === 'Escape' && openCombo?.input === input) {
    // The list goes first; a help card or a dialog behind it is not closed too.
    event.preventDefault();
    event.stopPropagation();
    closeCombo();
  }
}

/* ---- editing -------------------------------------------------------------- */

function onConnectionEdit(card, name) {
  if (name === 'transcription_url') syncAutofill(card);
  if (Object.hasOwn(CONNECTION_SIBLINGS, name)) card.auto[name] = false;
  if (name === 'cleanup.enabled' && card.fields['cleanup.enabled'].checked) syncAutofill(card);
  // An edit answers the complaint about this field, and a check or an apply
  // result no longer describes what the card holds.
  delete card.errors[name];
  if (name === 'transcription_url') for (const sibling of Object.keys(CONNECTION_SIBLINGS)) delete card.errors[sibling];
  card.state = '';
  card.stateKind = '';
  card.failure = '';
  if (openCombo?.input === card.fields[name]) paintCombo();
  renderConnection(card);
  void reportConnectionsDirty();
}

function replaceConnectionKey(card) {
  wipeConnectionSecrets(card);
  card.keyMode = 'new';
  renderConnection(card);
  card.fields.key.focus();
}

function cancelConnectionKey(card) {
  wipeConnectionSecrets(card);
  card.keyMode = 'saved';
  delete card.errors.key;
  renderConnection(card);
  void reportConnectionsDirty();
  card.actions['key-replace'].focus();
}

/** Shows or hides the saved key. Only this window asks for it, and the value
 * goes away with the section, the window and any change of the card's key. */
async function toggleConnectionKey(card) {
  if (card.revealed !== '') {
    wipeConnectionSecrets(card);
    renderConnection(card);
    return;
  }
  if (card.id === null) return;
  const epoch = ++card.revealEpoch;
  try {
    const answer = await invoke(CMD.revealConnectionKey, { id: card.id });
    if (!cardLive(card) || card.revealEpoch !== epoch || card.keyMode !== 'saved' || section !== 'providers') return;
    card.revealed = typeof answer?.key === 'string' ? answer.key : '';
    card.failure = '';
  } catch (cause) {
    if (!cardLive(card) || card.revealEpoch !== epoch) return;
    showConnectionError(card, errorOf(cause));
  }
  renderConnection(card);
}

function resetConnectionInstruction(card) {
  card.fields['cleanup.instruction'].value = defaultInstruction();
  onConnectionEdit(card, 'cleanup.instruction');
  card.fields['cleanup.instruction'].focus();
}

/** Every typed or revealed connection key leaves the page; an applied card
 * that was being given a new key keeps its saved one. */
function forgetConnectionSecrets() {
  for (const card of connections) {
    wipeConnectionSecrets(card);
    if (card.entry && card.entry.has_key !== false) card.keyMode = 'saved';
    delete card.errors.key;
  }
  renderConnections();
  void reportConnectionsDirty();
}

/** «Не применять»: drafts go, applied cards return to what is applied. */
function discardConnectionDrafts() {
  for (const card of connections.slice()) {
    if (card.entry === null) {
      removeConnectionCard(card);
      continue;
    }
    writeForm(card, connectionForm(card.entry));
    resetAutofill(card);
    card.errors = {};
    card.state = '';
    card.stateKind = '';
    card.failure = '';
  }
  forgetConnectionSecrets();
}

/** The reports to the shell, one after another, so they cannot arrive reordered. */
let connectionsDirtySent = Promise.resolve();

/**
 * Tells the shell whether some card is unapplied, so a native close or quit
 * asks about it too. Only a change is sent, behind every earlier report; the
 * answer settles once the shell has taken all of them, and a lost report is
 * sent again by the next edit.
 */
function reportConnectionsDirty() {
  if (!shell || view === null || closed) return connectionsDirtySent;
  const dirty = connections.some(connectionDirty);
  if (dirty !== connectionsDirtyReported) {
    connectionsDirtyReported = dirty;
    connectionsDirtySent = connectionsDirtySent
      .then(() => invoke(CMD.setConnectionsDirty, { dirty }))
      .catch(() => {
        if (connectionsDirtyReported === dirty) connectionsDirtyReported = !dirty;
      });
  }
  return connectionsDirtySent;
}

/* ---- validation ----------------------------------------------------------- */

function endpointOf(text) {
  const address = text.trim();
  if (address === '' || address.includes('#')) return null;
  let url;
  try {
    url = new URL(address);
  } catch {
    return null;
  }
  if (url.username !== '' || url.password !== '') return null;
  if (url.protocol === 'https:') return url;
  return url.protocol === 'http:' && LOOPBACK_HOSTS.has(url.hostname) ? url : null;
}

function modelValid(text) {
  const model = text.trim();
  return model !== '' && [...model].length <= 200 && !CONTROL_CHARS.test(model);
}

/**
 * What a command sends, taken at the click: the card's values, the key it
 * means (the one typed, or null for the saved one) and the key epoch then. A
 * replacement is never null: an empty one fails validation before this.
 */
function connectionSnapshot(card) {
  return {
    id: card.id,
    payload: connectionPayload(readForm(card)),
    key: card.keyMode === 'new' ? card.fields.key.value : null,
    keyEpoch: card.keyEpoch,
  };
}

/**
 * The shell's rules for what `purpose` needs: «apply» checks the whole card,
 * «check» what a model-list request and the model comparison need, «models»
 * only the list request. Answers `{ field: descriptor }`.
 */
function validateConnection(card, purpose) {
  const form = readForm(card);
  const errors = {};
  const apply = purpose === 'apply';
  const cleanup = form['cleanup.enabled'] === true;
  if (apply) {
    const name = form.name.trim();
    if (name === '' || [...name].length > 40 || CONTROL_CHARS.test(name) || name.toLowerCase() === 'gemini') {
      errors.name = msg('ConnectionNameInvalid');
    } else if (connectionEntries().some((entry) => entry.id !== `${CONNECTION_PREFIX}${card.id}` && entry.name.toLowerCase() === name.toLowerCase())) {
      errors.name = msg('ConnectionDuplicateName');
    }
  }
  const origin = endpointOf(form.transcription_url)?.origin ?? null;
  if (origin === null) errors.transcription_url = msg('ConnectionUrlInvalid');
  const sameServer = (name, required) => {
    if (form[name].trim() === '') {
      if (required) errors[name] = name === 'models_url' ? msg('SettingsConnectionModelsUrlRequired') : msg('ConnectionUrlInvalid');
      return;
    }
    const url = endpointOf(form[name]);
    if (url === null) errors[name] = msg('ConnectionUrlInvalid');
    else if (origin !== null && url.origin !== origin) errors[name] = msg('ConnectionOriginMismatch');
  };
  sameServer('models_url', !apply);
  // Every address the card holds is checked, even one kept while cleanup is
  // off: the key is shared, so the shell refuses a foreign server anywhere.
  sameServer('cleanup.chat_url', apply && cleanup);
  if (purpose !== 'models' && !modelValid(form.model)) errors.model = msg('ConnectionModelInvalid');
  const cleanupModel = form['cleanup.model'].trim();
  const cleanupModelNeeded = purpose !== 'models' && cleanup;
  if (cleanupModelNeeded ? !modelValid(cleanupModel) : cleanupModel !== '' && !modelValid(cleanupModel)) {
    errors['cleanup.model'] = msg('ConnectionModelInvalid');
  }
  if (card.keyMode === 'new') {
    // A replacement that is empty is not the saved key: «Отменить замену» is.
    const key = card.fields.key.value;
    if (key === '') {
      errors.key = msg('SettingsConnectionKeyRequired');
    } else if ([...key].length > 4096 || !KEY_PATTERN.test(key)) {
      errors.key = msg('ConnectionKeyInvalid');
    }
  }
  if (apply) {
    if ([...form.prompt].length > 4000) errors.prompt = msg('ConnectionPromptInvalid');
    const fragment = form.max_fragment_seconds.trim();
    if (fragment !== '' && !(/^\d+$/.test(fragment) && Number(fragment) >= 10 && Number(fragment) <= 600)) {
      errors.max_fragment_seconds = msg('ConnectionFragmentInvalid');
    }
    const instruction = form['cleanup.instruction'].trim();
    if ((cleanup && instruction === '') || [...instruction].length > 8000) errors['cleanup.instruction'] = msg('ConnectionInstructionInvalid');
  }
  return errors;
}

/** Puts the errors under their fields and the focus on the first one. */
function failConnection(card, errors) {
  const names = CONNECTION_FIELDS.concat('key').filter((name) => Object.hasOwn(errors, name));
  if (names.length === 0) return false;
  card.errors = { ...errors };
  card.state = '';
  card.stateKind = '';
  // An error under a folded «Дополнительно» would be one nobody sees.
  if (names.some((name) => card.parts.advanced.contains(card.fields[name]))) card.parts.advanced.open = true;
  // The cleanup fields are not on screen while cleanup is off: their error is
  // said on the card itself.
  const cleanupHidden = !card.fields['cleanup.enabled'].checked;
  const offScreen = (name) => cleanupHidden && card.parts.cleanup.contains(card.fields[name]);
  const hidden = names.find(offScreen);
  card.failure = hidden === undefined ? '' : errors[hidden];
  renderConnection(card);
  focusConnectionField(card, names.find((name) => !offScreen(name)) ?? 'cleanup.enabled');
  return true;
}

function focusConnectionField(card, name) {
  const field = card.fields[name];
  if (!field) return;
  if (card.parts.advanced.contains(field)) card.parts.advanced.open = true;
  if (!field.hidden) field.focus();
}

/** A refusal of the shell goes under the field it names, or on the card. */
function showConnectionError(card, error) {
  if (error.code === 'FORBIDDEN') disableForm(messageOf(error));
  const field = typeof error.field === 'string' ? error.field : null;
  if (field !== null && card.fields[field]) {
    card.errors[field] = messageOf(error);
    // A cleanup field that is not on screen is named on the card instead.
    const hidden = card.parts.cleanup.contains(card.fields[field]) && !card.fields['cleanup.enabled'].checked;
    if (hidden) card.failure = messageOf(error);
    renderConnection(card);
    focusConnectionField(card, hidden ? 'cleanup.enabled' : field);
    return;
  }
  card.failure = messageOf(error);
  renderConnection(card);
}

/* ---- commands --------------------------------------------------------------- */

/**
 * Runs one connection command over a snapshot taken at the click. A saved key
 * that would travel to a new address is asked about first (`confirm`), and so
 * is the replacement of an unreadable key store on apply (`replaceToken`, the
 * shell's own token echoed back after a yes); both may be due in one command,
 * one after the other, and neither is asked twice. A typed key the page wiped
 * before the command could be sent voids the command: it is never replaced by
 * the saved key.
 */
async function connectionCommand(card, command, snapshot) {
  const asked = new Set();
  let confirm = false;
  let replaceToken = null;
  for (;;) {
    if (snapshot.key !== null && card.keyEpoch !== snapshot.keyEpoch) return { dropped: true };
    const args = { id: snapshot.id, card: snapshot.payload, key: snapshot.key, confirm };
    if (replaceToken !== null) args.replaceToken = replaceToken;
    try {
      return { value: await invoke(command, args) };
    } catch (cause) {
      const error = errorOf(cause);
      if (error.code !== 'CONFIRM_REQUIRED') return { error };
      const host = typeof error.host === 'string' && error.host !== '' ? error.host : null;
      const token = typeof error.confirmationToken === 'string' && error.confirmationToken !== '' ? error.confirmationToken : null;
      if (host === null && (token === null || command !== CMD.applyConnection)) return { error };
      const question = host !== null ? `origin:${host}` : 'store';
      if (asked.has(question)) return { error };
      asked.add(question);
      const alive = () => cardLive(card);
      const agreed = host !== null
        ? await askConfirm(
          msg('SettingsConnectionOriginTitle'),
          msg('SettingsConnectionOriginQuestion', { name: typeof error.name === 'string' ? error.name : connectionTitle(card), host }),
          msg('SettingsConnectionOriginConfirm'),
          { alive },
        )
        : await askConfirm(msg('SettingsApplyConfirmTitle'), messageOf(error), msg('SettingsConnectionApply'), { alive });
      if (!agreed || !cardLive(card)) return { canceled: true };
      if (host !== null) confirm = true;
      else replaceToken = token;
    }
  }
}

/** Card commands still running; a close waits for every one of them. */
const cardOperations = new Set();

/** Waits until no card command runs any more. */
async function settleCardOperations() {
  while (cardOperations.size > 0) await Promise.allSettled(Array.from(cardOperations));
}

/** Marks a card busy for one command, and frees it whatever happens. */
async function withCardBusy(card, state, task) {
  card.busy = true;
  card.state = state;
  card.stateKind = '';
  card.failure = '';
  closeCombo();
  renderConnection(card);
  const running = (async () => task())();
  cardOperations.add(running);
  try {
    return await running;
  } finally {
    cardOperations.delete(running);
    card.busy = false;
    if (cardLive(card)) renderConnection(card);
    // A close request that arrived while this held the card is answered now.
    if (pendingCloseReason !== null && !closePending && !busy) void closeFlow();
  }
}

async function checkConnection(card) {
  if (failConnection(card, validateConnection(card, 'check'))) return;
  card.errors = {};
  const snapshot = connectionSnapshot(card);
  await withCardBusy(card, msg('SettingsConnectionChecking'), async () => {
    const answer = await connectionCommand(card, CMD.checkConnection, snapshot);
    if (!cardLive(card)) return;
    card.state = '';
    if (answer.canceled) return;
    if (answer.dropped) {
      card.failure = msg('SettingsConnectionKeyDropped');
      return;
    }
    if (answer.error) {
      showConnectionError(card, answer.error);
      return;
    }
    const report = answer.value ?? {};
    const missing = Array.isArray(report.missing) ? report.missing.filter((model) => typeof model === 'string') : [];
    if (report.status === 'ok') {
      card.state = msg('SettingsConnectionCheckOk');
      card.stateKind = 'ok';
    } else if (report.status === 'model_missing') {
      card.state = msg('SettingsConnectionCheckMissing', { model: missing.join(', ') });
      card.stateKind = 'warning';
    } else if (report.status === 'denied' || report.status === 'forbidden') {
      card.state = msg(report.status === 'denied' ? 'SettingsConnectionCheckDenied' : 'SettingsConnectionCheckForbidden');
      card.stateKind = 'denied';
    } else {
      card.state = msg('SettingsConnectionCheckFailed', { category: report.category ?? msg('InternalError') });
      card.stateKind = 'denied';
    }
  });
}

async function listConnectionModels(card) {
  if (failConnection(card, validateConnection(card, 'models'))) return;
  card.errors = {};
  const snapshot = connectionSnapshot(card);
  await withCardBusy(card, msg('SettingsConnectionModelsLoading'), async () => {
    const answer = await connectionCommand(card, CMD.listConnectionModels, snapshot);
    if (!cardLive(card)) return;
    card.state = '';
    if (answer.canceled) return;
    if (answer.dropped) {
      card.failure = msg('SettingsConnectionKeyDropped');
      return;
    }
    if (answer.error) {
      // Without a list the model fields stay plain text fields.
      card.models = null;
      if (typeof answer.error.field === 'string' && card.fields[answer.error.field]) showConnectionError(card, answer.error);
      else card.errors.model = messageOf(answer.error);
      return;
    }
    const models = answer.value.models.filter(({ id }) => id !== '').sort((a, b) => a.id.localeCompare(b.id));
    const recognition = models.filter(({ subtype }) => subtype === 'transcription');
    card.models = {
      count: models.length,
      model: recognition.length ? recognition : models,
      'cleanup.model': models.filter(({ type, subtype }) => type !== 'audio' && !AUDIO_MODEL_SUBTYPES.has(subtype)),
    };
  });
}

/**
 * Applies one card whole and answers whether the shell took it. The card and
 * the key it means are taken at the click; the write then goes through the
 * page's serial queue like every other draft write. A typed key is dropped
 * from the page the moment it is applied.
 */
async function applyConnectionCard(card) {
  if (!cardLive(card) || card.busy) return false;
  if (failConnection(card, validateConnection(card, 'apply'))) return false;
  card.errors = {};
  const snapshot = connectionSnapshot(card);
  setStatus(msg('SettingsConnectionApplying'));
  return withCardBusy(card, msg('SettingsConnectionApplying'), () => enqueue(async () => {
    if (!cardLive(card)) return false;
    const answer = await connectionCommand(card, CMD.applyConnection, snapshot);
    if (!cardLive(card)) return false;
    card.state = '';
    if (answer.canceled) {
      setStatus('');
      return false;
    }
    if (answer.dropped) {
      card.failure = msg('SettingsConnectionKeyDropped');
      setStatus(msg('SettingsConnectionKeyDropped'));
      return false;
    }
    if (answer.error) {
      if (answer.error.code === 'SAVE_PARTIAL') {
        partialObligation = true;
        setText(partialWarning, messageOf(answer.error));
        show(partialWarning);
      }
      setStatus(messageOf(answer.error));
      showConnectionError(card, answer.error);
      return false;
    }
    if (typeof answer.value?.id === 'string' && answer.value.id !== '') card.id = answer.value.id;
    wipeConnectionSecrets(card);
    card.keyMode = 'saved';
    if (answer.value?.view) applyView(answer.value.view);
    // The applied values are what the card holds now, as the shell stored them.
    if (card.entry) {
      writeForm(card, connectionForm(card.entry));
      resetAutofill(card);
    }
    card.state = msg('SettingsConnectionApplied');
    card.stateKind = 'ok';
    setStatus(msg('SettingsConnectionApplied'));
    void reportConnectionsDirty();
    return true;
  }));
}

/** Deletes a card after a question that names it. An applied connection is
 * removed from the key store at once; a draft only leaves the window. */
async function deleteConnection(card) {
  const agreed = await askConfirm(
    msg('SettingsConnectionDeleteTitle'),
    msg('SettingsConnectionDeleteQuestion', { name: connectionTitle(card) }),
    msg('SettingsConnectionDeleteAction'),
    { alive: () => cardLive(card) },
  );
  if (!agreed || !cardLive(card) || card.busy) return;
  if (card.id === null) {
    removeConnectionCard(card);
    void reportConnectionsDirty();
    setStatus(msg('SettingsConnectionDeleted'));
    connectionAdd.focus();
    return;
  }
  await withCardBusy(card, '', () => enqueue(async () => {
    if (!cardLive(card)) return;
    try {
      const answer = await invoke(CMD.deleteConnection, { id: card.id });
      if (!cardLive(card)) return;
      // The card goes before the view lands: an edited card of a connection
      // that is gone would otherwise stay behind as a draft.
      removeConnectionCard(card);
      if (answer?.view) applyView(answer.view);
      void reportConnectionsDirty();
      setStatus(msg('SettingsConnectionDeleted'));
      connectionAdd.focus();
    } catch (cause) {
      const error = errorOf(cause);
      if (error.code === 'SAVE_PARTIAL') {
        partialObligation = true;
        setText(partialWarning, messageOf(error));
        show(partialWarning);
      }
      setStatus(messageOf(error));
      if (cardLive(card)) showConnectionError(card, error);
    }
  }));
}

/* -------------------------------------------------------------------------- */
/* Recording history                                                           */
/* -------------------------------------------------------------------------- */

/**
 * The list is a read of the shell's store. Open players own their blob URLs;
 * a covered deletion retains its original card and URL until Undo or a shell
 * result. Closing the page releases every decrypted player.
 *
 * A delete is a promise, not a call: the row keeps its place under a cover and
 * the shell is told five seconds later unless the user takes it back. A second
 * delete, a close request and the page going away all settle that promise
 * first, so no deletion is left waiting on a page that no longer exists.
 */

/** The wording behind each status glyph; the glyph itself is never read out. */
const HISTORY_STATUS_KEY = Object.freeze({
  recognized: 'SettingsHistoryStatusRecognized',
  failed: 'SettingsHistoryStatusFailed',
  transcribing: 'SettingsHistoryStatusTranscribing',
});
/** The glyph of each status. Symbols only: no language renders them. */
const HISTORY_GLYPH = Object.freeze({ recognized: '✓', failed: '✕', transcribing: '◌' });
/** How long a deleted recording stays recoverable. */
const HISTORY_UNDO_MS = 5000;

/** Newest accepted `history_list` answer, or null when there is none. */
let historyView = null;
/** The list was filled at least once for this document. */
let historyLoaded = false;
/** A change arrived while the panel was hidden: the next switch reloads. */
let historyStale = false;
/** Grows with every read, so an answer for an abandoned one is dropped. */
let historyEpoch = 0;
/** The row whose body is open, or null. */
let expandedHistoryId = null;
/** The object URL of the open row's player; revoked whenever it changes. */
let historyAudioUrl = null;
/** The recording a retry runs for; every Retry waits while it is set. */
let historyRetryingId = null;
/** Retry feedback belongs to the recording, not to a particular rendered row. */
const historyRetryErrors = new Map();
/** Wording of a failed history action, above the list until the next read. */
let historyFailure = '';
/** Clear failures survive a hidden completion and the next list reload. */
let historyClearFailure = '';
/** The one deletion still offering Undo; other deletions may await the shell. */
let pendingHistoryDelete = null;
/** Covered rows survive reads until their own delete command settles. */
const historyDeletes = new Map();
/** Delete failures stay visible across list and language repaints. */
const historyDeleteErrors = new Map();
/** One whole-history clear, retained across hides until cancellation or result. */
let historyClearing = null;
// This button owns dynamic children: static translation must not replace SVG.
const historyClearLabel = document.createElement('span');
const historyClearCountdown = document.createElement('span');
historyClearCountdown.className = 'history-clear-countdown';
historyClearCountdown.setAttribute('aria-hidden', 'true');
historyClear.removeAttribute('data-i18n');
historyClear.replaceChildren(historyClearLabel, historyClearCountdown);

/** The row of one recording, or null when the list does not show it. */
function historyRowOf(id) {
  if (typeof id !== 'string' || id === '') return null;
  for (const row of Array.from(historyList.querySelectorAll('.history-row'))) {
    if (row.dataset.id === id) return row;
  }
  return null;
}

function historyEntryOf(id) {
  const entries = Array.isArray(historyView?.entries) ? historyView.entries : [];
  return entries.find((entry) => entry && entry.id === id) ?? historyDeletes.get(id)?.entry ?? null;
}

/** The row's one-line preview: the text it holds, why there is none, or the
 * fact that it is still being transcribed. */
function historyPreview(entry, status) {
  if (typeof entry.text === 'string' && entry.text !== '') return entry.text;
  if (status === 'transcribing') return msg('SettingsHistoryStatusTranscribing');
  return entry.error ?? msg('HistoryNotRecognized');
}

/** A start time as the row shows it: today and yesterday are named, and the
 * rest is written out in the interface language. */
function historyTime(startedUtcMs) {
  if (!Number.isFinite(startedUtcMs)) return '';
  const language = runtimeLanguage ?? 'en';
  const at = new Date(startedUtcMs);
  const time = new Intl.DateTimeFormat(language, { hour: '2-digit', minute: '2-digit' }).format(at);
  const now = new Date();
  if (sameCalendarDay(at, now)) return msg('SettingsHistoryToday', { time });
  if (sameCalendarDay(at, new Date(now.getFullYear(), now.getMonth(), now.getDate() - 1))) {
    return msg('SettingsHistoryYesterday', { time });
  }
  return new Intl.DateTimeFormat(language, { day: 'numeric', month: 'long', hour: '2-digit', minute: '2-digit' }).format(at);
}

function sameCalendarDay(left, right) {
  return left.getFullYear() === right.getFullYear() && left.getMonth() === right.getMonth() && left.getDate() === right.getDate();
}

/** A duration as `m:ss`: a length is a number, not copy. */
function historyDuration(durationMs) {
  const total = Number.isFinite(durationMs) && durationMs > 0 ? Math.round(durationMs / 1000) : 0;
  return `${Math.floor(total / 60)}:${String(total % 60).padStart(2, '0')}`;
}

/** The default file name's stamp: local time, `YYYY-MM-DD HH-MM`. */
function historyFileNameTime(startedUtcMs) {
  const at = new Date(Number.isFinite(startedUtcMs) ? startedUtcMs : Date.now());
  const pad = (value) => String(value).padStart(2, '0');
  return `${at.getFullYear()}-${pad(at.getMonth() + 1)}-${pad(at.getDate())} ${pad(at.getHours())}-${pad(at.getMinutes())}`;
}

function historyButton(className, label, action) {
  const button = document.createElement('button');
  button.type = 'button';
  button.className = className;
  setText(button, label);
  button.addEventListener('click', action);
  return button;
}

/** The SVG namespace. Icons are drawn, not typed: a symbol taken from a font
 * is not part of the palette and cannot follow the colour of the button it
 * sits in. */
const SVG_NS = 'http://www.w3.org/2000/svg';

/** The header icons, on a 24×24 grid: a copy sheet and a waste bin. */
const HISTORY_ICONS = Object.freeze({
  copy: Object.freeze([
    ['rect', { x: '8', y: '8', width: '14', height: '14', rx: '2', ry: '2' }],
    ['path', { d: 'M4 16c-1.1 0-2-.9-2-2V4c0-1.1.9-2 2-2h10c1.1 0 2 .9 2 2' }],
  ]),
  delete: Object.freeze([
    ['path', { d: 'M3 6h18' }],
    ['path', { d: 'M19 6v14c0 1-1 2-2 2H7c-1 0-2-1-2-2V6' }],
    ['path', { d: 'M8 6V4c0-1 1-2 2-2h4c1 0 2 1 2 2v2' }],
    ['path', { d: 'M10 11v6' }],
    ['path', { d: 'M14 11v6' }],
  ]),
});
/** What each icon is called: the tooltip the pointer shows and the name a
 * screen reader reads are the same localized wording. */
const HISTORY_ICON_KEY = Object.freeze({
  copy: 'SettingsHistoryCopy',
  delete: 'SettingsHistoryDelete',
});

/** One inline icon, stroked in the current colour and hidden from assistive
 * technology: the button it belongs to carries the name. */
function historyIcon(name) {
  const svg = document.createElementNS(SVG_NS, 'svg');
  svg.setAttribute('viewBox', '0 0 24 24');
  svg.setAttribute('width', '16');
  svg.setAttribute('height', '16');
  svg.setAttribute('fill', 'none');
  svg.setAttribute('stroke', 'currentColor');
  svg.setAttribute('stroke-width', '2');
  svg.setAttribute('stroke-linecap', 'round');
  svg.setAttribute('stroke-linejoin', 'round');
  svg.setAttribute('aria-hidden', 'true');
  svg.setAttribute('focusable', 'false');
  svg.classList.add('history-icon');
  for (const [tag, attributes] of HISTORY_ICONS[name] ?? []) {
    const shape = document.createElementNS(SVG_NS, tag);
    for (const [attribute, value] of Object.entries(attributes)) shape.setAttribute(attribute, value);
    svg.append(shape);
  }
  return svg;
}

/** An icon-only button. The drawing is decoration, so the button carries the
 * name, and its title is the same text for the pointer. */
function historyIconButton(className, icon, action) {
  const label = formatMessage(msg(HISTORY_ICON_KEY[icon]));
  const button = document.createElement('button');
  button.type = 'button';
  button.className = className;
  button.title = label;
  button.setAttribute('aria-label', label);
  button.append(historyIcon(icon));
  button.addEventListener('click', action);
  return button;
}

/**
 * One row: a header that opens the recording and a body that holds it. Copy and
 * Delete close the header, beside the toggle that opens the row rather than
 * inside it: a button inside a button is not reachable, and neither action may
 * open a recording. The text of a dictation is untrusted, so it only ever
 * reaches the document as text.
 */
function historyRow(entry) {
  const status = Object.hasOwn(HISTORY_STATUS_KEY, entry.status) ? entry.status : 'failed';
  const text = typeof entry.text === 'string' ? entry.text : '';
  const row = document.createElement('li');
  row.className = 'settings-result history-row';
  row.dataset.id = entry.id;
  row.dataset.status = status;

  const head = document.createElement('div');
  head.className = 'history-row-head';
  const toggle = document.createElement('button');
  toggle.type = 'button';
  toggle.className = 'history-row-toggle';
  toggle.setAttribute('aria-expanded', 'false');
  toggle.setAttribute('aria-controls', `history-body-${entry.id}`);
  const glyph = document.createElement('span');
  glyph.className = 'history-glyph';
  glyph.setAttribute('role', 'img');
  glyph.setAttribute('aria-label', formatMessage(msg(HISTORY_STATUS_KEY[status])));
  setText(glyph, HISTORY_GLYPH[status]);
  const time = document.createElement('span');
  time.className = 'history-time';
  setText(time, historyTime(entry.startedUtcMs));
  const duration = document.createElement('span');
  duration.className = 'history-duration';
  setText(duration, historyDuration(entry.durationMs));
  // A recording without text says why on a line of its own under the header:
  // the header is already full with the retry that names its provider.
  const failed = text === '' && status !== 'transcribing';
  const preview = document.createElement('span');
  preview.className = 'history-preview';
  setText(preview, failed ? '' : historyPreview(entry, status));
  toggle.append(glyph, time, duration);
  const method = historyMethod(entry.method);
  if (method !== null) {
    const chip = document.createElement('span');
    chip.className = 'history-method';
    setText(chip, method);
    toggle.append(chip);
  }
  toggle.append(preview);
  head.append(toggle);
  // A recording without text is the one a retry is for: the header carries it
  // where the row is read, and the body carries it where the text is.
  if (status !== 'recognized') head.append(...historyRetryControls(entry.id, 'head'));
  // A recording without text keeps its Copy button in place, disabled, so the
  // two actions stay where the eye last found them.
  const copy = historyIconButton('settings-button history-icon-button history-copy', 'copy', () => void copyHistoryText(entry.id));
  copy.disabled = text === '';
  head.append(copy, historyIconButton('settings-button history-icon-button history-delete', 'delete', () => deleteHistory(entry.id)));

  const body = document.createElement('div');
  body.className = 'history-row-body';
  body.id = `history-body-${entry.id}`;
  body.hidden = true;
  const player = document.createElement('audio');
  player.controls = true;
  player.preload = 'none';
  body.append(player);
  if (text !== '') {
    const full = document.createElement('p');
    full.className = 'history-text';
    setText(full, text);
    body.append(full);
  }
  const actions = document.createElement('div');
  actions.className = 'settings-actions';
  actions.append(
    ...historyRetryControls(entry.id, 'body'),
    historyButton('settings-button', msg('SettingsHistorySaveAudio'), () => void saveHistoryAudio(entry.id)),
  );
  body.append(actions);

  toggle.addEventListener('click', () => toggleHistoryRow(entry.id));
  const retryFailure = document.createElement('p');
  retryFailure.className = 'error history-retry-error';
  setError(retryFailure, historyRetryErrors.get(entry.id) ?? '');
  // The row's own error sits outside the body: a Copy that failed has nowhere
  // to show its complaint while the row is closed, and a message the reader
  // cannot see is not a message.
  const failure = document.createElement('p');
  failure.className = 'error history-row-error';
  setError(failure, historyDeleteErrors.get(entry.id) ?? '');
  row.append(head);
  if (failed) {
    const reason = document.createElement('p');
    reason.className = 'history-fail-line';
    setText(reason, historyPreview(entry, status));
    row.append(reason);
  }
  row.append(retryFailure, failure, body);
  return row;
}

/** The way a recording was recognized, as the shell stored it for its take:
 * a Gemini mode, or a connection under the name it had then. Older records
 * carry no way and get no label. */
function historyMethod(method) {
  if (method?.provider === 'gemini' && Object.hasOwn(MODE_LABEL_KEYS, method.mode)) {
    return msg('SettingsRecognitionMethodGemini', { mode: msg(MODE_LABEL_KEYS[method.mode]) });
  }
  if (method?.provider === 'openai' && typeof method.name === 'string' && method.name !== '') {
    return method.cleanup === true ? msg('SettingsRecognitionMethodCleanup', { name: method.name }) : method.name;
  }
  return null;
}

/**
 * Retry names the provider it will use — the one chosen now, with its current
 * settings. When that provider is unavailable the button is disabled and a «?»
 * beside it says why.
 */
function historyRetryControls(id, place) {
  const provider = typeof historyView?.retryProvider === 'string' && historyView.retryProvider !== '' ? historyView.retryProvider : null;
  // The provider this button names is the one its retry expects.
  const expected = typeof historyView?.retryProviderId === 'string' ? historyView.retryProviderId : null;
  const button = historyButton('settings-button history-retry', provider === null ? msg('SettingsHistoryRetry') : msg('SettingsRecognitionRetryVia', { provider }), () => void retryHistory(id, expected));
  if (expected === null) button.dataset.noProvider = '';
  const reason = historyView?.retryDisabledReason;
  if (!reason || typeof reason.key !== 'string') return [button];
  const trigger = document.createElement('button');
  trigger.type = 'button';
  trigger.className = 'settings-help';
  trigger.textContent = '?';
  setText(trigger, msg('SettingsRecognitionRetryHelpAria'), 'ariaLabel');
  trigger.setAttribute('aria-expanded', 'false');
  const panel = document.createElement('div');
  panel.className = 'settings-help-panel';
  panel.setAttribute('role', 'tooltip');
  panel.id = `history-retry-help-${place}-${id}`;
  panel.hidden = true;
  setText(panel, reason);
  trigger.setAttribute('aria-controls', panel.id);
  trigger.setAttribute('aria-describedby', panel.id);
  button.setAttribute('aria-describedby', panel.id);
  wireDynamicHelp(trigger, panel);
  return [button, trigger, panel];
}

function setHistoryRowError(id, text) {
  const node = historyRowOf(id)?.querySelector('.history-row-error');
  if (node) setError(node, text);
}

/** Opens one row. A row that already has a player keeps the URL it was opened
 * with: a repaint must not read the decrypted recording a second time. */
function openHistoryRow(id, url) {
  const row = historyRowOf(id);
  if (row === null) return;
  expandedHistoryId = id;
  const body = row.querySelector('.history-row-body');
  if (body) body.hidden = false;
  const toggle = row.querySelector('.history-row-toggle');
  if (toggle) toggle.setAttribute('aria-expanded', 'true');
  const player = row.querySelector('audio');
  if (url == null) {
    void loadHistoryAudio(id);
    return;
  }
  historyAudioUrl = url;
  if (player) player.src = url;
}

function toggleHistoryRow(id) {
  if (expandedHistoryId === id) {
    collapseHistoryRow();
    return;
  }
  collapseHistoryRow();
  openHistoryRow(id, null);
}

function collapseHistoryRow() {
  const id = expandedHistoryId;
  expandedHistoryId = null;
  revokeHistoryAudio();
  if (id === null) return;
  const row = historyRowOf(id);
  if (row === null) return;
  const body = row.querySelector('.history-row-body');
  if (body) body.hidden = true;
  const toggle = row.querySelector('.history-row-toggle');
  if (toggle) toggle.setAttribute('aria-expanded', 'false');
}

function revokeHistoryAudio() {
  if (historyAudioUrl === null) return;
  URL.revokeObjectURL(historyAudioUrl);
  historyAudioUrl = null;
}

/** The decrypted FLAC as bytes: the raw answer, or the number array a build
 * without the raw IPC response falls back to. */
function historyBytes(value) {
  if (value instanceof ArrayBuffer) return new Uint8Array(value);
  if (ArrayBuffer.isView(value)) return new Uint8Array(value.buffer, value.byteOffset, value.byteLength);
  return Array.isArray(value) ? Uint8Array.from(value) : new Uint8Array(0);
}

async function loadHistoryAudio(id) {
  try {
    const bytes = await invoke(CMD.historyAudio, { id });
    if (closed) return;
    const owner = historyDeletes.get(id);
    if (owner?.expanded) {
      if (owner.audioUrl !== null) URL.revokeObjectURL(owner.audioUrl);
      owner.audioUrl = URL.createObjectURL(new Blob([historyBytes(bytes)], { type: 'audio/flac' }));
      const player = owner.row.querySelector('audio');
      if (player) player.src = owner.audioUrl;
      return;
    }
    if (expandedHistoryId !== id) return;
    revokeHistoryAudio();
    historyAudioUrl = URL.createObjectURL(new Blob([historyBytes(bytes)], { type: 'audio/flac' }));
    const player = historyRowOf(id)?.querySelector('audio');
    if (player) {
      player.src = historyAudioUrl;
      player.load();
    }
  } catch (cause) {
    if (closed || (expandedHistoryId !== id && !historyDeletes.get(id)?.expanded)) return;
    setHistoryRowError(id, formatError(errorOf(cause)));
  }
}

async function copyHistoryText(id) {
  const entry = historyEntryOf(id);
  if (entry === null || typeof entry.text !== 'string' || entry.text === '') return;
  try {
    await navigator.clipboard.writeText(entry.text);
    setStatus(msg('SettingsHistoryCopied'));
  } catch (cause) {
    setHistoryRowError(id, formatError(errorOf(cause)));
  }
}

/**
 * Retries one recording: the shell transcribes the stored audio again with the
 * provider chosen now and its current settings (a Gemini mode, or a connection
 * with its cleanup), and the stored text and way are replaced together. The
 * provider the button named travels with the request; the shell refuses it
 * when the choice has changed since, and the list is read again. Only one retry
 * may run — the shell refuses a second — so every Retry waits for this answer.
 */
async function retryHistory(id, expectedProvider) {
  if (!controlsReady() || historyClearing !== null || historyRetryingId !== null || retryStale()) return;
  if (typeof expectedProvider !== 'string' || expectedProvider === '') return;
  historyRetryingId = id;
  historyRetryErrors.delete(id);
  const retryFailure = historyRowOf(id)?.querySelector('.history-retry-error');
  if (retryFailure) setError(retryFailure, '');
  paintHistoryControls();
  try {
    const entry = await invoke(CMD.historyRetry, { id, expectedProvider });
    historyRetryErrors.delete(id);
    if (!closed) replaceHistoryEntry(entry);
  } catch (cause) {
    const error = errorOf(cause);
    if (error.code === 'HISTORY_PROVIDER_CHANGED') {
      historyRetryErrors.set(id, msg('SettingsHistoryProviderChanged'));
      setStatus(msg('SettingsHistoryProviderChanged'));
      historyStale = true;
      if (!closed) void loadHistory();
      return;
    }
    historyRetryErrors.set(id, error);
    if (!closed) {
      const retryFailure = historyRowOf(id)?.querySelector('.history-retry-error');
      if (retryFailure) setError(retryFailure, error);
    }
  } finally {
    historyRetryingId = null;
    if (!closed) paintHistoryControls();
  }
}

function replaceHistoryEntry(entry) {
  if (!entry || typeof entry.id !== 'string') {
    void loadHistory();
    return;
  }
  const entries = Array.isArray(historyView?.entries) ? historyView.entries.slice() : [];
  const index = entries.findIndex((item) => item && item.id === entry.id);
  if (index === -1) entries.push(entry);
  else entries[index] = entry;
  historyView = { ...(historyView ?? {}), entries };
  renderHistory();
}

async function saveHistoryAudio(id) {
  const entry = historyEntryOf(id);
  if (entry === null) return;
  const fileName = `Speechek ${historyFileNameTime(entry.startedUtcMs)}.flac`;
  try {
    if ((await invoke(CMD.historySaveAudio, { id, fileName })) === true) {
      setStatus(msg('SettingsHistoryAudioSaved'));
    }
  } catch (cause) {
    setHistoryRowError(id, formatError(errorOf(cause)));
  }
}

/** Keeps the original row and player covered until Undo or a shell result. */
function deleteHistory(id) {
  if (!controlsReady() || historyClearing !== null || historyDeletes.has(id)) return;
  const row = historyRowOf(id);
  const entry = historyEntryOf(id);
  if (row === null || entry === null) return;
  flushPendingHistoryDelete();
  const expanded = expandedHistoryId === id;
  const deletion = {
    id, row, entry, expanded,
    index: Array.from(historyList.children).indexOf(row),
    audioUrl: expanded ? historyAudioUrl : null,
    deadline: performance.now() + HISTORY_UNDO_MS,
    committing: false,
    timer: null,
    countdownTimer: null,
  };
  // The covered player owns its URL now, even if another row is opened.
  if (expanded) {
    expandedHistoryId = null;
    historyAudioUrl = null;
  }
  historyDeleteErrors.delete(id);
  historyDeletes.set(id, deletion);
  pendingHistoryDelete = deletion;
  row.style.height = `${row.getBoundingClientRect().height}px`;
  coverHistoryRow(row, historyDeleteElapsed(deletion), true);
  deletion.timer = setTimeout(() => onHistoryDeleteDeadline(deletion), Math.max(0, deletion.deadline - performance.now()));
  deletion.countdownTimer = setInterval(() => updateHistoryDeleteCountdown(deletion), 1000);
}

/** Covers one row for the wait: the row itself stays, darkened and inert, under
 * a perimeter that runs out exactly when the undo window does. */
function coverHistoryRow(row, elapsedMs, focusUndo, committing = false) {
  row.querySelector('.history-overlay')?.remove();
  const overlay = historyDeleteOverlay(elapsedMs, committing);
  row.classList.add('history-row-deleting');
  row.append(overlay);
  if (focusUndo) {
    if (committing) {
      overlay.tabIndex = -1;
      overlay.focus();
    } else {
      overlay.querySelector('.history-overlay-undo')?.focus();
    }
  }
  // Everything but the cover is out of reach — pointer, keyboard and the
  // accessibility tree alike — while the delete is the only thing happening.
  for (const child of Array.from(row.children)) {
    if (child === overlay) continue;
    child.inert = true;
    child.setAttribute('aria-hidden', 'true');
  }
}

/** Uncovers one row: the delete was taken back or refused, so its own content
 * and its own actions are the row's again. */
function uncoverHistoryRow(row) {
  row.querySelector('.history-overlay')?.remove();
  row.classList.remove('history-row-deleting');
  row.style.removeProperty('height');
  for (const child of Array.from(row.children)) {
    child.inert = false;
    child.removeAttribute('aria-hidden');
  }
}

/** SVG uses physical CSS pixels, not a stretched square: the corner radius
 * and inset match the card/button at any aspect ratio. The rect is clockwise.
 * Source: https://svgwg.org/svg2-draft/shapes.html#RectElement */
function historyCountdownFrame(elapsedMs) {
  const frame = document.createElementNS(SVG_NS, 'svg');
  frame.setAttribute('class', 'history-overlay-frame');
  frame.setAttribute('aria-hidden', 'true');
  frame.setAttribute('focusable', 'false');
  const perimeter = document.createElementNS(SVG_NS, 'rect');
  perimeter.setAttribute('class', 'history-overlay-perimeter');
  perimeter.setAttribute('x', '1');
  perimeter.setAttribute('y', '1');
  perimeter.setAttribute('rx', '5');
  perimeter.setAttribute('pathLength', '100');
  perimeter.style.animationDuration = `${HISTORY_UNDO_MS}ms`;
  perimeter.style.animationDelay = `-${elapsedMs}ms`;
  frame.append(perimeter);
  return frame;
}

function historyDeleteOverlay(elapsedMs, committing) {
  const overlay = document.createElement('div');
  overlay.className = 'history-overlay';
  const frame = historyCountdownFrame(elapsedMs);
  if (committing) frame.setAttribute('hidden', '');
  const text = document.createElement('span');
  text.className = 'history-overlay-text';
  text.setAttribute('role', 'status');
  setText(text, msg('SettingsHistoryDeleting'));
  overlay.append(frame, text);
  if (!committing) {
    const countdown = document.createElement('span');
    countdown.className = 'history-overlay-countdown';
    countdown.setAttribute('aria-hidden', 'true');
    setText(countdown, msg('SettingsHistoryDeleteRemaining', { seconds: Math.ceil((HISTORY_UNDO_MS - elapsedMs) / 1000) }));
    overlay.append(countdown);
    overlay.append(historyButton('settings-button history-overlay-undo', msg('SettingsHistoryUndo'), undoHistoryDelete));
  }
  return overlay;
}

/** A monotonic deadline is unaffected by system clock adjustments.
 * Source: https://developer.mozilla.org/en-US/docs/Web/API/Performance/now */
function historyDeleteElapsed(deletion) {
  return Math.min(Math.max(HISTORY_UNDO_MS - (deletion.deadline - performance.now()), 0), HISTORY_UNDO_MS);
}

function updateHistoryDeleteCountdown(deletion) {
  const countdown = deletion.row.querySelector('.history-overlay-countdown');
  if (countdown) {
    const seconds = Math.max(0, Math.ceil((deletion.deadline - performance.now()) / 1000));
    setText(countdown, msg('SettingsHistoryDeleteRemaining', { seconds }));
  }
}

function onHistoryDeleteDeadline(deletion) {
  if (pendingHistoryDelete !== deletion) return;
  const pending = deletion;
  const remaining = pending.deadline - performance.now();
  if (remaining > 0) {
    pending.timer = setTimeout(() => onHistoryDeleteDeadline(deletion), remaining);
    return;
  }
  commitPendingHistoryDelete();
}

function commitPendingHistoryDelete() {
  const pending = pendingHistoryDelete;
  if (pending === null) return;
  clearTimeout(pending.timer);
  clearInterval(pending.countdownTimer);
  pendingHistoryDelete = null;
  pending.committing = true;
  const hadFocus = !closed && pending.row.contains(document.activeElement);
  coverHistoryRow(pending.row, HISTORY_UNDO_MS, hadFocus, true);
  pending.result = deleteHistoryNow(pending);
}

async function deleteHistoryNow(deletion) {
  const { id } = deletion;
  try {
    await invoke(CMD.historyDelete, { id });
    if (historyDeletes.get(id) !== deletion) return;
    historyDeletes.delete(id);
    const hadFocus = !closed && deletion.row.contains(document.activeElement);
    if (deletion.audioUrl !== null) URL.revokeObjectURL(deletion.audioUrl);
    // Invalidate list reads started before the command succeeded.
    historyEpoch += 1;
    historyStale = true;
    dropHistoryEntry(id);
    if (hadFocus) {
      const rows = Array.from(historyList.children);
      const next = rows[Math.min(deletion.index, rows.length - 1)];
      next?.querySelector('.history-overlay-undo, .history-row-toggle')?.focus();
    }
  } catch (cause) {
    if (historyDeletes.get(id) !== deletion) return;
    const error = errorOf(cause);
    historyDeleteErrors.set(id, error);
    historyEpoch += 1;
    historyStale = true;
    restoreHistoryDelete(deletion);
    setHistoryRowError(id, error);
  }
}

function restoreHistoryDelete(deletion) {
  const hadFocus = !closed && deletion.row.contains(document.activeElement);
  historyDeletes.delete(deletion.id);
  uncoverHistoryRow(deletion.row);
  // Restore the data behind the original card as well as its DOM and player.
  const entries = Array.isArray(historyView?.entries) ? historyView.entries.slice() : [];
  const index = entries.findIndex((entry) => entry?.id === deletion.id);
  if (index === -1) entries.splice(deletion.index, 0, deletion.entry);
  else entries[index] = deletion.entry;
  historyView = { ...(historyView ?? {}), entries };
  if (deletion.expanded) {
    collapseHistoryRow();
    expandedHistoryId = deletion.id;
    historyAudioUrl = deletion.audioUrl;
  }
  setText(deletion.row.querySelector('.history-time'), historyTime(deletion.entry.startedUtcMs));
  const glyph = deletion.row.querySelector('.history-glyph');
  glyph?.setAttribute('aria-label', formatMessage(msg(HISTORY_STATUS_KEY[deletion.row.dataset.status])));
  for (const [icon, key] of Object.entries(HISTORY_ICON_KEY)) {
    const button = deletion.row.querySelector(`.history-${icon}`);
    if (button) {
      button.title = formatMessage(msg(key));
      button.setAttribute('aria-label', button.title);
    }
  }
  paintHistoryControls();
  if (hadFocus) deletion.row.querySelector('.history-delete')?.focus();
}

function undoHistoryDelete() {
  const pending = pendingHistoryDelete;
  if (pending === null || closed) return;
  // A throttled timer must not extend Undo past its absolute deadline.
  if (performance.now() >= pending.deadline) {
    commitPendingHistoryDelete();
    return;
  }
  clearTimeout(pending.timer);
  clearInterval(pending.countdownTimer);
  pendingHistoryDelete = null;
  restoreHistoryDelete(pending);
}

/** Settles a delete inside its undo window for another delete, quit or unload.
 * A normal settings close only hides the document and preserves the deadline. */
function flushPendingHistoryDelete() {
  if (pendingHistoryDelete !== null) commitPendingHistoryDelete();
}

function dropHistoryEntry(id) {
  const removedIndex = Array.from(historyList.children).indexOf(historyRowOf(id));
  for (const deletion of historyDeletes.values()) {
    if (removedIndex >= 0 && deletion.index > removedIndex) deletion.index -= 1;
  }
  historyRetryErrors.delete(id);
  historyDeleteErrors.delete(id);
  const entries = Array.isArray(historyView?.entries) ? historyView.entries.filter((entry) => entry && entry.id !== id) : [];
  historyView = { ...(historyView ?? {}), entries };
  if (!closed) renderHistory();
  else historyRowOf(id)?.remove();
}

function clearHistory() {
  const clearing = historyClearing;
  if (clearing !== null) {
    if (clearing.committing || closed) return;
    // Timer throttling never extends the Cancel window.
    if (performance.now() >= clearing.deadline) {
      commitHistoryClear();
      return;
    }
    stopHistoryClearCountdown(clearing);
    historyClearing = null;
    restoreHistoryClearButton();
    if (historyStale) void loadHistory();
    return;
  }
  if (!controlsReady() || confirmPending > 0 || historyRetryingId !== null || generalInFlight > 0) return;
  const size = historyClear.getBoundingClientRect();
  historyClear.style.width = `${size.width}px`;
  historyClear.style.height = `${size.height}px`;
  const pending = {
    deadline: performance.now() + HISTORY_UNDO_MS,
    committing: false,
    timer: null,
    countdownTimer: null,
    result: null,
  };
  historyClearing = pending;
  // A limit question still awaiting its list read cannot leak a draft limit
  // through an unrelated settings change during the pending clear.
  historyLimit.value = String(view.settings.history_limit);
  // Older reads cannot replace the entries while the clear is awaiting success.
  historyEpoch += 1;
  historyStale = true;
  historyFailure = '';
  historyClearFailure = '';
  flushPendingHistoryDelete();
  historyClear.append(historyCountdownFrame(historyDeleteElapsed(pending)));
  paintHistoryError();
  paintHistoryControls();
  historyClear.focus();
  pending.timer = setTimeout(() => onHistoryClearDeadline(pending), Math.max(0, pending.deadline - performance.now()));
  pending.countdownTimer = setInterval(paintHistoryClearButton, 1000);
}

function paintHistoryClearButton() {
  const pending = historyClearing !== null && !historyClearing.committing;
  const label = historyClearing === null ? msg('SettingsHistoryClear')
    : pending ? msg('SettingsCancel') : msg('SettingsHistoryDeleting');
  setText(historyClearLabel, label);
  setText(historyClear, label, 'title');
  setText(historyClear, label, 'ariaLabel');
  historyClear.classList.toggle('history-clear-pending', pending);
  historyClear.setAttribute('aria-busy', String(historyClearing?.committing === true));
  historyClearCountdown.hidden = !pending;
  if (pending) {
    const seconds = Math.max(0, Math.ceil((historyClearing.deadline - performance.now()) / 1000));
    setText(historyClearCountdown, msg('SettingsHistoryDeleteRemaining', { seconds }));
  }
}

function stopHistoryClearCountdown(clearing) {
  clearTimeout(clearing.timer);
  clearInterval(clearing.countdownTimer);
  historyClear.querySelector('.history-overlay-frame')?.remove();
}

function restoreHistoryClearButton() {
  historyClear.style.removeProperty('width');
  historyClear.style.removeProperty('height');
  paintHistoryControls();
}

function onHistoryClearDeadline(clearing) {
  if (historyClearing !== clearing || clearing.committing) return;
  const remaining = clearing.deadline - performance.now();
  if (remaining > 0) {
    clearing.timer = setTimeout(() => onHistoryClearDeadline(clearing), remaining);
    return;
  }
  commitHistoryClear();
}

/** Deadline, quit and pagehide settle an accepted clear exactly once. */
function commitHistoryClear() {
  const clearing = historyClearing;
  if (clearing === null) return null;
  if (clearing.committing) return clearing.result;
  clearing.hadFocus = !closed && document.activeElement === historyClear;
  clearing.committing = true;
  stopHistoryClearCountdown(clearing);
  paintHistoryControls();
  clearing.result = clearHistoryNow(clearing);
  return clearing.result;
}

async function clearHistoryNow(clearing) {
  let cleared = false;
  try {
    // A flushed row delete must settle first: its failure cannot resurrect a
    // row after the whole-history command has succeeded.
    await Promise.all(Array.from(historyDeletes.values(), (deletion) => deletion.result));
    await invoke(CMD.historyClear, {});
    historyEpoch += 1;
    expandedHistoryId = null;
    revokeHistoryAudio();
    historyRetryErrors.clear();
    historyDeleteErrors.clear();
    historyFailure = '';
    historyClearFailure = '';
    historyView = { ...(historyView ?? {}), entries: [] };
    historyLoaded = true;
    historyStale = true;
    cleared = true;
  } catch (cause) {
    historyClearFailure = errorOf(cause);
    historyEpoch += 1;
    historyStale = true;
  } finally {
    if (historyClearing === clearing) historyClearing = null;
    restoreHistoryClearButton();
    if (!closed) renderHistory();
    if (clearing.hadFocus && !closed && section === 'history' && !historyClear.disabled && document.activeElement === document.body) {
      historyClear.focus();
    }
  }
  if (cleared && !closed) await loadHistory();
}

/** Reads the shell's history. Not queued: it changes nothing, and a change
 * event that arrives while one read is on its way is answered by the next. */
async function loadHistory() {
  if (view === null || closed || formDisabled) return;
  if (historyClearing !== null) {
    historyStale = true;
    return;
  }
  const epoch = ++historyEpoch;
  historyFailure = '';
  let loaded = false;
  // The buttons name the provider of the list on screen: until the new read
  // lands, they may name one that is no longer chosen.
  historyLoading += 1;
  paintHistoryControls();
  try {
    const next = await invoke(CMD.historyList, {}).finally(() => {
      historyLoading -= 1;
      paintHistoryControls();
    });
    if (epoch !== historyEpoch || closed) return;
    historyView = next && typeof next === 'object' ? next : null;
    loaded = true;
  } catch (cause) {
    if (epoch !== historyEpoch || closed) return;
    // A reload failure must not erase a deletion's restored card or feedback.
    if (historyDeletes.size === 0 && historyDeleteErrors.size === 0 && historyClearFailure === '') historyView = null;
    historyFailure = formatError(errorOf(cause));
  }
  // A read that failed is not the list: the next switch to the panel reads
  // again instead of showing an empty history for the rest of the session.
  historyLoaded = loaded;
  historyStale = !loaded;
  renderHistory();
}

/** Covered cards are reused, including their body and player. Only their cover
 * is repainted from the original deadline; committing rows never regain Undo. */
function renderHistory() {
  if (closed) return;
  const open = expandedHistoryId;
  const kept = historyAudioUrl;
  const focused = document.activeElement;
  const focusedDelete = Array.from(historyDeletes.values()).find((deletion) => deletion.row.contains(focused));
  clearChildren(historyList);
  const entries = Array.isArray(historyView?.entries) ? historyView.entries : [];
  const visible = entries.filter((entry) => entry && typeof entry.id === 'string' && !historyDeletes.has(entry.id));
  // Retain each covered card at its previous position even if a read omitted it.
  for (const deletion of Array.from(historyDeletes.values()).sort((a, b) => a.index - b.index)) {
    visible.splice(Math.min(deletion.index, visible.length), 0, deletion.entry);
  }
  for (const entry of visible) {
    const deletion = historyDeletes.get(entry.id);
    const row = deletion?.row ?? historyRow(entry);
    historyList.append(row);
    if (deletion) {
      coverHistoryRow(row, historyDeleteElapsed(deletion), deletion === focusedDelete, deletion.committing);
    }
  }
  for (const errors of [historyRetryErrors, historyDeleteErrors]) {
    for (const id of errors.keys()) {
      if (!visible.some((entry) => entry.id === id)) errors.delete(id);
    }
  }
  historyList.hidden = visible.length === 0;
  historyEmpty.hidden = !(historyView !== null && visible.length === 0);
  if (open !== null) {
    if (historyRowOf(open) === null) {
      expandedHistoryId = null;
      revokeHistoryAudio();
    } else {
      openHistoryRow(open, kept);
    }
  }
  // Rows that were rebuilt take the help cards of their old retry buttons along.
  sweepDynamicHelp();
  paintHistoryError();
  paintHistoryControls();
}

function paintHistoryError() {
  const stored = historyView?.storageError ? formatMessage(historyView.storageError) : '';
  setError(historyError, historyClearFailure || historyFailure || stored);
}

/** Every history control follows the same gate as the rest of the form; Retry
 * additionally waits for the one retry already running. */
function paintHistoryControls() {
  const usable = controlsReady() && historyClearing === null;
  historyLimit.disabled = !usable;
  // Cancel belongs to its own deadline, not to the unrelated settings gate.
  historyClear.disabled = historyClearing !== null
    ? historyClearing.committing || closed
    : !usable || historyRetryingId !== null || generalInFlight > 0;
  paintHistoryClearButton();
  for (const row of Array.from(historyList.querySelectorAll('.history-row'))) {
    const entry = historyEntryOf(row.dataset.id);
    const hasText = typeof entry?.text === 'string' && entry.text !== '';
    for (const button of Array.from(row.querySelectorAll('button'))) {
      // The cover's own Undo belongs to the delete, not to the form: it stays
      // usable while the window is open, and the deadline is what ends it.
      if (button.classList.contains('history-overlay-undo')) continue;
      // The «?» beside an unavailable retry is read, never acted on: it stays usable.
      if (button.classList.contains('settings-help')) continue;
      if (button.classList.contains('history-copy')) button.disabled = !usable || !hasText;
      else if (button.classList.contains('history-retry')) {
        button.disabled = !usable || historyRetryingId !== null || Boolean(historyView?.retryDisabledReason)
          || retryStale() || Object.hasOwn(button.dataset, 'noProvider');
      } else button.disabled = !usable;
    }
  }
}

function onHistoryChanged() {
  if (closed) return;
  if (section === 'history') {
    void loadHistory();
    return;
  }
  historyStale = true;
}

/**
 * The limit is a general setting like the others, except that lowering it
 * deletes recordings the user can still see: that one is asked about first, and
 * a refused question puts the previous value back instead of sending it.
 */
function onHistoryLimitChange() {
  if (!controlsReady() || historyClearing !== null) return;
  const next = Number(historyLimit.value);
  const current = typeof view.settings?.history_limit === 'number' ? view.settings.history_limit : null;
  if (current === null || next >= current) {
    onGeneralChange();
    return;
  }
  // How many recordings would go is only known from the list: one that was
  // never read is read now, and the question waits for it.
  if (!historyLoaded) {
    void confirmHistoryLimitAfterLoad(next, current);
    return;
  }
  void confirmHistoryLimit(next, current);
}

async function confirmHistoryLimitAfterLoad(next, current) {
  await loadHistory();
  if (!controlsReady() || historyClearing !== null) return;
  await confirmHistoryLimit(next, current);
}

async function confirmHistoryLimit(next, current) {
  if (!controlsReady() || historyClearing !== null || confirmPending > 0) return;
  const entries = Array.isArray(historyView?.entries) ? historyView.entries.length : 0;
  if (entries <= next) {
    onGeneralChange();
    return;
  }
  const agreed = await askConfirm(
    msg('SettingsHistoryLimitTitle'),
    msg('SettingsHistoryLimitQuestion', { count: entries - next }),
    msg('SettingsHistoryDeleteConfirm'),
  );
  if (!agreed) {
    historyLimit.value = String(current);
    return;
  }
  if (!controlsReady() || historyClearing !== null) return;
  onGeneralChange();
}

/** Invalidates draft-era reads without touching standalone deletion operations.
 * Their cards, players, deadlines and feedback belong to the retained document.
 * An idle history can drop its cache; the next open always reloads the store. */
function forgetHistory() {
  historyEpoch += 1;
  historyStale = true;
  if (historyClearing !== null || historyDeletes.size > 0
    || historyDeleteErrors.size > 0 || historyClearFailure !== '') return;
  expandedHistoryId = null;
  revokeHistoryAudio();
  historyView = null;
  historyLoaded = false;
  historyFailure = '';
  historyRetryErrors.clear();
  setError(historyError, '');
  clearChildren(historyList);
  sweepDynamicHelp();
  historyList.hidden = true;
  historyEmpty.hidden = true;
}

/* -------------------------------------------------------------------------- */
/* Applying keys, closing and quitting                                         */
/* -------------------------------------------------------------------------- */

/**
 * Applies the key draft. The field is frozen for the whole sequence: a
 * keystroke typed while the list is being written cannot be erased by the
 * field being cleared afterwards. The list is sent first, and only a list the
 * shell actually received is applied. General settings never wait for this.
 */
async function applyKeys() {
  if (view === null || closed) return false;
  busy = true;
  keysText.readOnly = true;
  renderControls();
  try {
    const flushed = await flushEditor();
    if (!flushed) {
      // The list never reached the shell: applying now would write the previous
      // one. The field keeps the text and the error for a retry.
      setStatus(msg('SettingsKeySendApplyRetry'));
      return false;
    }
    let confirmedReplace = false;
    for (;;) {
      if (view === null || closed) return false;
      const draftId = view.draftId;
      const revision = view.revision;
      try {
        const result = await invoke(CMD.applyKeys, { draftId, revision, confirmedReplace });
        if (result && result.view) applyView(result.view);
        const applied = result?.applied === true;
        const warning = result?.warningUi ? { ui: result.warningUi } : typeof result?.warning === 'string' && result.warning !== '' ? { message: result.warning } : '';
        if (applied) {
          partialObligation = false;
          // An applied list leaves nothing transient behind in this page.
          invalidateReveal();
        }
        if (warning !== '') {
          setStatus(warning);
          show(partialWarning);
          setText(partialWarning, warning);
        } else {
          setStatus(applied ? msg('SettingsKeysApplied') : msg('SettingsKeysNotApplied'));
        }
        return applied;
      } catch (cause) {
        const error = errorOf(cause);
        if (error.code === 'STALE_DRAFT') {
          setStatus(msg('SettingsKeysApplyStale'));
          if (draftLive(draftId)) await resync();
          return false;
        }
        if (error.code === 'CONFIRM_REQUIRED') {
          const empty = view.keyCount === 0 && view.keysChanged === true;
          let text;
          if (view.secretsStatus === 'unavailable') {
            text =
              msg('SettingsReplaceStoreQuestion');
          } else if (empty) {
            text = msg('SettingsApplyEmptyQuestion');
          } else {
            text = messageOf(error);
          }
          const agreed = await askConfirm(msg('SettingsApplyConfirmTitle'), text, msg('SettingsApplyKeys'), { alive: () => draftLive(draftId) });
          if (!agreed) {
            setStatus(msg('SettingsKeysApplyCanceled'));
            return false;
          }
          confirmedReplace = true;
          continue;
        }
        if (error.code === 'SAVE_PARTIAL') {
          partialObligation = true;
          setText(partialWarning, messageOf(error));
          show(partialWarning);
          setStatus(messageOf(error));
          return false;
        }
        if (error.code === 'KEY_LIST_INVALID') {
          showKeyError(error);
          return false;
        }
        setStatus(messageOf(error));
        if (error.code === 'DICTATION_ACTIVE' || error.code === 'HOTKEY_CONFLICT') {
          setError(hotkeyError, messageOf(error));
        }
        return false;
      }
    }
  } finally {
    busy = false;
    keysText.readOnly = false;
    if (!closed) renderControls();
    // A close request that arrived while this held the page is answered now;
    // inside a close flow that request is already being handled.
    if (pendingCloseReason !== null && !closePending) void closeFlow();
  }
}

/**
 * Closes the draft. A plain close drops the draft and hides the window; a quit
 * (`forQuit`) drops the key draft and the secrets but leaves the window up
 * until the native quit really starts. All of that is the shell's decision.
 */
async function closeDraft({ discard, forQuit = false }) {
  if (view === null || closed) return true;
  if (forQuit) await commitHistoryClear();
  try {
    await invoke(CMD.close, { draftId: view.draftId, discard: discard === true, forQuit });
    forgetDraft();
    return true;
  } catch (cause) {
    const error = errorOf(cause);
    if (error.code === 'UNSAVED_CHANGES' || error.code === 'SAVE_PARTIAL') {
      setStatus(messageOf(error));
      if (error.code === 'SAVE_PARTIAL') {
        partialObligation = true;
        setText(partialWarning, messageOf(error));
        show(partialWarning);
      }
      return false;
    }
    setStatus(messageOf(error));
    return false;
  }
}

/** Drops every local trace of a draft the shell has already closed. */
function forgetDraft() {
  view = null;
  closed = true;
  // The chord field belongs to the draft that just went away: nothing typed
  // for it may still be sent, and the next open paints a fresh field.
  hotkeyIntent += 1;
  hotkeySubmit = null;
  hotkeyFieldEpoch += 1;
  hotkeyChangeBaseline = null;
  hotkeyDirty = false;
  hotkeyFailure = '';
  pendingLanguage = null;
  // The vocabulary field belongs to the draft that just went away too: nothing
  // typed for it may still be sent, and the next open paints a fresh field.
  vocabularyIntent += 1;
  vocabularySubmit = null;
  vocabularyFieldEpoch += 1;
  vocabularyChangeBaseline = null;
  vocabularyDirty = false;
  vocabularyFailure = '';
  setError(vocabularyError, '');
  setText(vocabularyNotice, '');
  vocabularyText.value = '';
  // The device choice belongs to the draft that went away too, and a read still
  // on its way must not paint the next one.
  deviceEpoch += 1;
  deviceDirty = false;
  pendingDevice = null;
  deviceFailure = '';
  deviceListFailure = '';
  paintDeviceError();
  setText(deviceNotice, '');
  clearChildren(deviceSelect);
  clearChildren(dictationPrimary);
  clearChildren(dictationSecondary);
  dictationSecondary.hidden = true;
  invalidateReveal();
  resetCheckReport();
  setText(keysSummary, '');
  setError(keysError, '');
  setError(hotkeyError, '');
  setText(hotkeyState, '');
  // The cards, their typed and revealed keys and their drafts belong to the
  // window that closed; the next open builds them from the shell again.
  closeCombo();
  clearConnectionCards();
  // Every question about the draft that went away is answered no.
  dropStaleConfirm();
  connectionsDirtyReported = false;
  providerDirty = false;
  pendingProvider = null;
  clearChildren(providerPicker);
  clearChildren(providerSummary);
  forgetHistory();
  renderControls();
}

/** The reason a running close flow must answer, with anything newer merged. */
function closeReasonNow() {
  return pendingCloseReason === 'quit' ? 'quit' : 'close';
}

/** Drops the merged close request and its consent: nothing of it may fire. */
function clearCloseIntent() {
  pendingCloseReason = null;
  partialConsentedFor = null;
}

/**
 * Resolves the close sequence: a key draft is offered Apply keys / Do not apply
 * / Return, a clean view closes at once. Returns true when the window was
 * closed (or, for a quit, handed over to the native quit action). Everything
 * that needs the window visible — the dialog and the partial warning — happens
 * before settings_close would hide it.
 *
 * The reason is re-read after every await: a tray quit that arrives while a
 * close dialog is up upgrades this very flow instead of being lost behind it.
 */
async function resolveClose() {
  if (view === null) {
    await openSettings();
    if (view === null) return false;
  }
  // A native close may never blur the chord field, so the completed text is
  // submitted here — before the page is frozen — and the drain below waits for
  // its answer: a partial flag such a send raised is then known to the warning
  // instead of being missed in a window that is about to hide.
  flushHotkey();
  flushVocabulary();
  // The editor is flushed first: it decides whether there is anything to apply,
  // and a refused send leaves the text on screen for the dialog below.
  const draftId = view.draftId;
  keysText.readOnly = true;
  let flushed;
  try {
    flushed = await flushEditor();
  } finally {
    keysText.readOnly = false;
  }
  // The close contract: the sent hotkey update and every queued answer are
  // waited out, and the decision below is then made on a freshly read
  // non-secret view — a draft a failed apply left untouched, or a partial flag
  // a late answer raised, is seen here instead of being decided on the view
  // that predates it. The editor keeps its text (resync never touches it), and
  // a draft that is gone by now is not revived.
  await drainQueue();
  if (draftLive(draftId)) await resync();
  const unsent = !flushed && takeEditor() !== null;
  let discard = false;
  // Only a list that really differs from the saved one - or text the shell
  // never received - is worth a question. The native draft's own flag is not
  // asked about on its own: a revealed list that was merely viewed, or retyped
  // as it is, is not a change. A connection card counts when it holds anything
  // its applied connection does not.
  const keysDirty = view.keysChanged === true || unsent;
  // A check or a model list still running holds its card: the close waits for
  // it, then decides on what the cards hold now.
  await settleCardOperations();
  if (!draftLive(draftId)) {
    clearCloseIntent();
    return false;
  }
  const dirtyCards = connections.filter(connectionDirty);
  if (keysDirty || dirtyCards.length > 0) {
    const answer = await askUnsaved(closeReasonNow(), dirtyCards.length > 0);
    if (answer === 'return') {
      clearCloseIntent();
      setStatus(closeReasonNow() === 'quit' ? msg('SettingsQuitCanceled') : msg('SettingsCloseCanceled'));
      return false;
    }
    if (answer === 'apply') {
      if (keysDirty && !(await applyKeys())) {
        // A failed apply leaves the window and the request behind: nothing of
        // this intent may fire later on its own.
        clearCloseIntent();
        return false;
      }
      // Each card in turn; the first refusal keeps the window up on that card.
      for (const card of dirtyCards) {
        if (!cardLive(card) || !connectionDirty(card)) continue;
        if (!(await applyConnectionCard(card))) {
          clearCloseIntent();
          if (cardLive(card)) {
            await switchSection('providers');
            card.el.scrollIntoView({ block: 'nearest' });
          }
          setStatus(msg('SettingsProvidersApplyFailed'));
          return false;
        }
      }
    } else {
      discard = true;
      discardConnectionDrafts();
    }
  }
  // The shell's own close asks about unapplied cards too: it hears that there
  // are none left before the window is closed.
  await reportConnectionsDirty();
  // A chord send or a terminal answer may have queued a re-read of the
  // non-secret view; it lands before the questions below, so the flags they ask
  // about are the newest ones the shell has and a late partial flag is not
  // skipped in a window that is about to hide.
  await drainQueue();
  // The reason may have been upgraded while the dialog was open, so the
  // question below is asked for what is about to happen now — and consent to a
  // plain close never counts as consent to quit.
  const reason = closeReasonNow();
  if (!(await acknowledgePartial(reason))) {
    clearCloseIntent();
    return false;
  }
  const closed = await closeWithReason(discard);
  // A refusal of settings_close keeps the window up; the request is spent, so
  // only a new one from the shell may start a fresh flow.
  if (!closed) clearCloseIntent();
  return closed;
}

/**
 * Ends the session. The reason is re-read after the close command: a tray quit
 * that arrived while settings_close was in flight is merged, not lost, and the
 * quit still happens. The merged intent is kept until the quit really starts.
 */
async function closeWithReason(discard) {
  const forQuit = closeReasonNow() === 'quit';
  if (!(await closeDraft({ discard, forQuit }))) return false;
  if (closeReasonNow() !== 'quit') {
    clearCloseIntent();
    return true;
  }
  // The consent is read before the intent is dropped: it is what the native
  // quit action is told, so it must survive this flow's own bookkeeping.
  const consented = partialConsentedFor === 'quit';
  const done = await quitThroughPage(consented);
  clearCloseIntent();
  return done;
}

/**
 * Asks about the partial-persistence obligation while the window is still on
 * screen. Returns false only when the user refused to go on. Consent is kept
 * per reason: agreeing to close the window is not agreeing to quit.
 */
async function acknowledgePartial(reason) {
  const fromView = view !== null && view.partialPersistence !== false && view.partialPersistence !== undefined;
  if (!partialObligation && !fromView) return true;
  if (partialConsentedFor === reason) return true;
  const own = view?.partialPersistenceUi ? { ui: view.partialPersistenceUi } : typeof view?.partialPersistence === 'string' && view.partialPersistence !== '' ? { message: view.partialPersistence } : '';
  const base =
    own ||
    msg('SettingsPartialBase');
  const quitting = reason === 'quit';
  const agreed = await askConfirm(
    quitting ? msg('SettingsQuitTitle') : msg('SettingsCloseTitle'),
    msg(quitting ? 'SettingsPartialQuitQuestion' : 'SettingsPartialCloseQuestion', { message: base }),
    quitting ? msg('SettingsQuitAction') : msg('SettingsCloseAction'),
  );
  if (!agreed) {
    setStatus(quitting ? msg('SettingsQuitCanceled') : msg('SettingsCloseCanceled'));
    return false;
  }
  partialConsentedFor = reason;
  return true;
}

/**
 * A one-shot wait for the open request the shell sends after showing the window
 * again. Registration completes before this returns, so the caller invokes the
 * command that may need the event only once the listener is really in place;
 * there is no timer and no way to show the window from this page.
 */
async function waitForOpenRequest() {
  const holder = { unlisten: null, settled: false };
  let resolvePromise;
  const promise = new Promise((resolve) => {
    resolvePromise = resolve;
  });
  const settle = () => {
    if (holder.settled) return;
    holder.settled = true;
    if (holder.unlisten) void holder.unlisten();
    resolvePromise();
  };
  try {
    const off = await tauri.event.listen(EVENT_OPEN_REQUEST, () => settle());
    holder.unlisten = off;
    // The event may already have arrived while registration was in flight.
    if (holder.settled) void off();
  } catch {
    // Without a shell that can register a listener there is nothing to wait
    // for; the caller's own error handling still runs.
    settle();
  }
  return { promise, cancel: () => settle() };
}

/**
 * Runs the native quit action. A refusal asks the shell to bring the window
 * back first; the one-shot listener above catches that, the fresh non-secret
 * view is re-read, and the quit-specific partial warning is asked before the
 * action is repeated with the consent it was waiting for.
 */
async function quitThroughPage(acknowledgedPartial, attempt = 0) {
  // Awaited, not started: the listener is in place before the action can refuse.
  const reopened = await waitForOpenRequest();
  try {
    await invoke(CMD.action, { action: 'quit', acknowledgedPartial });
    setStatus(msg('SettingsQuitting'));
    reopened.cancel();
    return true;
  } catch (cause) {
    const error = errorOf(cause);
    if ((error.code === 'SAVE_PARTIAL' || error.code === 'UNSAVED_CHANGES') && attempt < 2) {
      if (error.code === 'SAVE_PARTIAL') {
        partialObligation = true;
        setText(partialWarning, messageOf(error));
        show(partialWarning);
      }
      setStatus(messageOf(error));
      // The shell asked for the window before refusing; wait for the request it
      // sent after showing it, then read the newest view from the page that is
      // visible again. Nothing is asked in a hidden window.
      await reopened.promise;
      const fresh = await resync();
      if (fresh === null) return false;
      if (error.code === 'UNSAVED_CHANGES') {
        // The shell still sees a draft this page does not: drop it, then ask
        // the question that the refusal was really about.
        discardConnectionDrafts();
        await reportConnectionsDirty();
        if (!(await closeDraft({ discard: true, forQuit: true }))) return false;
      }
      partialConsentedFor = null;
      if (!(await acknowledgePartial('quit'))) return false;
      return quitThroughPage(partialConsentedFor === 'quit', attempt + 1);
    }
    reopened.cancel();
    setStatus(messageOf(error));
    return false;
  }
}

/** Runs the comparison-lab action; it never touches the key draft. */
async function runLab() {
  try {
    await invoke(CMD.action, { action: 'lab' });
    setStatus(msg('SettingsOpeningLab'));
    return true;
  } catch (cause) {
    setStatus(messageOf(errorOf(cause)));
    return false;
  }
}

async function openLab() {
  // A dictation owns the microphone and the foreground: the lab is not opened
  // over one, exactly as its disabled button says.
  if (view === null || dictationActive) return;
  flushHotkey();
  flushVocabulary();
  if (!(await flushOrHold(msg('SettingsKeySendRetry')))) return;
  invalidateReveal();
  await runLab();
}

/* -------------------------------------------------------------------------- */
/* Sections                                                                    */
/* -------------------------------------------------------------------------- */

/** The page's name for a section the shell asked for, or null. */
function sectionNamed(name) {
  const known = Object.hasOwn(LEGACY_SECTIONS, name) ? LEGACY_SECTIONS[name] : name;
  return SECTIONS.includes(known) ? known : null;
}

async function switchSection(name, { focus = false } = {}) {
  if (!SECTIONS.includes(name)) return;
  // The card describes the section being left; it goes before anything of the
  // next section can be painted under it.
  closeHelp();
  // The completed chord is sent before anything is hidden or locked: a tab
  // click may never blur the field, and the section switch must not lose text
  // the shell has not received. The dedup keeps this from duplicating the
  // Enter or the blur that already sent the same text.
  flushHotkey();
  flushVocabulary();
  // The intent to reveal dies before anything can hide the field, and the
  // field's text is taken before it is cleared, so a switch can never lose a
  // keystroke that had not reached the shell yet — and an untouched blank
  // replacement field is never sent as an empty list.
  const pending = takeEditor();
  revealIntent = false;
  if (name === section) {
    // The panel is already on screen, but its content may not be: a first
    // switch that failed to read, or a change that arrived while the window
    // was away, is caught up here.
    if (name === 'history' && (!historyLoaded || historyStale)) void loadHistory();
    if (focus) tabs[name].focus();
    return;
  }
  if (section === 'providers') {
    invalidateReveal();
    // A connection key typed or revealed here does not outlive the section.
    closeCombo();
    forgetConnectionSecrets();
  }
  section = name;
  renderSection();
  // The history list is a read of the shell's store: it is fetched when its
  // panel is first shown, and refreshed when a change arrived meanwhile.
  if (name === 'history' && (!historyLoaded || historyStale)) void loadHistory();
  if (focus) tabs[name].focus();
  void pipelineKeys(pending);
}

async function openSettings() {
  // A card left open when the window was hidden must not greet the next open.
  closeHelp();
  const wanted = pendingSection;
  pendingSection = null;
  const next = await resync();
  if (next === null) return null;
  // Showing a retained document never grants a fresh undo window, even if its
  // background timers have not run yet. Repaint from the original deadlines.
  if (pendingHistoryDelete !== null && performance.now() >= pendingHistoryDelete.deadline) commitPendingHistoryDelete();
  if (historyClearing !== null && performance.now() >= historyClearing.deadline) commitHistoryClear();
  if (historyView !== null) renderHistory();
  const requested = wanted ?? sectionNamed(next.selectedSection) ?? 'last';
  const target = requested === 'last' ? section : requested;
  // "last" keeps the section on screen; anything else goes through the very
  // same switch the tabs use, so no keystroke is left behind on the way.
  await switchSection(target);
  // The window is open and takes focus: the host's device list is read here,
  // and again on every later activation.
  void refreshDevices();
  return next;
}

/* -------------------------------------------------------------------------- */
/* Events                                                                      */
/* -------------------------------------------------------------------------- */

function onOpenRequest(event) {
  const payload = payloadOf(event);
  const wanted = payload && typeof payload === 'object' ? payload.section : null;
  pendingSection = sectionNamed(wanted) ?? 'last';
  void openSettings();
}

/**
 * The shell may hand the same close request over more than once until
 * settings_close answers it — the window's own close button, the tray's quit,
 * or both. The reason is merged before anything else, so a quit can never be
 * lost behind the close it upgrades, and a second dialog is never stacked on
 * the first: the running flow re-reads the merged reason after each await.
 */
function onCloseRequest(event) {
  const payload = payloadOf(event);
  const raw = payload && typeof payload === 'object' ? payload.reason : null;
  const reason = raw === 'quit' ? 'quit' : 'close';
  pendingCloseReason = reason === 'quit' ? 'quit' : pendingCloseReason === 'quit' ? 'quit' : 'close';
  // Only an actual quit may flush early: a close can be refused by the key
  // dialog, and an accepted normal close merely hides this retained document.
  if (reason === 'quit') flushPendingHistoryDelete();
  if (dialogClose.open || confirmPending > 0 || closePending || busy) return;
  void closeFlow();
}

async function closeFlow() {
  closePending = true;
  // The freeze is painted at once: the chord field and the general controls
  // stop taking new intents while settings_close is on its way.
  renderControls();
  try {
    await resolveClose();
  } finally {
    closePending = false;
    if (!closed) renderControls();
  }
}

function onDictationState(event) {
  const payload = payloadOf(event);
  const active = Boolean(payload && typeof payload === 'object' ? payload.active : payload);
  // Counted, not just assigned: a view that answers an older question may seed
  // the flag, but it may never undo the newest dictation event.
  dictationEvents += 1;
  dictationActive = active;
  // The field is disabled while a dictation runs and the reason is named;
  // native DICTATION_ACTIVE stays the backstop against the race.
  setText(hotkeyState, active ? DICTATION_HINT : '');
  renderControls();
}

/**
 * A press of the launcher chord that belongs to the chord field.
 *
 * Windows hands the chord to the shell instead of the page, so the field never
 * sees the keys and its own `keydown`/`input` cannot write the chord. The
 * shell therefore sends the chord it is running, and this writes it into the
 * field exactly as a typed edit would: the text is the user's until Enter or
 * leaving the field sends it, and no keystroke here applies anything.
 */
function onHotkeyKey(event) {
  if (view === null || closed || busy || dictationActive) return;
  if (!hotkeyFieldHoldsKeyboard()) return;
  const payload = payloadOf(event);
  const chord = payload && typeof payload === 'object' && typeof payload.hotkey === 'string'
    ? payload.hotkey.trim()
    : '';
  if (chord === '' || hotkeyInput.value === chord) return;
  hotkeyInput.value = chord;
  hotkeyInput.setSelectionRange(chord.length, chord.length);
  hotkeyDirty = true;
  hotkeyFieldEpoch += 1;
  hotkeyChangeBaseline = null;
  hotkeyFailure = '';
  setError(hotkeyError, '');
  setText(hotkeyState, '');
}

/* -------------------------------------------------------------------------- */
/* Wiring                                                                      */
/* -------------------------------------------------------------------------- */
function disableForm(message) {
  formDisabled = true;
  const hotkeyWasHeld = hotkeyFieldHoldsKeyboard();
  for (const node of [languageSelect, keyReveal, keyApply, keyClear, keyCheck, actionLab, hotkeyInput, deviceSelect, dictationPrimary, dictationSecondary, muteToggle, autostartToggle, historyLimit, historyClear, providerPicker, connectionAdd]) {
    node.disabled = true;
  }
  renderConnections();
  if (hotkeyWasHeld) signalHotkeyField(false);
  modePicker.querySelectorAll('input').forEach((input) => {
    input.disabled = true;
  });
  keysText.readOnly = true;
  // The history list follows the same gate as the rest of the form.
  paintHistoryControls();
  if (message) setStatus(message);
}

/** The help card on screen: its trigger and the panel it opened, or null. */
let helpTrigger = null;
let helpPanel = null;

/**
 * Places the open card inside the window: under its trigger by default, above
 * it when there is no room below, and never across the 8 px viewport margin.
 * Its height is capped to the window so a long hint cannot leave the screen,
 * and the left edge is pulled back when the card would cross the right margin.
 */
function placeHelp() {
  if (!helpPanel || !helpTrigger || helpPanel.hidden) return;
  const margin = 8;
  const gap = 6;
  const rect = helpTrigger.getBoundingClientRect();
  const viewportWidth = document.documentElement.clientWidth;
  const viewportHeight = document.documentElement.clientHeight;
  helpPanel.style.maxHeight = `${Math.max(0, viewportHeight - margin * 2)}px`;
  const width = helpPanel.offsetWidth;
  const height = helpPanel.offsetHeight;
  const below = rect.bottom + gap;
  const above = rect.top - gap - height;
  // Under the trigger by default, above it when there is no room below, and
  // inside the viewport even when its trigger has been scrolled out of it.
  const preferred = below + height <= viewportHeight - margin || above < margin
    ? below
    : above;
  const top = Math.min(Math.max(preferred, margin), Math.max(margin, viewportHeight - margin - height));
  const left = Math.min(Math.max(rect.left, margin), Math.max(margin, viewportWidth - margin - width));
  helpPanel.style.left = `${Math.round(left)}px`;
  helpPanel.style.top = `${Math.round(top)}px`;
}

/** Takes the open card off the screen and frees its trigger. */
function closeHelp() {
  if (helpTrigger) helpTrigger.setAttribute('aria-expanded', 'false');
  if (helpPanel) helpPanel.hidden = true;
  helpTrigger = null;
  helpPanel = null;
}

/**
 * Shows one card at a time. The panel moves into the body for good: the
 * scrollable settings area can no longer clip it, and the panel's own geometry
 * can never add to that area's scroll size. Its id stays, so the trigger's
 * `aria-controls` and `aria-describedby` keep naming the same element, and
 * `[hidden]` still takes it out of the page.
 */
function openHelp(trigger, panel) {
  if (helpTrigger === trigger && helpPanel === panel) {
    placeHelp();
    return;
  }
  closeHelp();
  document.body.appendChild(panel);
  panel.style.position = 'fixed';
  panel.hidden = false;
  trigger.setAttribute('aria-expanded', 'true');
  helpTrigger = trigger;
  helpPanel = panel;
  placeHelp();
}

/**
 * The question-mark buttons beside the blocks. Every trigger names its panel by
 * `aria-controls`; the panel is what the trigger points at with
 * `aria-describedby`, and `aria-expanded` says whether it is on screen now.
 * Hovering the trigger opens its card and the pointer leaving closes it; Tab
 * focus opens it for a keyboard reader and blur takes it away. A click never
 * pins: the focus it leaves is not `:focus-visible`, so taking the pointer off
 * the trigger closes the card. Escape closes it, and nothing brings it back
 * until the pointer enters a trigger again or Tab focuses one anew. Only one
 * card is on screen: opening another closes the first, and a section switch
 * closes the open one. A panel never touches the draft: it may be read while a
 * command runs.
 */
function wireHelp() {
  for (const trigger of document.querySelectorAll('.settings-help')) {
    const panel = el(trigger.getAttribute('aria-controls'));
    if (panel) wireHelpTrigger(trigger, panel);
  }
  // Escape closes the open card wherever the focus is; the next hover or Tab
  // focus is what may bring a card back.
  document.addEventListener('keydown', (event) => {
    if (event.key === 'Escape' && helpTrigger) closeHelp();
  });
  // The card is placed from geometry, so scrolling the settings area or
  // resizing the window moves it with its trigger.
  document.addEventListener('scroll', () => placeHelp(), { capture: true, passive: true });
  window.addEventListener('resize', () => placeHelp());
}

/** One trigger and its card: hover and keyboard focus show it, leaving hides it. */
function wireHelpTrigger(trigger, panel) {
  trigger.addEventListener('pointerenter', () => openHelp(trigger, panel));
  trigger.addEventListener('pointerleave', () => {
    // A keyboard-focused trigger keeps its card: the focus ring is still on
    // it, and Tab or the pointer will take the card away.
    if (helpTrigger === trigger && !trigger.matches(':focus-visible')) closeHelp();
  });
  trigger.addEventListener('focus', () => {
    // Focus opens the card only when the keyboard put it there: a mouse
    // click focuses the trigger too, and that card must not outlive the
    // hover that showed it.
    if (trigger.matches(':focus-visible')) openHelp(trigger, panel);
  });
  trigger.addEventListener('blur', () => {
    if (helpTrigger === trigger) closeHelp();
  });
}

function wire() {
  wireHelp();
  languageSelect.addEventListener('change', () => {
    if (view === null || closed || busy) return;
    if (languageSelect.value !== 'en' && languageSelect.value !== 'ru') return;
    pendingLanguage = languageSelect.value;
    onGeneralChange();
  });
  for (const name of SECTIONS) {
    tabs[name].addEventListener('click', () => void switchSection(name));
    tabs[name].addEventListener('keydown', (event) => {
      if (event.key !== 'ArrowRight' && event.key !== 'ArrowLeft' && event.key !== 'ArrowDown' && event.key !== 'ArrowUp') return;
      event.preventDefault();
      const index = SECTIONS.indexOf(name);
      const step = event.key === 'ArrowRight' || event.key === 'ArrowDown' ? 1 : SECTIONS.length - 1;
      const next = SECTIONS[(index + step) % SECTIONS.length];
      void switchSection(next, { focus: true });
    });
  }
  modePicker.addEventListener('change', (event) => {
    if (event.target.name !== 'transcription-mode') return;
    onGeneralChange();
  });
  // Clicking the mode that is already in effect is still a general action: a
  // radio fires no `change` for it, and it is the way a draft owed a partial
  // write is reconciled with what is running now.
  modePicker.addEventListener('click', (event) => {
    const input = event.target;
    if (!(input instanceof HTMLInputElement) || input.name !== 'transcription-mode' || !input.checked) return;
    const current = view?.settings && typeof view.settings.mode === 'string' ? view.settings.mode : null;
    if (input.value !== current) return;
    const owed = partialObligation || (view.partialPersistence !== false && view.partialPersistence !== undefined);
    if (!owed) return;
    onGeneralChange();
  });

  // The chord is typed: a keystroke only edits the field, and only a completed
  // string — Enter, or leaving the field — is sent. Enter and the blur that
  // follows share one snapshot, so the two gestures cannot race each other.
  hotkeyInput.addEventListener('input', () => {
    hotkeyDirty = true;
    hotkeyFieldEpoch += 1;
    // An edit is a new gesture: whatever was sent before says nothing about it,
    // even when the text ends up the same.
    hotkeyChangeBaseline = null;
    // The user is answering the complaint by typing: it stops being current.
    hotkeyFailure = '';
    setError(hotkeyError, '');
    setText(hotkeyState, '');
  });
  hotkeyInput.addEventListener('keydown', (event) => {
    if (event.key !== 'Enter' || event.isComposing) return;
    event.preventDefault();
    submitHotkey('enter');
  });
  hotkeyInput.addEventListener('change', () => submitHotkey('blur'));
  // The chord field is exactly what the launcher chord must not steal: the
  // shell hears when it takes the keyboard and when it gives it up, so a press
  // with the field focused stays text while a press without it starts a take.
  hotkeyInput.addEventListener('focus', () => signalHotkeyField(true));
  hotkeyInput.addEventListener('blur', () => signalHotkeyField(false));

  // The mute switch is an ordinary general setting: one change event is one
  // intent, and the value is read from the control itself when it is sent.
  muteToggle.addEventListener('change', () => onGeneralChange());

  // The autostart switch is an ordinary general setting with its own command:
  // one change event is one intent, and the value is read from the control here.
  autostartToggle.addEventListener('change', () => onAutostartChange());

  // The vocabulary is typed like the chord, but a plain Enter is a line break:
  // the list is one term per line, so only Ctrl+Enter completes it — plus the
  // blur that leaving the field causes, which may follow a native action that
  // never blurred it. An edit is a new gesture and takes the complaint about
  // the previous list away.
  vocabularyText.addEventListener('input', () => {
    vocabularyDirty = true;
    vocabularyFieldEpoch += 1;
    vocabularyChangeBaseline = null;
    vocabularyFailure = '';
    setError(vocabularyError, '');
  });
  vocabularyText.addEventListener('keydown', (event) => {
    if (event.key !== 'Enter' || !event.ctrlKey || event.isComposing) return;
    event.preventDefault();
    submitVocabulary('enter');
  });
  vocabularyText.addEventListener('change', () => submitVocabulary('blur'));

  // The picker is a completed gesture too: one selection is one general change,
  // and the value is read from the control itself when it is sent.
  deviceSelect.addEventListener('change', () => {
    if (view === null || closed || busy) return;
    deviceDirty = true;
    pendingDevice = deviceSelect.value === '' ? null : deviceSelect.value;
    deviceFailure = '';
    paintDeviceError();
    onGeneralChange();
  });

  // Auto-detect drops the second language, and a first language equal to the
  // second one takes it out of the second picker: the pickers are rebuilt from
  // the choice before it is sent.
  dictationPrimary.addEventListener('change', () => {
    if (view === null || closed || busy) return;
    renderDictationLanguages(selectedDictationLanguages());
    onGeneralChange();
  });
  dictationSecondary.addEventListener('change', () => {
    if (view === null || closed || busy) return;
    onGeneralChange();
  });

  // The provider is a general setting: one pick is one change, applied at once.
  providerPicker.addEventListener('change', () => {
    if (view === null || closed || busy) return;
    providerDirty = true;
    pendingProvider = providerPicker.value;
    renderProvider();
    onGeneralChange();
  });
  configureProvider.addEventListener('click', () => void configureChosenProvider());
  connectionAdd.addEventListener('click', () => addConnection());

  keyReveal.addEventListener('click', () => void revealKeys());
  keyApply.addEventListener('click', () => void applyKeys());
  keyClear.addEventListener('click', () => clearKeys());
  keyCheck.addEventListener('click', () => checkKeys());

  keysText.addEventListener('input', () => {
    replaceTouched = true;
    // The field no longer holds the text the shell last accepted.
    editEpoch += 1;
    // A report about the list that was there a moment ago would be read as a
    // verdict on this new text: it goes at once, before any debounce.
    resetCheckReport();
    scheduleTyping();
  });
  keysText.addEventListener('blur', () => queueEditorSend());

  actionLab.addEventListener('click', () => void openLab());

  // The window is shown and activated again: the host may have gained or lost
  // a device while it was hidden, and Windows may have changed the autostart
  // registration in the meantime, so both are re-read on every focus — and the
  // chord field may hold the keyboard again, which the shell has to know.
  window.addEventListener('focus', () => {
    void refreshLanguageSnapshot();
    void refreshDevices();
    void refreshAutostartOnActivation();
    signalHotkeyField(hotkeyFieldHoldsKeyboard());
  });

  window.addEventListener('pagehide', () => {
    // The page is going away with whatever held its keyboard: the shell must
    // not keep a chord gate that no field will ever release.
    signalHotkeyField(false);
    revealIntent = false;
    revealEpoch += 1;
    editEpoch += 1;
    acceptedEpoch = -1;
    keysText.value = '';
    for (const card of connections) wipeConnectionSecrets(card);
    // A delete inside its undo window is settled here: the page is going away,
    // and no promise may outlive it. The recording's player goes with it.
    flushPendingHistoryDelete();
    commitHistoryClear();
    revokeHistoryAudio();
    for (const deletion of historyDeletes.values()) {
      if (deletion.audioUrl !== null) URL.revokeObjectURL(deletion.audioUrl);
      deletion.audioUrl = null;
    }
  });

  historyLimit.addEventListener('change', onHistoryLimitChange);
  historyClear.addEventListener('click', () => void clearHistory());
}

/* -------------------------------------------------------------------------- */
/* Boot                                                                        */
/* -------------------------------------------------------------------------- */

async function boot() {
  const initialized = await initI18n();
  catalogReady = initialized.catalogReady;
  if (!catalogReady) {
    disableForm();
    return;
  }
  applyTranslations();
  onLanguageChange(translateSettings);
  translateSettings(initialized.language);
  wire();
  renderSection();
  renderControls();

  if (!shell) {
    show(notice);
    disableForm(msg('SettingsNativeOnly'));
    setStatus(msg('SettingsBrowserStatus'));
    return;
  }

  try {
    // The listeners come first: a section request or a close request may be
    // waiting for this page, and it must not miss either of them.
    unlisteners.push(await tauri.event.listen(EVENT_OPEN_REQUEST, onOpenRequest));
    unlisteners.push(await tauri.event.listen(EVENT_CLOSE_REQUEST, onCloseRequest));
    unlisteners.push(await tauri.event.listen(EVENT_DICTATION_STATE, onDictationState));
    unlisteners.push(await tauri.event.listen(EVENT_HOTKEY_KEY, onHotkeyKey));
    unlisteners.push(await tauri.event.listen(EVENT_HISTORY_CHANGED, onHistoryChanged));
    // The document identity comes before any report: the shell drops a report
    // it cannot place, and a focus that arrives while this is in flight is
    // reported by the handshake itself.
    void handshakeHotkeyField();
  } catch (cause) {
    shell = false;
    show(notice);
    disableForm(msg('SettingsShellUnavailable'));
    console.error('speechek settings: the shell did not accept an event listener', cause);
    return;
  }

  setStatus(msg('SettingsLoading'));
  await openSettings();
  if (retainedText.get(statusLine)?.textContent?.key === 'SettingsLoading') {
    setStatus(msg('SettingsLoaded'));
  }
}

void boot();
