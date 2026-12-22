# FLIP for macOS

**100% local Liquid Glass radial file converter & Create New File utility for macOS Finder.**

[Italiano (README.it.md)](README.it.md)

FLIP brings a fast, cursor-centered radial actions wheel (inspired by Logi Options+ Actions Ring) directly to macOS Finder and Desktop. Convert images, PDFs, documents, structured data, audio, video, and Apple iWork files **without ever overwriting originals or uploading anything to the cloud** — and create new files or custom templates directly inside your active Finder folder with instant inline rename.

---

## Screens

| FLIP wheel | Hero Studio |
|---|---|
| <img src="./docs/assets/screenshots/wheel.png" alt="FLIP radial wheel" width="440"> | <img src="./docs/assets/screenshots/hero-studio.png" alt="Hero Studio animation retarget panel" width="440"> |

| Mesh Studio | Batch converter |
|---|---|
| <img src="./docs/assets/screenshots/mesh-studio.png" alt="Mesh Studio local 3D components in FLIP Settings" width="440"> | <img src="./docs/assets/screenshots/batch.png" alt="FLIP Batch and Multi-Format Converter" width="440"> |

| 3D turntable animation |
|---|
| <img src="./docs/assets/screenshots/onda.gif" alt="FLIP 3D turntable GIF export" width="320"> |

---

## Features

- **Enhanced Liquid Glass Radial Wheel**: Translucent layered glass sectors, directional specular rim highlights, spring transitions, QuickLook center hub thumbnail, `Convert` / `New File` mode pill (`Tab`), radial progress arc with percentage readout, **VoiceOver live announcer**, **English / Italiano (`EN` / `IT`) UI switcher** (`Settings → General`), acoustic tick (`flip-tick.wav`), Force Touch trackpad haptics, and a live **Test Wheel Sound & Haptics** preview button.
- **Image Tools (second wheel face, `T`)**: for any selection of images the wheel also offers **Crop** (`9:16` Reel, `4:5`, `1:1`, `16:9`), **Rotate / Flip**, **Scale** (50 %, 25 %, 1080p, 720p, under 1 MB), **colour palette** extraction, **Redact** (OCR finds IBANs, card numbers, emails, phone numbers and tax codes and covers them with opaque black boxes, dropping EXIF; the label always reminds you to check the result) and **EXIF / location removal** — each writes a new file next to the original (`photo-crop-9x16.jpg`), keeps the source format and never overwrites anything. Also available from the CLI: `flip convert photo.jpg --to CROP_9_16,SCALE_1080P` (`flip --help` lists every tool).
- **Accessory Menu Bar App & Single-Instance IPC**: Lives cleanly in the macOS menu bar (`LSUIElement`) with zero Dock clutter (`Open FLIP Wheel`, `New File in Finder Folder…`, `Batch / Multiple Formats…`, `Settings & Shortcuts…`, `Open Templates Folder`, `Reveal Diagnostic Logs`, `Quit FLIP`). Enforces single-instance exclusivity via `flock` + local Unix domain socket IPC (`flip-instance.sock`, mode `0600`) so Finder Quick Actions, `flip://` URLs, and CLI control commands drive the active instance seamlessly.
- **Batch & Multi-Format Converter**: Convert multiple files into one or more output formats simultaneously (`Shift+Click` any sector, click `Multi` in the hub, or open from the menu bar).
- **Hero Studio**: Blender-backed panel for retargeting Mixamo motion onto a Hero character rig and batch-converting static OBJ meshes. Choose the character file, output folder, pose, FPS and output format (GLB, BLEND, FBX or OBJ); clips are filtered and selected in a dedicated list. Requires Blender installed separately.
- **Mesh Studio**: Install only the local 3D tools you need from Settings → Mesh Studio: TripoSR (image to model), CurioMesh (retopology), COLMAP (multi-photo reconstruction), Real-ESRGAN (texture upscale) and TRELLIS (image to 3D). Components and weights are downloaded on demand and run offline; Blender is detected if installed.
- **Zero-Overwrite Naming**:
  - **Conversions** directly inherit the original filename stem (`photo.heic` → `photo.png`). On collision, FLIP appends a Finder-style counter (`photo 2.png`, `photo 3.png`). Multi-page exports use `<stem>-p001.<ext>`. Original files are never modified or overwritten, and inline rename is **not** triggered on conversions.
  - **Atomic Staging & Safety Guards**: Every job executes inside an isolated `.flip-job-<uuid>` folder, validates outputs before committing with `renamex_np(RENAME_EXCL)`, rejects symlinks/Finder aliases/undownloaded iCloud stubs/network volumes, caps batches at 128 files, blocks > 40 MP image bombs, > 200-page PDF optimization bombs, and > 256 MiB / 4,096-entry ZIP / Zip-Slip containers, and strips external/local-file inclusions from offline HTML and SVG inputs.

---

## Triggers

| Mode | Default Trigger | How It Works |
|---|---|---|
| **Drag + Keyboard** | `Down Arrow` (configurable) | Start dragging file(s) from Finder/Desktop and press `Down` (or hold `Down` first, then drag). Drop directly onto a compatible format sector. Reads `NSPasteboard(name: .drag)` in real time before drop. |
| **Idle + Keyboard** | `Option+Shift+Space` (configurable) | Opens at your cursor anywhere on macOS. If Finder has selected files, opens in **Convert** mode; otherwise opens in **New File** mode targeting the active Finder folder (`~/Desktop` fallback). Press `Tab` to switch modes. |
| **Mouse Button (Optional)** | Disabled (optional `Btn 2` / `3` / `4`) | Hold-and-release support for middle or side mouse buttons (Logi / multi-button mice). |

Wheel navigation also supports arrow keys, number keys `1`–`8`, `Enter`/`Space`, `Tab` (switch Convert / New File), `R` (Smart / Raw), `T` (Formats / Tools, images only), `Esc` (cancel active conversion or dismiss), and 300 ms drag-dwell over `More ▸` / `Back ◂` when more than 7 formats exist (and over Crop / Rotate / Scale on the Tools face).

### Linux shortcuts

On Linux, `flip wheel` with no `--mode` is automatic: it opens in **Convert** mode when files are selected or passed, otherwise in **New File** mode. How the shortcut reaches FLIP depends on the display server:

| Session | Idle combo (default `Alt+Shift+Space`) | Drag + Down |
|---|---|---|
| **X11** | Works in-app | Works in-app |
| **Hyprland (Wayland)** | One click: Automatic on the last page of the setup tour, or **Set up Hyprland** in Settings → Shortcuts | Included (from file managers) |
| **GNOME (Wayland)** | Settings → Keyboard → Custom Shortcuts → add `flip wheel` on your combo | Not available |
| **KDE (Wayland)** | System Settings → Shortcuts → Custom Shortcuts → new shortcut running `flip wheel` | Not available |
| **Sway (Wayland)** | `bindsym Alt+Shift+Space exec flip wheel` | Not available |

Full details: [docs/LINUX.md](docs/LINUX.md).

---

## Create New File

macOS Finder has no built-in "New File" menu. FLIP adds instant creation in the frontmost Finder folder (falling back to `~/Desktop` or a custom folder in Settings), selects the item in Finder, and **immediately triggers inline rename (`Return`)** so you can type the final name right away:

- **Built-in Kinds**: Folder (`untitled folder`), Plain Text (`.txt`), Markdown (`.md`), Rich Text (`.rtf`), Word Document (`.docx`), Spreadsheet (`.xlsx`), Presentation (`.pptx`), Blank PDF A4 (`.pdf`), HTML (`.html`), JSON (`.json`), CSV (`.csv`), YAML Config (`.yaml`), TOML Config (`.toml`), XML Document (`.xml`), executable Shell Script (`.sh`, `chmod +x`), Python (`.py`), Swift (`.swift`).
- **From Clipboard**: Inspects `NSPasteboard.general` and creates `.png`, `.pdf`, `.rtf`, `.webloc` URL bookmark, or `.txt` as `Clipboard <timestamp>.<ext>`.
- **Apple iWork**: Blank `.pages`, `.numbers`, and `.key` files when Pages, Numbers, or Keynote are installed.
- **Custom User Templates**: Drop any file into `~/Library/Application Support/FLIP/Templates` (subfolders become groups). Plain-text templates automatically expand `{{date}}`, `{{time}}`, `{{user}}`, and `{{folder}}`.

---

## Supported Conversions & Apple Integration

| Family | Inputs | Outputs | Engines |
|---|---|---|---|
| **Images** | `PNG`, `JPG/JPEG`, `WEBP`, `HEIC/HEIF`, `AVIF`, `TIFF`, `GIF`, `BMP`, `ICNS`, `ICO`, `SVG` (offline-sanitized) | `PNG`, `JPG`, `WEBP`, `HEIC`, `PDF`, `TIFF`, `GIF`, `BMP`, `ICO`, `ICNS`, `TXT` (OCR), `REMOVE_BG`, `ZIP`, plus `COMBINE_PDF` & `ANIMATE_GIF` (`GIF+`) | Native `ImageIO` (EXIF orientation & optional GPS strip) + `Vision` (`VNGenerateForegroundInstanceMaskRequest` `REMOVE_BG`) + Rust `image` + `PDFKit` |
| **PDF** | `PDF` | `PNG`, `JPG`, `WEBP`, `HEIC`, `TIFF` (144/200/300 DPI), `TXT` (with **Apple Vision** OCR for scanned pages), `DOCX`, `MD`, `HTML`, `RTF`, `ODT`, `EPUB` (native EPUB 3), `FB2`, `RST` (native zero-Pandoc or Pandoc), `OPTIMIZE_PDF` (text-preserving PDF compression), `PDFA` (PDF/A-2b, needs the optional Ghostscript), `ZIP`, `Merge PDFs` | Native `PDFKit` / Quartz + `Vision` (`VNRecognizeTextRequest`) + pure-Rust EPUB 3 / FB2 / RST writers + optional `Ghostscript` (`PDFA`) |
| **Documents** | `TXT`, `MD`, `HTML`, `RTF`, `DOC`, `DOCX`, `ODT`, `EPUB`, `FB2`, `RST` | `PDF` (A4/Letter paginated), `DOCX`, `MD`, `HTML`, `TXT`, `RTF`, `ODT`, `EPUB` (native EPUB 3), `FB2`, `RST` (native zero-Pandoc or Pandoc), `PNG`, `JPG`, `WEBP`, `HEIC`, `ZIP` | Native `NSAttributedString` / CoreText + `pulldown-cmark` + pure-Rust EPUB 3 / FB2 / RST + optional `Pandoc` |
| **Apple iWork** | `.pages`, `.numbers`, `.key` | `PDF`, `ZIP` (+ `DOCX`/`RTF`/`TXT`/`EPUB` for Pages, `XLSX`/`CSV` for Numbers, `PPTX` for Keynote) | QuickLook preview + AppleScript app automation |
| **Structured Data** | `JSON`, `JSONL`, `YAML/YML`, `TOML`, `XML`, `CSV`, `TSV`, `INI`, `XLSX` | `JSON`, `JSONL`, `YAML`, `TOML`, `XML`, `CSV`, `TSV`, `INI`, `XLSX` (native OOXML), `TXT`, `MD`, `HTML`, `PDF`, `PDFA` (with Ghostscript), `ZIP` | Native Rust parsers + pure-Rust `XLSX` OOXML reader/writer + CoreText PDF |
| **Audio** | `MP3`, `WAV`, `M4A`, `AAC`, `AIFF`, `ALAC`, `CAF`, `FLAC`, `OGG`, `OPUS`, `WMA`, `AC3`, `EAC3`, `DTS`, `APE`, `WV`, `MP2`, `AMR`, `AU`, `VOC`, `MKA`, `RA` | **Native (zero FFmpeg)**: `M4A`, `WAV`, `FLAC`, `AIFF`, `ALAC`, `CAF` · With FFmpeg: + `MP3`, `OGG`, `OPUS`, `AAC`, `AC3`, `EAC3`, `WV`, `MP2`, `AU`, `VOC`, `MKA`, `DTS`, `RA`, `WMA`, plus `MD` metadata report and `ZIP` · `TRANSCRIBE` (`.txt`, needs the optional Whisper tools) | Native `AVFoundation` + CoreAudio `ExtAudioFile` + `/usr/bin/afconvert` + optional `FFmpeg` |
| **Video** | `MP4`, `MOV`, `M4V`, `MKV`, `WEBM`, `AVI`, `WMV`, `3GP`, `3G2`, `TS`, `M2TS`, `MTS`, `FLV`, `F4V`, `ASF`, `VOB`, `RM`, `RMVB`, `OGV`, `M2V`, `DIVX`, `XVID`, `HEVC`, `MPEG`, `MPG`, `GIF` | Native: `MP4`, `MOV`, `M4V`, `M4A`, `WAV`, animated `GIF`, `ZIP` · With FFmpeg: + `MKV`, `WEBM`, `AVI`, `MP3`, `HEVC`, `MPEG`, `MPG`, `DIVX`, `XVID`, `RMVB`, `3GP`, `TS`, `M2TS`, `FLV`, `F4V`, `ASF`, `VOB`, `OGV`, `WMV`, `RM`, every audio container, `DTS`, `RA`, `WMA`, `MD` report, subtitles `SRT`/`VTT`/`ASS` · `TRANSCRIBE` (`.txt`, needs FFmpeg and the optional Whisper tools) | Native `AVFoundation` + optional `FFmpeg` (real-time progress & `Esc` cancel) |
| **Archives** | `ZIP`, `CBZ`, `TAR`, `TGZ`, `GZ`, `7Z`, `RAR` (RAR needs system `unrar`/`unar`) | `UNZIP` (safe subfolder extraction for every archive type) · `ZIP`, `TAR`, `TGZ`, `GZ` creation from any selection | Pure-Rust `zip`/`tar`/`flate2` engines (`archive.rs` with Zip-Slip, link, >256 MiB and 4,096-entry guards) |

> **Note on Optional Tools**: FFmpeg and Pandoc are **not** bundled inside FLIP. **EPUB 3, `FB2`, `RST` books, and lossless `CAF`/`FLAC` audio conversions work out of the box with zero FFmpeg and zero Pandoc installed.** Install `brew install ffmpeg pandoc` (or set custom paths in **Settings → Engines & Permissions**) to unlock extra media formats (`MKV`/`WebM`/`AVI`/`MP3`/`OGG`/`OPUS`/`AAC` with FFmpeg) or prefer Pandoc when available. Set `FLIP_DISABLE_FFMPEG=1` or `FLIP_DISABLE_PANDOC=1` in the environment to force built-in native engines only.
>
> **Transcribe (`TRANSCRIBE`)** is optional too: `whisper.cpp` and the speech model are **not** bundled. Install them with `./scripts/install-whisper.sh` (it first prints the commands it would run, and only acts with `--yes`), or by hand with `brew install whisper-cpp` plus `ggml-small.bin` in `~/Library/Application Support/FLIP/models/`. The transcript is produced fully on your Mac; set `FLIP_DISABLE_WHISPER=1` to hide the Transcribe bubble.
>
> **PDF/A (`PDFA`)** is optional too and needs **Ghostscript**, which is **not** included: it is free software under the AGPL and you install it yourself, with `./scripts/install-ghostscript.sh` (it first prints what it would do, and only acts with `--yes`) or by hand with `brew install ghostscript`. FLIP turns a PDF into a **PDF/A-2b** file named like the other PDF results (`name 2.pdf`); the original is never touched. What this promises: the result is declared PDF/A-2b and checked by FLIP's own inspection, and in a test on 2026-11-21 veraPDF validated it on 16 of 16 real files. That is **not a certification**. Links, bookmarks and titles are kept. What it costs: colours are converted to RGB (a print PDF loses its CMYK), overprint settings are dropped, and images marked `/Interpolate true` are changed. Password-protected PDFs are refused. **If FLIP cannot keep the text selectable it writes nothing and says so** (it happened with 2 of the 16 files). Set `FLIP_DISABLE_GHOSTSCRIPT=1` to hide the PDF/A bubble.

---

## CLI & Control Commands

FLIP ships an integrated CLI inside `FLIP.app/Contents/MacOS/flip` (linkable to `~/.local/bin/flip` via **Settings → Engines & Permissions**):

```bash
flip                                          # Launch menu bar host (single-instance)
flip convert <file...> --to <FMT[,FMT2]>      # Local conversion with JSON report
flip new <kind> [--in <folder>] [--no-rename] # Create new file/folder in target folder
flip wheel [--mode convert|new] [files...]    # Open radial wheel via Unix socket IPC
flip settings                                 # Open FLIP Settings window
flip batch [files...]                         # Open Batch & Multi-Format Converter
flip preview --out <path.svg> [--files f1,f2] [--mode convert|new] [--hover N]
                                              # Render standalone radial wheel SVG preview
flip quit                                     # Quit active menu bar instance cleanly
flip --help                                   # Show CLI usage
flip --version                                # Show version
```

---

## macOS Permissions

- **Accessibility** (`Privacy & Security → Accessibility`): Needed so FLIP's `CGEventTap` can intercept your drag trigger key *only* while dragging files (without interfering with normal typing) and send `Return` to trigger Finder inline rename after creating a new file.
- **Finder Automation** (`Privacy & Security → Automation → FLIP → Finder`): Needed to inspect your selected Finder files and active Finder insertion folder.
- **Limited Mode**: If permissions are not granted, FLIP still works cleanly using your Idle hotkey (`Option+Shift+Space`), drag-and-drop directly onto the wheel or Batch window, and `~/Desktop` fallback for New File creation.

---

## Install on Linux

Arch Linux and derivatives, x86_64:

```bash
git clone --depth 1 https://github.com/mehdizabo/FLIP-macOS
cd FLIP-macOS/packaging/aur
makepkg -si
```

This installs `flip-converter-bin` from the [Linux release](https://github.com/mehdizabo/FLIP-macOS/releases/tag/v1.0.0-linux).

## Local Build & Run

### Prerequisites

- **macOS 15.0+** (Apple Silicon; designed and tested on **macOS 27.2.1 Golden Gate**)
- **Apple Command Line Tools** (`xcode-select --install`) — full `Xcode.app` is **not** required (`/usr/bin/swiftc` and `/usr/bin/clang` are used directly)
- **Rust toolchain** (`cargo`) and `tauri-cli` (`cargo install tauri-cli --version ^2`)
- **Node.js and pnpm** (`corepack enable` or `brew install pnpm`; the version is pinned in `package.json`), plus optional **Bun** for fast frontend unit tests
- Optional: `brew install ffmpeg pandoc`

### Development Mode

```bash
pnpm install
./native-bridge/build.sh
cargo tauri dev
```

### Production `.app` & `.dmg` Bundle + Ad-Hoc Signing

Build the native Swift bridge, Vite frontend, release `.app` bundle, verify embedded resources (`flip-macos-bridge` with `+x` and `flip-tick.wav`), and ad-hoc sign + strictly verify in one command (append `--dmg` to also package and sign the compressed Apple Silicon `.dmg` installer):

```bash
./scripts/build-macos.sh --dmg
```

Signed outputs are written to:

```text
src-tauri/target/release/bundle/macos/FLIP.app
src-tauri/target/release/bundle/dmg/FLIP-0.6.1-macOS-arm64.dmg
```

You can also install or uninstall `FLIP.app` locally (copies to `/Applications` or `~/Applications`, clears `com.apple.quarantine`, installs/removes Finder Quick Actions, and manages `~/.local/bin/flip`), package/update the Homebrew Cask SHA-256 (`packaging/homebrew/flip.rb`), audit repository privacy, export a clean source archive, or re-sign with `./scripts/sign-local.sh`:

```bash
# Install built FLIP.app + Quick Actions + ~/.local/bin/flip symlink
./scripts/install-local.sh

# Cleanly uninstall FLIP.app + Quick Actions + ~/.local/bin/flip symlink
./scripts/install-local.sh --uninstall

# Repackage DMG and sync SHA-256 into packaging/homebrew/flip.rb
./scripts/package-dmg.sh --update-cask

# Audit tracked/untracked files for secrets/personal paths and export source-only ZIP
./scripts/audit-repository.sh
./scripts/export-source.sh

# Default ad-hoc signature (no Apple Developer account required)
./scripts/sign-local.sh

# Optional Developer ID signing + notarization
APPLE_SIGNING_IDENTITY="Developer ID Application: Your Name (TEAMID)" \
APPLE_NOTARY_PROFILE="notary-profile" \
./scripts/sign-local.sh
```

### Running Tests

```bash
./native-bridge/build.sh
pnpm exec tsc --noEmit
pnpm run build
bun test
cd src-tauri && cargo clippy --all-targets -- -D warnings && cargo test
```

See [`TEST_RESULTS.md`](TEST_RESULTS.md) for verified unit, integration, 50-cycle stress, latency benchmark, and release bundle test outputs.

---

## Architecture Overview

- `native-bridge/` — Swift CLI & daemon helper (`flip-macos-bridge`, compiled via `/usr/bin/swiftc`) handling real-time `NSPasteboard(name: .drag)` monitoring, `CGEventTap`/`NSEvent` triggers, Finder Apple Events, `QuickLookThumbnailing`, `PDFKit` & Quartz `OPTIMIZE_PDF`, `Vision` (`VNRecognizeTextRequest` OCR & `VNGenerateForegroundInstanceMaskRequest` `REMOVE_BG`), `NSAttributedString` A4/Letter PDF pagination, `AVFoundation` / CoreAudio `ExtAudioFile` + `/usr/bin/afconvert` zero-FFmpeg `CAF`/`FLAC`, `NSSound`, and `NSHapticFeedbackManager`.
- `src-tauri/` — Rust core policies (`policy.rs`), preferences (`en`/`it`), atomic `.flip-job-<uuid>` staging, conversion engines (`archive.rs` `ZIP`/`UNZIP`, `document.rs` native EPUB 3 / FB2 / RST, `image.rs` incl. `ICO` & `ANIMATE_GIF`, `data.rs`, `media.rs`), single-instance `flock` + Unix domain socket IPC (`ipc_socket.rs`), `tauri::tray::TrayIconBuilder` accessory host, multi-monitor clamping, Tauri v2 IPC commands, `flip preview` SVG generator (`cli.rs`), and `tests/stress_and_perf.rs`.
- `src/` — Vite + TypeScript Liquid Glass radial wheel (`#wheel` with VoiceOver live announcer), bilingual `src/i18n.ts` (`EN` / `IT`), Settings & Shortcut/Format Order/Feedback Test editor (`#settings`), Batch & Multi-Format converter (`#batch`), Onboarding wizard (`#onboarding`), and automated DOM E2E suite (`src/views.e2e.test.ts`).
- `integrations/raycast/` — Ready-to-use Raycast Script Commands (`flip-convert.sh`, `flip-new-file.sh`, `flip-wheel.sh`) driving `flip` CLI & Unix socket IPC.
- `packaging/homebrew/flip.rb` — Homebrew Cask manifest for `FLIP-<version>-macOS-arm64.dmg` synced via `scripts/package-dmg.sh --update-cask`.
- `scripts/audit-repository.sh` & `scripts/export-source.sh` — Pre-release privacy/secret/path scanner and clean `git archive` source ZIP exporter.
- `ARCHITECTURE.md`, `CONTRIBUTING.md`, `ROADMAP.md`, `PUBLIC_RELEASE_REVIEW.md`, `CHANGELOG.md` — Root governance, architecture, roadmap, and pre-release readiness docs.
- `docs/PORTING-NOTES.md` — Module-by-module mapping from `FLIP-windows/src/Flip/*.cs` and macOS deltas.
- `ACCEPTANCE.md` — Physical desktop GUI QA checklist for macOS releases.
- `TEST_RESULTS.md` — Recorded toolchain versions, stress/latency metrics, and `.app`/`.dmg`/CLI verification results.

---

## Known Issues & Limitations

1. **Ad-hoc code signing**: `FLIP.app` and the `.dmg` are ad-hoc signed rather than Apple-notarized (expect a Gatekeeper first-launch prompt, or clear quarantine via `./scripts/install-local.sh`). Because ad-hoc signatures change their `cdhash` when `FLIP.app` is replaced on updates, macOS resets Accessibility and Input Monitoring trust—remove the old `FLIP` entry with `–` in System Settings and re-add it.
2. **Apple Silicon & macOS 15+ only**: built exclusively for `arm64` on macOS 15 Sequoia or later (no Intel `x86_64` builds).
3. **Global `CONVERSION_GATE` serialization**: concurrent wheel or batch conversions wait while a long `TRANSCRIBE` or `PDFA` job is running (active jobs can be cancelled with `Esc`).
4. **PDF/A-2b caveats**: validated with `veraPDF` (not a formal ISO certification); converts CMYK colors to sRGB, drops overprint settings, alters `/Interpolate true` images, and refuses password-protected PDFs as well as PDFs where selectable text cannot be preserved.
5. **Transcribe caveats**: requires external `whisper-cli`, `ggml-small.bin`, and `FFmpeg`; silent audio (`<= -50 dB`) is refused, though non-speech background noise above `-50 dB` can still cause Whisper hallucinations.
6. **Partial permissions & Logitech HID++**: without Accessibility, `Option+Shift+Space` still works via Carbon hotkey (`RegisterEventHotKey`), but drag trigger keys/wheel shortcuts cannot be suppressed and Finder inline rename (`Return`) does not trigger; mouse haptics target Logitech MX Master devices (HID++) and require Input Monitoring.
7. **Minor UI/overlay limits**: Aura edge glow renders on the active display under the cursor; the `440×440` wheel overlay is non-focusable (`Manual Crop` and `Space` preview render inside it).
8. **Linux – wheel shortcut on Wayland**: only Hyprland with a Lua configuration (`hyprland.lua`) gets the one-click setup and the tour's automatic check. With `hyprland.conf`, GNOME, KDE or Sway you add the `flip wheel` shortcut by hand.
9. **Linux – drag + `Down` on Wayland**: available on Hyprland only, and only for drags that start in a file manager. Press the key during the drag; holding it beforehand does nothing.
10. **Linux – Folio selection**: Folio does not tell other apps which files are selected, so the shortcut opens the New File wheel there. To convert, use **Convert with FLIP** in its right-click menu or drag the file onto the wheel.
11. **Linux – removing the Hyprland setup**: **Remove** takes out the shortcuts only; the right-click menu entries are removed in Settings → Engines & Permissions.
12. **Linux – packages**: not on the AUR yet and no Flatpak; x86_64 only. The in-app update check does not see Linux releases, so update by building the package again.

---

## License

MIT License — see [LICENSE](LICENSE).
