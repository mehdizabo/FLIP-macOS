# Linux shortcuts

Su Linux, `flip wheel` senza `--mode` è automatico: si apre in modalità
**Converti** se ci sono file selezionati o passati come argomenti, altrimenti
in **Nuovo File**. Non serve specificare `--mode`.

Gli eventi globali di tastiera e mouse non sono osservabili da FLIP su Wayland
puro: il compositore possiede le scorciatoie e gli eventi nativi non transitano
da XWayland. In quel caso FLIP gira in modalità *command-only* e va aperto dal
bind del compositore. Su X11 invece il monitoraggio XInput2 funziona in app.

La combinazione predefinita è `Alt+Shift+Space` (impiegabile anche la tua
`idleShortcut` da Impostazioni → Scorciatoie). Il tasto di drag (`Down` di
default) funziona in app solo su X11; su Hyprland lo aggiunge la guida
iniziale (vedi sotto), sugli altri Wayland resta disponibile solo il trigger idle via bind.

| Sessione | Come aprire la ruota | Drag + Down |
|---|---|---|
| **X11** | Combinazione idle intercettata in app | Funziona in app |
| **Hyprland** | **Set up Hyprland** nella guida iniziale (vedi sotto) | Incluso |
| **GNOME** | Impostazioni → Tastiera → Scorciatoie personalizzate → nuova scorciatoia che esegue `flip wheel` | Non disponibile |
| **KDE** | Impostazioni di sistema → Scorciatoie → Scorciatoie personalizzate → nuova scorciatoia che esegue `flip wheel` | Non disponibile |
| **Sway** | Nella config: `bindsym Alt+Shift+Space exec flip wheel` | Non disponibile |

Note:

- Il percorso del comando deve essere quello installato (es.
  `~/.local/bin/flip`). Il bind va creato una sola volta.
- FLIP scrive nella configurazione del compositore solo su Hyprland e solo
  quando premi **Set up Hyprland**. Altrove l'onboarding e le Impostazioni mostrano l'avviso quando
  il backend è in fallback Wayland.
- In una sessione Wayland il monitoraggio XInput2 resta spento anche se
  XWayland è attivo: vedeva solo una parte degli eventi e apriva la ruota per
  trascinamenti mai avvenuti.

## Folio su Hyprland

Folio non comunica quali file sono selezionati, quindi il bind apre sempre la
ruota «New File». Per convertire:

- clic destro sul file → **Convert with FLIP** (si installa da Settings →
  Engines & Permissions → Install Quick Actions, in
  `~/.local/share/folio/plugins/flip/`; compare alla prossima apertura di Folio);
- oppure apri la ruota col bind, prima o durante il trascinamento, e rilascia
  il file sul formato;
- oppure premi `Down` mentre trascini.

Appena il puntatore si muove sulla ruota, FLIP riceve il nome del file e mostra
i formati compatibili.

La cartella dei nuovi file è quella aperta in Folio, letta dalla cartella di
lavoro del suo processo. Se è già visibile in una finestra, FLIP porta in primo
piano quella invece di aprirne un'altra.

## Configurazione automatica su Hyprland

Nell'ultimo passo della guida iniziale (Settings → Setup Tour…) e in Settings →
Shortcuts c'è **Set up Hyprland**. Con un clic FLIP:

1. copia `hyprland.lua` in `hyprland.lua.bak.<data>`;
2. scrive `~/.config/hypr/flip.lua` con la scorciatoia della ruota e l'apertura
   con `Down` durante un trascinamento;
3. aggiunge in fondo a `hyprland.lua` la riga che lo carica;
4. installa le voci di menu per i file manager;
5. ricarica Hyprland e controlla che le scorciatoie ci siano davvero. Se
   qualcosa non va, rimette tutto com'era.

Se hai già un bind per `flip wheel` resta il tuo; se la combinazione è usata da
altro, FLIP non la tocca e te lo dice. Cambiando le scorciatoie nelle
Impostazioni `flip.lua` si aggiorna da solo. **Remove** toglie file e riga.

Serve la configurazione Lua di Hyprland (`hyprland.lua`); con quella vecchia
(`hyprland.conf`) i bind vanno aggiunti a mano.

Drag + `Down`: Wayland non avvisa le app di un trascinamento finché non passa
sopra una loro finestra, quindi se ne accorge Hyprland. Vale solo per i
trascinamenti che partono da un file manager; altrove il tasto resta normale.
