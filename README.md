# PUBG-MatchLog

**English** · [**Русский**](README.ru.md)

A portable Windows utility (Rust + WebView2) — an external visual reader and match analyzer for the **PUBG: Battlegrounds (PC)** graphical killfeed captured from a selected monitor or local video recordings. Displays a scrollable **Match Log**, **Enemies Alive** counter, **Team Cards (Solo / Duo / Squad)**, and **local JSON match analytics**.

> **Important: this is not a cheat.**
> `PUBG-MatchLog` is an independent visual analyzer for screen images and local video recordings. It **does not search for or track game processes or windows, does not read process memory, does not inject hooks, does not intercept network traffic, does not modify game files, and does not emulate input**. It processes only the visible pixels of a chosen display or local video file using standard Windows screen capture APIs and `ffmpeg`.
>
> **Natural limitations:**
> - Killfeed information is inherently **incomplete** due to PUBG's game mechanics and map event visibility range;
> - Computer vision and OCR **can make mistakes** (especially on compressed streams, bright/busy backgrounds, or long/complex nicknames);
> - Recognition has been primarily **tested on the English PUBG client interface** (`ALIVE`, `KILLED`). Russian HUD counters (`В ЖИВЫХ`, `УБИТО`) are also supported when the Windows `ru` OCR language pack is installed, while the English game interface is the main tested target.

## Download

[![release](https://img.shields.io/github/v/release/numbereleven-a/PUBG-MatchLog)](https://github.com/numbereleven-a/PUBG-MatchLog/releases/latest) [![downloads](https://img.shields.io/github/downloads/numbereleven-a/PUBG-MatchLog/total)](https://github.com/numbereleven-a/PUBG-MatchLog/releases)

**[Download for Windows x64](https://github.com/numbereleven-a/PUBG-MatchLog/releases/latest)** · [Installation & Updating](#installation--updating) · [Nicknames & Alerts](#nicknames--alerts)

![PUBG-MatchLog interface](docs/screenshot.jpg)

## Use Cases

- **VOD & local match review** — analyze `.mp4` and other video files directly via `ffmpeg` at `1× / 2× / Max` speed with seeking, reconstructed event chronology, and JSON match exports.
- **Tournaments & livestreams (Twitch, YouTube, Kick)** — run a second-monitor summary of teams, kills, knocks, and feed events for viewers, analysts, streamers, and casters.
- **Local archive & statistics** — automatically or manually save parsed matches as JSON grouped by date, with charts, lobby weapon meta, frequent teammates, and head-to-head (H2H) opponent history.

## Features

- **Two independent sources with no game/process attachment:**
  - **Monitor (`Monitor 1 / 2 / ...`)** — analyzes the visible image on any selected display (for example, a fullscreen Twitch/YouTube stream or video player) with pause and reset controls/hotkeys;
  - **Local Video (`Video...`)** — decodes local video files directly via `ffmpeg.exe` with start-time seeking, pause, stop, and `1× / 2× / Max` playback speed.
- **Killfeed text recognition (PP-OCRv5 Mobile EN + Windows OCR):**
  - By default, killfeed nicknames are recognized locally on a single CPU thread by the embedded **PP-OCRv5 Mobile EN** model (`onnxruntime.dll` is bundled in the release ZIP);
  - Turning PP-OCR off in **Settings → Capture & OCR** (or if `onnxruntime.dll` / Microsoft Visual C++ Redistributable x64 is missing) switches cleanly to **Windows OCR** without losing match history.
- **Match Log feed** — scrollable event timeline (knocks, kills, finishes, headshots, bluezone, vehicles, etc.) with **All / Only Mine / Team Events / Knocks / Kills** filters and two display formats:
  - **Icons** — modern graphical PUBG killfeed (official weapon and status silhouettes);
  - **Text** — classic text feed (`knocked out`, `killed`, `finally killed`, `headshot`, weapon name).
- **Reset Log** clears the visible feed and team cards. A team returns on its next event, even when only the attacker's team badge is readable. Resetting the feed keeps the scoreboard totals. Its card counts kills and knocks since the reset and keeps player status from the entire match. Use **New Match** to start a separate match.
- **New Match** and **Reset Log** require a confirmation click within 1–6 seconds by default (configurable in Settings).
- **Watchlist alerts** — list comma-separated nicknames in Settings to receive notifications when they appear in the killfeed (clan tag and letter case are ignored), with configurable per-match alert cap (`0` = unlimited), repeat interval, and prominent alert toggle.
- **Knocks scoreboard** — **Knocked · last seen** tracks active knocks with a configurable auto-clear timeout (`45s / 60s / 90s / 100s / ∞`, default `45s`), while **Total knocks** counts every confirmed knock in the match (including repeat knocks). In **Feed & Teams Only** mode, the **Scoreboard** toggle controls KPI strip visibility.
- **Enemies Alive card** — subtracts known living members of your squad from the HUD `ALIVE` counter (an upper bound if your squad roster is only partially known).
  - Filtering works at any `ALIVE` count once your squad is known and team cards contain more enemies than the counter allows (for example, with `10 ALIVE` and 2 own players alive, seeing 8 distinct enemies in fresh activity identifies the remaining lobby).
  - If an enemy knocks someone on your squad, 3 matching readings of the team badges and knock icon confirm that opposing team even if the attacker's nickname is unreadable (shown as `?` without misattributing it to a specific player). An active knock timer keeps running if a change in `ALIVE` makes the player's status uncertain.
  - Match Log and Alive use the same first sighting time. When OCR recovers a name, the confirmed team number carries over. With several opponents left, deaths that fully explain a drop in `ALIVE` preserve sightings of other players. An unexplained count change starts a new observation window and keeps the match history intact.
  - The **Alive** filter orders pinned teams first, followed by confirmed enemies and `?` candidates (candidates with known living nicknames rank higher). When `1` enemy remains, activity since the current `ALIVE` count and knocks on your squad after the last enemy death are both respected, and conflicting readings keep candidates visible. Filtered-out teams remain viewable under **All → Excluded**; estimates never add deaths to the log or archive.
- **Inventory kill counter (`KILLED`)** — open your inventory for a few seconds; after two matching readings while `ALIVE` is visible, the screen value is shown next to the Match ID (stored separately from killfeed kills without altering archives).
- **Lobby detection** — during monitor capture and video playback, after two consecutive lobby toolbar detections without `ALIVE`, a **Lobby · End match?** prompt appears next to the Match ID to finalize and archive the match cleanly.
- **Team Cards (Solo / Duo / Squad)** — automatic grouping by team badge number with strict slot caps (`1` in Solo, `≤ 2` in Duo, `≤ 4` in Squad):
  - per-player status: alive, knocked (with a live seconds timer and configurable auto-clear, default `45s`), dead, or recalled via blue chip;
  - slot profiles using multi-frame OCR consensus, nickname voting, and typo unification across cards, Match Log, and archive;
  - team badge colors sampled directly from the in-game badge and persisted across feed, cards, and archive;
  - sorting by Kills, Recent activity, or Team Number (pinned teams stay on top; active/partial/mixed teams rank above uncertain and wiped/excluded teams; ties break by lower team number);
  - displays each player's latest firearm (preferring guns over throwables/consumables);
  - auto-detection of your nickname and squad from bottom HUD areas plus optional manual nickname;
  - pinning (`📌`) for any team or individual nickname, wipe-credit anti-resurrection guard, and multi-stage event deduplication.
- **Visible `Match ID`, false-reset protection & pulse alerts:**
  - `Match ID` is pinned in the **Match Log** header (or **Team Cards** header in Teams-only layout), including in **Feed & Teams Only** mode;
  - **Hamming-distance guard:** a 1–2 character OCR change in the 6-character `Match ID` is ignored unless backed by a boundary signal (a confirmed `+5` jump in `ALIVE` or repeated lobby detection); two consistent reads of a new ID are required to transition;
  - **Manual (default) / Auto reset mode:** in Manual mode, a customizable pulsing `↻ New Match #xxxxxx?` button (with dismiss `✕`) appears instead of wiping data automatically;
  - **Pulse customization:** enable/disable, cycle speed (`600–3000 ms`), duration (`∞` or `15–120 s`), glow brightness (`20–100%`), and live preview in Settings;
  - automatic crash/restart recovery from `session_state.json` when returning to the same `Match ID`.
- **Local JSON match archive & Analytics tab:**
  - saves per-match killfeed JSON files into `YYYY-MM-DD/<match_id>.json` inside your chosen archive folder;
  - **Analytics** tab (`⚔ Match | 📊 Analytics`) with period and mode filters (`Solo / Duo / Squad`): KPI summary, kill/knock trends, daily breakdown, personal weapon stats and lobby meta, frequent teammates, recurring opponents (H2H), and match history inspector.
- **Global hotkeys** — dedicated **⌨ Hotkeys** tab in Settings (standard Win32 `RegisterHotKey`, supporting modifier combinations plus standalone `F1–F24` and `Numpad`), 12 bindable actions:
  - **Filters & sorting:** cycle feed filter (`Ctrl+Alt+F`), cycle team sort (`Ctrl+Alt+S`), toggle hide wiped teams;
  - **View & window:** toggle Feed & Teams Only (`Ctrl+Alt+H`), switch Match/Analytics tab, toggle compact mode, toggle Always on Top, cycle feed format (`Icons ↔ Text`), cycle layout (`Both → Teams → Feed`);
  - **Capture & match:** toggle pause, save match to archive, reset match.
- **Flexible layout & independent panel sizing:**
  - **Feed & Teams Only** mode hides the header and top controls;
  - independent density presets (**Minimal / Standard / Large**) for Match Log and Team Cards;
  - global UI scale (`85%–125%`), compact KPI toggle, layout (`Both / Teams / Feed`), Always on Top, capture rate (`2 / 4 / 6 FPS`), `16:9` letterbox compensation for `16:10` / `21:9` monitors, and live ROI preview.

Default settings use the English interface, text feed format, team sorting by kills, **PP-OCRv5 Mobile EN** for killfeed nicknames, `45s` knock auto-clear timeout, Manual Match ID reset mode, and startup release update checks.

## Nicknames & Alerts

Open **Settings → Nicknames & Alerts**. On startup, three UTF-8 files with commented examples are created next to the executable (one nickname per line). Edits reload automatically after saving, or manually via **Reload**.

| File | Purpose |
|---|---|
| `nicknames.txt` | Spelling dictionary applied to the live feed, team cards, match viewer, and H2H statistics. |
| `teammates.txt` | Spelling hints applied only to players already observed on your own squad (never assigns team membership). |
| `watchlist.txt` | Extends the in-app watchlist field (case and clan tag ignored; alert caps apply across both sources). |

In `nicknames.txt` and `teammates.txt`, you can define OCR aliases such as `CedarFox = CedarF0x, CcdarFox` (canonical spelling on the left). Exact entries take precedence, ambiguous mappings are skipped, and dictionaries never invent players or change team numbers.

### Importing from PUBG

1. Enter a Steam PUBG player name and choose a 1–14 day range. Obtain a personal key on the [PUBG Developer Portal](https://developer.pubg.com/). Paste it for a one-off lookup, or leave the field empty to use a selected key file or the `PUBG_API_KEY` environment variable.
2. Click **Check matches**. The app queries the [PUBG API](https://documentation.pubg.com/en/getting-started.html) for recent match history and participant rosters; all lists, archives, and frames stay local.
3. Review the count of new names and click **Add to dictionary** to append them to `nicknames.txt` while preserving comments and manual edits.

**Compare with local archive** measures what share of card nicknames appear in the corresponding match roster before and after applying your current dictionary (imported names are not added until confirmed).

### Hourly Auto-Sync

1. In **Settings → Nicknames & Alerts**, enter your Steam PUBG nickname.
2. Click **Choose key file…** and select a UTF-8 text file containing only your API key (without quotes or `Bearer`). Keep the key file outside the app folder; only its file path is saved in settings. Alternatively, use `PUBG_API_KEY`.
3. Enable **Sync names every hour** (off by default). While open, the app checks the last 14 days once per hour and keeps up to 10,000 most recently seen unique names in `nicknames.auto.json` (manual `nicknames.txt` entries always take priority and do not count toward the cap).

### Checking Recognition (ROI Preview)

Open **Settings → Capture & OCR** and click **Capture ROI preview now** to inspect the captured top-right frame alongside raw OCR outputs and parsed row/counter results without affecting the active match. In the lobby, look for **Lobby toolbar detected in this frame** above the preview table.

## Technical Overview

### Architecture & Stack
- **Native x64 Rust binary** (`tao` + `wry` WebView2); the frontend (`ui/index.html`) is embedded at compile time (`include_bytes!`) and served via the local `pubgassets` custom protocol.
- **Threading model:** UI thread (`tao` + WebView2) communicates via IPC with a dedicated worker thread (`THREAD_PRIORITY_BELOW_NORMAL`, `WinRT MTA`, `PER_MONITOR_AWARE_V2`), a global hotkey thread (`RegisterHotKey`), and background file dialog threads. Closing the window flushes `session_state.json` and the match archive synchronously.
- **Screen & video capture (`src/capture.rs`):**
  - Primary monitor path: **DXGI Desktop Duplication (`IDXGIOutputDuplication`)** across all GPU adapters (including iGPU + dGPU laptops), copying only compact ROI rectangles via `CopySubresourceRegion` with exponential retry backoff (`2 → 5 → 15 → 30 → 60 s`);
  - Fallback monitor path: **GDI `BitBlt`** where DXGI is unavailable;
  - Local video decoding via external `ffmpeg` (`rawvideo rgb24`) with scaling and ROI cropping;
  - Proportional ROI scaling for `1080p` / `1440p (2K)` / `2160p (4K)` plus `16:9` letterbox compensation for `16:10` and `21:9` displays.
- **Killfeed & HUD recognition (`src/parser.rs`, `src/icons.rs`, `src/ocr.rs`, `src/ppocr.rs`):**
  - **Team badge auto-localization** (`16..22 × 14..16 px`, up to 8 rows, RGB edge-contrast detector for bright and dark badges on bright backgrounds, vertical NMS, and attacker fallback bounds when a left badge is missed);
  - **Badge fill subtraction + `5×10` digit normalization + 2D-shift NCC + `0 ↔ 8` topology disambiguation** for team numbers (including Solo `#100`), status icons (`Kill X`, `DBNO`, `Headshot`), and **78 weapon/cause silhouettes** (up to `86 px` wide);
  - **PP-OCRv5 Mobile EN (`src/ppocr.rs`):** embedded ONNX recognition model for killfeed nicknames (single-threaded local CPU inference via `onnxruntime.dll` with dynamic strip width and automatic fallback to WinRT OCR on error or missing DLL);
  - **WinRT OCR (`Windows.Media.Ocr`)** fully in-memory: condensed-font rescaling (`4.5× × 2.8×`), contrast fallback (`3.4× × 3.0×`) for compressed streams, clan-tag cleanup, hybrid `ALIVE` / `В ЖИВЫХ` reading, `Match ID` below the minimap, bottom-left squad HUD, inventory `KILLED` counter, and lobby toolbar icon detection.
- **Dictionaries & PUBG API (`src/nicknames.rs`, `src/pubg.rs`):** exact, manual alias, optical-shape, and OCR-weighted fuzzy indexes rebuilt on file change and applied only to display copies; on-demand PUBG API fetches run via WinHTTP on a worker thread.
- **Tracker, deduplication & storage (`src/tracker.rs`, `src/match_store.rs`, `src/debug_log.rs`):**
  - Multi-frame OCR caches matching clean readings after two frames. Conflicting weapon readings trigger further checks. Correcting a zone death requires two matching readings of the attacker, team, weapon and victim. Cached copies do not count.
  - team slot profiles (`#N`) with multi-event nickname voting, character consensus, pixel-width matching, clan-tag awareness, and live knock timeout expiration;
  - Hamming-distance `Match ID` guard, persistent-row deduplication (`last_seen_ms`), 45s repeat-death filter, and wipe-credit anti-resurrection guard;
  - atomic JSON writes for `settings.json`, `session_state.json`, and archives (with local PC timestamps, late Match ID file migration, and disk-error backup queue);
  - session logs in `logs/session_YYYYMMDD_HHMMSS_p<pid>.log` (UTF-8 with BOM, local PC time, keeps last 20 sessions).

### Building from Source

Requires Rust `stable` (`x86_64-pc-windows-msvc` or `x86_64-pc-windows-gnu`).

The ONNX model in `models/` is embedded into the executable at build time. For PP-OCRv5, place `onnxruntime.dll` from `runtimes/win-x64/native/` of [Microsoft.ML.OnnxRuntime 1.24.2](https://www.nuget.org/packages/Microsoft.ML.OnnxRuntime/1.24.2) next to `pubg-matchlog.exe` (already included in the release ZIP). `--bench-video` respects your saved OCR engine setting.

```powershell
# Run unit tests (Rust + UI Alive projection)
cargo test
node tests/alive.test.cjs

# Release build
cargo build --release

# Headless benchmark on a local video (requires ffmpeg.exe in PATH or next to exe; optional --nicknames-dir <dir>)
.\target\release\pubg-matchlog.exe --bench-video sample_1080p.mp4 --fps 4 --team-size 2 --debug-log
```

## Minimum Requirements & Resource Usage

| Component | Minimum | Recommended |
|---|---|---|
| **OS** | Windows 10 (1903+) / Windows 11 x64 | Windows 10 / 11 x64 |
| **Windows Components** | Microsoft Edge WebView2 Runtime + `en-US` OCR language pack (optional `ru` for Russian `В ЖИВЫХ`); Microsoft Visual C++ Redistributable x64 for PP-OCRv5 | Pre-installed on Windows 10/11 |
| **CPU** | 4 cores / 8 threads (capture/OCR worker runs at `BELOW_NORMAL` priority) | Usage depends on chosen OCR engine, FPS, and killfeed activity |
| **RAM** | 512 MB free RAM | Depends on chosen OCR engine and WebView2 runtime processes |
| **GPU** | Any DirectX 11 (DXGI) or GDI capable GPU | **~0%** GPU load (copies compact ROI regions only) |
| **Disk** | 50 MB for the app and OCR library (+ ~20–80 KB per archived match JSON) | — |

## Recommended Source & Video Settings

- **Source resolution:** `1920×1080`, `2560×1440` (2K), `3840×2160` (4K), or other fullscreen `16:9` sources (`16:9` letterbox compensation is built in for `16:10` and `21:9` displays).
- **Killfeed:** standard graphical PUBG killfeed with team numbers enabled (Streamer Mode off).
- **Game HUD language:** primarily **tested on the English PUBG interface** (`ALIVE`, `KILLED`). Russian HUD counters (`В ЖИВЫХ`, `УБИТО`) are also supported when the Windows `ru` OCR pack is installed; killfeed icons, team badges, and `Match ID` parsing are language-independent.
- **Local videos:** `Video...` and `--bench-video` require `ffmpeg.exe` next to the executable, on `PATH`, or pointed to by `FFMPEG_PATH`.

## Installation & Updating

1. Download the Windows x64 ZIP from the [latest release](https://github.com/numbereleven-a/PUBG-MatchLog/releases/latest) and extract it to a writable folder.
2. Run `pubg-matchlog.exe`, pick a monitor and mode (`Solo / Duo / Squad`), and verify alignment in **Settings → Capture & OCR**. Neither a PUBG API key nor FFmpeg is required for monitor capture.
3. For local video playback, install FFmpeg separately (not bundled in the ZIP) or place `ffmpeg.exe` next to `pubg-matchlog.exe`.

**To update**, close the app and extract the new ZIP over your existing folder. Your `settings.json`, match archive, and nickname lists are not in the ZIP and remain untouched.

## Assets & Legal Notice

Icon & dictionary reference: [pubg.army/objects](https://www.pubg.army/objects) (official PNG assets & dictionaries: [pubg/api-assets](https://github.com/pubg/api-assets)).

Contents of `assets/`:
- `assets/icons/killfeed/` — 20 killfeed event icons (`DBNO`, `Headshot`, `Headshot_DBNO`, `Death`, `Bluezone`, `Vehicle`, etc.);
- `assets/icons/weapons/` — 67 monochrome weapon silhouettes (`main/`, `handgun/`, `melee/`, `throwable/`);
- `assets/templates/` — digit (`0–9`) and status icon calibration templates;
- `assets/dictionaries/` — official item and damage-causer dictionaries (`itemId.json`, `damageCauserName.json`).

All game icons, silhouettes, and trademarks belong to **KRAFTON, Inc.** and are used under the **PUBG Developer Terms of Use / Player-created Content** guidelines (they are not covered by GPLv3). This project is an independent community utility and is not affiliated with KRAFTON, Inc.

## License

Original source code is licensed under the **GNU General Public License v3.0 (`GPL-3.0-only`)** — see [LICENSE](LICENSE). Details on third-party libraries and game asset rights are listed in [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).

## ☕ Support Development

If you find PUBG-MatchLog useful, you can support ongoing development:

- **Boosty** — [boosty.to/numbereleven](https://boosty.to/numbereleven)
- **Telegram Wallet** — USDT on the TON (The Open Network) network (minimum donation `0.01 USDT`).

![TON wallet QR code](assets/TON.png)

~~~
UQCPR4mSZ_FgQ54Ng-0pHg8ZuBA3OtPQFccw9CKCyFGWBPFU
~~~

Thank you for your support!
