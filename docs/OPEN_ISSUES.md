# Open Issues

<!-- open-issues-ledger next=7 · managed by the plugin, entries are never deleted -->

## Open

### ISSUE-007 · limitation · Funzioni wave 1 (hold-to-open, watch folders, recipes, undo) provate solo con test
- Date: 2026-12-15
- Status: open
- Context: Undo/watch folders/recipes hanno test Rust unit; hold-to-open compila (bridge Swift) e ha l'evento `trigger_hold_wheel` gestito in monitor.rs ma non è stato provato dal vivo con accessibilità/eventi mouse reali
- Location: native-bridge/Sources/Monitor.swift, HoldRing.swift, src-tauri/src/host/watch.rs, commands.rs
- Impact: Verificare nella app: hold sul file Finder (ring dopo 0,5s, wheel a 3s), cartella monitorata reale, recipe su conversione, tray Undo

### ISSUE-004 · limitation · Lettura di APE e AMR non provata con file veri
- Date: 2026-12-09
- Status: open
- Context: Questo FFmpeg non ha encoder APE/AMR per creare un file di prova; DTS invece provato (→ MP3/FLAC ok) e ora anche in scrittura (dca, -strict -2). AMR resta solo lettura: nessun encoder AMR in questo ffmpeg
- Location: src-tauri/src/core/policy.rs AUDIO_FFMPEG_ONLY_EXTS
- Impact: Probabile che funzioni via FFmpeg, ma non verificato

### ISSUE-005 · limitation · Nuovi formati non visti dal vivo nella ruota
- Date: 2026-12-09
- Status: open
- Context: Provati con CLI, test Rust e bun; icone verificate da test, non a occhio nella app (ora anche HEVC/MPEG/MPG/DIVX/XVID/RMVB/DTS/RA/WMA/TSV/INI/JSONL)
- Location: src/icons.ts, ruota
- Impact: Possibili problemi di impaginazione con molte voci video

### ISSUE-006 · decision · App installata in /Applications non aggiornata
- Date: 2026-12-09
- Status: open
- Context: Le modifiche sono in [Unreleased]; ricostruire FLIP.app richiede rifirma e ri-concessione di Accessibilità (nota TCC); DMG e cask 0.6.1 già pubblicati
- Location: /Applications/FLIP.app, scripts/build-macos.sh
- Impact: I nuovi formati non sono nell'app che Capo usa finché non si ricostruisce

## Non-goals dichiarati (parità 1.0.4)

- **3D / vettori / geo** (STL OBJ PLY GLB GLTF 3MF DAE FBX, SVG↔DXF, GPX/KML/GeoJSON): richiede un renderer mesh e conversione vettoriale, non esistono crate Rust maturi equivalenti al motore Windows.
- **Ebook Calibre** (MOBI, AZW3, KEPUB, LIT, LRF, PDB): dipende da Calibre installato dall'utente, non incluso nel port.
- **Office legacy / LibreOffice** (DOC, XLS, XLSM, XLTX, XLSB, ODT/ODS/ODP, PPT, PUB, WPS e conversioni Office→XLSX): richiede LibreOffice come motore esterno; il port non lo integra.
- **AMR in scrittura**: questo FFmpeg non compila un encoder AMR; resta solo in lettura.
- **Repack archivio→archivio** (es. ZIP→TAR): non offerto; estrazione UNZIP sì.
- **Pandoc-only** (ADOC, IPYNB, ORG, TEX, TYP, PPTX) e conversioni via Whisper verso SRT/VTT: opzionali, richiedono Pandoc/Whisper installati e il routing non è ancora nel port.

## History

### ISSUE-001 · decision · Quali lacune verso FLIP 1.0.4 implementare nel port macOS
- Date: 2026-12-09
- Status: resolved
- Context: Confronto 0.6.1 vs upstream v1.0.4: mancano motori 3D/vettori/geo, archivi tar/gz/7z, LibreOffice, Calibre, dati jsonl/tsv/ini, strumenti e funzioni (watch folder, undo, preset, hold-to-open...)
- Location: FLIP-macOS-port src-tauri/src/core/policy.rs
- Impact: Decide il prossimo lavoro sul port
- Resolved: 2026-12-15
- Resolution: Wave 2 di parità — chiusi 609 gap (1233 → 624): target media HEVC/MPEG/MPG/DIVX/XVID/RMVB/MD/RA/WMA/DTS, audio completo da video, GIF→media, archivi TAR/TGZ/GZ/7Z/RAR/CBZ, dati TSV/INI/JSONL, PDF/A da immagini/dati/documenti. Non-obiettivi dichiarati: 3D/vettori/geo, Calibre, Office legacy/LibreOffice, AMR in scrittura, repack archivio→archivio, Pandoc-only.

### ISSUE-002 · decision · Cosa fare del lavoro non committato su policy/media/mod (formati audio/video estesi e sottotitoli)
- Date: 2026-12-09
- Status: resolved
- Context: 564 righe modificate e non committate sul ramo feat/0.6-tools, non provate in questa sessione
- Location: FLIP-macOS-port working tree
- Impact: Chiude parte delle lacune FFmpeg se completato
- Resolved: 2026-12-09
- Resolution: Capo: 'Sì, procedi' (completare e committare il lavoro non committato)
- Log 2026-12-09: close — Capo: 'Sì, procedi' (completare e committare il lavoro non committato)

### ISSUE-003 · problem · Test di parità e nota brain basati su FLIP 0.5.1, non su 1.0.4
- Date: 2026-12-09
- Status: resolved
- Context: original_flip_parity.rs dice 0 mancanti ma contro 1.0.4 mancano molte estensioni
- Location: src-tauri/tests/original_flip_parity.rs
- Impact: Falsa garanzia di parità
- Resolved: 2026-12-09
- Resolution: Fatto: tests/original_flip_1_0_4_parity.rs + registro tests/fixtures/flip-1.0.4-gaps.txt, commit d48c8d7
- Log 2026-12-09: close — Fatto: tests/original_flip_1_0_4_parity.rs + registro tests/fixtures/flip-1.0.4-gaps.txt, commit d48c8d7
