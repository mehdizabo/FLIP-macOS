# Mesh Studio — licenze e provenienza

Il codice originale in questa directory è distribuito sotto [GPL-3.0-only](LICENSE). La licenza MIT di FLIP resta invariata. Mesh Studio invoca programmi esterni e installa ambienti locali in `.local/`. Il repository non contiene i loro eseguibili o pesi. Per ridistribuire tali componenti occorre rispettare i rispettivi termini, inclusa la disponibilità dei sorgenti ove richiesta.

| Componente | Uso e condizioni |
| --- | --- |
| [CurioMesh standalone](https://github.com/CurioCrafter/CurioMesh/tree/4a459fba2f97560908c2a7b75ff6e987b1103ab9/standalone) | CLI Rust di retopologia, GPL-3.0-or-later secondo Cargo.toml. Dipendenze e attribuzioni nel THIRD_PARTY_NOTICES.md upstream. |
| [Blender](https://www.blender.org/about/license/) | Bake in processo esterno, GNU GPL, installazione separata. |
| [TripoSR](https://github.com/VAST-AI-Research/TripoSR) | Codice MIT; [checkpoint stabilityai/TripoSR](https://huggingface.co/stabilityai/TripoSR) MIT. Lo script verifica il checkpoint con SHA-256. |
| [DINO ViT-B/16](https://huggingface.co/facebook/dino-vitb16) | Solo configurazione Apache-2.0, senza scaricare pesi DINO separati. |
| [Real-ESRGAN](https://github.com/xinntao/Real-ESRGAN) | Codice BSD-3-Clause. Il setup opzionale scarica il [checkpoint x2plus](https://github.com/xinntao/Real-ESRGAN/releases/tag/v0.2.1) e ne controlla SHA-256. Non è stata verificata una licenza distinta per il file dei pesi: non presumere diritti di ridistribuzione dal solo codice. |

Dipendenze Python dirette di TripoSR e upscaling (versioni negli script di setup): PyTorch, NumPy, OmegaConf e scikit-image (BSD-3-Clause), Pillow (HPND), einops e trimesh (MIT), huggingface_hub e transformers (Apache-2.0), imageio (BSD-2-Clause). Python è distribuito sotto licenza PSF; uv è MIT o Apache-2.0. SwiftUI, AppKit e Metal fanno parte degli SDK Apple richiesti su macOS.

Non inclusi: [Hunyuan3D](https://github.com/Tencent-Hunyuan/Hunyuan3D-2.1/blob/main/LICENSE) e [Hunyuan3D-Part](https://github.com/Tencent-Hunyuan/Hunyuan3D-Part) escludono l’UE dal territorio della licenza consultata. [PartPacker](https://huggingface.co/nvidia/PartPacker) è soggetto a termini non commerciali.
