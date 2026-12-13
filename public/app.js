import { createMicWarmup, createRecorder } from './recorder.js';
import { t, formatError, initI18n, onLanguageChange, applyTranslations, acceptLanguageSnapshot, refreshLanguageSnapshot } from './i18n.js';

const GEMINI_MODES = ['live', 'smart', 'verbatim'];
const GEMINI_EMPTY = { live: 'LabLiveEmpty', smart: 'LabSmartEmpty', verbatim: 'LabVerbatimEmpty' };

/** The Tauri global the shell injects; absent when the page runs in a browser. */
const tauri = globalThis.__TAURI__;
/** True only when the page really can reach the shell, so the native path is used. */
const shell = Boolean(tauri?.core?.invoke && tauri?.event?.listen);
/** True inside any Speechek window, whether or not the shell answers this page. */
const embedded = Boolean(tauri);

/** The shell's native capture: frames, readiness, failure and window closing. */
const EVENT_PCM_FRAME = 'speechek:pcm-frame';
const EVENT_MIC_READY = 'speechek:mic-ready';
const EVENT_MIC_ERROR = 'speechek:mic-error';
const EVENT_LAB_CLOSED = 'speechek:lab-closed';

/** Ten minutes, the cap the lab always applied; an external take owns its own time. */
const LAB_CAP_MS = 600000;
/** Grace for the frames the shell had queued when it answered the stop. */
const LAB_TAIL_MS = 1500;

const ui = (key, args) => args ? { key, args } : { key };
const MIC_FAILED = ui('LabRecordingNotStarted');
const TAIL_LOST = ui('LabRecordingFramesLost');
const LAB_CLOSED = ui('LabCaptureWindowClosed');

const $ = (id) => document.getElementById(id);
const button = $('record-button');
const label = $('record-label');
const status = $('status');
const error = $('error');
const warning = $('warning');
const browserNote = $('browser-note');
const timer = $('timer');
const resultGrid = $('result-grid');
const panels = new Map(GEMINI_MODES.map((mode) => [mode, [$(`${mode}-text`), $(`${mode}-meta`)]]));
const connectionCards = new Map();
let modes = [];
let providerIds = [];
let providerSignature = null;
let providerLoad = 0;
let labEpoch = 0;
let starting = false;

let sessionStarted = false;
let recording = false;
let halting = false;
let tick = null;
let tickFrom = 0;
/** Confirmed text per mode, for a take the recorder stopped on its own. */
const confirmed = new Map();
/** Reported failures per mode ('', for a session error). */
const failures = new Map();
/** When each batch mode's request started, for the footer timing. */
const batchBegan = new Map();

/** The recorder of the take that runs now; rebuilt after a take is dropped. */
let recorder = null;
let browserMic = null;
/** The shell's native laboratory take; null while no native take runs. */
let native = null;
/** Every lab event subscription, released with the page. */
const unlisten = [];
/**
 * Resolves once the lab events are subscribed. A native take awaits this before
 * it asks the shell to reserve a generation, so no frame of it can be missed.
 */
let listening = Promise.resolve();

function subscribeCaptureEvents() {
  if (!shell) return Promise.resolve();
  return Promise.all([
    [EVENT_PCM_FRAME, onPcmFrame],
    [EVENT_MIC_READY, onMicReady],
    [EVENT_MIC_ERROR, onMicError],
    [EVENT_LAB_CLOSED, onLabClosed],
  ].map(([name, handler]) => tauri.event.listen(name, handler)
    .then((off) => { if (typeof off === 'function') unlisten.push(off); })
    .catch(() => { /* the page still works, without the shell's frames */ })));
}

// The device chosen in Speechek's settings belongs to the shell's capture. A page
// in a plain browser has no shell and always records through the browser's own
// microphone, so it says that instead of pretending the choice applies.
if (browserNote && !embedded) browserNote.hidden = false;

/** Presentation state is separate from capture state and user transcript text. */
const resultDisplay = new Map();
let labelDisplay = ui('LabStartRecording');
let statusDisplay = ui('LabReadyToRecord');
let errorDisplay = null;
let warningDisplay = null;
const titleSuffix = document.title.match(/\s(?:\[(?:Dev|Test)\]|\((?:Dev|Test)\)|— (?:Dev|Test)|(?:Dev|Test))$/)?.[0] ?? '';
document.querySelector('title')?.removeAttribute('data-i18n');

function displayText(value) { return typeof value === 'string' ? value : formatError(value); }
function setResult(name, text, meta, empty = false) {
  const [body, footer] = panels.get(name);
  // Strings here are dictated text; only descriptors are rewritten on translation.
  resultDisplay.set(name, { body: typeof text === 'string' ? null : text, meta });
  body.textContent = displayText(text);
  body.classList.toggle('empty', empty);
  footer.textContent = displayText(meta);
}
function showError(message) {
  errorDisplay = message;
  error.textContent = displayText(message);
  error.hidden = false;
}
function clearError() { errorDisplay = null; error.hidden = true; error.textContent = ''; }
function setLabel(message) { labelDisplay = message; label.textContent = displayText(message); }
function setStatus(message) { statusDisplay = message; status.textContent = displayText(message); }
function showWarning(message) {
  warningDisplay = message;
  if (!warning) return;
  warning.textContent = displayText(message);
  warning.hidden = false;
}
function clearWarning() {
  warningDisplay = null;
  if (!warning) return;
  warning.textContent = '';
  warning.hidden = true;
}

/** Never enters onState: translating must not restart a timer or clear a take. */
function renderLanguage() {
  applyTranslations();
  document.title = t('LabTitle') + titleSuffix;
  label.textContent = displayText(labelDisplay);
  status.textContent = displayText(statusDisplay);
  if (errorDisplay !== null) error.textContent = displayText(errorDisplay);
  if (warning && warningDisplay !== null) warning.textContent = displayText(warningDisplay);
  for (const [key, card] of connectionCards) {
    if (key.endsWith(':clean')) card.querySelector('h3').textContent = t('LabConnectionCleaned', { name: card.dataset.providerName });
  }
  for (const [name, display] of resultDisplay) {
    const [body, footer] = panels.get(name);
    if (display.body !== null) body.textContent = displayText(display.body);
    footer.textContent = displayText(display.meta);
  }
}
function connectionCard(key, name, model, cleanup) {
  const card = document.createElement('article');
  card.className = 'result';
  card.setAttribute('aria-labelledby', `${key}-title`);
  const head = document.createElement('div');
  head.className = 'result-head';
  const tag = document.createElement('span');
  tag.className = 'result-tag';
  tag.dataset.i18n = 'LabConnectionKind';
  const title = document.createElement('h3');
  title.id = `${key}-title`;
  if (cleanup) card.dataset.providerName = name;
  title.textContent = cleanup ? t('LabConnectionCleaned', { name }) : name;
  const modelName = document.createElement('span');
  modelName.className = 'model-name';
  modelName.textContent = model;
  head.append(tag, title, modelName);
  const body = document.createElement('p');
  body.className = 'transcript empty';
  const meta = document.createElement('div');
  meta.className = 'result-meta';
  card.append(head, body, meta);
  panels.set(key, [body, meta]);
  connectionCards.set(key, card);
  resultGrid.append(card);
  setResult(key, ui('LabConnectionEmpty'), ui('LabWaitingRecording'), true);
}

function paintProviders(providers) {
  modes = providers.some(({ id, available }) => id === 'gemini' && available) ? GEMINI_MODES : [];
  const connections = providers.filter(({ id, kind, available }) => kind === 'openai' && available && /^conn:[0-9a-f]{12}$/.test(id));
  providerIds = connections.map(({ id }) => id);
  for (const mode of GEMINI_MODES) {
    $(`${mode}-card`).hidden = modes.length === 0;
    if (modes.length) setResult(mode, ui(GEMINI_EMPTY[mode]), ui('LabWaitingRecording'), true);
  }
  for (const [id, card] of connectionCards) {
    card.remove();
    panels.delete(id);
    resultDisplay.delete(id);
  }
  connectionCards.clear();
  for (const { id, name, cleanup, model, cleanupModel } of connections) {
    connectionCard(id, name, model, false);
    if (cleanup) connectionCard(`${id}:clean`, name, [model, cleanupModel].filter(Boolean).join(' · '), true);
  }
  applyTranslations(resultGrid);
}

async function loadProviders({ forTake = false } = {}) {
  const epoch = labEpoch;
  const request = ++providerLoad;
  let canRecord = true; // An inventory read failure is retryable.
  button.disabled = true;
  try {
    const response = await fetch('/api/settings', { cache: 'no-store', signal: AbortSignal.timeout(2000) });
    if (!response.ok) throw new Error();
    const settings = await response.json();
    if (epoch !== labEpoch || request !== providerLoad) return false;
    acceptLanguageSnapshot(settings);
    canRecord = showProviderInventory(settings.providers, forTake);
    return canRecord;
  } catch {
    if (epoch === labEpoch && request === providerLoad) setStatus(ui('LabConnectionLoadFailed'));
    return false;
  } finally {
    if (epoch === labEpoch && request === providerLoad) button.disabled = !canRecord;
  }
}

function showProviderInventory(providers, forTake = false) {
  const signature = JSON.stringify(providers);
  const changed = signature !== providerSignature;
  if (changed || forTake) {
    paintProviders(providers);
    providerSignature = signature;
    clearError();
    clearWarning();
  }
  const available = modes.length + providerIds.length > 0;
  if (changed || forTake || !sessionStarted || statusDisplay.key === 'LabConnectionLoadFailed') {
    setStatus(ui(available ? 'LabReadyToRecord' : 'LabConnectionNoProviders'));
  }
  return available;
}

const targets = () => [...modes, ...providerIds];

function timeText(seconds) {
  return `${String(Math.floor(seconds / 60)).padStart(2, '0')}:${String(seconds % 60).padStart(2, '0')}`;
}
function stopTick() { clearInterval(tick); tick = null; }

function showRecordingStatus(micState) {
  if (micState === 'preparing') setStatus(ui('MicrophonePreparing'));
  else if (micState === 'no-sound') setStatus(ui('MicrophoneNoSound'));
  else setStatus(ui(modes.includes('live') ? 'LabRecordingAndTranscribing' : 'LabConnectionRecording'));
}

/** Status line after a take, from the recorder's report or from the live callbacks. */
function summarize(report) {
  if (!sessionStarted) { setStatus(ui('LabRecordingCancelled')); return; }
  const text = (name) => (report ? report.results[name] : confirmed.get(name));
  const failure = (name) => (report ? report.errors[name] : failures.get(name));
  const live = text('live');
  if (live) setResult('live', live, ui('LabDone'));
  const wanted = targets();
  const succeeded = wanted.filter((name) => text(name));
  if (succeeded.length === wanted.length && succeeded.length) { setStatus(ui('LabTranscriptionReady')); return; }
  if (failure('')) { setStatus(ui('LabTranscriptionFailed')); return; }
  if (succeeded.length) { setStatus(ui('LabPartialResults')); return; }
  setStatus(ui('LabTranscriptionFailed'));
}

/* -------------------------------------------------------------------------- */
/* Recorder                                                                    */
/* -------------------------------------------------------------------------- */

/**
 * Builds the recorder of the next take. One take at a time: a dropped take (a
 * failed or closed native capture) takes its recorder with it, so the take after
 * it starts from an empty buffer instead of inheriting a damaged one.
 */
function ensureRecorder() {
  if (!recorder) {
    recorder = createRecorder({
      onState(next) {
        if (next === 'arming') {
          confirmed.clear();
          failures.clear();
          batchBegan.clear();
          clearWarning();
          button.disabled = true;
          setLabel(ui('LabStartRecording'));
          clearError();
          timer.textContent = '00:00';
          if (shell) showRecordingStatus('preparing');
          else setStatus(ui('LabRequestingMicrophone'));
          for (const name of [...modes, ...connectionCards.keys()]) setResult(name, ui('LabWaitingRecordingEllipsis'), ui('LabWaiting'), true);
          return;
        }
        if (next === 'recording') {
          recording = true;
          sessionStarted = true;
          button.disabled = false;
          button.classList.add('recording');
          setLabel(ui('LabStopRecording'));
          tickFrom = Date.now();
          stopTick();
          tick = setInterval(() => { timer.textContent = timeText(Math.floor((Date.now() - tickFrom) / 1000)); }, 250);
          if (!shell) browserMic = createMicWarmup(showRecordingStatus);
          showRecordingStatus('preparing');
          return;
        }
        if (next === 'stopping') {
          recording = false;
          browserMic?.stop();
          browserMic = null;
          stopTick();
          button.disabled = true;
          setLabel(ui('LabProcessing'));
          setStatus(ui(modes.includes('live') ? 'LabFinishingLive' : 'LabProcessingRecording'));
          for (const name of [...modes.filter((mode) => mode !== 'live'), ...connectionCards.keys()]) {
            batchBegan.set(name, performance.now());
            const request = connectionCards.has(name) ? 'LabConnectionRequest' : 'LabBatchRequest';
            setResult(name, ui('LabProcessingRecording'), ui(request), true);
          }
          return;
        }
        if (next === 'idle') {
          recording = false;
          browserMic?.stop();
          browserMic = null;
          stopTick();
          button.disabled = false;
          button.classList.remove('recording');
          setLabel(ui(sessionStarted ? 'LabNewRecording' : 'LabStartRecording'));
          // A stop the page did not ask for (the ten-minute cap) still needs a status.
          if (!halting) summarize();
        }
      },
      onLevel() { /* level meter is not part of this layout */ },
      onBrowserPcm(chunk) { browserMic?.observeBrowserPcm(chunk); },
      onInterim(name, text) {
        setResult(name, text, ui('LabInterimText'));
      },
      onFinal(name, text, raw, warning) {
        confirmed.set(name, text);
        failures.delete(name);
        const began = batchBegan.get(name);
        const meta = name === 'live' ? ui('LabConfirmedText') : began === undefined ? ui('LabDone')
          : ui('LabDoneDuration', { seconds: ((performance.now() - began) / 1000).toFixed(1) });
        setResult(name, raw ?? text, warning ?? meta);
        const cleaned = `${name}:clean`;
        if (connectionCards.has(cleaned)) {
          connectionCards.get(cleaned).hidden = raw === undefined;
          if (raw !== undefined) setResult(cleaned, text, meta);
        }
      },
      onError(name, message, descriptor) {
        confirmed.delete(name);
        failures.set(name, message);
        const detail = descriptor ?? message;
        if (name === '') {
          for (const target of targets()) {
            if (!confirmed.has(target)) setResult(target, ui('LabTextNotTranscribed'), ui('LabErrorNotComparable'), true);
            const cleaned = connectionCards.get(`${target}:clean`);
            if (cleaned && !confirmed.has(target)) cleaned.hidden = true;
          }
        } else {
          if (panels.has(name)) setResult(name, typeof detail === 'string' ? { message: detail } : detail, ui('LabErrorNotComparable'));
          const cleaned = connectionCards.get(`${name}:clean`);
          if (cleaned) cleaned.hidden = true;
        }
        showError(detail);
      },
    });
  }
  return recorder;
}

/** Drops the take and its recorder; the next take builds a fresh one. */
function dropRecorder() {
  const dying = recorder;
  recorder = null;
  dying?.dispose();
}

/* -------------------------------------------------------------------------- */
/* Native capture                                                              */
/* -------------------------------------------------------------------------- */

/** Calls a shell command and answers undefined instead of throwing. */
async function callShell(command, args) {
  try {
    return await tauri.core.invoke(command, args);
  } catch (cause) {
    console.error(`speechek lab: ${command} failed`, cause);
    return undefined;
  }
}

function messageOf(cause, fallback = ui('InternalError')) {
  if (cause?.ui && typeof cause.ui.key === 'string') return cause.ui;
  if (cause && typeof cause.key === 'string') return cause;
  const detail = typeof cause === 'string' ? cause : cause?.message;
  return typeof detail === 'string' && detail.trim() ? detail : fallback;
}

/** Best-effort release of the shell's reservation; the answer decides nothing. */
function stopNative(take) {
  if (!take || take.generation === null) return Promise.resolve();
  return callShell('lab_stop_capture', { generation: take.generation });
}

/**
 * The shell sends 16 kHz mono PCM16 as base64, little-endian, and WebView2 only
 * runs on x86-64: the bytes are already in the order the samples are read in.
 */
function decodePcm(data) {
  if (typeof data !== 'string' || data.length === 0) return null;
  let binary;
  try {
    binary = atob(data);
  } catch {
    return null;
  }
  const bytes = new Uint8Array(binary.length);
  for (let index = 0; index < binary.length; index += 1) bytes[index] = binary.charCodeAt(index);
  return new Int16Array(bytes.buffer, 0, bytes.length >> 1);
}

/**
 * One frame of the shell's capture. Only a frame of the generation that runs
 * right now, numbered right after the last one seen, reaches the recorder: a
 * replayed or late frame is never spoken twice, and a skipped or unreadable one
 * marks the take as damaged so its tail is never transcribed as if it were whole.
 */
function onPcmFrame(event) {
  const take = native;
  const payload = event?.payload;
  if (!take || !payload || payload.generation !== take.generation) return;
  const sequence = payload.sequence;
  if (!Number.isSafeInteger(sequence) || sequence <= take.received) return;
  if (sequence !== take.received + 1) {
    take.damaged = true;
    globalThis.__speechekDevDiagnostics?.nativeGap?.('lab', take.generation, take.received + 1, sequence, 'sequence');
    return;
  }
  const samples = decodePcm(payload.data);
  if (!samples) {
    take.damaged = true;
    globalThis.__speechekDevDiagnostics?.nativeGap?.('lab', take.generation, take.received + 1, sequence, 'decode');
    return;
  }
  take.received = sequence;
  if (sequence === 1 && !take.stopping) take.mic.firstFrame();
  recorder?.acceptPcmChunk(samples);
  take.waiting?.();
}

function onMicReady(event) {
  const take = native;
  if (!take || take.stopping || event?.payload?.generation !== take.generation) return;
  take.mic.ready();
}

/**
 * The shell's native capture failed. The reason the shell sent is the one the
 * user reads, and the take ends without transcription: the live text that
 * arrived before the failure is not a result of it either.
 */
function onMicError(event) {
  const take = native;
  const payload = event?.payload;
  if (!take || !payload || payload.generation !== take.generation) return;
  dropNativeTake(take, messageOf(payload, MIC_FAILED));
}

/**
 * The laboratory window is going away. The shell stops its capture with the
 * window, so nothing is asked of it here and no part of the take is transcribed.
 */
function onLabClosed() {
  labEpoch += 1;
  starting = false;
  if (native) dropNativeTake(native, LAB_CLOSED);
  else dropRecorder();
}

/**
 * Waits for the frames the shell had queued when it answered the stop. Answers
 * false when they did not arrive in time or the take was dropped meanwhile.
 */
function waitLabTail(take, total) {
  return new Promise((resolve) => {
    const timer = setTimeout(() => {
      take.waiting = null;
      resolve(false);
    }, LAB_TAIL_MS);
    take.waiting = () => {
      if (!take.dropped && take.received < total) return;
      take.waiting = null;
      clearTimeout(timer);
      resolve(!take.dropped && take.received >= total);
    };
  });
}

/**
 * Ends a native take that cannot be transcribed: the shell's capture is released
 * first (best effort), then the recorder is disposed, so nothing of the take can
 * reach the server, and the message that caused it is the one left on screen.
 * Only the first cause is reported; a later one describes the same take.
 */
function dropNativeTake(take, message) {
  // Only the take that is still current may touch the recorder and the screen: a
  // late answer of a settled take belongs to a take nobody is showing.
  if (take.dropped || native !== take) return;
  take.dropped = true;
  take.mic.stop();
  clearTimeout(take.capTimer);
  take.capTimer = null;
  native = null;
  take.waiting?.();
  if (!take.stopping) {
    take.stopping = true;
    void stopNative(take);
  }
  // Disposing reports the recorder's own idle state; that summary would claim a
  // result this take does not have, so it is suppressed for the one call.
  const narrating = halting;
  halting = true;
  try {
    dropRecorder();
  } finally {
    halting = narrating;
  }
  confirmed.clear();
  failures.clear();
  batchBegan.clear();
  clearWarning();
  for (const name of [...modes, ...connectionCards.keys()]) setResult(name, ui('LabTextNotTranscribed'), ui('LabErrorNotComparable'), true);
  showError(message);
  setStatus(ui('LabTranscriptionNotStarted'));
}

/**
 * Starts the shell's native laboratory take. The events are subscribed before
 * the shell reserves a generation, the recorder is armed externally and awaited
 * before the shell may open a microphone, and only then is the generation the
 * frames belong to fixed.
 */
async function beginNative() {
  if (native) return;
  const take = {
    generation: null, received: 0, damaged: false, stopping: false, dropped: false, waiting: null, capTimer: null,
    mic: createMicWarmup(showRecordingStatus),
  };
  native = take;
  try {
    await listening;
    if (take.dropped || take.stopping || native !== take) return;
    let prepared;
    try {
      prepared = await tauri.core.invoke('lab_prepare_capture');
    } catch (cause) {
      if (!take.dropped) dropNativeTake(take, messageOf(cause, ui('LabBusyRecording')));
      return;
    }
    if (take.dropped || native !== take || take.stopping) {
      // Stop can finish before prepare answers. Release the late reservation;
      // it must not block the next take or open a microphone behind this page.
      if (Number.isSafeInteger(prepared) && prepared > 0) void stopNative({ generation: prepared });
      return;
    }
    if (!Number.isSafeInteger(prepared) || prepared <= 0) {
      dropNativeTake(take, ui('LabBusyRecording'));
      return;
    }
    take.generation = prepared;
    // Development-only diagnostics: name this take's native generation before
    // the genuine start, so the decorator can bind it. The optional call is
    // absent in production, where the marker does not exist.
    globalThis.__speechekDevDiagnostics?.setContext?.('lab', take.generation);
    // External first, and awaited: a shell that opened a device before the
    // recorder accepted the frames of it would drop the beginning of the take.
    await ensureRecorder().start({ modes, providers: providerIds, external: true });
    if (take.dropped || take.stopping || native !== take) return;
    let answer;
    try {
      answer = await tauri.core.invoke('lab_start_capture', { generation: take.generation });
    } catch (cause) {
      if (!take.dropped && !take.stopping && native === take) dropNativeTake(take, messageOf(cause, MIC_FAILED));
      return;
    }
    if (take.dropped || take.stopping || native !== take) return;
    if (typeof answer?.fallbackDevice === 'string' && answer.fallbackDevice) {
      showWarning(fallbackLine(answer.fallbackDevice));
    }
    // An external take has no recorder timer; the laboratory keeps its ten minutes.
    take.capTimer = setTimeout(() => { void haltNative(); }, LAB_CAP_MS);
  } catch (cause) {
    if (!take.dropped && !take.stopping && native === take) dropNativeTake(take, messageOf(cause, MIC_FAILED));
  }
}

/**
 * Stops the shell's native take: the microphone is closed and its whole tail is
 * waited for, and only a complete one is handed to the recorder. A damaged or
 * missing tail drops the take without a single transcription request.
 */
async function haltNative() {
  const take = native;
  if (!take || take.stopping) return;
  take.stopping = true;
  take.mic.stop();
  clearTimeout(take.capTimer);
  take.capTimer = null;
  halting = true;
  button.disabled = true;
  setLabel(ui('LabProcessing'));
  setStatus(ui('LabWaitingLastFrames'));
  try {
    let last;
    try {
      last = await tauri.core.invoke('lab_stop_capture', { generation: take.generation });
    } catch (cause) {
      // Development-only diagnostics: the shell never answered, so the tail of
      // this take is unknown. Absent in production.
      globalThis.__speechekDevDiagnostics?.nativeStop?.('lab', take.generation, null, take.received, take.damaged);
      if (!take.dropped) dropNativeTake(take, messageOf(cause, TAIL_LOST));
      return;
    }
    if (take.dropped) return;
    let whole = !take.damaged && Number.isSafeInteger(last) && take.received <= last;
    if (whole && take.received < last) whole = await waitLabTail(take, last);
    // Development-only diagnostics: the tail this take really waited for, with
    // its own generation. Absent in production.
    globalThis.__speechekDevDiagnostics?.nativeStop?.(
      'lab',
      take.generation,
      Number.isSafeInteger(last) ? last : null,
      take.received,
      take.damaged,
    );
    if (!whole || take.damaged || take.dropped) {
      dropNativeTake(take, TAIL_LOST);
      return;
    }
    // Keep this take current while the recorder drains and uploads: closing the
    // window must still be able to dispose it and abort in-flight requests.
    const result = await ensureRecorder().stop();
    if (take.dropped || native !== take) return;
    native = null;
    clearWarning();
    summarize(result);
  } catch (cause) {
    if (!take.dropped && native === take) dropNativeTake(take, ui('LabProcessingFailed', { cause: messageOf(cause) }));
  } finally {
    halting = false;
  }
}

/**
 * The shell's capsule for a take that had to record from the system microphone
 * because the chosen one was not there. It names the device that recorded for
 * this take only: the settings keep the device the user chose.
 */
function fallbackLine(device) {
  return ui('LabFallbackMicrophone', { device });
}

/* -------------------------------------------------------------------------- */
/* Takes                                                                       */
/* -------------------------------------------------------------------------- */

/** Opens the microphone the laboratory records with, from the shell or the browser. */
async function begin() {
  if (starting) return;
  starting = true;
  const epoch = labEpoch;
  try {
    if (!(await loadProviders({ forTake: true })) || epoch !== labEpoch) return;
    sessionStarted = false;
    if (shell) await beginNative();
    else await ensureRecorder().start({ modes, providers: providerIds });
  } catch (cause) {
    if (epoch !== labEpoch) return;
    showError(cause?.ui ? cause : messageOf(cause, MIC_FAILED));
    setStatus(MIC_FAILED);
  } finally {
    if (epoch === labEpoch) starting = false;
  }
}

/** Ends the running take and shows whatever it produced. */
async function halt() {
  if (shell && native) {
    await haltNative();
    return;
  }
  halting = true;
  try {
    summarize(await ensureRecorder().stop());
  } catch (cause) {
    showError(ui('LabProcessingFailed', { cause: messageOf(cause) }));
    setStatus(ui('LabProcessingError'));
  } finally {
    halting = false;
  }
}

/** Catalog failure must never arm either capture path or install its actions. */
let initialProviders;
void initI18n({ onSettings(settings) {
  if (providerSignature === null && Array.isArray(settings.providers)) initialProviders = settings.providers;
} }).then((ready) => {
  if (!ready.catalogReady) return;
  renderLanguage();
  onLanguageChange(renderLanguage);
  listening = subscribeCaptureEvents();
  button.addEventListener('click', () => { if (recording) void halt(); else void begin(); });
  window.addEventListener('focus', () => {
    if (!native && !starting && !halting && !button.classList.contains('recording')) void loadProviders();
    else void refreshLanguageSnapshot();
  });
  if (initialProviders !== undefined) {
    button.disabled = !showProviderInventory(initialProviders);
    initialProviders = undefined;
  } else void loadProviders();
});

// Leaving the page takes the shell's capture with it, best effort: the frames of
// the take have nowhere to go after this page does, so it is never transcribed.
window.addEventListener('pagehide', () => {
  labEpoch += 1;
  const take = native;
  if (take) {
    take.dropped = true;
    take.mic.stop();
    clearTimeout(take.capTimer);
    take.capTimer = null;
    take.waiting?.();
    if (!take.stopping) {
      take.stopping = true;
      void stopNative(take);
    }
    native = null;
  }
  dropRecorder();
  for (const off of unlisten) off?.();
});
