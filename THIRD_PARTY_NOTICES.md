# Third-Party Notices & Asset Attribution

## Project License Scope

All original source code, UI templates, tests, default list templates, app icons (`assets/app.rc`, `assets/app_icon.*`, `assets/TON.png`), and documentation of **PUBG-MatchLog** (`src/`, `ui/`, `tests/`, `defaults/`, `build.rs`, `README.md`, `README.ru.md`) are licensed under the **GNU General Public License v3.0** (`GPL-3.0-only`), Copyright © 2026 `numbereleven-a`. See [LICENSE](LICENSE) for full terms.

---

## PUBG Game Assets (`assets/`)

The icons and dictionaries under `assets/icons/` and `assets/dictionaries/` originate from the official [pubg/api-assets](https://github.com/pubg/api-assets) repository, and `assets/templates/` contains calibration templates extracted from PUBG killfeed HUD glyphs.

- These game assets are **not** covered by the GNU GPLv3 license of the project's source code.
- All rights to PUBG: BATTLEGROUNDS, weapon/killfeed silhouettes, and game trademarks belong to **KRAFTON, Inc.**
- Usage is governed by the [PUBG Developer Portal Terms of Use](https://developer.pubg.com/) and KRAFTON's Player-created Content guidelines.
- **PUBG-MatchLog** is an independent community utility and is not affiliated with, endorsed by, or sponsored by KRAFTON, Inc.

---

## Killfeed text recognition

- The embedded English PP-OCRv5 mobile recognition model from [PaddleOCR](https://huggingface.co/PaddlePaddle/en_PP-OCRv5_mobile_rec_onnx) uses the [Apache License 2.0](licenses/Apache-2.0.txt). The unmodified ONNX file comes from [RapidOCR v3.10.0](https://www.modelscope.cn/models/RapidAI/RapidOCR/resolve/v3.10.0/onnx/PP-OCRv5/rec/en_PP-OCRv5_rec_mobile.onnx).
- The Windows package includes the CPU library from [Microsoft.ML.OnnxRuntime 1.24.2](https://www.nuget.org/packages/Microsoft.ML.OnnxRuntime/1.24.2). See its [MIT license](licenses/ONNXRuntime-MIT.txt) and [third-party notices](licenses/ONNXRuntime-ThirdPartyNotices.txt).
- The Windows ZIP includes the original Microsoft-signed `onnxruntime.dll` from `runtimes/win-x64/native/` in that package.

## Rust Dependencies (`Cargo.toml` / `Cargo.lock`)

All direct and transitive Rust crates linked into `pubg-matchlog.exe` are distributed under GPLv3-compatible permissive licenses (`MIT`, `Apache-2.0`, `ISC`, `BSD-3-Clause`, `Zlib`, `Unicode-3.0`, `CC0-1.0`, `Unlicense`):

| Crate | License |
|---|---|
| `image` | MIT OR Apache-2.0 |
| `libloading` | [ISC](licenses/libloading-ISC.txt) |
| `ort` / `ort-sys` | MIT OR Apache-2.0 |
| `rfd` | MIT |
| `serde` / `serde_json` | MIT OR Apache-2.0 |
| `tao` | Apache-2.0 |
| `wry` | Apache-2.0 OR MIT |
| `windows` | MIT OR Apache-2.0 |

---

## Optional External Tools

- **FFmpeg (`ffmpeg.exe`)** — not linked into `pubg-matchlog.exe` and not included in this repository. Used optionally as an external subprocess solely for local video playback / benchmarking (`Video...` / `--bench-video`). FFmpeg is licensed under the LGPL/GPL by the FFmpeg project (https://ffmpeg.org/).
- **Microsoft Edge WebView2 Runtime** — system runtime provided by Windows / Microsoft under Microsoft's runtime terms.
