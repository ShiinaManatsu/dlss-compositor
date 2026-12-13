import {useEffect, useMemo, useState} from 'react';
import {ActionButton} from '@react-spectrum/s2/ActionButton';
import {ActionMenu, MenuItem} from '@react-spectrum/s2/ActionMenu';
import {AlertDialog, DialogContainer} from '@react-spectrum/s2/AlertDialog';
import {Badge} from '@react-spectrum/s2/Badge';
import {Button, Text} from '@react-spectrum/s2/Button';
import {Checkbox} from '@react-spectrum/s2/Checkbox';
import {Heading, IllustratedMessage} from '@react-spectrum/s2/IllustratedMessage';
import {SegmentedControl, SegmentedControlItem} from '@react-spectrum/s2/SegmentedControl';
import {GlowProgressBar} from '../components/GlowProgressBar';
import AlertTriangle from '@react-spectrum/s2/icons/AlertTriangle';
import CheckmarkCircle from '@react-spectrum/s2/icons/CheckmarkCircle';
import Copy from '@react-spectrum/s2/icons/Copy';
import Delete from '@react-spectrum/s2/icons/Delete';
import Filmstrip from '@react-spectrum/s2/icons/Filmstrip';
import FolderOpen from '@react-spectrum/s2/icons/FolderOpen';
import Refresh from '@react-spectrum/s2/icons/Refresh';
import Video from '@react-spectrum/s2/icons/Video';
import {PauseSolidIcon, PlaySolidIcon, StopSolidIcon} from '../components/MediaIcons';
import FileVideo from '@react-spectrum/s2/illustrations/gradient/generic1/FileVideo';
import {style} from '@react-spectrum/s2/style' with {type: 'macro'};
import {useApp, padFrame} from '../appState';
import {
  extensionForFormat,
  formatLabel,
  isSequenceFormat,
  joinPath,
  parseFg,
  sequenceBase,
  type JobRecord
} from '../dcp';

type JobFilter = 'all' | 'paused' | 'done' | 'other';

type PendingDelete =
  | {kind: 'single-paused'; job: PausedJob}
  | {kind: 'batch'; pausedJobs: PausedJob[]; historyIndices: number[]};

function recordKey(record: JobRecord) {
  return `${record.finishedAt}-${record.template}`;
}

function sequenceFrameRange(record: JobRecord) {
  return `${padFrame(record.frameStart)}–${padFrame(record.frameEnd)}`;
}

function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes <= 0) return '0 MB';
  const gb = bytes / (1024 ** 3);
  if (gb >= 1) return `${gb >= 10 ? gb.toFixed(1) : gb.toFixed(2)} GB`;
  const mb = bytes / (1024 ** 2);
  return `${Math.max(1, Math.round(mb))} MB`;
}

function formatTime(ts: number): string {
  if (!Number.isFinite(ts) || ts <= 0) return '';
  const d = new Date(ts);
  const pad = (n: number) => String(n).padStart(2, '0');
  return `${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(d.getHours())}:${pad(d.getMinutes())}`;
}

function pausedPercent(job: PausedJob): number {
  if (job.totalOutputFrames > 0) {
    return Math.min(99, Math.max(0, Math.round((job.completedOutputFrames / job.totalOutputFrames) * 100)));
  }
  if (job.totalInputFrames > 0) {
    return Math.min(99, Math.max(0, Math.round((job.completedInputFrames / job.totalInputFrames) * 100)));
  }
  return 0;
}

async function openOutputFileOrFirstPart(outputDir: string, template: string) {
  const exact = joinPath(outputDir, template);
  if (await window.dlss.exists(exact)) {
    await window.dlss.openPath(exact);
    return;
  }
  const dot = template.lastIndexOf('.');
  if (dot > 0) {
    const firstPart = joinPath(outputDir, `${template.slice(0, dot)}_001${template.slice(dot)}`);
    if (await window.dlss.exists(firstPart)) {
      await window.dlss.openPath(firstPart);
      return;
    }
  }
  await window.dlss.openPath(outputDir);
}

export function JobsPage() {
  const app = useApp();
  const [filter, setFilter] = useState<JobFilter>('all');
  const [seqCounts, setSeqCounts] = useState<Record<string, number>>({});
  const [selectMode, setSelectMode] = useState(false);
  const [selectedPausedIds, setSelectedPausedIds] = useState<Set<string>>(() => new Set());
  const [selectedHistoryIndices, setSelectedHistoryIndices] = useState<Set<number>>(() => new Set());
  const [deletingBatch, setDeletingBatch] = useState(false);
  const [pendingDelete, setPendingDelete] = useState<PendingDelete | null>(null);

  useEffect(() => {
    void app.refreshPausedJobs();
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  // Scan sequence directories once per record set to show real frame counts.
  useEffect(() => {
    let cancelled = false;
    void Promise.all(
      app.history
        .filter((record) => isSequenceFormat(record.format))
        .map(async (record) => {
          const entries = await window.dlss.listDir(record.outputDir);
          if (!entries) return [recordKey(record), 0] as const;
          const base = sequenceBase(record.template);
          const ext = extensionForFormat(record.format).toLowerCase();
          const count = entries.filter(
            (entry) =>
              !entry.isDir && entry.name.toLowerCase().endsWith(ext) && entry.name.startsWith(base)
          ).length;
          return [recordKey(record), count] as const;
        })
    ).then((pairs) => {
      if (!cancelled) setSeqCounts(Object.fromEntries(pairs));
    });
    return () => {
      cancelled = true;
    };
  }, [app.history]);

  const active = app.jobs.find((job) => job.status === 'running') ?? null;

  const resumingSource = useMemo(
    () =>
      active
        ? app.pausedJobs.find(
            (job) =>
              (app.resumingPausedId && job.id === app.resumingPausedId) ||
              (job.outputTemplate.toLowerCase() === active.template.toLowerCase() &&
                job.request.exportDir.replace(/[\\/]+$/, '').toLowerCase() ===
                  active.outputDir.replace(/[\\/]+$/, '').toLowerCase())
          ) ?? null
        : null,
    [active, app.pausedJobs, app.resumingPausedId]
  );

  // Exclude the currently resuming paused job so the same task never renders twice.
  const idlePausedJobs = useMemo(
    () => (resumingSource ? app.pausedJobs.filter((job) => job.id !== resumingSource.id) : app.pausedJobs),
    [app.pausedJobs, resumingSource]
  );

  const indexedHistory = useMemo(
    () => app.history.map((record, index) => ({record, index})),
    [app.history]
  );

  const visibleHistory = useMemo(() => {
    if (filter === 'paused') return [];
    if (filter === 'done') return indexedHistory.filter(({record}) => record.status === 'done');
    if (filter === 'other') return indexedHistory.filter(({record}) => record.status !== 'done');
    return indexedHistory;
  }, [filter, indexedHistory]);

  const showActive = Boolean(active && filter === 'all');
  const visiblePaused = useMemo(
    () => (filter === 'all' || filter === 'paused' ? idlePausedJobs : []),
    [filter, idlePausedJobs]
  );
  const showPaused = visiblePaused.length > 0;
  const isEmpty = !showActive && !showPaused && visibleHistory.length === 0;

  const doneTotal = indexedHistory.filter(({record}) => record.status === 'done').length;
  const totalSelectable = idlePausedJobs.length + app.history.length;

  useEffect(() => {
    if (totalSelectable === 0 && selectMode) {
      setSelectMode(false);
      setSelectedPausedIds(new Set());
      setSelectedHistoryIndices(new Set());
    }
  }, [totalSelectable, selectMode]);

  useEffect(() => {
    const validPaused = new Set(idlePausedJobs.map((j) => j.id));
    setSelectedPausedIds((prev) => {
      if (prev.size === 0) return prev;
      const next = new Set([...prev].filter((id) => validPaused.has(id)));
      return next.size === prev.size ? prev : next;
    });
  }, [idlePausedJobs]);

  useEffect(() => {
    const maxLen = app.history.length;
    setSelectedHistoryIndices((prev) => {
      if (prev.size === 0) return prev;
      const next = new Set([...prev].filter((idx) => idx >= 0 && idx < maxLen));
      return next.size === prev.size ? prev : next;
    });
  }, [app.history.length]);

  const visibleSelectedPausedCount = visiblePaused.filter((j) => selectedPausedIds.has(j.id)).length;
  const visibleSelectedHistoryCount = visibleHistory.filter(({index}) =>
    selectedHistoryIndices.has(index)
  ).length;
  const visibleSelectableCount = visiblePaused.length + visibleHistory.length;
  const visibleSelectedCount = visibleSelectedPausedCount + visibleSelectedHistoryCount;
  const totalSelectedCount = selectedPausedIds.size + selectedHistoryIndices.size;
  const allVisibleSelected = visibleSelectableCount > 0 && visibleSelectedCount === visibleSelectableCount;
  const someVisibleSelected = visibleSelectedCount > 0 && !allVisibleSelected;
  const visibleFailedIndices = useMemo(
    () => visibleHistory.filter(({record}) => record.status !== 'done').map(({index}) => index),
    [visibleHistory]
  );

  function exitSelectMode() {
    setSelectMode(false);
    setSelectedPausedIds(new Set());
    setSelectedHistoryIndices(new Set());
  }

  function togglePausedSelection(id: string) {
    setSelectedPausedIds((prev) => {
      const next = new Set(prev);
      if (next.has(id)) next.delete(id);
      else next.add(id);
      return next;
    });
  }

  function toggleHistorySelection(index: number) {
    setSelectedHistoryIndices((prev) => {
      const next = new Set(prev);
      if (next.has(index)) next.delete(index);
      else next.add(index);
      return next;
    });
  }

  function toggleSelectAllVisible(checked: boolean) {
    if (checked) {
      setSelectedPausedIds((prev) => {
        const next = new Set(prev);
        for (const j of visiblePaused) next.add(j.id);
        return next;
      });
      setSelectedHistoryIndices((prev) => {
        const next = new Set(prev);
        for (const {index} of visibleHistory) next.add(index);
        return next;
      });
    } else {
      setSelectedPausedIds((prev) => {
        const next = new Set(prev);
        for (const j of visiblePaused) next.delete(j.id);
        return next;
      });
      setSelectedHistoryIndices((prev) => {
        const next = new Set(prev);
        for (const {index} of visibleHistory) next.delete(index);
        return next;
      });
    }
  }

  function selectAllVisibleFailed() {
    setSelectedPausedIds(new Set());
    setSelectedHistoryIndices(new Set(visibleFailedIndices));
  }

  async function executeDeleteSelected(pausedIds: string[], historyIndices: number[]) {
    if (deletingBatch) return;
    setDeletingBatch(true);
    try {
      if (historyIndices.length > 0) {
        app.removeHistoryRecords(historyIndices);
      }
      if (pausedIds.length > 0) {
        await app.deletePausedJobs(pausedIds);
      }
      setSelectedPausedIds(new Set());
      setSelectedHistoryIndices(new Set());
    } finally {
      setDeletingBatch(false);
    }
  }

  function requestDeleteSelectedBatch() {
    if (deletingBatch || totalSelectedCount === 0) return;
    const pausedToDelete = idlePausedJobs.filter((j) => selectedPausedIds.has(j.id));
    const historyIndices = [...selectedHistoryIndices];
    if (pausedToDelete.length > 0) {
      setPendingDelete({kind: 'batch', pausedJobs: pausedToDelete, historyIndices});
    } else {
      void executeDeleteSelected([], historyIndices);
    }
  }

  return (
    <div className={`page-jobs ${style({backgroundColor: 'layer-1', borderRadius: 'xl'})}`}>
      <header className="jobs-header">
        <div className="jobs-header-title">
          <h2 className={style({font: 'heading-sm', margin: 0})}>任务历史</h2>
          <span className={style({font: 'detail-sm', color: 'neutral-subdued'})}>
            {idlePausedJobs.length > 0 ? `${idlePausedJobs.length} 个已暂停 · ` : ''}
            {doneTotal} 个已完成 · 共 {idlePausedJobs.length + app.history.length} 条
          </span>
        </div>
        <div className="jobs-header-controls">
          <SegmentedControl
            aria-label="筛选任务"
            selectedKey={filter}
            onSelectionChange={(key) => setFilter(String(key) as JobFilter)}>
            <SegmentedControlItem id="all">全部</SegmentedControlItem>
            <SegmentedControlItem id="paused">
              暂停中{idlePausedJobs.length > 0 ? ` (${idlePausedJobs.length})` : ''}
            </SegmentedControlItem>
            <SegmentedControlItem id="done">已完成</SegmentedControlItem>
            <SegmentedControlItem id="other">停止 / 失败</SegmentedControlItem>
          </SegmentedControl>
          {totalSelectable > 0 ? (
            <ActionButton
              size="S"
              isQuiet={!selectMode}
              onPress={() => (selectMode ? exitSelectMode() : setSelectMode(true))}>
              {selectMode ? '取消多选' : '多选'}
            </ActionButton>
          ) : null}
          <ActionButton
            aria-label="刷新任务列表"
            size="S"
            isQuiet
            onPress={() => void app.refreshPausedJobs()}>
            <Refresh />
          </ActionButton>
        </div>
      </header>

      {selectMode ? (
        <div className={`jobs-bulk-bar ${style({backgroundColor: 'layer-2'})}`}>
          <div className="jobs-bulk-left">
            <Checkbox
              size="S"
              isSelected={allVisibleSelected}
              isIndeterminate={someVisibleSelected}
              isDisabled={visibleSelectableCount === 0}
              onChange={(checked) => toggleSelectAllVisible(checked)}>
              全选当前列表
            </Checkbox>
            {visibleFailedIndices.length > 0 ? (
              <ActionButton size="S" isQuiet onPress={selectAllVisibleFailed}>
                仅选失败 / 停止 ({visibleFailedIndices.length})
              </ActionButton>
            ) : null}
            <span className={style({font: 'detail-sm', color: 'neutral-subdued'})}>
              已选 {totalSelectedCount} 项
            </span>
          </div>
          <div className="jobs-bulk-right">
            <Button
              size="S"
              variant="negative"
              isDisabled={totalSelectedCount === 0 || deletingBatch}
              onPress={requestDeleteSelectedBatch}>
              <Delete />
              <Text>{deletingBatch ? '删除中…' : `删除所选 (${totalSelectedCount})`}</Text>
            </Button>
            <Button size="S" variant="secondary" isDisabled={deletingBatch} onPress={exitSelectMode}>
              <Text>完成</Text>
            </Button>
          </div>
        </div>
      ) : null}

      <div className="jobs-scroll">
        {isEmpty ? (
          <div className="jobs-empty">
            <IllustratedMessage size="L">
              <FileVideo />
              <Heading>
                {filter === 'paused' ? '暂无暂停任务' : '暂无导出记录'}
              </Heading>
              <span className={style({font: 'body-sm', color: 'neutral-subdued'})}>
                {filter === 'paused'
                  ? '渲染过程中点击顶部「暂停」，可将当前缓冲与进度保存至此，随时续渲'
                  : '完成、暂停或停止的导出任务会记录在这里'}
              </span>
            </IllustratedMessage>
          </div>
        ) : (
          <div className="jobs-sections">
            {showActive && active ? (
              <section className="jobs-section" aria-label="进行中任务">
                <div className="jobs-section-head">
                  <span className={style({font: 'detail-sm', color: 'neutral-subdued'})}>正在导出</span>
                </div>
                <div className={`job-card is-active ${style({backgroundColor: 'layer-2', borderRadius: 'lg'})}`}>
                  {resumingSource?.previewJpegB64 ? (
                    <div className="job-thumb" aria-hidden="true">
                      <img
                        src={`data:image/jpeg;base64,${resumingSource.previewJpegB64}`}
                        alt=""
                        className="job-thumb-img"
                      />
                    </div>
                  ) : null}
                  <div className="job-card-body">
                    <div className="job-card-top">
                      <div className="job-card-title-row">
                        <span className="job-card-title">{active.template || active.name}</span>
                        <Badge variant="informative" fillStyle="subtle" size="S">
                          {resumingSource ? `续渲中 · ${app.progressPercent}%` : `进行中 · ${app.progressPercent}%`}
                        </Badge>
                      </div>
                      <div className="job-card-actions">
                        <Button size="S" variant="secondary" onPress={() => app.setRoute('export')}>
                          <Text>查看导出</Text>
                        </Button>
                        <Button
                          size="S"
                          variant="secondary"
                          isDisabled={app.exportPhase === 'prepare' || app.pausing || app.stopping}
                          onPress={() => void app.pauseExport()}>
                          <PauseSolidIcon />
                          <Text>{app.pausing ? '暂停中…' : '暂停'}</Text>
                        </Button>
                        <Button
                          size="S"
                          variant="secondary"
                          isDisabled={app.stopping || app.pausing}
                          onPress={() => void app.stopExport()}>
                          <StopSolidIcon />
                          <Text>{app.stopping ? '停止中…' : '停止'}</Text>
                        </Button>
                      </div>
                    </div>
                    <div className={`job-card-meta ${style({font: 'detail-sm', color: 'neutral-subdued'})}`}>
                      <span>{active.mode.toUpperCase()}</span>
                      <span>·</span>
                      <span>{formatLabel(active.outputFormat)}</span>
                      <span>·</span>
                      <span>{active.outputWidth}×{active.outputHeight}</span>
                      <span>·</span>
                      <span>Blender {active.frameStart}–{active.frameEnd}</span>
                      {app.etaText ? (
                        <>
                          <span>·</span>
                          <span>{app.etaText}</span>
                        </>
                      ) : null}
                    </div>
                    <GlowProgressBar
                      ariaLabel="当前任务进度"
                      value={app.progressPercent}
                      tone="active"
                      animated
                      compact
                    />
                  </div>
                </div>
              </section>
            ) : null}

            {showPaused ? (
              <section className="jobs-section" aria-label="已暂停任务">
                <div className="jobs-section-head">
                  <span className={style({font: 'detail-sm', color: 'neutral-subdued'})}>
                    暂停任务（已完成分段已保存到导出目录，续渲将回退 12 帧预热，完成后归档为 _001/_002…）
                  </span>
                </div>
                <div className="jobs-list">
                  {visiblePaused.map((job) => {
                    const pct = pausedPercent(job);
                    const fg = parseFg(job.request.fg);
                    const remaining = Math.max(0, job.frameEnd - job.nextFrame + 1);
                    const canResume = !app.busy;
                    const isSelected = selectMode && selectedPausedIds.has(job.id);
                    const savedWorkers =
                      (job.request.parallelSegments ?? 0) >= 2
                        ? Math.min(6, Math.trunc(job.request.parallelSegments!))
                        : 1;
                    const jobPct =
                      job.request.effectivePercentage ?? job.request.overrides?.percentage ?? 100;
                    const jobIsDual =
                      Boolean(job.request.nativeResBuffers) &&
                      job.request.mode === 'sr' &&
                      jobPct < 100;
                    const overrideHints: string[] = [];
                    if (app.pausedMatchesOpenProject(job)) {
                      const curWorkers = jobIsDual
                        ? 1
                        : app.parallelSegments >= 2
                          ? Math.min(6, app.parallelSegments)
                          : 1;
                      if (curWorkers !== savedWorkers) {
                        overrideHints.push(curWorkers >= 2 ? `${curWorkers} 进程` : '单进程');
                      }
                      if (
                        job.request.cacheLimitGb != null &&
                        Math.round(app.effectiveCacheLimitGb) !== Math.round(job.request.cacheLimitGb)
                      ) {
                        overrideHints.push(`缓存 ${Math.round(app.effectiveCacheLimitGb)} GB`);
                      }
                      if (app.perfPersistent !== (job.request.perfPersistent ?? true)) {
                        overrideHints.push(app.perfPersistent ? '持久化 开' : '持久化 关');
                      }
                      if (app.perfHourlyRecycle !== (job.request.perfHourlyRecycle ?? true)) {
                        overrideHints.push(app.perfHourlyRecycle ? '定时重启 开' : '定时重启 关');
                      }
                      if (
                        job.request.perfTileSize != null &&
                        app.perfTileSize !== job.request.perfTileSize
                      ) {
                        overrideHints.push(`分块 ${app.perfTileSize}`);
                      }
                      if (
                        app.perfCameraCull !== (job.request.perfCameraCull ?? true) ||
                        app.perfDistanceCull !== (job.request.perfDistanceCull ?? true)
                      ) {
                        overrideHints.push('剔除已调');
                      }
                    }
                    return (
                      <article
                        key={job.id}
                        className={`job-card is-paused${selectMode ? ' is-selectable' : ''}${isSelected ? ' is-selected' : ''} ${style({backgroundColor: 'layer-2', borderRadius: 'lg'})}`}
                        onClick={selectMode ? () => togglePausedSelection(job.id) : undefined}>
                        {selectMode ? (
                          <div
                            className="job-select-slot"
                            onClick={(e) => e.stopPropagation()}>
                            <Checkbox
                              aria-label={`选择暂停任务 ${job.outputTemplate}`}
                              size="S"
                              isSelected={isSelected}
                              onChange={() => togglePausedSelection(job.id)}
                            />
                          </div>
                        ) : null}
                        <div className="job-thumb" aria-hidden="true">
                          {job.previewJpegB64 ? (
                            <img
                              src={`data:image/jpeg;base64,${job.previewJpegB64}`}
                              alt=""
                              className="job-thumb-img"
                            />
                          ) : isSequenceFormat(job.request.outputFormat) ? (
                            <Filmstrip />
                          ) : (
                            <Video />
                          )}
                        </div>
                        <div className="job-card-body">
                          <div className="job-card-top">
                            <div className="job-card-title-row">
                              <span className="job-card-title">{job.outputTemplate}</span>
                              <Badge variant="notice" fillStyle="subtle" size="S">
                                已暂停 · {pct}%
                              </Badge>
                              {overrideHints.length > 0 ? (
                                <Badge variant="informative" fillStyle="subtle" size="S">
                                  续渲将用：{overrideHints.join(' · ')}
                                </Badge>
                              ) : null}
                            </div>
                            {!selectMode ? (
                              <div className="job-card-actions">
                                <Button
                                  size="S"
                                  variant="accent"
                                  isDisabled={!canResume}
                                  onPress={() => void app.resumePausedJob(job)}>
                                  <PlaySolidIcon />
                                  <Text>继续渲染</Text>
                                </Button>
                                <ActionMenu align="end">
                                  <MenuItem
                                    textValue="打开暂停缓存目录"
                                    onAction={() => void window.dlss.openPath(job.pauseDir)}>
                                    <FolderOpen />
                                    <Text slot="label">打开暂停缓存目录</Text>
                                  </MenuItem>
                                  <MenuItem
                                    textValue="打开导出目录"
                                    onAction={() => void window.dlss.openPath(job.request.exportDir)}>
                                    <FolderOpen />
                                    <Text slot="label">打开导出目录</Text>
                                  </MenuItem>
                                  <MenuItem
                                    textValue="删除暂停任务与缓存"
                                    onAction={() => setPendingDelete({kind: 'single-paused', job})}>
                                    <Delete />
                                    <Text slot="label">删除暂停任务与缓存</Text>
                                  </MenuItem>
                                </ActionMenu>
                              </div>
                            ) : null}
                          </div>
                          <div className={`job-card-meta ${style({font: 'detail-sm', color: 'neutral-subdued'})}`}>
                            <span>{job.request.mode.toUpperCase()}</span>
                            <span>·</span>
                            <span>{formatLabel(job.request.outputFormat)}</span>
                            {job.request.outputWidth && job.request.outputHeight ? (
                              <>
                                <span>·</span>
                                <span>{job.request.outputWidth}×{job.request.outputHeight}</span>
                              </>
                            ) : null}
                            {fg >= 2 ? (
                              <>
                                <span>·</span>
                                <span>{fg}x FG</span>
                              </>
                            ) : null}
                            <span>·</span>
                            <span>{savedWorkers >= 2 ? `${savedWorkers} 进程并行` : '单进程'}</span>
                            <span>·</span>
                            <span>
                              已完成 {job.completedInputFrames}/{job.totalInputFrames} 帧（剩 {remaining} 帧，从第 {job.nextFrame} 帧续渲）
                            </span>
                          </div>
                          <GlowProgressBar
                            ariaLabel="暂停进度"
                            value={pct}
                            tone="paused"
                            compact
                          />
                          <div className={`job-card-foot ${style({font: 'detail-sm', color: 'neutral-subdued'})}`}>
                            <span>
                              {job.parts.length > 0 ? `已保存 ${job.parts.length} 个视频分段 · ` : ''}
                              占用 {formatBytes(job.cacheBytes)}
                            </span>
                            <span className="job-card-path" title={job.request.exportDir}>
                              {formatTime(job.pausedAt)} · {job.request.exportDir}
                            </span>
                          </div>
                        </div>
                      </article>
                    );
                  })}
                </div>
              </section>
            ) : null}

            {visibleHistory.length > 0 ? (
              <section className="jobs-section" aria-label="历史导出记录">
                <div className="jobs-section-head">
                  <span className={style({font: 'detail-sm', color: 'neutral-subdued'})}>历史记录</span>
                </div>
                <div className="jobs-list">
                  {visibleHistory.map(({record, index}) => {
                    const sequence = isSequenceFormat(record.format);
                    const base = sequence ? sequenceBase(record.template) : record.template;
                    const ext = extensionForFormat(record.format);
                    const title = sequence ? `${base}${sequenceFrameRange(record)}${ext}` : record.template;
                    const file = sequence ? undefined : joinPath(record.outputDir, record.template);
                    const count = seqCounts[recordKey(record)];
                    const badgeVariant =
                      record.status === 'done'
                        ? 'positive'
                        : record.status === 'error'
                          ? 'negative'
                          : 'neutral';
                    const badgeLabel =
                      record.status === 'done'
                        ? '已完成'
                        : record.status === 'error'
                          ? '失败'
                          : '已停止';

                    const isSelected = selectMode && selectedHistoryIndices.has(index);
                    return (
                      <article
                        key={`rec-${index}-${record.finishedAt}`}
                        className={`job-card${selectMode ? ' is-selectable' : ''}${isSelected ? ' is-selected' : ''} ${style({backgroundColor: 'layer-2', borderRadius: 'lg'})}`}
                        onClick={selectMode ? () => toggleHistorySelection(index) : undefined}>
                        {selectMode ? (
                          <div
                            className="job-select-slot"
                            onClick={(e) => e.stopPropagation()}>
                            <Checkbox
                              aria-label={`选择历史记录 ${title}`}
                              size="S"
                              isSelected={isSelected}
                              onChange={() => toggleHistorySelection(index)}
                            />
                          </div>
                        ) : null}
                        <div className="job-icon-slot" aria-hidden="true">
                          {record.status === 'error' ? (
                            <AlertTriangle />
                          ) : record.status === 'done' ? (
                            <CheckmarkCircle />
                          ) : sequence ? (
                            <Filmstrip />
                          ) : (
                            <Video />
                          )}
                        </div>
                        <div className="job-card-body">
                          <div className="job-card-top">
                            <div className="job-card-title-row">
                              <span className="job-card-title">{title}</span>
                              <Badge variant={badgeVariant} fillStyle="subtle" size="S">
                                {badgeLabel}
                              </Badge>
                            </div>
                            {!selectMode ? (
                              <div className="job-card-actions">
                                {file ? (
                                  <ActionButton
                                    size="S"
                                    isQuiet
                                    aria-label="打开文件"
                                    onPress={() => void openOutputFileOrFirstPart(record.outputDir, record.template)}>
                                    <Video />
                                  </ActionButton>
                                ) : null}
                                <ActionButton
                                  size="S"
                                  isQuiet
                                  aria-label="打开文件夹"
                                  onPress={() => void window.dlss.openPath(record.outputDir)}>
                                  <FolderOpen />
                                </ActionButton>
                                <ActionMenu align="end">
                                  <MenuItem
                                    textValue="打开文件夹"
                                    onAction={() => void window.dlss.openPath(record.outputDir)}>
                                    <FolderOpen />
                                    <Text slot="label">打开文件夹</Text>
                                  </MenuItem>
                                  {file ? (
                                    <MenuItem
                                      textValue="打开文件"
                                      onAction={() => void openOutputFileOrFirstPart(record.outputDir, record.template)}>
                                      <Video />
                                      <Text slot="label">打开文件</Text>
                                    </MenuItem>
                                  ) : null}
                                  <MenuItem
                                    textValue="复制路径"
                                    onAction={() => void navigator.clipboard.writeText(file ?? record.outputDir)}>
                                    <Copy />
                                    <Text slot="label">复制路径</Text>
                                  </MenuItem>
                                  <MenuItem
                                    textValue="移除记录"
                                    onAction={() => app.removeHistoryRecord(index)}>
                                    <Delete />
                                    <Text slot="label">移除记录</Text>
                                  </MenuItem>
                                </ActionMenu>
                              </div>
                            ) : null}
                          </div>
                          <div className={`job-card-meta ${style({font: 'detail-sm', color: 'neutral-subdued'})}`}>
                            <span>{record.mode.toUpperCase()}</span>
                            <span>·</span>
                            <span>{formatLabel(record.format)}</span>
                            {record.width && record.height ? (
                              <>
                                <span>·</span>
                                <span>{record.width}×{record.height}</span>
                              </>
                            ) : null}
                            <span>·</span>
                            <span>Blender {record.frameStart}–{record.frameEnd}</span>
                            {sequence && count != null ? (
                              <>
                                <span>·</span>
                                <span>{count > 0 ? `${count} 帧` : '未找到文件'}</span>
                              </>
                            ) : null}
                          </div>
                          <div className={`job-card-foot ${style({font: 'detail-sm', color: 'neutral-subdued'})}`}>
                            <span>{formatTime(record.finishedAt)}</span>
                            <span className="job-card-path" title={record.outputDir}>
                              {record.outputDir}
                            </span>
                          </div>
                        </div>
                      </article>
                    );
                  })}
                </div>
              </section>
            ) : null}
          </div>
        )}
      </div>

      <DialogContainer onDismiss={() => setPendingDelete(null)}>
        {pendingDelete ? (
          <AlertDialog
            title={
              pendingDelete.kind === 'single-paused'
                ? '删除暂停任务与缓存？'
                : `删除选中的 ${pendingDelete.pausedJobs.length} 个暂停任务？`
            }
            variant="destructive"
            cancelLabel="取消"
            primaryActionLabel="确认删除"
            autoFocusButton="cancel"
            onPrimaryAction={() => {
              const target = pendingDelete;
              setPendingDelete(null);
              if (target.kind === 'single-paused') {
                void app.deletePausedJob(target.job.id);
              } else {
                void executeDeleteSelected(
                  target.pausedJobs.map((j) => j.id),
                  target.historyIndices
                );
              }
            }}>
            {pendingDelete.kind === 'single-paused' ? (
              <>
                将永久删除暂停任务「{pendingDelete.job.outputTemplate}」及其已保存的
                {pendingDelete.job.parts.length > 0
                  ? ` ${pendingDelete.job.parts.length} 个视频分段`
                  : '断点缓存'}
                （共 {formatBytes(pendingDelete.job.cacheBytes)}），删除后无法继续渲染且不可恢复。
              </>
            ) : (
              <>
                将永久删除 {pendingDelete.pausedJobs.length} 个暂停任务及其已保存的视频分段与缓存（共{' '}
                {formatBytes(pendingDelete.pausedJobs.reduce((sum, j) => sum + j.cacheBytes, 0))}）
                {pendingDelete.historyIndices.length > 0
                  ? `，同时移除 ${pendingDelete.historyIndices.length} 条历史记录`
                  : ''}
                。删除后无法继续渲染且不可恢复。
              </>
            )}
          </AlertDialog>
        ) : null}
      </DialogContainer>
    </div>
  );
}
