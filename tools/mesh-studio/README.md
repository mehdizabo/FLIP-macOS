# Mesh Studio for macOS

Double-click **Mesh Studio.command**. Choose **From images** to generate a mesh from a photo or **Mesh cleanup** to reduce an existing mesh. Select a **new output folder** for each conversion. The first launch compiles the SwiftUI interface.

Mesh Studio works independently of FLIP. The following commands run from `tools/mesh-studio`.

## Setup

On Apple Silicon you need the Xcode command line tools, Git, [uv](https://docs.astral.sh/uv/) and Python 3.11 (manageable with uv). Install only the components you need. The first installation requires network access; conversion processes then use the local files in `.local/`.

| Feature | Setup |
| --- | --- |
| Single photo → dense mesh | `bash scripts/setup_tripo.sh` for TripoSR. The checkpoint takes about 1.7 GB. |
| Single photo → TRELLIS mesh | `bash scripts/setup_trellis.sh` for TRELLIS-image-large (MIT) and DINOv2 (Apache-2.0). The script asks before downloading about 4.4 GB; `--with-rembg` adds U2Net (Apache-2.0). |
| Cleanup or reduction | `bash scripts/setup_curio.sh` with Cargo and Rust, or set `CURIOMESH_BIN` to the absolute path of the standalone CLI. |
| Texture | Install Blender in `/Applications/Blender.app`. Tested version: 5.2.3. |
| Texture upscaling | `bash scripts/setup_upscale.sh` for Real-ESRGAN x2plus. |

## Try it with the sample chair

After setting up TripoSR and CurioMesh, generate the dense mesh and then use its OBJ as input for reduction. To repeat the run, choose different folder names and update the second input path as well.

```sh
uv run --no-project --python 3.11 python -m mesh_studio images .local/tripo/TripoSR/examples/chair.png --output .local/demo-dense
uv run --no-project --python 3.11 python -m mesh_studio clean .local/demo-dense/model.obj --target 3000 --topology quad --output .local/demo-quad
```

To get the reduced model directly with a 4K texture upscaled to 8K, after also preparing Blender and Real-ESRGAN:

```sh
uv run --no-project --python 3.11 python -m mesh_studio images .local/tripo/TripoSR/examples/chair.png --reduce --target 3000 --texture 4096 --upscale --output .local/demo-texture
```

Open `model.obj`. To move it, copy the whole folder: the textured model also uses `textured.mtl` and `texture.png`. `manifest.json` holds the settings, timings and file fingerprints. In the chair test with a target of 3,000 the result was 3,242 quads: the requested face count is an estimate.

## Reconstruct an object from several photos

Run `bash scripts/setup_multiview.sh` once. In **From images**, select multiple overlapping photos of the same stationary object. Walk around the object in small steps, keeping lighting and focus consistent. Use a textured surface; reflections, uniform surfaces and large gaps between views can prevent alignment.

```sh
uv run --no-project --python 3.11 python -m mesh_studio images views/*.jpg --output .local/scan
```

The CPU backend uses local photogrammetry without model weights. It needs at least two distinct views and may reject a set if it cannot match enough features. Check the result for gaps where surfaces were hidden. A test with 16 synthetic views produced an OBJ with 44,164 vertices and 62,903 faces. Real-world results depend on coverage and image quality.

Run the full multi-view tests in their own environment:

```sh
.local/multiview/bin/python -m unittest discover -s tests -p test_multiview.py
```

## TRELLIS single-photo image to 3D

Run `bash scripts/setup_trellis.sh` once. It builds an isolated environment in `.local/trellis`, fetches the pinned `trellis-mac-mps` source, checks the upstream licenses, and downloads the TRELLIS (MIT) and DINOv2 (Apache-2.0) weights after confirmation. The optional `--with-rembg` flag also installs U2Net (Apache-2.0) for opaque photos.

```sh
uv run --no-project --python 3.11 python -m mesh_studio images photo.png --generator trellis --output .local/trellis-run
```

TRELLIS is geometry only: it writes an OBJ mesh without texture. `--quality`, `--texture` and `--upscale` are not supported with `--generator trellis`.

Run the offline TRELLIS tests in their own environment:

```sh
.local/trellis/bin/python -m unittest discover -s tests -p test_trellis.py
```

## Controls and limits

- **Single photo:** PNG, JPEG or WebP. Prefer an isolated subject on a real transparent background (a PNG with an alpha channel). A checkerboard that is only drawn into the pixels is not transparency: the mesh will follow the squares. TripoSR estimates hidden surfaces; check the back before using the model.
- **TRELLIS:** `--generator trellis` is available for a single photo and returns geometry only. It requires the separate setup above; without it the CLI reports that TRELLIS is not installed.
- **Quality:** `--quality standard`, `2k` or `4k` selects an extraction grid of 256, 384 or 512. These names denote geometric detail profiles, independent of texture pixels.
- **Texture:** omit `--texture` to export geometry only. With `--texture 2048` or `--texture 4096`, Blender transfers the dense mesh colours onto a UV atlas. `--upscale` doubles the size of this atlas. Upscaling does not recover detail that is absent from the photo.
- **Fragment removal:** enable **Remove floating fragments** (CLI `--remove-fragments`) to filter small detached pieces before reduction, in image generation or when cleaning an OBJ. The original stays untouched; the manifest reports removals. It does not smooth connected surfaces or fill holes.
- **Reduction:** add `--reduce` in images mode. In `clean` it is already active. Use `--target` from 24 to 15,000 and `--topology quad` or `--topology tri`. With `--high-detail` the limit rises to 250,000 and topology is forced to quad. CurioMesh may deviate from the target; for OBJ parts under 12 triangles, Mesh Studio automatically uses CurioMesh’s detail mode.
- **Cleanup:** accepts OBJ, GLB, glTF and PLY. `clean --split` works only on OBJ and also keeps the individual files of each part. It separates components that do not share edges; it does not recognise clothing or limbs merged into the same surface. The pose is not modified. Keep the original for materials and textures.

## Progress protocol

`--progress` writes `MESH_STUDIO_PROGRESS <json>` lines to stderr (the normal log and the final `ok:` line stay separate). The base fields are:

- `completed`, `total`: finished and planned pipeline stages. `completed == total` appears only on the final `Done` line, after the output directory has been published.
- `stage`: the stage starting now, or a more specific label for work inside it.

A backend may add fine-grained work for its current stage:

- `step_completed`, `step_total`: integers scoped to that stage. They count real work units (TRELLIS sampler steps), never elapsed time, and `step_completed` never exceeds `step_total`.
- When present, `stage` may be a step label such as `Sampling structure`.

A consumer may use `step_completed / step_total` as a fraction of the current stage (for example `(completed + step_completed / step_total) / total`). It must not treat the fraction as a time estimate, and only the final `Done` line means 100%. The step fields are optional: a line without them keeps exactly the old meaning.

## Local verification

```sh
bash tests/ui_smoke.sh
.local/tripo/bin/python -m unittest discover -s tests
```

The first command compiles and briefly opens the window. Exercising every stage also requires the corresponding programs and local weights.

Project license: [GPL-3.0-only](LICENSE). See [components and weights](THIRD_PARTY.md) for the terms of each tool.
