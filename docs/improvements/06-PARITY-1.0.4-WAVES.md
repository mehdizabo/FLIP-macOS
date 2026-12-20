# 06 — Parità con FLIP Windows 1.0.4: catene, LibreOffice, Calibre (piano)

Status (2026-12-17): **Wave A implemented and verified** on `feat/0.6-tools`. Reference and documentation work can run alongside the 3D track. The route baseline must pass before Wave A begins. No push or release without explicit approval.

## Progress and verification

Mark a step complete only after reviewing its changes and running the relevant checks. Record the revision, measured result and local commit here as each wave closes.

- [x] **0.1 — Windows reference:** official tag v1.0.4 is the newest release (2026-12-08). Shallow clone of the tag at `../FLIP-v1.0.4`, commit `e7195063175684b91e8120e1ff7ae187b664ba9d`. `main` is one commit ahead and touches only packaging, the edge-aura window and asset scripts, with no routing change.
- [x] **0.2 — Documentation:** superseded non-goals removed from `docs/OPEN_ISSUES.md`; RAR, GPS-in-PDF and AMR limitations kept. The routing contract in §5 was corrected against the real C# source: ten statements in the first draft were wrong or imprecise, notably the per-hop depth cost, the text bridge being a hard rejection, audio versus video transcription rules, wheel ordering, and the non-existent `IsEdgeCompatible` symbol.
- [x] **0.3 — Route baseline:** `src-tauri/tests/original_flip_1_0_4_routes.rs` compares the port against a deterministic transcription of `RoutePlanner`. Fixture `flip-1.0.4-route-gaps.txt`: **16 source extensions, 93 missing routes within three hops (51 at two, 42 at three)**. Gate `cargo test --offline --test original_flip_1_0_4_routes` passes, and regeneration is byte-identical.
- [ ] **0.4 — Improve the baseline model:** the comparison graph holds direct edges only and does not model `IsUsableEdge`, engine availability or costs, so 93 is a lower bound. Widen it before treating the numbers as the Wave A target.
- [x] **A — Route planner and execution:** capability-filtered chains of up to three hops use the shared dispatcher. PDF → BMP → GIF verified with real engines; cancellation and second-hop failure are covered by staging tests. On the same comparison baseline, remaining gaps fell from 93 to 59; the direct-only ledger is unchanged. Live wheel gestures remain to be checked.
- [x] **A follow-up — Bounded batch execution:** up to two audited in-process units per batch, with stable result ordering and monotonic progress. The audited PDF → BMP → GIF route can now share the pool; other engine-backed chains remain serial. A scheduler test proves overlap for eligible units, and real batch tests verify delivery, filename collisions and multi-page rejection without affecting valid peers. The native bridge checks the 40-megapixel limit before allocating a PDF raster.
- [ ] **B — Optional LibreOffice engine:** pending Wave A.
- [ ] **C — Optional Calibre engine:** pending Wave B.
- [ ] **D — Optional formats:** deferred until the main waves are complete.
- [ ] **1.0.0 acceptance:** run the full gates and record manual checks still owed.

## 1. Decisioni prese (Capo, 2026-12-17)

| Domanda | Risposta |
|---|---|
| LibreOffice e Calibre come motori esterni **opzionali** (non inclusi, rilevati se installati) | **Sì** |
| Catene multi-passaggio (fino a 3 salti, come il RoutePlanner di Windows) | **Nella 1.0.0** |
| AMR in uscita, creazione RAR, JPEG XR | Non confermati come non-obiettivi: **ultima ondata**, se c'è margine |

## 2. Dove siamo (numeri veri, non quelli dei documenti vecchi)

`tests/fixtures/flip-1.0.4-gaps.txt` dopo il 3D: **250 coppie dirette su 73 estensioni sorgente**.

| Blocco | Coppie | Chiuso da |
|---|---|---|
| Office / LibreOffice | 122 | Ondata B |
| Ebook / Calibre | 85 | Ondata C |
| AMR in uscita | 43 | Ondata D (facoltativa) |

Lacune **non contate** dal registro: catene fino a 3 salti (ondata A), JPEG XR `wdp`/`jxr` (~34 coppie), creazione RAR.

## 3. Regole di esecuzione (come le ondate 0.6)

- Formato `/assign`: `.assign/RULES.md` + `P*.md`. **Una ondata alla volta**; i file della N+1 si scrivono dopo la fusione della N.
- **Un solo proprietario per file condiviso** in ogni ondata: `engines/mod.rs` (detect_tools, dispatch), `core/policy.rs`,
  `core/engine_advice.rs`, `core/preferences.rs`, `src/i18n.ts`, liste token TS↔Rust, `CHANGELOG.md`, il registro di parità.
- Worker normale DeepSeek; Haiku solo se Capo lo chiede **e** con contesto < 100k. I report dei worker non bastano:
  il lead rilancia i gate.
- Gate del lead dopo ogni fusione: `pnpm exec tsc --noEmit`, `bun test`, `cargo clippy --all-targets -- -D warnings`,
  `cargo test` (**intera**, non solo `--lib`), typecheck swiftc, `./scripts/audit-repository.sh`.
- Nuovo campo nel payload della ruota → passa da `WheelStatePayload::apply_inspection` (`host/mod.rs`), un solo punto.
- La prova visiva (ruota, pagine, etichette) resta a Capo in `ACCEPTANCE.md`.

## 4. Ondata 0 — Pulizia e misura (piccola, prima di tutto)

1. **Fonte upstream.** In locale c'è solo la 1.0.1 (`FLIP-main-latest-update-from-git-extracted`, ha già
   `src/Flip/Routing/RoutePlanner.cs`). Riclonare il tag `v1.0.4` di `github.com/thetinyfoundry/FLIP` accanto agli altri
   e controllare se esistono tag più recenti: se sì, Capo decide se il riferimento sale.
2. **Documenti superati:** in `docs/OPEN_ISSUES.md` togliere 3D/vettori/QuickLook 3D dai non-obiettivi (sono entrati);
   sistemare l'intestazione del registro che cita 390; LibreOffice e Calibre escono dai non-obiettivi (decisione §1).
3. **Misura delle catene.** Nuovo test `tests/original_flip_1_0_4_routes.rs` + fixture `flip-1.0.4-route-gaps.txt`:
   applica le regole di `FindRoutes`/`IsSensibleRoute` (§5) al grafo upstream già ricostruito in
   `original_flip_1_0_4_parity.rs` e scrive cosa Windows raggiunge in ≤3 salti che il port non offre. Stesso meccanismo
   `FLIP_UPDATE_PARITY=1`. È il numero che dice quanto vale l'ondata A.

Accettazione: test verde, fixture committata, numero riportato in questo documento.

## 5. Ondata A — Pianificatore di percorsi (1.0.0)

**Obiettivo:** ogni formato raggiungibile in ≤3 salti con i motori presenti compare nella ruota e si converte, con
risultato atomico. Il pianificatore è generico: le ondate B e C aggiungono archi, non logica.

File nuovi: `src-tauri/src/core/routing.rs` (grafo, ricerca, regole), `src-tauri/src/engines/route_exec.rs` (esecuzione).
Proprietario unico di `policy.rs` e `engines/mod.rs` in questa ondata.

Contratto verificato sul sorgente v1.0.4 (`e7195063`, `src/Flip/Routing/RoutePlanner.cs`). I punti sotto sostituiscono
la descrizione approssimativa della prima stesura: sono stati letti nel codice, non dedotti.

- Archi = `SupportedEdges` dei motori registrati, filtrati da `IsAvailable(settings)` e `IsUsableEdge`. Costo del
  cammino = Σ `base_cost` con il bonus di priorità sottratto per arco (`max(1, 15 - index*3)`, minimo 1) **più
  `depth × 25` a ogni espansione**: un cammino a 2 salti paga 25, uno a 3 salti 75. Massimo **3 salti** anche se il
  chiamante ne chiede di più; per profondità si tiene il cammino più economico per `(estensione, ponte di testo)`.
- Potatura: niente prosecuzione dopo `pdfa` o `doc`; sorgente raster non prosegue dopo `pdf`; audio resta audio; video
  resta video/audio; GIF intermedio non torna in ffmpeg; video → `gif`/`webp` solo a 1 salto; DOCX → PDF solo diretto e
  solo con `libreoffice` o `pdf_builtin`; `.doc` è esattamente `pdf → docx` (`pdf_builtin`) poi `docx → doc`
  (`libreoffice`). Sorgenti testo/markup/dati/fogli non passano da PDF verso raster (tranne `pdf → pdfa`).
- Audio → `txt`/`srt` a 1 salto vale con qualunque motore; **video** → `txt`/`srt` richiede Whisper come primo salto, e
  le uscite dirette `vtt`/`md` di Whisper sono bloccate dalla regola dei media.
- Il "ponte di testo" è un **rifiuto secco**, non una penalità: si marca per le sorgenti con struttura visiva e la
  destinazione con struttura visiva viene scartata.
- Ordine nella ruota: prima i fissati dall'utente, poi `GetNaturalTargetOrder` (indice della lista di priorità, altrimenti
  100 a 1 salto o `200 + salti*10`), poi numero di salti, grado, costo, forma canonica, lunghezza estensione, estensione.
  Un multiselto presente nella lista di priorità può quindi superare un diretto assente. Selezione mista: un formato
  compare solo se raggiungibile da **tutte** le sorgenti.
- Esecuzione: cartella di staging per lavoro, un salto alla volta, annullamento tra un salto e l'altro, errore che dice
  quale salto è fallito, commit atomico con le regole di naming in uso, staging cancellato anche in caso di errore.
  Le uscite multi- artefatto o multi-pagina sono ammesse e numerate `.page-NNN`: non è garantito "un solo file finale".
- Corretto: in v1.0.4 **non esiste** `IsEdgeCompatible`; la tabella dei filtri LibreOffice Writer/Calc/Impress vive in
  `RoutePlanner.IsUsableEdge` (correzione da applicare anche all'ondata B).
- Avvertenza di misura: la ricostruzione del grafo in `original_flip_1_0_4_parity.rs` contiene solo gli archi diretti e
  non modella `IsUsableEdge`, disponibilità dei motori né costi. La fixture delle catene è quindi una stima per difetto
  finché non si ricostruisce anche quella semantica.

Test: unità sulle regole (un test per regola), cammini noti (`epub → png` via PDF, `heic → pdf`, `mkv → flac`),
nessun cammino audio → documento, atomicità con un salto finto che fallisce al 2°, regressione: le uscite dirette non
cambiano ordine. Rigenerare le due fixture di parità.

Rischio: la ruota si allunga (video già ~31 voci, 4 pagine). Limite proposto: le voci a 2–3 salti vanno dopo le dirette,
nella pagina "+ EXTRA" come su Windows. Da guardare dal vivo.

## 6. Ondata B — Motore LibreOffice (opzionale, 122 coppie)

File nuovo: `src-tauri/src/engines/office.rs`.
- Rilevamento: preferenza `libreoffice_path` → `/Applications/LibreOffice.app/Contents/MacOS/soffice` → PATH Homebrew;
  `FLIP_DISABLE_LIBREOFFICE=1` per i test. Nuovo flag in `EngineCapabilities`.
- Esecuzione: `soffice --headless --norestore --convert-to <ext[:filtro]> --outdir <staging> <file>` con
  `-env:UserInstallation=file://<profilo temporaneo>` (evita il blocco se LibreOffice è già aperto), timeout, una
  conversione alla volta (LibreOffice è a istanza singola), controllo che il file d'uscita esista e non sia vuoto.
- Archi: la tabella dei filtri Writer/Calc/Impress di `IsEdgeCompatible` upstream (DOCX/ODT/RTF/TXT solo da
  testo; XLSX/ODS solo da fogli; PPTX/ODP solo da presentazioni; HTML da testo e fogli).
- Priorità: i motori nativi vincono (Pages/Numbers/Keynote, bridge, Pandoc); LibreOffice copre ciò che manca.
  Prima priorità: **ingressi oggi illeggibili** PPT, WPS, XLSB, PUB, poi ODP → PDF/PPTX, poi DOCX → DOC.
- `engine_advice`: "Installa LibreOffice per sbloccare …" con le estensioni selezionate. Campo percorso in Impostazioni.
- Test con un `soffice` finto (come il Pandoc finto) + test reali `#[ignore]` se LibreOffice è installato.

Accettazione: ~122 righe in meno nel registro diretto (quelle che restano vanno motivate), e la misura delle catene si
aggiorna (LibreOffice moltiplica i cammini).

## 7. Ondata C — Motore Calibre (opzionale, 85 coppie)

File nuovo: `src-tauri/src/engines/ebook.rs`.
- Rilevamento: preferenza → `/Applications/calibre.app/Contents/MacOS/ebook-convert` → PATH;
  `FLIP_DISABLE_CALIBRE=1`.
- Ingressi nuovi: MOBI, AZW3, KEPUB, LIT, LRF, PDB. Uscite nuove: le stesse più EPUB/FB2/PDF/TXT da quelle sorgenti, e
  EPUB/FB2/PDF/TXT/CBZ → AZW3/MOBI/KEPUB/LIT/LRF/PDB.
- EPUB ↔ PDF/TXT nativi restano nativi; Calibre solo dove manca.
- File con DRM → errore chiaro ("ebook protetto da DRM"), nessun file. Timeout lungo (Calibre è lento sui PDF).
- Priorità: MOBI/AZW3/KEPUB → EPUB/PDF prima di tutto; LIT/LRF/PDB in fondo.
- `engine_advice`, Impostazioni, test con `ebook-convert` finto + reali `#[ignore]`.

Accettazione: ~85 righe in meno nel registro, misura delle catene aggiornata.

## 8. Ondata D — Code (facoltativa, solo se resta margine)

| Voce | Cosa vuol dire | Costo |
|---|---|---|
| AMR in uscita (43) | Salvare in AMR, formato vocale dei vecchi telefoni | FFmpeg con `libopencore-amrnb` (non c'è in quello di brew): ricompilarlo o un binario a parte. Valore basso |
| Creazione RAR | Creare archivi `.rar` (leggerli già funziona) | Serve il programma `rar` di RARLAB, a pagamento: si può solo rilevarlo se l'utente lo ha. Valore basso |
| JPEG XR `wdp`/`jxr` (~34) | Formato immagine Microsoft, raro fuori da Windows | Lettura con `jxrlib` (`JxrDecApp`) come motore opzionale. Valore basso |

## 9. Chiusura 1.0.0

Dopo A, B, C (e D se fatta): gate interi, `ACCEPTANCE.md` aggiornato (catene, LibreOffice, Calibre), prova dal vivo di
Capo, poi DMG nuovo con `SHA256SUMS`. Push e release solo con il suo OK. Le voci aperte di `docs/OPEN_ISSUES.md`
(ISSUE-004…012) vanno chiuse o rimandate una per una con Capo prima di dichiarare finito.
