# Speechek user guide

[English](user-guide.md) | [Русский](user-guide.ru.md) · Back to [README](../README.md)

The [README](../README.md) gets you from download to your first dictation with Gemini. This guide covers settings, Gemini keys, OpenAI-compatible connections, recordings, updates, uninstallation and common problems.

**Contents:** [Requirements](#requirements) · [Install](#install) · [Gemini API key](#gemini-api-key) · [OpenAI-compatible connections](#openai-compatible-connections) · [Dictating](#dictating) · [Recognition modes and the lab](#recognition-modes-and-the-lab) · [Settings](#settings) · [The settings file](#the-settings-file) · [Privacy and limitations](#privacy-and-limitations) · [Start at sign-in and the taskbar](#start-at-sign-in-and-the-taskbar) · [Updating](#updating) · [Uninstalling](#uninstalling) · [Troubleshooting](#troubleshooting)

## Requirements

- **Windows 11 x64.** The installer refuses to run on ARM64 PCs, Windows 10 and Windows Server.
- **Microsoft WebView2 Runtime.** Windows 11 usually has it. If it's missing, the installer downloads it, so install with the internet on.
- **Access to your recognition server.** For Gemini, you need an internet connection and a country where the [Gemini API is available](https://ai.google.dev/gemini-api/docs/available-regions). An OpenAI-compatible connection needs access to the server you configure.
- **A microphone** that Windows can see.

## Install

Download `Speechek_<version>_x64-setup.exe` from [Releases](https://github.com/girte/speechek/releases) and run it.

- It installs for your user only, into `%LOCALAPPDATA%\Speechek`. No administrator rights needed.
- On a first install it offers **Create a desktop shortcut** and **Start Speechek when I sign in to Windows**. Both are unchecked; tick what you want.
- **Run Speechek** on the last page is checked, so the app starts right away.
- The installer isn't code-signed. SmartScreen may warn you: click **More info → Run anyway**. Smart App Control or a strict company policy can block it completely.

Speechek has no main window. It lives in the system tray (by the clock; look under the **^** arrow if the icon is hidden). On first run, it opens **Providers** so you can add a Gemini key or set up a connection.

## Gemini API key

Gemini is the default option. Speechek sends audio straight to Google under your own Gemini key; it has no recognition servers of its own.

### Getting a key

1. Open [Google AI Studio → API keys](https://aistudio.google.com/apikey) and sign in with your Google account.
2. Accept the terms. On your first visit AI Studio creates a project and a key for you. If it doesn't, create a project right there in AI Studio (you don't need the Google Cloud console) and click **Create API key**.
3. Copy the key.

You don't need to add a payment method: the Free Tier works on a project without billing. Free limits depend on the model and can change; current numbers are on Google's [rate limits](https://ai.google.dev/gemini-api/docs/rate-limits) and [pricing](https://ai.google.dev/gemini-api/docs/pricing) pages. AI Studio shows how much each project has used.

### Adding it to Speechek

Right-click the tray icon → **Settings** → **Providers**. Open **Gemini · Google API**, paste the key and click **Apply keys**. No restart needed.

If no provider is set up, the hotkey opens settings instead of recording. If you're adding a Gemini key after using another provider, choose **Gemini** in **Recognition → Provider** to switch back.

### Several keys

Google counts free limits **per project, not per key**. Two keys from the same project share one quota and give you nothing extra. To get more free dictation, create a **separate project for each key** in AI Studio and add all the keys to Speechek, one per line.

Speechek then uses them in turn: the first dictation goes to the first key, the next one to the second, and so on in a circle. A few details:

- If you change the list, counting starts again from the first key. A dictation already in progress finishes on the old list.
- If Gemini rejects the key chosen for a dictation (quota used up, key revoked), that dictation ends with an error. Speechek doesn't retry it on another key; the next dictation simply gets the next key.
- A request that fails before it reaches Gemini, for example because the recording is damaged, doesn't use up a turn.

## OpenAI-compatible connections

Already have a server that supports OpenAI Audio Transcriptions? You can use it instead of Gemini. You don't need a Gemini key for a connection.

1. In **Settings → Providers**, click **+ Add OpenAI-compatible connection**. Enter a unique **Name**, the full **Transcription endpoint** (not just the server's base URL), and the **API key**. On a saved card, use **Show** to reveal the key or **Replace** to enter a new one.
2. Enter the **Transcription model**, or click **Get models** and choose one from the server's list. You can still type a model name that's not listed. In **Language**, leave **Auto** unless you want to send a language code. If the server rejects the language parameter, switch back to **Auto**. You can use **Transcription prompt** to suggest names, spellings or a style example. It isn't a strict vocabulary, and some servers ignore it.
3. For cleaner text, turn on **Clean up text with a chat model**. Set the **Chat model endpoint** and **Cleanup model**. The prefilled **Cleanup instruction** asks the model to remove filler and fix punctuation without changing the meaning or language. Edit it to suit your needs or click **Restore default**. Cleanup sends the transcript and instruction to the same server in a separate request. It adds a few seconds. If cleanup fails, Speechek pastes the unedited text and shows a warning.
4. Open **Advanced** to set the optional **Model list endpoint**, used by **Get models** and **Check access**. If the transcription endpoint ends in `/audio/transcriptions`, Speechek can fill the model list and chat endpoints using `/models` and `/chat/completions`. Change them if your server uses different paths. All addresses on a card must use the same scheme, host and port.
5. If your server limits audio length, set **Maximum fragment length, s** (10–600 seconds). Speechek splits longer recordings at pauses where possible, transcribes the pieces in order and joins the text. Leave it blank to send the whole recording. The overall limit is still 10 minutes, with or without splitting.
6. Use **Check access** to check the key and whether the server lists the models you entered. It doesn't send audio, save changes or guarantee that transcription will work. Click **Apply** to save the card. The connection is now available in the lab and under **Recognition → Provider**, where you can select it for your next recording.

To remove one, click **Delete connection** and confirm with **Delete**. This removes its settings and key, not its history. If it was selected, the selection returns to Gemini; Gemini still needs its own key.

### What goes to your server

After you stop recording, Speechek sends a `POST` with `multipart/form-data`: `file` is WAV (16-bit PCM, 16 kHz, mono), `model` is the model name, and `response_format` is `json`. It sends `language` only if you selected one and `prompt` only if you entered one. It expects JSON with a string in `text`, for example `{"text":"Recognized speech"}`. The API key goes in the `Authorization: Bearer` header.

Connections don't show live text. Speechek sends only one transcription or cleanup request at a time to the same server, even when several connections use it. It doesn't automatically retry with another provider.

## Dictating

1. Click into the text field where the text should go.
2. Press **F2** (or your own hotkey). Some microphones, for example with NVIDIA Broadcast, need a moment. Wait for the pill at the bottom of the screen to switch from **Preparing** to **Recording**, then speak. The pill also shows a level meter and a timer.
3. Press **F2** again. The pill switches to **Processing**.
4. When the text is ready, the pill disappears and the text is pasted into whatever field is active at that moment. The text also stays on your clipboard.

The pill never takes focus, so you can keep working while it's visible. One recording can be up to 10 minutes long.

### Cancelling

Press **Esc** while recording or while the pill says **Processing**. The pill disappears, the microphone turns off, nothing is pasted, and your clipboard stays as it was.

Two limits:

- Audio already sent to a provider can't be called back. Esc stops any remaining fragments or cleanup requests from being sent and prevents the answer from being pasted.
- Once the paste has started, it's too late: Windows has already received Ctrl+V.

Outside a dictation, Esc works as usual in your other apps.

### When the text isn't pasted automatically

Sometimes Speechek can't confirm that the target app accepted the paste. Then the pill shows **Copied — paste manually** for a few seconds. The text is on your clipboard: click into the field and press **Ctrl+V**.

This also happens when:

- the Speechek settings window is the active window when the text is ready (Speechek doesn't paste into its own fields);
- the target app runs as administrator, and Windows blocks a normal app from pasting into it.

If you copy something else while Speechek is working, your newer copy wins: Speechek won't overwrite it.

## Recognition modes and the lab

These three modes are for Gemini. A connection uses the settings on its own card and recognizes speech after you stop.

| Mode | When the text arrives | What you get |
|---|---|---|
| **Live Smart** | Recognized while you speak, pasted after you stop | Clean text without filler words, formatted by meaning |
| **Smart** | The whole recording is processed after you stop | Clean text without filler words, formatted by meaning |
| **Verbatim** | The whole recording is processed after you stop | Your exact words, without Smart editing |

Live Smart pastes only the final text, never the partial results it sees along the way.

For long recordings, Live Smart starts successive recognition activities in the live stream. If the live result is incomplete, Speechek sends the whole retained recording for batch recognition in **Smart** mode. This can keep the pill on **Processing** longer after you stop and needs internet access, a working key and available Gemini quota. If this fallback fails, nothing is pasted. It is recovery from an incomplete Live result, not an automatic retry on another key when Google rejects one; it doesn't make recording duration or quotas unlimited.

**The lab** compares all applied providers on one recording. Go to **Settings → General → Open laboratory**. You'll see Gemini's three modes if keys are saved, plus each applied connection, regardless of which provider you use for dictation. With cleanup enabled, the lab shows both the unedited and cleaned text. A recording sends requests to every provider shown: three for Gemini, plus each connection's transcription and any extra fragment or cleanup requests. The button is unavailable during dictation. Closing the lab stops its recording.

## Settings

Right-click the tray icon → **Settings**. Left-clicking the icon does nothing. The menu has two items: **Settings** and **Exit**. The settings window has four sections: **Recognition**, **Providers**, **General** and **History**.

You can open settings at any time, even mid-dictation; the recording carries on. Closing the window doesn't quit Speechek. Only **Exit** in the tray menu does that, and it frees the microphone, the hotkey and the local port.

Most settings apply as soon as you change them. In **Providers**, use **Apply keys** for Gemini and **Apply** for a connection. If you close settings or exit with unapplied provider changes, Speechek asks you to apply them, discard the drafts with **Do not apply**, or go back with **Return**. Discarding drafts doesn't undo applied changes.

If you change recognition settings during a dictation, the current recording finishes with the settings it started with. Those changes apply from the next one. The interface language and history retention limit apply immediately.

### Interface language

The **Language** selector is in the Settings header: **English** or **Русский**. The **?** beside its label shows help. The choice is saved and applied at once to every window, the pill and the tray menu, with no restart. It doesn't stop a recording, doesn't touch unapplied keys, and doesn't translate your dictated text.

On the very first start Speechek picks the language you chose in the installer. Without one, it follows the Windows display language: Russian if Windows is in Russian, English otherwise.

### Recognition

**Provider.** Choose Gemini or an applied connection. The choice takes effect from the next recording. **Configure →** opens that provider's card in **Providers**. When you select a connection, **Recognition** shows a summary instead of the Gemini controls below.

**Recognition mode.** Live Smart, Smart or Verbatim; see [the table above](#recognition-modes-and-the-lab).

**Dictation language.** **Auto-detect** (the default) suits most cases. If you dictate in one language, choose it: Gemini gets a hint that helps it recognize speech more accurately. If you mix two, for example Russian speech with English terms, choose the second one in the picker that appears next to the first. Dictate in the language you chose. The setting works in Live Smart, Smart and Verbatim and in the lab, applies from the next recording, and a dictation already running keeps the languages it started with.

**Custom vocabulary.** Words and phrases you want Gemini to lean toward: names, brands, terms and abbreviations as they should be spelled, one per line. It works in all three Gemini modes, including in the lab. It biases recognition instead of replacing text. Leave the field or press Ctrl+Enter to save it; a plain Enter starts a new line. Changes apply from the next recording. Speechek removes blank lines and exact, case-sensitive repeats, so `Speechek` and `speechek` are different terms. The limit is 1000 terms. A longer list is rejected and the previous list stays in use. Google recommends at most 100 terms.

### General settings

**Open laboratory.** Compare all applied providers on a single recording. See [the lab](#recognition-modes-and-the-lab).

**Hotkey.** Type a key or a combination, for example `F2` or `Ctrl+Shift+Space`, then press Enter or click elsewhere. It applies immediately.

- You can use a letter (A–Z), a digit (0–9), F1–F24 except F12, Space, Enter, Tab, the arrows, Home/End, PageUp/PageDown, Insert, Delete or Backspace. Add `Ctrl`, `Alt`, `Shift` or `Super` (the Windows key) in front if you like.
- A modifier is optional, but a bare letter, digit or Space would take that key away from every other app. Function keys or combinations are the safer choice.
- Not allowed: F12 (reserved), Fn (Windows doesn't report it to apps), Esc on its own (it cancels dictation), modifiers on their own.
- If the combination is invalid or taken by another program, you'll see why next to the field, and the old key keeps working.
- The hotkey can't be changed while a dictation is running.
- While your cursor is in this field, pressing the hotkey types it instead of starting a recording.

**Microphone.** The system default or a specific device. The choice applies to the next recording, in both dictation and the lab. If the selected microphone gets disconnected, Speechek records from the system default and warns you. Your choice stays saved, so once the device is back, Speechek uses it again. If the warning doesn't go away after you reconnect it, select the device in the list again.

**Mute sound while recording.** Silences Windows audio on the default playback device while the microphone is on, then restores the previous state. If you change the volume yourself during a recording, Speechek leaves it as you set it. If muting fails, the recording still goes on and the pill shows a warning. Off by default.

**Start Speechek when signing in to Windows.** The same autostart setting as the installer's checkbox. If you disabled Speechek in Windows startup apps, turning this on enables it again. If Speechek can't read its autostart entry (for example, another program's entry has the same name), the switch is greyed out and says so instead of guessing.

### Providers

Use the **Gemini · Google API** card to manage Gemini keys or [add an OpenAI-compatible connection](#openai-compatible-connections) for your own server.

- Saved Gemini keys are hidden; the card shows only how many there are. **Show keys** reveals the list. Switching tabs, applying or closing the window hides it again.
- Edit the list in the text box, one key per line. Empty lines and duplicates are dropped; a key with a space inside is flagged with its line number.
- **Apply keys** saves the list. Nothing else does.
- **Clear list** empties the box after you confirm. The saved keys are deleted only when you then click **Apply keys**. Without keys, Gemini is unavailable, but applied connections can still be selected.
- **Check keys** tests whether each key in the box can reach the Gemini API. It saves nothing and doesn't spend a dictation turn. Passing the check doesn't tell you how much quota is left.
- If the saved key file can't be read (for example, it was copied from another Windows account), the button says **Enter keys**: you can type a new list, and Speechek asks before replacing the old one.

### Recording history

Open **Settings → History** to find recent dictations, including failed recognition with no text. History is always on; there is no off switch. Recordings cancelled with Esc, lab recordings and recordings that are too short aren't added.

**Keep the last.** Choose **5, 10, 20 or 50** recordings; the default is **10**. The limit applies immediately. If lowering it would remove older recordings, Speechek asks for confirmation first. As new recordings exceed the limit, the oldest are removed automatically.

Each collapsed row shows the date, time, duration and a text preview, with copy and trash icons on the right. It also shows which provider recognized the recording: Gemini with its mode, or the connection name at the time, with **+ cleanup** if cleanup succeeded. Older recordings don't have a provider label. Status means recognition, not whether pasting succeeded: **✓ Recognized**, **✕ Not recognized** (no recognized text) or **◌ Transcribing…**. The copy icon is disabled when there is no recognized text.

Click a row to play its FLAC audio, read the full text or use these controls:

- **Retry with &lt;provider&gt;** sends the saved audio to the provider currently selected in **Recognition**, using the settings in effect when you click it. The microphone stays off. If you're switching providers, make sure you're happy for the new server to receive the audio. If the selected provider isn't ready, the button is disabled and **?** explains why. With Gemini, **Live Smart** streams the recording and doesn't fall back to batch Smart; replay takes roughly the recording's duration plus final processing. **Smart** and **Verbatim** use batch recognition. Connections use their own settings, including cleanup. Success updates the saved text and provider label without undo; a recognition failure keeps the previous text and audio. Retry never pastes automatically. Use the copy icon to move the result elsewhere.
- **Save audio…** opens a normal file-save dialog and exports decrypted FLAC audio. **The exported file is unencrypted outside Speechek**; protect it yourself before sharing or storing it elsewhere.
- The **trash icon** starts a **5-second countdown inside that row**. Click **Undo** before it expires to keep the recording.
- **Clear history** starts a **5-second countdown directly on the button**, with **Cancel** and no confirmation dialog. Cancel before it expires to keep the history.

Closing Settings hides the window but neither cancels these deletion countdowns nor deletes anything early. They keep their original deadlines; reopen the window before a deadline to undo or cancel for the remaining time. This describes hiding Settings, not exiting Speechek.

Audio and text are encrypted with Windows DPAPI for the current user in `%APPDATA%\Speechek\history`; a portable **Development** build uses a `history` folder beside its EXE. Encryption protects the local copy. Dictation and retry still send audio to the selected provider. See [Privacy and limitations](#privacy-and-limitations).

## The settings file

You never have to edit files by hand, since the settings window covers everything. If you want to, settings live in `%APPDATA%\Speechek\settings.json`. Paste that path into the Explorer address bar to open the folder.

- It's plain JSON. Comments are allowed only as whole lines starting with `//`. Trailing commas aren't allowed.
- `hotkey` and `mode` must appear exactly once. Other fields can be left out; then the defaults apply.
- When Speechek saves settings, it changes only its own values and keeps your comments and any other text in the file.
- Hand-editing isn't required, but if you write `custom_vocabulary` yourself, whitespace around a term, empty lines and exact repeats are removed exactly as they are in the field. A value that isn't a list of strings, a term containing a line break, or more than 1000 terms stops Speechek at startup with an error naming `custom_vocabulary`.
- `dictation_languages` is checked strictly: an unknown code, a different spelling (`ru-ru` instead of `ru-RU`), a repeat or more than two codes stops Speechek at startup with an error naming `dictation_languages`.

| Field | Values | Default |
|---|---|---|
| `hotkey` | A key or combination, same rules as in [General settings](#general-settings) | `"F2"` |
| `mode` | Gemini mode: `"live"` (Live Smart), `"smart"`, `"verbatim"` | `"live"` |
| `provider` | `"gemini"` or `"conn:<id>"` for an applied connection | `"gemini"` |
| `mute_during_recording` | `true` or `false` | `false` |
| `input_device` | A microphone ID as Windows reports it, or `null` for the system default | `null` |
| `language` | `"en"` or `"ru"` | Picked on first start, see [Interface language](#interface-language) |
| `custom_vocabulary` | A list of words and phrases that recognition leans toward; an empty list turns the vocabulary off | `[]` |
| `dictation_languages` | Up to two different language codes from Gemini's list, for example `["ru-RU"]` or `["ru-RU", "en-US"]`; an empty list means Auto-detect | `[]` |
| `history_limit` | `5`, `10`, `20` or `50` recordings; see [Recording history](#recording-history) | `10` |

API keys and connection cards are never in this file. They're stored encrypted in `secrets.bin` in the same folder.

Speechek's windows use a local server on `127.0.0.1`. Windows chooses a free port at every start; there is nothing to configure. An old `port` line in `settings.json` is ignored and removed the next time you save settings.

If `settings.json` is broken (bad JSON or a duplicated field), Speechek shows an error at startup and doesn't start. It never overwrites your file; fix it and start Speechek again. Missing keys or a hotkey taken by another program don't stop the app: it starts and opens the settings tab where you can fix the problem.

Speechek writes `settings.json` and `secrets.bin` one after the other. If something interrupts the save between the two, the settings window warns that the save was only partial. Speechek keeps running on your previous settings, and the next successful apply rewrites both files and clears the warning.

## Privacy and limitations

> [!IMPORTANT]
> With Gemini, Speechek sends your speech to Google. On the Free Tier, Google may use what you send to improve its products, including human review; see the [Gemini API terms](https://ai.google.dev/gemini-api/terms). With a connection, speech goes to the server you configured. Its owner decides how to handle audio and text. Don't dictate confidential material unless you trust the provider with it.

**Your keys**

- They're encrypted with Windows DPAPI for your Windows account and stored in `%APPDATA%\Speechek\secrets.bin`. Only your account and SYSTEM can open the file. There's no plain-text copy on disk.
- DPAPI protects the keys from other Windows accounts, not from programs running under your own account. Any program you run can decrypt them the same way Speechek does.
- Saved keys are hidden unless you click **Show keys** for Gemini or **Show** for a connection. Error messages never include them. Speechek can't guarantee that no copy is ever left in memory or system logs.
- Connection addresses must use HTTPS. HTTP is allowed only on this computer (`localhost`, `127.0.0.1` or `[::1]`). Speechek never follows redirects; enter the final address. If you change a connection's scheme, host or port, Speechek asks before sending the saved key to the new server. Confirm only if you trust the new address.

**Your recordings**

- Speechek keeps your last dictations (10 by default), audio and recognized text, in `%APPDATA%\Speechek\history`, encrypted with Windows DPAPI for your user account and stored only on this computer. A normal (Production) build keeps no journals and no other automatic copies of audio or text. **Save audio…** exports an unencrypted FLAC file to the location you choose. Only a separate debug Development build with the explicit `dev-diagnostics` flag additionally writes a plaintext local archive; see [Building from source](#building-from-source).
- With Gemini Smart and Verbatim, the recording is uploaded temporarily and deleted after recognition. Speechek also asks Gemini not to store the request. This applies to history retries in those modes and to batch recovery for incomplete Live Smart dictations.
- Live Smart streams audio to Gemini while you speak. A history retry with Live Smart selected streams the saved audio instead, without using the microphone. Keeping a local history doesn't prevent this transmission.
- A custom vocabulary is sent only to Gemini, in all three modes. It's plain text in `settings.json`, never in `secrets.bin`. Connections use their own prompts instead.

**Limits**

- Speechek doesn't run a local model. It needs access to Google or the server you configured, which can run on your own computer.
- Gemini's Free Tier doesn't cover your own connections. Check the server owner's prices and limits.
- Speechek depends on Google's Free Tier, quotas and model availability, and Google can change any of them. On a project with billing enabled, requests may be charged.
- Several keys add headroom only if they come from different projects. A rejected request isn't retried on another key.

## Start at sign-in and the taskbar

The installer offers **start at sign-in** once, on the first install. Later, use **Start Speechek when signing in to Windows** in General settings: it changes the same Windows setting. Updates don't turn autostart back on if you switched it off.

To pin Speechek to the taskbar, find it in the Start menu, right-click it and choose **Pin to taskbar**. The installer doesn't pin anything itself.

## Updating

Speechek doesn't update itself and doesn't check for updates in the background. To update, download the new `*-setup.exe` from [Releases](https://github.com/girte/speechek/releases) and run it. It updates in place and keeps your settings and keys. If the installed copy is damaged, running the installer again also repairs it.

The installer closes the running Speechek automatically, but only the installed copy; it warns you first. Finish dictation and apply provider changes before updating, or you'll lose them. If you run a separate portable build, close it yourself first.

## Uninstalling

Open **Windows Settings → Apps → Installed apps → Speechek → Uninstall**. The uninstaller closes Speechek first.

By default your settings and keys stay on the PC, in case you reinstall. To remove them too, tick **Delete settings and API keys**: that deletes `%APPDATA%\Speechek` and Speechek's WebView2 data. Nothing else is touched.

## Troubleshooting

**Windows won't run the installer.** It isn't code-signed. On a SmartScreen warning, click **More info → Run anyway**. If Smart App Control or a company policy blocks unsigned apps, Speechek can't run on that PC.

**Speechek shows an error at startup and no tray icon appears.** Usually `settings.json` is broken; the message says what's wrong. Fix the file (see [The settings file](#the-settings-file)) or delete it: Speechek creates a fresh one with defaults on the next start, and your keys stay intact.

**The hotkey opens settings instead of recording.** The selected provider isn't ready. In **Providers**, apply Gemini keys or a connection, then check **Recognition → Provider**. If the saved key file can't be read, use the provider card to enter the settings again.

**The hotkey does nothing.** Another program may have taken the combination. Speechek then opens **General** at startup; choose a different hotkey there. No restart needed.

**"Recording did not start" or a microphone error.** Check that Windows lets apps use the microphone: **Windows Settings → Privacy & security → Microphone**. Also check which microphone is selected in General settings.

**The pill warns that it's recording from the system microphone.** Your selected microphone is disconnected. Plug it back in; your choice stays saved.

**The pill says "Copied — paste manually".** The text is on the clipboard: click into the field and press Ctrl+V. See [above](#when-the-text-isnt-pasted-automatically) for why.

**The recognized text is no longer on the clipboard, or recognition failed.** Open [History](#recording-history): copy the text from a saved row, or expand it and choose **Retry with &lt;provider&gt;** after fixing the key or connection problem. Cancelled, lab, too-short, deleted and automatically evicted recordings aren't available there.

**The pill says Smart and Verbatim fail on Google's side.** This message appears for a specific Gemini HTTP 400 error. [Google reported the outage fixed on October 7, 2026](https://github.com/googleapis/js-genai/issues/2011#issuecomment-6044792622); Speechek's live API has not been rechecked since that report. If you encounter the error, temporarily switch to **Live Smart** in **Recognition** and report it using the form below. A fix on Google's side does not require a Speechek update.

**An error says the key was rejected by Google.** The key was deleted, restricted or mistyped. Check it in AI Studio, and click **Check keys** after fixing the list.

**An error mentions Google HTTP 429.** The quota for that key's project is used up. Wait until it resets (daily limits reset at midnight Pacific time) or add a key from another project, which has its own quota.

**Still stuck?** Open an issue using the [bug report form](https://github.com/girte/speechek/issues/new/choose). Never attach your API keys, `secrets.bin`, `settings.json` or audio recordings.

## Building from source

See [CONTRIBUTING.md](../CONTRIBUTING.md).

### Development diagnostics

The portable **Development** debug build can keep a local archive of its own takes for troubleshooting ([issue #6](https://github.com/girte/speechek/issues/6)). It's a developer tool; the shipped app never has it.

- **Off unless asked for.** The `dev-diagnostics` Cargo feature is optional and never a default; Production and the isolated **Test** profile never enable it. Enable it for a local debug build:

  ```bat
  cargo build --manifest-path src-tauri\Cargo.toml --locked --no-default-features --features dev-diagnostics
  ```

  `scripts/prepare-preview.ps1` builds the official portable preview this way (the Development build is last, so no Test profile or `test-provider` remains in the executable). A debug build without the feature simply doesn't archive.
- **What is written.** One lossless FLAC of the raw PCM (16 kHz, mono, 16-bit) per native take, plus a technical JSONL journal of counters and events, plus the take's complete content: the settings and config snapshot, every recognition reply (interim, final and error), the provider requests and replies (`config`, `result`), the exact text handed to the paste step and its outcome. The snapshot also names the build that produced the take: the official portable preview records the exact commit it was built from, while a debug build compiled by hand without that identity records none rather than guessing one. Packets and replies that are not text — opaque WebSocket frames such as binary, Ping and Pong, or a body whose bytes aren't valid text — are kept as encoded data after the same key redaction, and plain text is never cut short. All of it stays inside the archive's own size budget, so anything that won't fit is dropped, counted and marked as incomplete. All outcomes are archived — successful, failed and cancelled takes. In the lab comparison, one take links its three Gemini requests to that single audio file. A take with no audio still carries its content, never an empty FLAC.
- **Self-contained.** A take directory is meant to be diagnosable on its own: with the archived audio and content, nobody has to retype the dictated speech or the recognized text to reproduce the problem.
- **Where.** `logs/` next to the Development `settings.json`; for the canonical debug build that's `src-tauri\target\debug\logs\`. Production creates no `logs` directory and writes no diagnostic audio, content or journals (its encrypted dictation history is separate), and no setting, URL or HTTP route can turn the archive on. The files are never served over HTTP.
- **Limits of the evidence.** The archive holds the audio Speechek sent and the replies it received; that cannot prove how Google's service interpreted the audio, and not every bug leaves a distinguishable trace.
- **Incomplete takes.** If the byte cap is reached or a write fails, a take records only what was saved and advertises itself as incomplete: dropped content, audio gaps and disk errors are counted, never presented as a complete take.
- **Retention.** Files are removed after 10 days or earlier if the archive outgrows a total cap of 100,000,000 bytes (decimal 100 MB) across audio, journals, content records, partial files and staging. Partial files and staging copies count toward the cap, as does the space reserved to finish an active take. Cleanup runs at startup, once a minute while Development runs and when a take closes; with the app closed, the files stay until the next launch.
- **Privacy.** The FLAC is plaintext personal audio and the archived content is plaintext recognized text — not encryption. Both are readable by your Windows user and SYSTEM (protected DACL), and therefore by any software running as you. Nothing is uploaded automatically and nothing in the archive is sent anywhere; it never contains API keys, authorization headers or its own WebSocket connection URL. The archived text is ordinary content, so a URL you dictated, or one Google returns in a reply, is kept like any other words. Use synthetic data only in automated checks; never use real keys or real speech.
- **Custom vocabulary.** A take never stores the terms themselves: the archived setup records only how many terms the vocabulary had.
