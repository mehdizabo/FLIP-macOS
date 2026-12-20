# FLIP for macOS — privacy / Informativa sulla privacy

Last updated / Ultimo aggiornamento: 16 December 2026 / 16 dicembre 2026

Applies to the macOS port of FLIP (the `mehdizabo/FLIP-macOS` builds).
Vale per il port macOS di FLIP (build di `mehdizabo/FLIP-macOS`).

## English

**FLIP does not collect personal information.** It has no account, advertising, analytics or telemetry. Nothing about you or your files leaves your Mac unless you start it.

**Your files.** FLIP reads the files you choose and converts them on your Mac; nothing is uploaded. Temporary copies live in your macOS temporary folder (`$TMPDIR`) only while a conversion or a preview runs.

**What FLIP stores on your Mac.** Preferences in `~/Library/Application Support/FLIP/settings.json`: general options, watch-folder rules, presets, the last 10 conversions (file name, formats, output path, time), the last successful target per source extension and your own templates folder. You can clear the history in the app's History section; deleting that folder removes everything.

**Keyboard, mouse and clipboard.** To open the wheel where you drag, FLIP asks for Accessibility permission and watches mouse drags and the shortcuts you configure (the monitor only reacts to those shortcuts and to hold/drag gestures; it does not record what you type). It reads the clipboard only when you use a command that needs it — the "From Clipboard" file type or the clipboard shortcut.

**Network connections.** FLIP connects only for an action you start:

- checking for updates on GitHub (the public Releases API, optionally downloading the package and its `SHA256SUMS`);
- installing an optional engine with Homebrew (pandoc, ffmpeg, ghostscript), which contacts Homebrew's servers;
- opening a link in your browser (the project page, the releases page, the support page).

Those services see the technical data of a normal connection, such as your IP address, under their own policies.

**Other programs.** FLIP runs the optional engines you installed (FFmpeg, Pandoc, Ghostscript, Whisper) on your Mac; it does not send your files to them over the network.

**Children.** FLIP collects no data from anyone, including children.

**Contact.** Open an issue at <https://github.com/mehdizabo/FLIP-macOS/issues>. Do not include personal files or data.

## Italiano

**FLIP non raccoglie dati personali.** Non ci sono account, pubblicità, statistiche né telemetria. Nulla che riguardi te o i tuoi file esce dal tuo Mac se non sei tu a chiederlo.

**I tuoi file.** FLIP legge i file che scegli e li converte sul tuo Mac; niente viene caricato online. Le copie temporanee stanno nella cartella temporanea di macOS (`$TMPDIR`) solo mentre una conversione o un'anteprima è in corso.

**Cosa resta sul tuo Mac.** Le preferenze in `~/Library/Application Support/FLIP/settings.json`: opzioni generali, regole delle cartelle automatiche, preset, ultime 10 conversioni (nome del file, formati, percorso di uscita, orario), l'ultimo formato riuscito per estensione e la tua cartella di modelli. Puoi svuotare la cronologia dalla sezione Cronologia dell'app; cancellando quella cartella sparisce tutto.

**Tastiera, mouse e appunti.** Per aprire la ruota dove trascini, FLIP chiede il permesso di Accessibilità e osserva trascinamenti e le scorciatoie che hai impostato (il monitor reagisce solo a quelle scorciatoie e ai gesti di pressione/trascinamento; non registra ciò che digiti). Legge gli appunti solo quando usi un comando che li richiede — il tipo di file "From Clipboard" o la scorciatoia degli appunti.

**Connessioni di rete.** FLIP si collega solo per un'azione che avvii tu:

- controllo degli aggiornamenti su GitHub (API pubblica delle Release, ed eventualmente download del pacchetto e del suo `SHA256SUMS`);
- installazione di un motore opzionale con Homebrew (pandoc, ffmpeg, ghostscript), che contatta i server di Homebrew;
- apertura di un link nel browser (pagina del progetto, delle release, pagina di supporto).

Quei servizi vedono i dati tecnici di una connessione normale, come l'indirizzo IP, secondo le proprie informative.

**Altri programmi.** FLIP esegue sul tuo Mac i motori opzionali che hai installato (FFmpeg, Pandoc, Ghostscript, Whisper); non manda i tuoi file a loro via rete.

**Bambini.** FLIP non raccoglie dati da nessuno, bambini compresi.

**Contatti.** Apri una issue su <https://github.com/mehdizabo/FLIP-macOS/issues>. Non includere file o dati personali.
