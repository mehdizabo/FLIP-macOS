# Open Issues

<!-- open-issues-ledger next=18 · managed by the plugin, entries are never deleted -->

## Open

### ISSUE-017 · limitation · Linux: non ancora su AUR, niente Flatpak, aggiornamenti non rilevati
- Date: 2026-12-22
- Status: open
- Context: La release v1.0.0-linux si installa con packaging/aur/PKGBUILD (flip-converter-bin, solo x86_64). Non è pubblicata su AUR. Il Flatpak richiede modifiche al codice: nella sandbox mancano hyprctl e gli strumenti del sistema, e scorciatoie e menu scrivono il percorso del binario. La release non è segnata "Latest" per lasciare quella macOS, quindi il controllo aggiornamenti dell'app Linux non la vede.
- Location: packaging/aur/PKGBUILD, src-tauri/src/core/updater.rs, src-tauri/src/core/hyprland_setup.rs
- Impact: Installazione e aggiornamenti passano da git e makepkg

### ISSUE-016 · problem · Due test di engines_integration falliscono a volte se la macchina è carica
- Date: 2026-12-22
- Status: open
- Context: `create_new_builtin_office_ooxml_user_templates_and_readonly_guard` (LibreOffice) e `regression_fixes_pdf_rotation_lock_exif_html_utf8_media_gif_cancel_and_iwork` (annullamento di FFmpeg dopo 80 ms) dipendono dai tempi. Visti fallire su Linux con più suite in parallelo; da soli passano.
- Location: src-tauri/tests/engines_integration.rs
- Impact: Un fallimento della suite completa può essere un falso allarme: rilanciare il singolo test prima di cercare un difetto

### ISSUE-015 · limitation · Linux: parti non ancora provate dal vivo
- Date: 2026-12-22
- Status: open
- Context: Guida, configurazione Hyprland, trascinamento da Folio e conversione sono stati provati in una sessione Hyprland isolata con mouse e tastiera simulati; Drag + Down da Folio anche con mouse e tastiera reali. NON provati: il controllo con installazione automatica dell'ultima pagina della guida (solo test), più monitor, mouse e tastiera reali, combinazione della ruota già usata da un'altra app (solo test), file manager diversi da Folio, GNOME/KDE/Sway/X11. Dopo le modifiche Linux il codice compila su macOS, ma le funzioni dell'app Mac non sono state riprovate; le modifiche alla guida successive al primo commit Linux non sono state compilate su macOS.
- Location: src-tauri/src/core/hyprland_setup.rs, src-tauri/src/host/{linux_session.rs,monitor_linux.rs}, src-tauri/src/engines/bridge_linux.rs
- Impact: Possibili difetti in queste situazioni; provarle a mano prima di una release Linux

### ISSUE-014 · limitation · Linux: Folio non espone i file selezionati
- Date: 2026-12-22
- Status: open
- Context: Folio non offre un modo per leggere la selezione, quindi la scorciatoia apre sempre New File
- Location: src-tauri/src/engines/bridge_linux.rs, src-tauri/src/core/quick_actions.rs
- Impact: Per convertire si usa "Convert with FLIP" nel menu del clic destro o si trascina il file sulla ruota

### ISSUE-013 · limitation · Linux su Wayland: configurazione automatica e Drag + Down solo in parte
- Date: 2026-12-22
- Status: open
- Context: "Set up Hyprland" e il controllo automatico della guida iniziale richiedono hyprland.lua; con hyprland.conf, GNOME, KDE e Sway la scorciatoia va aggiunta a mano. Drag + Down esiste solo su Hyprland, solo per trascinamenti partiti da un file manager e solo premendo il tasto durante il trascinamento. "Remove" toglie le scorciatoie ma non le voci di menu (si tolgono da Settings → Engines & Permissions).
- Location: src-tauri/src/core/hyprland_setup.rs, src-tauri/resources/hyprland/flip.lua
- Impact: Fuori da Hyprland con configurazione Lua serve un passaggio manuale, e il trascinamento con tasto non è disponibile

### ISSUE-012 · limitation · Wave 7 (file impostazioni, aggiornamento verificato, hotkey appunti, tutorial) provata con test, non nell'app
- Date: 2026-12-16
- Status: open
- Context: Gate verdi al merge (Rust 340 lib + suite, clippy -D warnings, tsc 0, bun 131+, build, bridge con `pick-file check`). NON provati nell'app: il pannello AppKit `pick-file open/save` (nessun test headless: apre una UI modale), l'export/import vero attraverso i due pannelli, `Cmd+Shift+F` con un event tap reale, il download di un aggiornamento (non esiste ancora una release macOS pubblicata con `SHA256SUMS`), lo scroll della ruota, l'avviso scuro, l'anteprima testo con Spazio, il tutorial a 4 schede, la sezione Motori cliccabile.
- Location: src-tauri/src/core/{settings_io.rs,updater.rs,preferences.rs}, src-tauri/src/host/{commands.rs,monitor.rs}, native-bridge/Sources/{FilePanels.swift,Monitor.swift,main.swift}, src/views/{WheelView.ts,SettingsView.ts,OnboardingView.ts}, src/ipc.ts
- Impact: Da provare a mano: Impostazioni ▸ Generale ▸ File delle impostazioni (Esporta…/Importa…), Impostazioni ▸ About ▸ Aggiornamenti (Controlla ora → se c'è una versione più nuova → Scarica e verifica), `Cmd+Shift+F` con un'immagine negli appunti, rotella sulla ruota aperta, Spazio su un .txt, prima schermata del tutorial.
- Nota: per provare il download serve una release con un asset macOS e un `SHA256SUMS`; senza `SHA256SUMS` il download si rifiuta per design.

### ISSUE-011 · limitation · Wave 6 (arco ultimo target, motori, Z, waveform, provino WCAG) provata con test, non nell'app
- Date: 2026-12-16
- Status: open
- Context: Gate verdi (306 test Rust, 131 TS, clippy, build). Non provati nell'app reale: l'arco ambra (dipende dal payload vivo e da una conversione precedente), il tasto `Z` nel drag, il tool forma d'onda dal trascinamento, l'installazione di un motore (il comando è testato con un brew finto; un'installazione vera cambia il sistema), il provino WCAG dentro il WebView con un'immagine vera.
- Location: src/views/{WheelView.ts,SettingsView.ts}, src/{wheelGeometry.ts,contrast.ts,ipc.ts}, src-tauri/src/host/{mod.rs,commands.rs}, src-tauri/src/core/{engine_advice.rs,preferences.rs}, native-bridge/Sources/MediaAndDocs.swift
- Impact: Provare nell'app: convertire un PNG in JPEG e riaprire la ruota sullo stesso PNG (arco ambra), selezionare file e premere Z, trascinare un MP3 e usare "Forma d'onda", aprire Spazio su un'immagine e leggere il badge WCAG, installare pandoc da Impostazioni.
- Nota: restano fuori da questa wave, e quindi dalla parità dichiarata: import/export impostazioni e self-update (mancano un file dialog e un client HTTP tra le dipendenze; il self-update non è verificabile finché non esiste una release pubblicata) e l'hotkey globale per gli appunti.

### ISSUE-010 · limitation · Wave 5 (fedeltà dati, strip immagini/PDF, PDF/A, trascrizione) provata con test e CLI, non nell'app
- Date: 2026-12-15
- Status: open
- Context: Tutto verde nei gate (Rust 347 test, clippy, tsc, 113 test TS, bridge ricostruito). Provati dal vivo solo: `strip-metadata` e `pdfa-inspect` del bridge su PDF sintetici, e la ricetta Ghostscript esatta (gs 10.08 installato) con DocInfo/PieceInfo reali. NON provati: conversione PDF/A dentro l'app, strip da trascinamento, trascrizione whisper reale con un file lungo (i test usano whisper finti), CSV con `sep=` trascinato dal Finder.
- Location: src-tauri/src/engines/{data.rs,image_tools.rs,pdfa.rs,transcribe.rs}, native-bridge/Sources/MediaAndDocs.swift
- Impact: Provare nell'app: un CSV `;` con codici `00123` → JSON/TSV, uno strip di un WebP/JPEG con C2PA, uno strip di un PDF con commenti, una conversione PDF/A di un PDF con autore/titolo, una trascrizione lunga.
- Note: la fine su inattività (15 s) presuppone che whisper-cli emetta almeno una riga di progresso per segmento; se un modello molto lento resta muto oltre 15 s con il file già completo, la trascrizione verrebbe chiusa in anticipo (il caso opposto, silenzio totale, fallisce dopo 10 minuti).

### ISSUE-009 · limitation · Wave 4 (merge PDF con formato pagina, Strip Metadata PDF, waveform, video target size, cartelle, Group by type) provata solo con test
- Date: 2026-12-15
- Status: open
- Context: Tutto verde nei gate (Rust + TS + bridge Swift ricostruito), ma non vista dal vivo: pill `A`/`G` e tasti nel drag non provati nella finestra reale (nessun accesso TCC/input in sessione), waveform audio mai disegnata a schermo, `--target-size-mb` provato solo via CLI/fake-ffmpeg, archiviazione di una cartella reale trascinata non provata (il pass-through nativo è stato esteso in Monitor.swift/FinderBridge.swift), Strip Metadata verificato su PDF sintetici
- Location: src-tauri/src/{engines/mod.rs,engines/media.rs,engines/pdf.rs,engines/archive.rs,core/policy.rs,host/*}, native-bridge/Sources/{MediaAndDocs.swift,Monitor.swift,FinderBridge.swift}, src/views/WheelView.ts
- Impact: Provare nell'app: merge di 2 PDF con `A` (anche durante un drag), Strip Metadata su un PDF con commenti, waveform su un MP3, ricetta video con max size, ZIP di una cartella trascinata, pill Group by type su una selezione mista

### ISSUE-008 · limitation · Wave 3 (Pandoc, repack archivi, SRT/VTT da audio, geo, varianti Excel, Blur) provata solo con test
- Date: 2026-12-15
- Status: open
- Context: Tutto verificato con test Rust/TS e gate verdi, ma non dal vivo: Pandoc non è installato su questa macchina (percorso Pandoc verificato con uno script pandoc finto), whisper non è stato eseguito su file reali, e i nuovi formati/il tool Blur non sono stati visti nella ruota dell'app
- Location: src-tauri/src/engines/{document.rs,archive.rs,transcribe.rs,geo.rs,data.rs,image_tools.rs}, src/ipc.ts, src/icons.ts
- Impact: Provare nell'app: ruota con uno ZIP (repack TAR/TGZ/GZ/7Z), un MP3 con Whisper (SRT/VTT), un .xlsm/.ods, un .gpx, il tool Blur su una foto, e i target Pandoc con `brew install pandoc`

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

- **RAR in creazione**: l'archivio RAR si estrae (`unrar`/`unar` di sistema) ma non si crea; servirebbe il CLI `rar` di RARLAB, non incluso.
- **GPS nelle foto incorporate nei PDF** (Strip Metadata): rimossi metadati di documento, XMP di pagina, PieceInfo e autori dei commenti (con ricontrollo del file prima della consegna); il GPS dentro le immagini JPEG incorporate resta, perché PDFKit ricopia gli stream `DCTDecode` byte per byte e la rimozione richiederebbe una riscrittura a basso livello dell'xref. Il caso resta contato in `unstrippableGPS` nel risultato.
- **AMR in scrittura**: questo FFmpeg non compila un encoder AMR; resta solo in lettura.
- **AMR/APE in scrittura**: nessun encoder in questo FFmpeg (restano in lettura). Da wave 3: repack archivio→archivio (ZIP/TAR/TGZ/GZ/7Z), Pandoc-only (ADOC/IPYNB/ORG/TEX/TYP/PPTX) e SRT/VTT da audio con Whisper **sono implementati** (richiedono Pandoc o Whisper installati).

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
