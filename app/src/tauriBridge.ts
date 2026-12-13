import {invoke} from '@tauri-apps/api/core';
import {listen, type UnlistenFn} from '@tauri-apps/api/event';
import {getCurrentWindow} from '@tauri-apps/api/window';
import {openUrl} from '@tauri-apps/plugin-opener';
import {parseDcp, serializeDcp, type DcpProject, type RecentProject} from './dcp';

function subscribe<T>(eventName: string, callback: (payload: T) => void): () => void {
  let active = true;
  let unlisten: UnlistenFn | null = null;
  void listen<T>(eventName, (event) => {
    if (active) callback(event.payload);
  }).then((fn) => {
    if (!active) fn();
    else unlisten = fn;
  });
  return () => {
    active = false;
    if (unlisten) {
      unlisten();
      unlisten = null;
    }
  };
}

export function installTauriBridge(): void {
  const win = getCurrentWindow();

  const api: DlssApi = {
    probe: () => invoke('pipeline_probe'),
    inspect: (blend: string) => invoke('pipeline_inspect', {blend}),
    start: (req) => invoke('pipeline_start', {req}),
    stop: () => invoke('pipeline_stop'),
    pause: () => invoke('pipeline_pause'),
    resumePaused: (id: string, overrides?: ResumeOverrides) =>
      invoke('pipeline_resume_paused', {id, overrides: overrides ?? null}),
    listPaused: () => invoke<PausedJob[]>('paused_list'),
    deletePaused: (id: string) => invoke<{ok: boolean; error?: string}>('paused_delete', {id}),

    nrOpen: (params) => invoke('nrtool_open', {params}),
    nrPreview: (frame, settings) => invoke('nrtool_preview', {frame, settings}),
    nrExport: (params) => invoke('nrtool_export', {params}),
    nrClose: () => invoke('nrtool_close'),
    nrStop: () => invoke('nrtool_stop'),

    chooseNrVideo: () =>
      invoke('dialog_pick_file', {
        title: '选择视频或 PNG 序列首帧',
        filterName: '视频或 PNG 序列',
        extensions: ['mov', 'mp4', 'm4v', 'mkv', 'avi', 'png'],
      }),
    chooseDir: (title: string) =>
      invoke('dialog_pick_dir', {title: title || '选择目录'}),
    chooseNrVideoSave: (defaultPath?: string) =>
      invoke('dialog_save_file', {
        title: '保存导出视频',
        defaultPath: defaultPath || null,
        filterName: '视频',
        extensions: ['mov', 'mp4'],
        ensureExt: null,
      }),
    chooseBlend: () =>
      invoke('dialog_pick_file', {
        title: '选择 Blender 场景',
        filterName: 'Blender 场景',
        extensions: ['blend'],
      }),
    chooseExportDir: () => invoke('dialog_pick_dir', {title: '选择导出目录'}),
    chooseDcpOpen: () =>
      invoke('dialog_pick_file', {
        title: '打开 DLSS Compositor 项目',
        filterName: 'DLSS Compositor 项目',
        extensions: ['dcp'],
      }),
    chooseDcpSave: (defaultPath?: string) =>
      invoke('dialog_save_file', {
        title: '新建 DLSS Compositor 项目',
        defaultPath: defaultPath || null,
        filterName: 'DLSS Compositor 项目',
        extensions: ['dcp'],
        ensureExt: '.dcp',
      }),

    loadDcp: async (filePath: string) => {
      const res = await invoke<{ok: boolean; raw?: string; error?: string}>('project_load_raw', {filePath});
      if (!res.ok || typeof res.raw !== 'string') {
        return {ok: false, error: res.error || '无法读取项目文件'};
      }
      const parsed = parseDcp(res.raw);
      return parsed.ok ? {ok: true, project: parsed.project} : {ok: false, error: parsed.error};
    },
    saveDcp: async (filePath: string, project: DcpProject) => {
      const parsed = parseDcp(serializeDcp(project));
      if (!parsed.ok) return {ok: false, error: parsed.error};
      return invoke<{ok: boolean; error?: string}>('project_save_raw', {
        filePath,
        raw: serializeDcp(parsed.project),
      });
    },
    listRecent: () => invoke<RecentProject[]>('project_recent'),
    rememberRecent: (filePath: string) => invoke<RecentProject[]>('project_remember', {filePath}),

    exists: (filePath: string) => invoke<boolean>('fs_exists', {filePath}),
    openPath: (filePath: string) => invoke<boolean>('shell_open_path', {filePath}),
    listDir: (dirPath: string) => invoke('fs_list_dir', {dirPath}),
    installWinfsp: () => invoke<{ok: boolean; error?: string}>('app_install_winfsp'),
    launchFlags: () => invoke('app_launch_flags'),
    setCliLog: (enabled: boolean) => invoke('app_set_cli_log', {enabled}),

    setTitle: (title: string) => win.setTitle(title),
    windowMinimize: () => win.minimize(),
    windowMaximize: () => win.toggleMaximize(),
    windowClose: () => win.close(),
    windowMaximized: () => win.isMaximized(),

    previewDataUrl: (filePath: string) => invoke<string | null>('preview_data_url', {filePath}),
    onMaximized: (callback) => subscribe<boolean>('window:maximized', callback),
    onEvent: (callback) => subscribe<PipelineEvent>('pipeline:event', callback),
  };

  window.dlss = api;

  // Suppress default WebView2 browser context menu (Back / Refresh / Save as / Print / More tools)
  // while keeping native copy/paste menus inside editable inputs or active text selections.
  document.addEventListener('contextmenu', (event) => {
    const target = event.target instanceof Element ? event.target : null;
    const editable = target?.closest('input, textarea, [contenteditable="true"], [contenteditable=""]');
    const hasSelection = Boolean(window.getSelection()?.toString().trim());
    if (!editable && !hasSelection) {
      event.preventDefault();
    }
  });

  // Prevent accidental WebView2 browser shortcuts (F5 / Ctrl+R reload, Ctrl+P print, Alt+Arrow nav).
  document.addEventListener('keydown', (event) => {
    const key = event.key.toLowerCase();
    const isReload = event.key === 'F5' || ((event.ctrlKey || event.metaKey) && key === 'r');
    const isPrint = (event.ctrlKey || event.metaKey) && key === 'p';
    const isHistoryNav = event.altKey && (event.key === 'ArrowLeft' || event.key === 'ArrowRight');
    if (isReload || isPrint || isHistoryNav) {
      event.preventDefault();
    }
  });

  // Open external http(s) links in the system browser instead of inside WebView2.
  document.addEventListener('click', (event) => {
    const target = event.target instanceof Element ? event.target.closest('a[href]') : null;
    if (!target) return;
    const href = target.getAttribute('href') || '';
    if (/^https?:\/\//i.test(href)) {
      event.preventDefault();
      void openUrl(href);
    }
  });
}
