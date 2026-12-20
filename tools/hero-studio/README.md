# Hero Studio worker

Headless Blender worker used by FLIP to convert static meshes and to retarget
Mixamo motion onto a Hero character rig.

## Invocation

Run it from Blender in background, with the job after `--`:

```sh
Blender -b --disable-autoexec -P tools/hero-studio/worker.py -- --job job.json
```

`--disable-autoexec` is supported: the worker never relies on scripts or
drivers auto-executed from a `.blend` file.

Without a job you can use the CLI flags:

```sh
Blender -b -P tools/hero-studio/worker.py -- \
  --base /path/to/character.blend \
  --input /path/to/fbx-folder \
  --output /path/to/output \
  --all
```

## Job file

All keys are optional unless noted. The original keys keep their meaning.

| Key      | Default | Meaning |
|----------|---------|---------|
| `input`  | `.`     | Input folder (required in practice) |
| `output` | `Hero 60fps` next to the worker | Output folder |
| `base`   | none    | Character `.blend` or mesh. Required for animated jobs, ignored by static jobs |
| `files`  | none    | Map `input-relative path` → `output name`. Required when a job is used |
| `fps`    | `60`    | Target frame rate |
| `first`  | `1`     | First output frame |
| `scale`  | `1.0`   | FBX import scale for motion |
| `leaf`   | `false` | Keep FBX leaf bones |
| `static` | `false` | Convert the input mesh without a character/base rig |
| `pose`   | `auto`  | `auto`, `legacy`, or `T`/`A` handling as before |
| `format` | none    | Optional lower-case output format: `blend`, `glb`, `fbx`, `obj`. Forces the target suffix |

`format` is normalized to lower case, so `"GLB"` and `"glb"` are equivalent.
When it is absent the output format comes from the mapped file name (`.blend`
when no job mapping is used), preserving the original defaults.

## Behaviour

- Progress lines keep the prefixes `HERO_START`, `OK`, `ERROR`, `Skipped:`.
- Existing outputs are skipped, never overwritten. The final write is a hard
  link, so it fails instead of replacing a file that appeared meanwhile.
- Static jobs do not need `base`.
- No assets are bundled with the worker.
