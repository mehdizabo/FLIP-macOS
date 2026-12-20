# Mesh Studio — licenses and provenance

The original code in this directory is distributed under [GPL-3.0-only](LICENSE). FLIP's MIT license remains unchanged. Mesh Studio invokes external programs and installs local environments in `.local/`. The repository does not contain their executables or weights. Redistributing those components requires complying with their respective terms, including source availability where required.

| Component | Use and terms |
| --- | --- |
| [CurioMesh standalone](https://github.com/CurioCrafter/CurioMesh/tree/4a459fba2f97560908c2a7b75ff6e987b1103ab9/standalone) | Rust retopology CLI, GPL-3.0-or-later according to Cargo.toml. Dependencies and attributions in the upstream THIRD_PARTY_NOTICES.md. |
| [Blender](https://www.blender.org/about/license/) | Bake in an external process, GNU GPL, separate installation. |
| [COLMAP / pycolmap](https://github.com/colmap/colmap) | Multi-view camera alignment on CPU, BSD-3-Clause. Depth estimation and meshing use NumPy and [SciPy](https://scipy.org/) (BSD-3-Clause); Pillow (HPND) loads the photos. No model weights required. |
| [TripoSR](https://github.com/VAST-AI-Research/TripoSR) | MIT code; [stabilityai/TripoSR checkpoint](https://huggingface.co/stabilityai/TripoSR) MIT. The script verifies the checkpoint with SHA-256. |
| [TRELLIS](https://github.com/microsoft/TRELLIS) / [trellis-mac-mps](https://github.com/vinayapathak/trellis-mac-mps) | MIT code; [microsoft/TRELLIS-image-large](https://huggingface.co/microsoft/TRELLIS-image-large) weights MIT. Optional single-photo backend; `setup_trellis.sh` checks the licenses and asks before downloading. |
| [DINOv2](https://github.com/facebookresearch/dinov2) | Apache-2.0 source and checkpoint, used as the TRELLIS image conditioner. |
| [U2Net](https://github.com/xuebinqin/U-2-Net) | Apache-2.0 optional background-removal weights for TRELLIS (`setup_trellis.sh --with-rembg`). |
| [DINO ViT-B/16](https://huggingface.co/facebook/dino-vitb16) | Apache-2.0 configuration only, without downloading separate DINO weights. |
| [Real-ESRGAN](https://github.com/xinntao/Real-ESRGAN) | BSD-3-Clause code. The optional setup downloads the [x2plus checkpoint](https://github.com/xinntao/Real-ESRGAN/releases/tag/v0.2.1) and verifies its SHA-256. No distinct license has been verified for the weights file: do not assume redistribution rights from the code alone. |

Direct Python dependencies of TripoSR and upscaling (versions in the setup scripts): PyTorch, NumPy, OmegaConf and scikit-image (BSD-3-Clause), Pillow (HPND), einops and trimesh (MIT), huggingface_hub and transformers (Apache-2.0), imageio (BSD-2-Clause). Python is distributed under the PSF license; uv is MIT or Apache-2.0. SwiftUI, AppKit and Metal are part of the Apple SDKs required on macOS.

Not included: [Hunyuan3D](https://github.com/Tencent-Hunyuan/Hunyuan3D-2.1/blob/main/LICENSE) and [Hunyuan3D-Part](https://github.com/Tencent-Hunyuan/Hunyuan3D-Part) exclude the EU from the territory of the license consulted. [PartPacker](https://huggingface.co/nvidia/PartPacker) is subject to non-commercial terms.
