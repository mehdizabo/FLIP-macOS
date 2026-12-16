# Mesh Studio per macOS

Apri **Mesh Studio.command** con un doppio clic. Scegli **Immagini** per generare una mesh da una foto oppure la modalità di pulizia per ridurre una mesh esistente. Indica una cartella di destinazione **nuova** per ogni conversione. La prima apertura compila la finestra SwiftUI.

Mesh Studio funziona indipendentemente da FLIP. I comandi seguenti si eseguono da `tools/mesh-studio`.

## Preparazione

Su Apple Silicon servono gli strumenti da riga di comando di Xcode, Git, [uv](https://docs.astral.sh/uv/) e Python 3.11 (gestibile con uv). Installa solo i componenti necessari. La prima installazione richiede rete; i processi di conversione usano poi i file locali in `.local/`.

| Funzione | Preparazione |
| --- | --- |
| Foto singola → mesh densa | `bash scripts/setup_tripo.sh` per TripoSR. Il checkpoint occupa circa 1,7 GB. |
| Pulizia o riduzione | `bash scripts/setup_curio.sh` con Cargo e Rust, oppure imposta `CURIOMESH_BIN` sul percorso assoluto della CLI standalone. |
| Texture | Installa Blender in `/Applications/Blender.app`. Versione provata: 5.2.3. |
| Ingrandimento della texture | `bash scripts/setup_upscale.sh` per Real-ESRGAN x2plus. |

## Prova con la sedia di esempio

Dopo il setup di TripoSR e CurioMesh, genera la mesh densa e poi usa il suo OBJ come ingresso per la riduzione. Per ripetere la prova scegli nomi di cartella diversi e aggiorna anche il percorso del secondo input.

```sh
uv run --no-project --python 3.11 python -m mesh_studio images .local/tripo/TripoSR/examples/chair.png --output .local/demo-densa
uv run --no-project --python 3.11 python -m mesh_studio clean .local/demo-densa/model.obj --target 3000 --topology quad --output .local/demo-quad
```

Per ottenere direttamente il modello ridotto con texture 4K ingrandita a 8K, dopo aver preparato anche Blender e Real-ESRGAN:

```sh
uv run --no-project --python 3.11 python -m mesh_studio images .local/tripo/TripoSR/examples/chair.png --reduce --target 3000 --texture 4096 --upscale --output .local/demo-texture
```

Apri `model.obj`. Per spostarlo, copia l’intera cartella: il modello con texture usa anche `textured.mtl` e `texture.png`. In `manifest.json` trovi le impostazioni, i tempi e le impronte dei file. Nella prova sulla sedia con obiettivo 3.000 sono usciti 3.242 quad: il numero di facce richiesto è una stima.

## Controlli e limiti

- **Foto singola:** PNG, JPEG o WebP. Preferisci un soggetto isolato con sfondo trasparente. TripoSR stima le superfici nascoste; controlla il retro prima di usare il modello.
- **Qualità:** `--quality standard`, `2k` o `4k` seleziona una griglia di estrazione di 256, 384 o 512. Questi nomi indicano profili di dettaglio geometrico, indipendenti dai pixel della texture.
- **Texture:** ometti `--texture` per esportare solo la geometria. Con `--texture 2048` o `--texture 4096`, Blender trasferisce i colori della mesh densa su un atlante UV. `--upscale` raddoppia le dimensioni di questo atlante. L’ingrandimento non recupera dettagli assenti dalla foto.
- **Riduzione:** aggiungi `--reduce` in modalità immagini. In `clean` è già attiva. Usa `--target` da 24 a 15.000 e `--topology quad` o `--topology tri`. Con `--high-detail` il limite sale a 250.000 e la topologia viene impostata su quad. CurioMesh può discostarsi dal target; per parti OBJ sotto 12 triangoli usa la modalità per dettaglio.
- **Pulizia:** accetta OBJ, GLB, glTF e PLY. `clean --split` opera solo su OBJ e conserva anche i singoli file delle parti. Separa le componenti che non condividono spigoli; non riconosce abiti o arti fusi nella stessa superficie. La posa non viene modificata. Conserva l’originale per materiali e texture.

## Verifica locale

```sh
bash tests/ui_smoke.sh
.local/tripo/bin/python -m unittest discover -s tests
```

Il primo comando compila e apre brevemente la finestra. Per esercitare tutti gli stadi servono anche i relativi programmi e pesi locali.

Licenza del progetto: [GPL-3.0-only](LICENSE). Vedi [componenti e pesi](THIRD_PARTY.md) per le condizioni dei singoli strumenti.
