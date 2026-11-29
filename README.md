<p align="center">
  <img src="docs/images/banner/banner.png" alt="Wizard101 Chat Translator" width="1000">
</p>

# Wizard101 Chat Translator

English | [繁體中文](README_ZH-TW.md) | [简体中文](README_ZH-CN.md)

[![ci](https://github.com/GoneTone/wizard101-chat-translator/actions/workflows/ci.yml/badge.svg)](https://github.com/GoneTone/wizard101-chat-translator/actions/workflows/ci.yml)
[![Latest release](https://img.shields.io/github/v/release/GoneTone/wizard101-chat-translator)](https://github.com/GoneTone/wizard101-chat-translator/releases/latest)
[![Crowdin](https://badges.crowdin.net/wizard101-chat-translator/localized.svg)](https://crowdin.com/project/wizard101-chat-translator)

Wizard101 Chat Translator — an AI translator for Wizard101's in-game chat, translating conversations both ways in real time.

**Reading chat**: every line that appears in chat is translated into the language you set and shown in an overlay window, with the original kept above the translation, so you always see what was actually said.

**Speaking**: open the chat input box in the game and the translation input box comes up on its own. Type in any language and press Enter, and the English translation is typed into the game's chat box character by character (the game does not accept pasted text). The translated line is **never sent for you** — you get to check it, then press Enter to send.

**Reading the screen**: text outside chat — NPC dialogue, quest books, item descriptions — is translated too. Press a hotkey, drag a box around it while the screen is frozen, and the translation card appears next to the selection, with the recognized text above it for comparison.

The language chat is translated into is up to you: write the language name straight into the settings (`繁體中文（台灣）`, `日本語`, `Español`, …). The language other people write in is detected by the AI automatically.

Chat is read straight out of the game's chat window rather than off the screen: nothing is misread, nothing arrives out of order, everyone's lines are covered — yours included, along with who said them — and no network traffic is touched.

Posts:

- 巴哈姆特 (Bahamut): <https://forum.gamer.com.tw/C.php?bsn=17541&snA=288&tnum=1>
- 旋風之音 GoneTone - Website: <https://blog.reh.tw/archives/4224>

## ⚠ Important

This software injects into the game process to read in-game conversations. KingsIsle does not sanction this, and it may be treated as a breach of the [Wizard101 Terms of Use](https://www.wizard101.com/game/termsofuse); under those terms KingsIsle may suspend an account for any reason, or for no reason. **Use at your own discretion.**

## Localization

Please help us translate this software!

<https://crowdin.com/project/wizard101-chat-translator>

## Contributing Built-in Glossaries

Built-in glossaries for other languages, and fixes to existing names, are welcome!

**If you don't use GitHub much**: create a glossary in the settings, with English as the source and your language as the translation; put your name as the creator, with a link if you like. Then export it to a file, [open an issue](https://github.com/GoneTone/wizard101-chat-translator/issues/new) and attach the file, and we'll add it for you. To fix a name, just say in the issue which name should change and to what.

**If you can open a pull request**: name the exported file after the language code (for example `ja-JP.json`; the valid codes match the file names in `src/i18n/locales/`), put it in `src/glossary/builtin/` and open a PR. To fix a name, edit the matching file there directly.

## Download

Download `Wizard101ChatTranslator.exe` and put it in any folder. The settings file `config.json` and the logs `app.log`, `messages.log` are all created next to the exe. If you use local models, the downloaded engine and models also go into the `llama` and `models` folders there (a single model is several GB, so remember them when you move or delete the program).

<https://github.com/GoneTone/wizard101-chat-translator/releases/latest>

**Updating**: click the update banner on the overlay (or check for updates in the *About* tab of the settings window) to download the new version inside the software; restart when the download is done to start using it. Your existing `config.json` is used as it is, so the provider, API key and other settings never have to be entered again. If the in-app update fails, update by hand: close the software (click the ✕ at the top-right of the overlay's title bar), then download the new `Wizard101ChatTranslator.exe` and overwrite the old one in the same folder.

**Anti-virus false positives**: this software reads the game's chat memory (by hooking into the game process) and listens for a global hotkey. That behavior pattern resembles some malware, so anti-virus programs may flag it or delete/quarantine it outright. This is a false positive; assess the risk yourself and add the program to your anti-virus allowlist.

**Administrator privileges**: normally not required (when the game starts with normal privileges). Only when Wizard101 itself runs **as administrator** must this software also run as administrator (hooking into a process requires equal or higher privileges). If privileges are insufficient, the overlay shows an "⚠  Access denied" banner: close the software, right-click it, choose *Run as administrator*, and start it again.

## How to Use

1. Double-click the exe:
   - When the **translation provider is not set up yet** (first launch, or `config.json` is missing the model, the API key or the self-hosted server URL) a **setup wizard** appears: step 1 picks the UI language, step 2 creates your first translation service, fills in the API key and tests the connection (for a local model it first downloads the engine, then picks a model that suits this computer to download), step 3 picks the target language, the hotkey and whether the translation input box pops up automatically. Once saved, the main flow starts automatically.
   - Once the provider is set up, every later launch goes straight to the main flow — no wizard. The UI language can still be changed at any time in the settings window (gear ⚙); saving applies it immediately, with no restart.
   - Only one copy runs at a time: double-clicking the exe while it is already running brings up the existing window.
2. Start Wizard101 and **log in, all the way into the game world** — only then can the overlay read chat.
3. A chat message appears → the overlay shows **the original plus the translation** in your target language (newest at the bottom, scroll up for history; by default nothing fades away on a timer, and at most 200 messages are kept with the oldest dropped beyond that; both can be changed on the *Advanced* tab of the settings).
   - **Movable and resizable**: drag the title bar at the top to move it, drag any edge or corner to resize (there is also a grip in the bottom-right corner; the ⛶ / ⚙ / ─ / ✕ buttons on the title bar stay buttons and do not start a resize). Position and size are saved automatically.
   - **Selectable and copyable**: press and drag the left mouse button over the messages to select text, across several messages if you want; dragging past the top or bottom edge of the message area auto-scrolls, so you can reach content that is off-screen. Then press `Ctrl+C`, or right-click the selection and choose *Copy*. Copied text has **a blank line between messages**.
   - Note: the window is not click-through — clicks on the area it covers do not reach the game.
4. To say something: open the chat input box in the game → the translation input box appears on its own, right below the game's chat box (above it when there is no room below) and just as wide, down to a minimum width (re-aligned every time the chat box opens) → type your message (in any language) → Enter → the software switches back to the game and **types the translated English into the chat box character by character** → check it yourself, then press Enter to send.
   - If you closed the translation input box, or turned the automatic popup off in the settings, press `Ctrl+Space` (the default) to bring it up; it opens under the game's chat box when that is open, otherwise at the mouse cursor. The hotkey only fires while the game window is in the foreground, so it never triggers in other apps.
   - A translation longer than the game chat box's 80-character limit is not typed: the translation input box shows the count and keeps your text so you can trim it or split it up and resend.
   - If the game closes its chat box while you are still typing, the translation input box hides with it but keeps the unsent text and restores it the next time it opens; only closing it yourself with Esc or ✕ discards the text.
   - Characters dropped, or typed too fast, while the translation goes into the game → open the settings window (⚙) and raise *Typing delay (s)* on the *Advanced* tab.
   - Keep the cursor in the game's chat input box while it types. If you switch to another window, typing stops right there; the rest is never typed into the other window.
5. To paste into the game: the game does not accept `Ctrl+V`, so with the game window in the foreground the software takes over `Ctrl+V` and **types the clipboard text character by character** instead (at the same typing delay). It works in any text field of the game, not just the chat box; while the game's chat input box is open, line breaks are typed as spaces so a multi-line clipboard does not send the message halfway through, elsewhere they are typed as Enter. `Ctrl+V` in any other window is untouched. It can be turned off in the settings.
6. To read text on screen (NPC dialogue, quest books, item descriptions…): press the region hotkey (`Ctrl+Shift+Space` by default) or click the region button (⛶) on the overlay's title bar → the screen freezes and dims → drag a rectangle around the text → a translation card appears next to the selection.
   - The frame stays on screen: drag inside it to move it or drag an edge to resize it, and the new area is translated again.
   - The card shows the recognized text above the translation for comparison; text can be highlighted and copied with `Ctrl+C` or the right-click menu. Click the card or its ✕ to dismiss it.
   - The text is read by built-in offline text recognition and then translated by the AI you configured; the screen never leaves your computer.
7. To change settings (provider, API key, target language, hotkey, glossary, …), click the gear (⚙) on the overlay's title bar to open the settings window; saving applies immediately, with no restart.
8. To quit, click the ✕ at the top-right of the overlay's title bar (it unhooks from the game before exiting).
9. The software checks GitHub for a new version at every launch and every hour after that; if there is one, a blue banner is added to the overlay (click the banner to see what's new and update from inside the software, click the ✕ on its right to dismiss it for this session). The *About* tab of the settings window also offers a manual update check, project links, and the folder where the logs live.

## Launching Multiple Accounts

Add your own accounts in the settings window once, and the software logs each of them in and opens the game directly, without going through the official launcher — several accounts with one click.

- **Launching**: while the overlay is waiting for the game, a button appears in the middle of it; the ▶ on the title bar works at any time. Both open a window listing your accounts: tick several and launch them together, or launch one with the button next to it. An account that is already running is skipped, whoever started it. Once every account has launched, the window closes itself (this can be turned off in the settings); if one fails, it stays open so you can read the error.
- **Game install location**: the official and Steam installs are found automatically; if yours is not, pick the game folder in the settings window.
- **Passwords**: stored in `config.json`, encrypted with Windows DPAPI, so only the same Windows user on the same computer can decrypt them — copied to another computer or Windows user, they have to be entered again. Passwords are never written to the logs.
- **Adding an account**: only the account name and password are needed. Saving signs in once to verify them and automatically detects whether it is an official or a Steam account; a wrong account name or password, or a failed connection, blocks saving. If the account is in a game, verifying may disconnect it; when the game is running on this computer, you are asked first.
- **Steam accounts**: the Steam client must be running and logged into the Steam account the game account is bound to. Either kind of account can be launched with whichever copy of the game you have installed, whether it came from the official site or from Steam.
- **Game updates**: before signing in, the software checks the game install it will use. An install from the official site is updated automatically and then launched; a Steam install is only checked, and if it is not the latest version those accounts are not launched — update it in Steam first. If the check cannot run, accounts on that install are not launched and the error is shown.

## Features

- **Understand what people are saying**: every line of chat is translated into your language in real time, with the original kept above it; it keeps up even when messages flood in
- **Speak in your own language**: open the game's chat input box and the translation input box appears on its own; type, press Enter, and the English translation is typed into the chat box — whether to send it is up to you
- **Paste text into the game**: the game itself cannot paste text, so `Ctrl+V` with the game in the foreground types the clipboard for you, in any text field
- **No misread characters, no missed messages**: the game's chat content is read directly rather than recognized off the screen, and both other people's lines and your own are covered
- **Multiple game clients are covered**: with several clients running at once, the translation window follows whichever game client is in the foreground; speaking and pasting go to the client you are currently using
- **Open several accounts with one click**: save your own accounts once and the ones you tick are logged straight into the game, skipping the official launcher; accounts already running are skipped
- **Tabs in sync with the game**: the translation window's tabs mirror the game's chat tabs, with names and unread counts shown just as in the game
- **On-screen text, translated too**: press a hotkey or a title-bar button and drag a box around NPC dialogue, quest books, item descriptions or anything else — the screen freezes while you aim; the translation sits next to the selection with the recognized text shown for comparison, and it can be highlighted and copied
- **You choose the language to translate into**: write the language name yourself (`繁體中文（台灣）`, `日本語`, `Español`, …); the language other people use is detected by the AI automatically
- **Pick the AI you want**: OpenAI, Claude, Gemini, your own OpenAI-compatible service, or a local model running on your own PC — set up as many named services as you like and switch between them anytime, with incoming chat, outgoing chat and area translation each free to use a different one
- **Run a model on your own PC**: no extra software to install — when you ask, the program downloads llama.cpp (the official prebuilt build) from GitHub and the models you pick from Hugging Face, choosing from a recommended list or searching Hugging Face for other GGUF models. Each model is rated for compatibility from this computer's free VRAM and RAM (the estimate is higher when the game is not running); you can have models loaded as soon as this app starts, or unloaded after a period of idle time to give the memory back to the game, and the first-run wizard can set one up for you. Files go into the `llama` and `models` folders beside the program. Translation then runs on your own GPU or CPU, so speed and quality depend on your hardware and the model
- **Names translated your way**: build glossaries that pin down how place names, monsters, spells or friends' nicknames are translated — keep several and switch anytime; only the terms a line actually uses go to the AI, for incoming chat, outgoing chat, system messages and area translation alike. Export a glossary to a file to share it with friends, or import theirs. A glossary can also pull in a built-in glossary (off by default). The built-in Simplified Chinese one uses the names from Subata's Simplified Chinese translation pack, so translations match what players using the pack see in game
- **System messages, if you want them**: loot, XP, level-up broadcasts and the like are hidden by default — turn them on in the settings and they are shown and translated
- **Arrange the window once and forget it**: drag to move, resize from an edge or corner, dial the opacity down, shrink it to a small bubble that shows the unread count when you are not reading it; position and size are remembered and it comes back in the same place next time
- **Copy anything worth keeping**: drag over the messages to select text, across several messages, then `Ctrl+C` or right-click to copy
- **Settings can be changed at any time**: a wizard walks you through the first launch; after that click the gear (⚙), and saving takes effect immediately with no restart
- **Survives a forced kill or a crash**: a normal exit unhooks itself; if it is force-killed, the next launch clears the leftovers before hooking in again, with no need to restart the game
- **Multi-language UI, automatic update check**: the first launch picks the UI language from your Windows system language; new versions are announced on the overlay

## Troubleshooting

- **The "Access denied" banner**: the game is running as administrator, so the software cannot hook into it. Close the software and start it as administrator (from source, open the terminal as administrator).
- **The "Game version not supported" banner**: the software finds the chat control through fixed memory patterns, and a game update can invalidate them. First update **both the game and this software** to the latest version; if both are already up to date and the banner is still there, the software has not caught up with this game version yet and you have to wait for a new release (the *About* tab of the settings window has an update check). While the banner is up the software keeps retrying and may briefly hook into the game, but it undoes every attempt before the next one, so nothing is left behind in the game.
- **Status stuck at "Connecting to game…", or "Game not ready or disconnected"**: make sure the game is running and that you are logged in, all the way into the game world.
- **Characters dropped while the translation is typed in**: raise *Typing delay (s)* on the *Advanced* tab of the settings window (⚙), and do not switch windows while it types (typing stops as soon as the game leaves the foreground).
- **Translations are often off, especially short replies, slang or typos**: this is mostly a limit of the model itself. Most providers offer models in different sizes, small and cheap or large and more accurate; switching to a larger model helps the most, at the cost of a higher price per translation and slower replies (a larger local model needs more video memory and runs slower). To avoid paying more across the board, use a larger model for outgoing messages only: you usually send far fewer messages than you receive, so the extra cost stays small, and those are the ones you least want mistranslated.
- **Local model translations are slow**: check the model's compatibility rating in the settings window; if it is not the top rating, switch to a smaller version or model. The game uses video memory too, so the rating is only accurate while the game is running.
- **The local model engine is blocked by antivirus**: like this software it can be falsely flagged; add the `llama` folder in the program folder to your antivirus allowlist, then reinstall the engine from the settings window.

## Screenshots

The overlay over the running game — every chat line keeps its original above the translation:

![The overlay showing a translated conversation over the running game](docs/images/1.png)

Open the game's chat box and the translation input box comes up on its own; type in any language:

![The translation input box with a message typed into it](docs/images/2.png)

The English translation is typed into the game's chat box character by character — pressing Enter to send is up to you:

![The game's chat box with the English translation typed into it](docs/images/3.png)

Drag a box around any text on screen — NPC dialogue, quest books, item descriptions — and the translation card appears right by the selection, with the recognized text above it for comparison:

![A box drawn around an in-game tip, with the translation card next to it](docs/images/4.png)

Everything is changed in the settings window, and saving applies it right away — interface language, the language messages are translated into, hotkeys and more:

![The basic page of the settings window](docs/images/5.png)

Set up as many translation services as you like — OpenAI, Claude, Gemini, your own OpenAI-compatible server or a local model on your PC — pick one as the default, or give each feature its own:

![The services page of the settings window, listing several translation services](docs/images/6.png)

Save each account once — adding one signs in to verify it and detects whether it is an official or a Steam account, and accounts already in a game are marked:

![The game accounts page of the settings window, listing several official and Steam accounts](docs/images/7.png)

Tick the accounts you want and launch them together — the game is checked for updates first, each account shows whether it is signing in, has launched or why it failed, and accounts already in a game are skipped:

![The account launch window, with some accounts launched and others signing in](docs/images/8.png)

## Known Limitations

- The game's chat whitelist: English words that are not on the whitelist may be filtered by the game itself, which no translation software can get around.
- Translations do not appear instantly: the game is checked for new chat every 0.1 seconds, and a line is only shown once the translation service answers — how long that takes depends mostly on the provider and model you picked.
- Player chat is never cached; every line is really sent for translation (so every line costs an API call; local models cost nothing). Two reasons: players hardly ever repeat themselves word for word, so a cache would almost never hit; and every translation carries the preceding lines as context, which means the same sentence can call for a different translation in a different conversation — forcing an old one on it would get it wrong. Only system messages, whose phrasing is fixed, are cached.
- It depends on memory patterns: registers and stack sizes are worked out from the game code when hooking, so an update that only shuffles those keeps working, but one that changes the instruction shape or the offsets invalidates the patterns (a pattern is no longer found or does not fit when hooking, or the hook installs but never fires), and it only works again once a new release of this project updates them. Both cases show the "⚠  Game version not supported" banner in the overlay, which is distinct from "the game is not running".
- Hooking into the game and the global hotkey only need the same elevation when the game itself runs as administrator (integrity levels have to match); otherwise nothing special is required. When privileges are insufficient the banner spells out the fix.

## Development

The rest of this file covers working from source: development, debugging and packaging.

### Prerequisites

- Windows
- [rustup](https://rustup.rs/) — the Rust version is pinned by `rust-toolchain.toml`; run `rustup toolchain install` once in the repository to install that version and its components (the same command CI uses), so local and CI environments agree

### Install

`cargo build` — downloads the dependencies and builds a debug binary.

### Running from source

1. Start Wizard101 and log in, all the way into the game world.
2. `cargo run` — the first run goes through the setup wizard (see [How to Use](#how-to-use)); the settings are written to `config.json` in the repository root, which is not version-controlled.
3. It works exactly as described in [How to Use](#how-to-use); when a banner shows up, see [Troubleshooting](#troubleshooting).

> The patterns only pin down the instruction shape and the offsets; registers, the push count and the stack displacement are derived from the matched bytes when hooking, and the stubs live in memory allocated near the game module at that time. When a game update changes the instruction shape or the offsets (`app.log` records the pattern that failed to match, or `does not fit this game build` with the failed check and the matched bytes), update the patterns in `src/reader/hook/`: `ANCHOR_PATTERN` in `add_line.rs` for the chat hook, `ROOT_WINDOW_PATTERN` in `root_window.rs` for the root window hook (input-box detection and tab state).

### Checks

```
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

On pushes to `master` and pull requests against it, CI (`.github/workflows/ci.yml`) runs these checks on a Windows runner, plus the release-build checks.

### Packaging (exe)

```
cargo build --release
```

The result is `target\release\Wizard101ChatTranslator.exe`, a single windowed exe with no console window. That exe is all you need to distribute — `config.json`, `app.log` and `messages.log` are created next to it on the user's first run, and the `llama` and `models` folders appear only once local models are used (see [Download](#download)).

### Logs

Both logs are split per launch, keep the last 7 days only, and start every line with a UTC+0 timestamp:

- `app.log`: diagnostic output (hooking, translation requests, settings changes, exceptions, …). When running from source (`cargo run`) it goes to the terminal (stderr) instead of a file; `messages.log` is written as usual.
- `messages.log`: the **raw** chat the reader saw, with no cleanup or filtering (one entry each time the game adds a line to a chat tab: the original text including markup and system messages, tagged with which game client and chat tab it came from and whether it was translated or skipped; only the `[WARN]` / `[ERRO]` / `[DBGM]`-style debug lines the game itself pushes into the chat control are left out). Attach this one for missed or duplicated translations.

## Icon

The program icon is adapted from the Wizard101 game icon with a "文A" translation badge in the top-right corner; the exe (`assets/icon.ico`) and every window use the same artwork. The base artwork is copyright KingsIsle Entertainment; this project is not affiliated with them.
