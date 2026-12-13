# AGENTS.md — DLSS Compositor

Verified engineering notes for agents working in this repository. Keep entries factual and grounded in the current code.

## Architecture & Repository Layout

- `cli/src/`: C++23 Vulkan + NVIDIA NGX engine (`dlss_engine_lib`) and `dlss-compositor-cli.exe`.
  - Runs as a subprocess (`--rpc-stdio` JSON-RPC 2.0 with LSP `Content-Length` framing, or batch `--config` / `--self-check`). Do not add an in-process native GUI plugin.
  - `cli/src/main_cli.cpp` owns the resident `VulkanContext` + `NgxContext` for the lifetime of `--rpc-stdio`.
- `pipeline/`: Session-only Python scripts executed inside Blender (`blender -b <scene.blend> --python pipeline/inject.py ...`) or as CLI orchestration (`pipeline/run.py`).
  - Never saves the user's `.blend` file. Inserts an isolated compositor File Output (`DLSS_Pipeline_V3`), configures render passes, Halton(2,3) jitter (`pipeline/jitter.py`), and OCIO LUT baking (`pipeline/lut_generator.py`), and writes EXRs + `dlssconfig.json` to the cache/RAM disk.
  - There is no Blender addon/extension to install; `blender-plugin/` has been removed.
- `app/`: Tauri 2 (Rust backend in `app/src-tauri/`) + React Spectrum 2 (`@react-spectrum/s2`, frontend in `app/src/`) desktop GUI.
  - Rail navigation (`app/src/Rail.tsx`): `项目` / `导出` / `Jobs` / `NR / FG` / `设置`.
  - Frontend bridge (`app/src/tauriBridge.ts`) exposes `window.dlss.*` over Tauri `invoke` / `listen`.
  - Packaging: `npm run dist` (NSIS installer; bundles `resources/nvngx_dlssnr.dll` automatically when present, plus `resources/winfsp.msi` and `dlss-memfs.exe` under `backend/redist/`) and `npm run dist:no-nr` (excludes NR DLL for public builds). `app/src-tauri/nsis/hooks.nsh` silently installs WinFsp 2.1 on install (if not already present) and uninstalls it cleanly on uninstall (only when installed by our installer). Backend bundle is staged by `app/scripts/pack-backend.mjs` into `app/pack/backend/`, bundled by Tauri into `backend/`, and copied to `build/release/` by `app/scripts/collect-release.mjs` (gitignored; do not commit).
  - `app/ref-v3ui/` holds 4 read-only pre-redesign UI reference files (excluded from `tsconfig.json` and Vite).
- `DLSS/`: NVIDIA DLSS SDK `v310.9.16` submodule (headers + import libs + release DLLs under `lib/Windows_x86_64/rel/`).
- `resources/`: gitignored local runtime artifacts (`nvngx_dlss.dll`, `nvngx_dlssd.dll`, `nvngx_dlssg.dll`, optional `nvngx_dlssnr.dll`, plus `winfsp.msi` for automatic RAM cache mounting; `dlss-memfs.exe` is built from `cli/src/memfs/dlss_memfs.cpp`).
  - Feature DLLs ship next to `dlss-compositor-cli.exe` (DLSS Programming Guide §5.1); CMake `POST_BUILD` and `pack-backend.mjs` prefer `resources/` (falling back to `DLSS/lib/Windows_x86_64/rel/` for SR/RR/FG) and also copy `resources/nvngx_dlssnr.dll` when present (unless `--without-nr`). Never bundle NGX core (`_nvngx.dll`) — it comes from the NVIDIA driver.
- `docs/dlss-refs/`: local DLSS SDK doc mirrors and `CHANGELOG-310.9.16.md`; cite section numbers before changing NGX calls.
- `docs/research/`: dated investigation notes (not source-of-truth specs).
- `docs/external/`: gitignored third-party reference drops.
- `cli/resources/legacy-luts/`: archival scratch LUT binaries, not the active OCIO `.cube` path.

## Build & Verification

- **Toolchain**: Windows x64 + MSVC (C++23, `/W4 /WX`), CMake 3.25+, Ninja Multi-Config, `VCPKG_ROOT` (triplet `x64-windows-static-md`), Git LFS, Vulkan SDK `glslc` (or vcpkg `glslang[tools]`), Rust stable (1.94+, for Tauri 2), and Node.js 22.12+ with npm.
- **No automated test suites**: The maintainer removed all automated tests. Do not add or restore test suites unless explicitly requested. Verify changes with builds and targeted manual runtime inspection.

```powershell
# Native CLI build (outputs to build/x64-windows-msvc-release/Release/)
git submodule update --init --recursive
git lfs pull
cmake --preset x64-windows-msvc-release
cmake --build --preset x64-windows-msvc-release --parallel

# Focused native targets
cmake --build build/x64-windows-msvc-release --config Release --target dlss-compositor-cli
cmake --build build/x64-windows-msvc-release --config Release --target dlss_engine_lib

# Tauri 2 Desktop GUI (app/)
cd app
npm install
npm run build   # tsc --noEmit + vite build + cargo check
npm run dev     # Vite dev server + Tauri 2 window
```

- `build/release/` holds packaged deliverables; other subdirectories under `build/` are disposable build caches. After cleaning `build/`, rebuild the native Release preset before running `pack-backend.mjs` / `npm run dist`.
- `dlss-compositor-cli.exe --self-check` initializes Vulkan and NGX and logs SR/FG/RR availability + DLL versions. In Release builds (`NDEBUG`), default CLI log level is `off`, so set `$env:DLSS_COMPOSITOR_LOG = "info"` (or `"debug"`) when inspecting CLI output directly.

## DLSS, Vulkan & Pipeline Invariants

- **NGX citations**: Every `NVSDK_NGX_*` API call must keep a nearby `// DLSS §...` comment referencing `docs/dlss-refs/` or `DLSS/doc/`.
- **Stdout isolation**: `stdout` of `dlss-compositor-cli` is strictly reserved for JSON-RPC `Content-Length` frames. All diagnostics go through `spdlog` (`LOG_*`) to `stderr` and the rotating log file. Never write to `stdout` (`std::cout`, `printf`, `fprintf(stdout, ...)`) outside the RPC transport.
- **No per-frame GPU image allocation**: Reuse GPU textures via `TexturePool::acquire/release`; per-frame `vkCreateImage` is a regression.
- **Motion vectors**: Pixel-space `curr -> prev`. Blender mapping in `cli/src/shaders/mv_blender_to_dlss.comp` is `DLSS_MV = (Blender.X, -Blender.Y)` — do not whole-vector negate. Keep SR/RR `InMVScaleX/Y = 1.0f`; FG `mvecScale` normalizes pixel-unit MVs by the motion-vector resource dimensions (`1.0f / width`, `1.0f / height`).
- **Temporal reset**: Set `InReset` only on the first frame, frame gaps, or camera cuts — never unconditionally every frame.
- **Color domain**: SR/RR consume scene-linear color before tonemap. FG and NR consume display-ready color after tonemap/EOTF (EXR is rejected for NR/FG tool input/output).
- **RR quality slots**: NGX DLSS RR has no `UltraQuality` slot (OptimalSettings silently returns zeros) and `UltraPerformance` accepts only exact 1/3 scale. Valid RR slots are `DLAA` / `Quality` / `Balanced` / `Performance`, enforced in `cli/src/rpc/dispatcher.cpp`, `app/src/dcp.ts` (`RR_QUALITY_IDS`), and `app/src-tauri/src/orchestrator.rs`. Odd-dimension NGX floors are CEILed (`ngx_min_render_size` in `pipeline/session_config.py`, `ngxMinSize` in `app/src/appState.tsx`).
- **DLSSNR (feature 18)**: Loaded directly from `nvngx_dlssnr.dll` next to the CLI exe by `cli/src/dlss/dlss_nr.cpp`. `nr_model`: `0` Auto, `1` Standard (A), `2` Lightweight (B, requires 310.9.16+; on 310.8 Auto selects A). Model changes recreate the feature. Keep `nvngx_dlssnr.dll` gitignored in `resources/`; `pack-backend.mjs` bundles it automatically when present (`--without-nr` / `npm run dist:no-nr` omits it).
- **RPC exclusivity**: Pipeline jobs and NR tool sessions are mutually exclusive in `RpcDispatcher` (`stop` cancels whichever is active).
- **Guide buffers**:
  - `nr_buffer_dir` holds `dlssnrbuffer.mkv` (FFV1 `gray16` panels: MV.x, MV.y quantized to 1/32 px, FP16 NDC depth bit-exact) plus `dlssconfig.json`. `NrBufferReader` also supports legacy `dlssnrbuffer_*.exr`. FG must be disabled when exporting the guide video.
  - Debug guide dumps are gated by `DLSS_COMPOSITOR_DUMP_GUIDES=1`.
- **WinFsp RAM cache & rolling parallel render** (`app/src-tauri/src/winfsp.rs`, `app/src-tauri/src/rolling_render.rs`, `cli/src/memfs/dlss_memfs.cpp`, `app/src/ramWindows.ts`): Each export dynamically mounts a zero-UAC WinFsp in-memory drive (`dlss-memfs.exe`, custom 4 MiB-paged RAM filesystem) and unmounts it when finished (no user-selectable cache directory). Default RAM cache cap is 10% of physical RAM (user-overridable per project in `导出`); backpressure checks both cache directory usage against the cap and live available physical RAM (`GlobalMemoryStatusEx`) minus an OS reserve so segmented renders never OOM. Multiple persistent Blender workers render windows and atomically publish EXRs into the RAM drive; a single CLI consumes and deletes frames in order so NGX history and video muxing stay contiguous. Stateful simulations must be baked before using multiple workers.

## Video, Color, Schema & Preview Gotchas

- **Premiere Pro MOV compatibility**: `cli/src/io/prores_writer.cpp` must keep `+write_colr+frag_keyframe+hybrid_fragmented` so interrupted renders remain recoverable while finalized MOVs are standard non-fragmented files.
- **ProRes packet duration**: `prores_writer.cpp` stamps `packet->duration = 1` (in codec `time_base`) when the encoder leaves it `<= 0`; without it, avformat derives a bogus `avg_frame_rate` and breaks `VideoReader`'s CFR frame seeking. `VideoReader` defends by checking `r_frame_rate` against `avg_frame_rate`.
- **libswscale fixed-point trap**: `sws_setColorspaceDetails` uses 16.16 fixed-point for contrast and saturation — neutral is `1 << 16`, **not** `0` (passing `0` outputs solid black). Always inspect decoded pixels when validating video changes.
- **Output formats**:
  - Blender export (`app/src/dcp.ts`): `prores_422hq` (MOV), `exr` (scene-linear), `png_16` (SDR only; HDR + PNG16 is rejected).
  - NR / FG tool (`app/src/pages/NrToolPage.tsx`, `cli/src/pipeline/nr_tool_session.cpp`): `prores_422hq` (MOV), `h265_hevc` (NVENC MP4), `png_16`.
  - Video outputs (`ProRes422HQ`, `H265Mp4`) go through `ProResWriter`, not the per-frame `EncoderRegistry` (`ExrLinear`, `Png16`). SDR with a Blender display LUT preserves `Display P3` / `Rec.2020` / `Rec.1886` tags (Rec.2020 uses BT.2020 non-constant YUV matrix); HDR uses HDR10/PQ + BT.2020. Other codecs in `OutputFormat` remain unimplemented and must not be exposed.
- **Preview color conversion**: WebView2 preview targets sRGB. `cli/src/shaders/preview_display.comp` applies display transfer/gamut conversion (e.g., Rec.2020 / Display P3 -> sRGB) in the final preview pass only, leaving export pixels untouched.
- **Schema single source**: `cli/src/core/dlssconfig.schema.json` is the single schema source; do not duplicate it into `app/`.
- **Logging paths**: Packaged Tauri app writes logs to `app_data_dir()/logs`; dev runs write to `build/stage4-out`. Native C++ writes `dlss-compositor-cli.log` to `DLSS_COMPOSITOR_LOG_DIR` (default `<cli-exe-dir>/logs/`). Rust orchestrator sets `DLSS_COMPOSITOR_LOG=info` when CLI logging is enabled and unset.

## Blender Session Injection Gotchas (`pipeline/inject.py`)

- **Blender 5.3+ compositor stack**: Use `scene.compositor_effects` (adding a separate pass-through effect for File Output) when present; fall back to `scene.compositing_node_group` on Blender 5.1/5.2. Enable compositing via `scene.render.use_compositing = True` (not `scene.use_nodes`).
- **File Output configuration**: Format `OPEN_EXR_MULTILAYER`, `view_transform = "Raw"`, items created via `file_output_items` with `VECTOR` sockets explicitly set to `vector_socket_dimensions = 4`.
- **Cycles RR passes**: Enable both `denoising_store_passes` and `denoising_store_motion_passes` (Blender 5.3+) for full RR guides; keep Cycles render denoising off in RR mode (`use_denoising = False`) since RR is the denoiser. Motion blur suppresses Cycles' denoising motion passes.
- **GUI & S2 notes**: `app/src/shell/ShellNavigation.tsx` uses React Aria Links + S2 macros and Provider routing (not `ToggleButtonGroup`). Product CJK font fallback and dev selector processing live in `app/scripts/vite-s2-fonts.ts` and `app/scripts/vite-s2-css.ts` — revalidate on `@react-spectrum/s2` upgrades.
