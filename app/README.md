# app — Tauri 2 + React Spectrum 2 Desktop GUI

Desktop shell for DLSS Compositor (`app/src/` React Spectrum 2 frontend, `app/src-tauri/` Rust backend). Communicates with `dlss-compositor-cli --rpc-stdio` over JSON-RPC and spawns `blender -b --python pipeline/inject.py` directly (no Blender addon, no native in-process plugin).

## Structure

- Navigation (`src/Rail.tsx`): `项目` / `导出` / `Jobs` / `NR / FG` / `设置`.
- Bridge (`src/tauriBridge.ts`): exposes `window.dlss.*` over Tauri 2 `invoke` / `listen`.
- Project files: `.dcp` JSON files storing scene overrides, DLSS/FG/export settings, filename template (`{job}_{mode}_v{version}`), and job history.
- Cache: automatic on-demand WinFsp in-memory RAM drive (`src-tauri/src/winfsp.rs`, `dlss-memfs.exe`), mounted per export and freed automatically on exit. Default budget is 10% of physical RAM (overridable in `导出`), guarded by live available RAM for rolling parallel rendering (`src-tauri/src/rolling_render.rs`). The NSIS installer silently installs WinFsp 2.1 when absent and uninstalls it cleanly on uninstall.
- NR / FG tool (`src/pages/NrToolPage.tsx`): standalone post-processing for SDR video or PNG16 sequences with optional guide buffers (`dlssnrbuffer.mkv` or legacy `dlssnrbuffer_*.exr`).

## Commands

```powershell
cd app
npm install
npm run dev        # Vite dev server + Tauri 2 window
npm run build      # tsc --noEmit + vite build + cargo check
npm run dist       # NSIS installer -> ../build/release/ (bundles resources/nvngx_dlssnr.dll if present)
npm run dist:no-nr # NSIS installer excluding nvngx_dlssnr.dll
```
