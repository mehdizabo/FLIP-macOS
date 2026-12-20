# Changelog

All notable changes to **FLIP for macOS** are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [1.0.0] - 2026-12-16

### Added

- **Parallel PDF to GIF.** Up to two single-page PDF chains can run in the same batch. PDF page rasterisation rejects bitmaps larger than 40 megapixels before allocating them.
- **Batch conversions.** Run up to two independent conversions at once for supported data, geographic and SVG/DXF formats.
- **Conversion chains.** Reach additional formats in up to three steps using available engines. FLIP publishes only the final output and keeps the original file intact.
- **Mesh Studio single-photo guidance.** Explain in the app that a real transparent PNG background gives the best reconstruction; a drawn checkerboard is not transparency.
- **Mesh Studio fragment removal.** Optionally remove small detached pieces before retopology in image generation and OBJ cleanup.
- **Mesh Studio image intake.** Open selected photos from Wheel → Tools, or drag them into Mesh Studio. By default, output goes beside the first photo.
- **Mesh Studio job status.** A fixed status bar shows elapsed time and the final result. Cancel stops the active conversion and cleans up its backend processes.
- **Mesh Studio.** Install TripoSR, CurioMesh, COLMAP, Real-ESRGAN and TRELLIS on demand in Settings → Mesh Studio. Check Blender availability and open the local conversion tool from the same panel. TRELLIS runs as a geometry-only single-photo backend in an isolated environment (TRELLIS MIT, DINOv2 Apache-2.0).
- **Hero Studio.** Open the Blender-backed retarget and conversion panel from the wheel for supported character files; retarget Mixamo motion onto a Hero rig or batch-convert static OBJ meshes to GLB, BLEND, FBX or OBJ.
- **3D meshes and vectors (FLIP 1.0.4 parity).** `STL`, `OBJ`, `PLY`, `GLB`/`GLTF`, `3MF`, `DAE` and `FBX` now convert into one another, render the four-view blueprint (`PNG`, `JPG`, `WEBP`, `BMP`, `PDF`) and the 360° turntable `GIF`, and project to `SVG`/`DXF`; `SVG` adds `DXF` and `DXF` becomes a source (`SVG`, raster, `PDF`). Readers and writers are native Rust (FBX reading through the vendored ufbx C library) with the geometry drawn by the native bridge (`mesh-blueprint`, `mesh-turntable`: orthographic wireframes, z-buffered shaded isometric, vector PDF, ImageIO GIF). Every parse is capped at 2 million triangles and every output passes its header check (STL, OBJ, PLY, GLB/GLTF, 3MF, DAE, FBX, SVG, DXF) before delivery. The parity ledger drops to **250** missing conversions over 73 source extensions (127 mesh and vector pairs closed).
- **More native conversions.** TXT and Markdown to CSV and JSON; PDF to BMP (one image per page) and JSON (page count and text); EPUB packaged into 7Z, GZ, TAR and TGZ; CBZ to PDF, EPUB and OCR text.
- **Wave 7 — the last three things Windows 1.0.4 had and we did not.**
  - **Settings file.** Export the preferences to a JSON file and import them on another Mac through native save/open panels. Importing keeps *this* Mac's engine paths, conversion history and last targets, turns imported watch folders off, and normalises the dismissed-engine list.
  - **Update from the app, verified.** "Scarica e verifica" (Settings ▸ About) asks GitHub for the latest release, picks the macOS asset (`.dmg` first, `.zip` otherwise), reads its hash from the release's `SHA256SUMS`, downloads it into ~/Downloads with curl and **only keeps it if the SHA-256 matches**; a mismatch deletes the file. You then drag the verified package to Applications yourself — the app never overwrites its own bundle.
  - **Clipboard shortcut.** `Cmd+Shift+F` anywhere saves whatever is on the pasteboard (image, PDF, RTF, link, text) to a temporary file and opens the wheel on it.
  - **The wheel follows the mouse wheel** to move between slices, shows its warnings in a dark box under the cursor, previews text files with Space, and the missing-engine hint is a link that opens Settings ▸ Engines (with a × to stop suggesting that engine).
  - **Interactive tutorial.** The first screen is now four clickable tabs with a mini wheel showing drag-and-release, hold, the keys inside the wheel and Space/clipboard, before the permission steps.
  - **PRIVACY.md** for the macOS build.
- **Wave 6 — the Windows refinements that were still missing.** Everything the original does around a conversion, not another format:
  - **The wheel remembers what worked.** Each successful conversion records the target per source extension; the next time the same kind of file is selected the wheel draws an **amber arc** (#FFB547) on that slice, and only when that target is still offered here.
  - **Missing engines are suggested.** When a selection contains files a missing engine would unlock, the wheel says so in one line ("Manca pandoc: sbloccherebbe 2 formati"). The maths lives in a pure `engine_advice` module (pandoc, ffmpeg, ghostscript, whisper — `tesseract` is absent because OCR runs through Vision).
  - **One-click engine install.** Settings ▸ Engines shows each installable engine, what it unlocks, and — when missing — an Install button that runs `brew install` through the new `install_engine` command, prints the log and re-probes the status. Whisper stays manual: it also needs a model download.
  - **`Z` archives**, `WAVEFORM_PNG` exports the waveform of an audio selection as a transparent PNG (bridge `waveform-png`, committed as `<track>-waveform.png`), and the Space preview's palette gains the **"Aa" typographic probe**: suggested foreground/background pair, WCAG ratio, AAA/AA/AA Large/FAIL badge, copy-hex and swap.

### Fixed

- **Window dragging on Settings, Batch and the tutorial window.** Drag regions now cover their whole subtree (Tauri `data-tauri-drag-region="deep"`) and the capability grants `core:window:allow-start-dragging` (missing from `core:default`, so Tauri's drag invocations were denied), so dragging works from the title text and labels instead of only from empty pixels of the header; the sidebar and onboarding window also stop text selection from taking over the drag.
- **Wave 5 — data and metadata fidelity.** Closes the gaps where the port quietly changed the user's files, which is what FLIP 1.0.1 fixed upstream:
  - **Text that looks like a number keeps its written form**: `00123`, `007`, `0815551234`, `+39081` and `1.50` stay text in CSV/TSV/INI/XML instead of becoming `123`, `815551234`, `39081`, `1.5`; `0`, `42`, `-15`, `0.5`, `-0.25` stay numbers. The rule is a canonical round-trip (a token is a number only when its canonical rendering is byte-identical), so no precision is invented either. JSON keeps serde's types and XLSX keeps the file's real numbers.
  - **CSV files with `;` or an Excel `sep=` header** parse with the right delimiter (comma wins ties); **non-UTF-8 files** decode as Windows-1252 instead of failing; **duplicate column headers** no longer collapse (`a`, `a_2`, `a_3`); **XML mixed content** keeps text that sits next to child elements; the UTF-8 BOM is dropped on every text format.
  - **Strip Metadata keeps only the image data.** WebP drops every chunk outside the image-data whitelist (C2PA and unknown blocks included) and clears the VP8X presence flags; PNG drops the C2PA `caBX` chunk as well as text/EXIF/time chunks; JPEG drops APP11/JUMBF (where a C2PA manifest lives) and XMP. Pixels are never re-encoded: the remaining chunks are preserved byte for byte.
  - **Strip Metadata for PDFs is verified before delivery**: author keys are cleared on every non-Widget annotation type (not only the classic markup ones) and the catalogue/page `PieceInfo` and XMP go; the written file is then re-read and, if any targeted item survived, the partial output is deleted and the conversion fails naming what remained.
  - **PDF/A no longer exposes the source's metadata**: the Ghostscript run clears Title/Author/Subject/Keywords/Creator once the input has been read (a PostScript prefix cannot do it — measured with Ghostscript 10.08, where it also aborted the run), and the acceptance check refuses an output that still carries those fields or a `PieceInfo`; `pdfa-inspect` in the bridge now reports `metadata` and `pieceInfo`.
  - **Transcription no longer stalls at "progress = 96%"**: when the transcript file is complete and whisper-cli stays quiet for 15 seconds the run is treated as finished and the child is stopped; the old 4-hour total cap is gone and only total silence (10 minutes) fails, so long transcriptions are not truncated by a clock. Cancellation stays reactive.

### Added

- **Wave 4 — the remaining FLIP 1.0.x functions.** Parity now covers every function of the original except the QuickLook 3D preview (mesh support is a declared non-goal) and RAR creation (needs an external `rar` tool):
  - **Merge PDF with a page-size choice**: while a multi-PDF selection is loaded, press `A` (or click the pill) to cycle Original → A4 → A3, portrait/landscape. `Original` keeps today's PDFKit merge; other sizes render each source page onto the target page, aspect-preserved and centred. Works in the drag path too (`A` is forwarded by the native event tap like `R`/`T`).
  - **Strip Metadata for PDFs**: a new wheel action for PDFs removes the document information (title/author/subject/keywords/creator/dates), each page's XMP and the annotation authors, keeping text, links, outlines and page geometry. Embedded-photo GPS is detected and reported but not removed (PDFKit preserves `DCTDecode` streams verbatim; a safe removal needs byte-level PDF surgery) — the label makes no GPS claim.
  - **Audio waveform in the Space QuickLook**: audio files now render their waveform (peaks computed through the native bridge with AVFoundation, drawn on canvas) with the duration, falling back to the thumbnail on failure.
  - **Video target size**: `--target-size-mb` on the CLI and a recipe's `max size (MB)` now apply to video targets — the bitrate is computed from the real probed duration minus the audio budget, clamped to a 100 kbit/s floor, and the real output size is logged with a warning above a 5 % overshoot.
  - **Folder archiving**: a dragged or opened folder becomes `Folder.zip` next to it (also `tar`/`tgz` in the engine), with the same guards as the other archives (no symlinks, no `..`, 4,096-entry/256 MiB budgets, never overwrites). A folder inside a mixed selection is still refused.
  - **Group a mixed selection by file type**: a "Group by type" pill (and `G`) on the wheel when the selection holds 2+ kinds; picking a kind converts only its files to that kind's own targets.

- **Pandoc-only document formats** (parity with the original FLIP 1.0.x, needs `pandoc`): sources `tex`, `typ`, `adoc`, `org`, `ipynb`, `pptx`, and targets `ADOC`, `IPYNB`, `ORG`, `TEX`, `TYP`, `PPTX` from every document the port already reads. Reader/writer names are mapped (tex→latex, typ→typst, adoc→asciidoc); PDF and image targets from a Pandoc-only source go Pandoc→HTML→native bridge, EPUB goes Pandoc→HTML→native EPUB 3 writer, and without Pandoc these edges fail with a clear `Unsupported` message instead of an empty result.
- **Archive repacking**: an archive source now offers `ZIP`, `TAR`, `TGZ`, `GZ` and `7Z` next to `UNZIP` (the same-format target is filtered out). Extraction keeps the existing guards (no `..`/absolute paths, no links, 4,096-entry and 256 MiB limits) and nested trees keep their relative entry paths. `GZ` refuses multi-file archives with a clear message. Each new output is checked by its header (tar `ustar`, gzip `1F 8B`, 7z magic) before delivery.
- **Subtitle cues from audio with Whisper**: audio files that already offered `TRANSCRIBE` now also offer `SRT` and `VTT`; the output keeps whisper's cue timings and rejects placeholder-only transcripts. Video sources keep extracting their embedded subtitle track with FFmpeg.
- **Geo formats**: `GPX`, `KML` and `GeoJSON` convert into each other (point/waypoint level: name, coordinates, optional elevation), with XML escaping, coordinate validation and a clear error on malformed input.
- **Spreadsheet variants**: `XLSM` and `XLTX` reuse the OOXML reader, `ODS` is read from `content.xml` (value types, repeats, covered cells), and `XLS` gets a minimal BIFF8 reader (OLE/CFB container plus SST/LABELSST/NUMBER/RK/FORMULA records, first worksheet). All four join the data targets (CSV, JSON, YAML, TOML, XML, TSV, INI, JSONL, XLSX, TXT, HTML, MD, PDF, PDF/A).
- **Blur (privacy) image tool**: like Redact, it finds the sensitive regions with on-device OCR, but Gaussian-blurs those boxes instead of covering them in black, writing `<name>-blurred.<ext>` in the source format with no EXIF; nothing recognised means an error and no file. EN/IT strings, icon and the Rust↔TypeScript token lock-step test included.
- **Parity ledger wave 3**: gaps against the original FLIP 1.0.4 down from 624 to **390** missing conversions (84 source extensions). The remainder is dominated by declared non-goals (3D mesh, Calibre e-books, LibreOffice Office outputs, AMR writing).



## [0.7.0] - 2026-12-15

### Added

- **More audio and video formats with FFmpeg** (parity with the original FLIP 1.0.x): inputs `ac3`, `eac3`, `dts`, `ape`, `wv`, `mp2`, `amr`, `au`, `voc`, `mka`, `3gp`, `3g2`, `ts`, `m2ts`, `mts`, `flv`, `f4v`, `asf`, `vob`, `rm`, `rmvb`, `ogv`, `m2v`, `divx`, `xvid`, `hevc`, `mpeg`, `mpg`, `ra`; outputs `AC3`, `EAC3`, `WV`, `MP2`, `AU`, `VOC`, `MKA` (audio only), `3GP`, `TS`, `M2TS` (Blu-ray 192-byte packets), `FLV`, `F4V`, `ASF`, `WMV`, `VOB`, `OGV` (Theora or VP8, Vorbis or Opus), `RM`, plus the new `HEVC` (VideoToolbox when available, libx265 fallback), `MPEG`/`MPG` (MPEG-1/2 program streams, resampled to CFR 25), `DIVX`/`XVID` (MPEG-4 Part 2 AVI), `RMVB` (RealVideo), `RA` (RealAudio), `WMA` (wmav2) and `DTS` (dca, written only when the ffmpeg build has the encoder; AMR stays read-only). A video source can now be saved into every audio container the engine knows (`FLAC`, `OGG`, `OPUS`, `AAC`, `AIFF`, `ALAC`, `CAF`, `DTS`, `RA`, `WMA`), and `MD` writes an ffprobe metadata report as Markdown. GIF sources can reach the whole media matrix too. Odd frame sizes are rounded down to the size each encoder accepts; each output is checked by its header before it is delivered.
- **Subtitles**: `srt`, `vtt`, `ass`/`ssa` convert into each other, and the first subtitle track of a video can be extracted to SRT, VTT or ASS. A video with no subtitle track gives a clear error and no file.
- **Archives without extra tools**: `TAR`, `TGZ` and `GZ` can be created and extracted; `7Z` and `RAR` are extracted (RAR needs the system `unrar`/`unar`, otherwise a clear message) and `CBZ` extracts like ZIP. All extractors keep the ZIP path's guards (no `..` or absolute paths, no links, 4,096-entry and 256 MiB limits, never overwrite).
- **Data formats**: `TSV`, `INI` and `JSONL` now convert to and from the existing table/data formats (`JSON`, `YAML`, `TOML`, `XML`, `CSV`, `XLSX`, `TXT`, `MD`, `HTML`, `PDF`). TSV reuses the CSV path with a tab delimiter; JSONL is one compact JSON value per line; INI supports `[section]` blocks, comments and values containing `=`.
- **PDF/A-2b from images, data tables and text documents**: any image, data file or text document can now go through an intermediate PDF to PDF/A when Ghostscript is installed — same capability gate as PDF sources.
- **Parity ledger wave 2**: gaps against the original FLIP 1.0.4 measured and reduced from 1,233 to 624 missing conversions (down from 116 to 102 source extensions). Remaining gaps are recorded in `src-tauri/tests/fixtures/flip-1.0.4-gaps.txt` and are dominated by 3D-mesh, Calibre e-book and legacy-Office engines that are explicit non-goals for the port.
- **Undo Last Conversion**: the tray menu gains "Undo Last Conversion". It moves the outputs of the last conversion to the macOS Trash (via the native bridge `trash` command) and restores any original a watch-folder rule moved to the Trash during that conversion (`restore-from-trash`). Also available as the `undo_last_conversion` IPC command.
- **Hold-to-open**: enable it in Settings → Shortcuts. Holding the left mouse button on a Finder file/Desktop item for 1–8 s (default 3 s) opens the wheel in Convert mode; a small progress ring appears near the cursor after 0.5 s. Moving the cursor (> 8 px), releasing, right-clicking or pressing Esc cancels; right-click or Esc closes an open wheel.
- **Watch Folders** (Settings → Automation): rules `{folder, include extensions, target extension, move original to Trash}` are polled in the background; new files are converted once their size/mtime is stable, self-generated outputs are ignored, and each conversion is recorded in Recent Conversions. Pure rule-matching and stable-fingerprint logic are unit-tested.
- **Recipes** (Settings → Automation): named presets with `target extension`, `max dimension`, `quality`, `strip metadata` and `max size (MB)` are applied automatically to conversions toward their target format (image outputs: quality/strip at encode time, optional downscale of the longest side and re-encode under the size cap).
- **Automation settings tab**: new Settings tab (Cmd+7) hosting Watch Folders and Recipes; Shortcuts tab gains the Hold-to-open switch and hold-time selector. EN/IT strings included.

## [0.6.1] - 2026-11-22

### Added

- **Aura screen-edge overlay & wheel enhancements**:
  - **Aura** (`Aura.swift`): subtle screen-edge glow on the active display under the cursor during drag/wheel sessions.
  - **Concentric outer tool sub-rings**, interactive **Manual Crop** modal (`CROP_MANUAL`), **Space-bar QuickLook preview**, and **`Cmd+,`** shortcut to open Settings.
  - **PDF/A-2b** (`PDFA`) fully wired into Rust runtime (`engines/mod.rs`, `policy.rs`, `naming.rs`), `flip` CLI, `get_engine_status`, and Settings → Engines detection (`ghostscript`, `FLIP_DISABLE_GHOSTSCRIPT=1`).
- **Custom stereo 48 kHz audio feedback pack** (`flip-tick.wav`, `flip-error.wav`, `flip-success.wav`) played via a 4-voice polyphonic `AVAudioEngine` + FX voices with intensity-matched gain.
- **Zero-permission Carbon hotkey & Logitech HID++ haptics**:
  - Carbon `RegisterEventHotKey` fallback for `Option+Shift+Space` (works without Accessibility), `.listenOnly`/`.defaultTap` event tap modes, and `NSInputMonitoringUsageDescription` in `Info.plist`.
  - **Logitech MX Master HID++ haptic live recovery** (`LogitechHapticDriver.reopenManager()` + `ActivePointerDetector.refreshClient()`) after runtime TCC Input Monitoring grant.
- **Smart vs Raw / Keep-Code conversion mode** toggle in the Wheel, Batch window and CLI; the `R` key toggles it globally, also during a Finder drag and in idle mode.
- **Image Tools** (the original FLIP 0.6 "Aura" tools, adapted to the port), available from the CLI (`--to CROP_9_16`, …) and from a new **Tools face** of the Wheel for any selection of images:
  - **Crop** to `9:16` (Reel), `4:5`, `1:1` or `16:9` (centred, exact ratio), **Rotate** 90° left/right and 180°, **Flip** horizontally/vertically, **Scale** to 50 %, 25 %, 1080p, 720p (never upscales) or **under 1 MB**, **Colour palette** (a strip of the dominant colours, as PNG) and **Remove EXIF & location** (lossless for JPEG and PNG; the camera orientation is baked into the pixels first).
  - Tools keep the source format, write `<name>-crop-9x16.jpg`-style results through the same atomic, never-overwrite staging as conversions, and never touch the original.
  - The wheel's top bar gets a **Tools / Formats** switch; `T` flips faces (also during a Finder drag, forwarded by the bridge's event tap like `R`). Crop, Rotate and Scale open a sub-page of presets with an "up" slot; during a drag, hovering a group for 300 ms opens it like `More ▸`.
  - EN/IT titles, VoiceOver labels and parity tests that keep the TypeScript token list identical to the Rust one.
- **Redact / Oscura** (image tool): on-device OCR finds IBANs, card numbers, emails, phone numbers and tax codes and covers them with opaque black boxes, writing `<name>-redacted.<ext>` in the source format with no EXIF. The original is never touched, and if nothing sensitive is recognised an error is shown and no file is written; the label always tells the user to check the result.
- **Transcribe** (optional, local): an audio or video file becomes a `.txt` transcript with `whisper.cpp` and the multilingual `ggml-small.bin` model, with the spoken language detected automatically. The bubble appears only when `whisper-cli` (or the older `whisper-cpp`), the model and FFmpeg are installed; `scripts/install-whisper.sh` installs the first two after an explicit confirmation; `FLIP_DISABLE_WHISPER=1` turns it off.
- **PDF/A** (optional, local): a PDF becomes a **PDF/A-2b** file named like the other PDF results (`<name> 2.pdf`), made with Ghostscript run as an external program that is not bundled. The bubble sits right after Optimize and appears only when Ghostscript, the native bridge and Ghostscript's sRGB profile are all present; `scripts/install-ghostscript.sh` runs `brew install ghostscript` after an explicit `--yes` (it first prints what Homebrew would add or upgrade); `FLIP_DISABLE_GHOSTSCRIPT=1` turns it off. Every annotation is first marked printable with PDFKit, because Ghostscript's PDF/A mode drops the ones without the Print flag, so links are kept; bookmarks and titles are kept too. The result is declared PDF/A-2b and checked by FLIP's own inspection, and was validated with veraPDF on 16 of 16 real files: it is **not a certification**. Known limits: colours are converted to RGB (a print PDF loses its CMYK), overprint settings are dropped, images with `/Interpolate true` are changed. Password-protected PDFs are refused, and if FLIP cannot keep the text selectable it writes nothing and shows an error (it happened with 2 of the 16 files).
- Parity guard: a Rust test embeds the original FLIP's extension/output tables and fails if this port stops supporting any input extension or output of the original (today: 0 missing; the port is a superset).

### Changed

- **Native macOS Sequoia Settings redesign**: `titleBarStyle: "Overlay"`, `windowEffects` (`sidebar` / `underWindowBackground`) translucency, grouped inset sections, `Cmd+1..6` tab shortcuts, and visual harmonization across Onboarding and Batch Converter.
- **Wheel redesigned as a Logi Options+-style actions ring** of circular bubbles on Apple Liquid Glass optics, with 120 fps magnetic spring physics (`wheelPhysics.ts`) and a circular icon-well hub. This supersedes the chamfered sectors and `68 px` QuickLook hub described under `0.1.0`.

### Fixed

- Drag: cursor jumping, hover flicker, hardened drag trigger, spring/WKWebView sync, and an `Esc` race that left the overlay open.
- Native `NSWindow` transparency is enforced on the wheel overlay.
- Dev/rebuild: arm64 bridge `SIGKILL` (137) after rebuilding `flip-macos-bridge`.
- Create New: Finder inline rename now receives `Return` via `cghidEventTap` after activation; the front Finder window is preferred and `open -R` is the reveal fallback.
- Documents: canvas-only HTML pages convert to text/Markdown instead of an empty result.
- Privacy audit handles NUL-delimited filenames and punctuation-delimited paths.

- Wheel physics: pointer events closer than 2 ms to the previous step no longer advance the spring by a fixed 6 ms (a 1 kHz pointer made the spring run ~60x faster than real time); the elapsed time is accumulated instead.

### Performance

- Release binary halved (21.0 MB to 10.8 MB): thin-LTO release profile (`codegen-units = 1`, `strip`) and `tokio` limited to `rt-multi-thread` + `time`. A clean release build takes about twice as long.

### Security & Privacy

- Release binaries no longer embed the build machine's checkout path or consult the source tree for the bridge and tick sound (debug builds keep the fallback; unbundled release runs can set `FLIP_BRIDGE_PATH`).
- `~/Library/Logs/FLIP/events.jsonl` redacts home directories and per-user temp paths to `~` when each line is written, not only when diagnostics are exported.

## [0.1.0] - 2026-11-18

Initial open-source release of **FLIP for macOS** (Apple Silicon `arm64`, macOS 15.0+ Sequoia / macOS 26 Tahoe / macOS 27 Golden Gate).

### Added

- **Liquid Glass Radial Wheel & UI Surfaces**:
  - Cursor-centered `440x440` Liquid Glass radial wheel (`#wheel`) with translucent chamfered SVG sectors, directional specular rim highlights, `68 px` QuickLook center hub dead-zone, `3°` angular hysteresis, and `<= 8` sectors per page with `300 ms` drag-dwell `More ▸` / `Back ◂` pagination.
  - Radial progress arc with percentage readout, `Convert` / `New File` mode pill (`Tab`), keyboard (`1`–`8`, Arrows, `Enter`/`Space`, `Esc`) and full **VoiceOver** `aria-live` announcements.
  - Native **English / Italiano (`EN` / `IT`)** live UI switcher (`Settings → General`).
  - Acoustic tick (`flip-tick.wav` via `NSSound`) + Force Touch trackpad haptics (`NSHapticFeedbackManager`) with live **Test Wheel Sound & Haptics** preview button.
  - `prefers-reduced-motion` and `prefers-reduced-transparency` accessibility fallbacks.
  - Multi-tab **Settings** (`#settings`) including interactive **Preferred Format Order** editor, **Batch / Multi-Format Converter** (`#batch`), and **First-Run Onboarding** (`#onboarding`).
- **Native macOS Host, Triggers & IPC**:
  - Accessory menu bar app (`LSUIElement`) with `TrayIconBuilder` menu and zero Dock clutter.
  - Single-instance `flock` lock + `0600` owner-only Unix domain socket IPC (`flip-instance.sock`) with stale socket recovery.
  - Persistent Swift/AppKit helper (`flip-macos-bridge`) using `CGEventTap` + `NSEvent` for Drag + Trigger (`DownArrow` default, Mouse Buttons `2`/`3`/`4`/`5`), both drag-first and trigger-first orderings, Idle global shortcut (`Option+Shift+Space`), full-screen Spaces overlay, and multi-monitor mixed-DPI clamping.
  - Finder Quick Actions (`~/Library/Services/Convert with FLIP.workflow` and `New File with FLIP.workflow`), `flip://` URL scheme routing, and `LaunchAgents` auto-start support.
- **100% Local Conversions & Apple Framework Integrations**:
  - **Images**: `PNG`, `JPG/JPEG`, `WEBP`, `HEIC/HEIF`, `AVIF`, `TIFF`, `GIF`, `BMP`, `ICNS`, `ICO`, and offline-sanitized `SVG` input rasterization -> `PNG`, `JPG`, `WEBP`, `HEIC`, `PDF`, `TIFF`, `GIF`, `BMP`, `ICO`, `ICNS`, `TXT` (Vision OCR), `REMOVE_BG` (`Vision` `VNGenerateForegroundInstanceMaskRequest`), `ZIP`, plus multi-image `COMBINE_PDF` and **`ANIMATE_GIF` (`GIF+`)**. Includes EXIF orientation baking and optional GPS metadata stripping.
  - **PDF**: `PDFKit` / Quartz rasterization (`144`/`200`/`300` DPI), Apple `Vision` OCR (`VNRecognizeTextRequest`), `OPTIMIZE_PDF` (text-preserving compression), `Merge PDFs`, and export to `TXT`, `DOCX`, `MD`, `HTML`, `RTF`, `ODT`, `EPUB`, `FB2`, `RST`, `ZIP`.
  - **Documents**: `TXT`, `MD`, `HTML`, `RTF`, `DOC`, `DOCX`, `ODT`, `EPUB`, **`FB2`**, **`RST`** -> paginated A4/Letter `PDF` (`NSAttributedString` / CoreText), `DOCX`, `MD`, `HTML`, `TXT`, `RTF`, `ODT`, native Pure-Rust **`EPUB 3`**, native Pure-Rust **`FB2`**, native Pure-Rust **`RST`**, image exports (`PNG`/`JPG`/`WEBP`/`HEIC`), and `ZIP`. Optional `Pandoc` support when installed, plus `FLIP_DISABLE_PANDOC` / `FLIP_DISABLE_FFMPEG` environment overrides.
  - **Structured Data**: Native Rust cross-converter across `JSON` (JSON5-tolerant), `YAML`, `TOML`, `XML`, `CSV` (dot-flattening), native bidirectional **`XLSX`** (shared strings, inline strings, cell formulas, numeric/boolean/date types, container bounds), `TXT`, `MD`, `HTML`, `PDF`, `ZIP`.
  - **Audio & Video**: Zero-FFmpeg native `AVFoundation` + CoreAudio `ExtAudioFile` + `/usr/bin/afconvert` conversions (`M4A`, `WAV`, `FLAC`, `AIFF`, `ALAC`, `CAF`, plus video `MP4`/`MOV`/`M4V`/animated `GIF`), with optional `FFmpeg` support for `MP3`, `OGG`, `OPUS`, `AAC`, `MKV`, `WEBM`, `AVI`.
  - **Apple iWork**: `.pages`, `.numbers`, `.key` export via QuickLook + AppleScript app automation.
  - **Archives**: Pure-Rust `ZIP` creation and collision-safe `UNZIP` subfolder extraction.
- **Create New File**:
  - Instant creation in the active Finder folder (`~/Desktop` fallback) with automatic Finder reveal and inline rename (`Return` — strictly suppressed on conversions).
  - Built-in kinds: Folder, `.txt`, `.md`, `.rtf`, `.docx`, `.xlsx`, `.pptx`, **Blank PDF (`.pdf`)**, `.html`, `.json`, `.csv`, **`.yaml`**, **`.toml`**, **`.xml`**, executable `.sh` (`chmod +x`), `.py`, `.swift`, **From Clipboard** (`.png`, `.pdf`, `.rtf`, `.webloc`, `.txt`), Apple iWork (`.pages`, `.numbers`, `.key`), and custom templates (`~/Library/Application Support/FLIP/Templates`) with `{{date}}`, `{{time}}`, `{{user}}`, `{{folder}}` expansion.
- **Atomic Safety & Defensive Guards**:
  - Isolated `.flip-job-<uuid>` staging, `renamex_np(RENAME_EXCL)` collision-free commits with Finder counters (`stem 2.ext`), refusal of symlinks/Finder aliases/undownloaded `.icloud` placeholders/network volumes, 128-file batch ceiling, `40 MP` / `200-page` / `256 MiB` / `4,096`-entry Zip-Slip limits, XXE/DOCTYPE stripping, and offline SVG/HTML LFI sanitization.
- **Integrated CLI & Testing**:
  - `flip` CLI (`convert`, `new`, `wheel`, `settings`, `batch`, `preview --out <path.svg>`, `quit`, `--help`, `--version`).
  - Automated DOM + SVG shim E2E test suite (`src/views.e2e.test.ts`), frontend unit tests (`bun test`), Rust unit/integration/IPC suites, and 50-cycle + 20+10 stress/latency benchmarks (`tests/stress_and_perf.rs`).
- **Packaging, Local Installer, Integrations & Governance**:
  - One-command build & ad-hoc/Developer ID signing (`scripts/build-macos.sh --dmg`, `scripts/sign-local.sh`), compressed `.dmg` packager with SHA-256 & Homebrew Cask sync (`scripts/package-dmg.sh --update-cask`), macOS local installer & uninstaller (`scripts/install-local.sh [--uninstall]`), Quick Actions installer & uninstaller (`scripts/install-quick-actions.sh [--uninstall]`, plus live Settings UI removal), Raycast Script Commands (`integrations/raycast/flip-{convert,new-file,wheel}.sh`), Homebrew Cask (`packaging/homebrew/flip.rb`), repository privacy audit & clean source exporter (`scripts/audit-repository.sh`, `scripts/export-source.sh`), root governance docs (`ARCHITECTURE.md`, `CONTRIBUTING.md`, `ROADMAP.md`, `PUBLIC_RELEASE_REVIEW.md`), and GitHub Actions `macos-15` CI (`.github/workflows/ci.yml`).
