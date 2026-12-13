# pipeline — Blender Session Injection & CLI Orchestration

Session-only Blender background scripts and headless CLI orchestration. No Blender addon installation is required, and `.blend` files are never saved.

## Files

- `inject.py` — Runs inside `blender -b <scene.blend> --python pipeline/inject.py -- ...`. Configures render passes, Halton(2,3) camera jitter, OCIO LUT baking, and an isolated compositor File Output (`DLSS_Pipeline_V3`) writing multilayer EXRs + `dlssconfig.json`.
- `inspect_blend.py` / `inspect_scene.py` — Read-only scene inspection (`blender -b <scene.blend> --python pipeline/inspect_blend.py -- --json-out <path>`). Not named `inspect.py` to avoid shadowing Python's stdlib `inspect`.
- `jitter.py` — Halton(2,3) camera jitter keyed by frame number (phase counts per DLSS SR §3.7.1.1).
- `lut_generator.py` — Bakes active Blender OCIO display/view transforms into forward/inverse 3D `.cube` LUTs.
- `session_config.py` — Shared quality/render-scale validation (`ngx_min_render_size`) and Cycles policy helpers.
- `ramdisk.py` — ImDisk Toolkit discovery, status, creation, and unmount helpers (`DLSSRAM` NTFS volume).
- `rpc_client.py` — LSP `Content-Length` JSON-RPC 2.0 client for `dlss-compositor-cli --rpc-stdio`.
- `run.py` — Headless orchestrator linking ImDisk/cache, Blender injection, and `dlss-compositor-cli --rpc-stdio` (`sr` / `rr`, optional `--fg 2x..6x`, optional `--native-res-buffers`). Standalone NR runs through the desktop app's NR / FG tool rather than `run.py`.

## Usage Examples

```powershell
# Inspect a scene (read-only)
& "$env:BLENDER_EXE" -b <scene.blend> --python pipeline/inspect_blend.py -- --json-out inspect.json

# Dry-run session inject (never saves the .blend)
& "$env:BLENDER_EXE" -b <scene.blend> --python pipeline/inject.py -- --output-dir R:\dlss --dry-run --frame-start 1 --frame-end 5

# Headless SR / RR run against an existing DLSSRAM volume
python pipeline/run.py --mode sr --blend <scene.blend> --frame-start 1 --frame-end 6 --quality BALANCED --export-dir out --output-format prores_422hq
python pipeline/run.py --mode rr --fg 2x --blend <scene.blend> --frame-start 1 --frame-end 4 --export-dir out --output-format png_16

# Check ImDisk status / discover volume
python pipeline/ramdisk.py status
python pipeline/ramdisk.py discover --letter R
```

## Key Invariants

- **Vector pass**: `VECTOR` socket with `vector_socket_dimensions = 4`; File Output uses `OPEN_EXR_MULTILAYER` + `view_transform = "Raw"`.
- **Blender 5.3+**: Uses `scene.compositor_effects` (pass-through effect) when available, falling back to `scene.compositing_node_group` on 5.1/5.2. Cycles RR enables both `denoising_store_passes` and `denoising_store_motion_passes` while disabling Cycles render denoising (`use_denoising = False`).
- **Existing nodes untouched**: User File Output nodes are preserved; `DLSS_Pipeline_V3` writes only to the temporary cache/RAM-disk directory.
