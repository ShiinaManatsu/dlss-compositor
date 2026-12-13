import type {ReactNode} from 'react';
import {ActionButton} from '@react-spectrum/s2/ActionButton';
import {Button, Text} from '@react-spectrum/s2/Button';
import {Checkbox} from '@react-spectrum/s2/Checkbox';
import {Disclosure, DisclosurePanel, DisclosureTitle} from '@react-spectrum/s2/Disclosure';
import {Workbench} from '../Workbench';
import {NumberField} from '@react-spectrum/s2/NumberField';
import {Picker, PickerItem} from '@react-spectrum/s2/Picker';
import {Switch} from '@react-spectrum/s2/Switch';
import {TextField} from '@react-spectrum/s2/TextField';
import {GlowProgressBar} from '../components/GlowProgressBar';
import FolderOpen from '@react-spectrum/s2/icons/FolderOpen';
import {useApp, engineLabel, type ExportSegment} from '../appState';
import {
  FG_OPTIONS,
  OUTPUT_FORMATS,
  QUALITY_OPTIONS,
  RECOMMENDED_PERCENT,
  RR_QUALITY_IDS,
  cyclesDenoiseMeta,
  cyclesDeviceMeta,
  formatLabel,
} from '../dcp';
import {style} from '@react-spectrum/s2/style' with {type: 'macro'};

function formatGb(bytes: number): string {
  const gb = bytes / (1024 ** 3);
  return gb >= 100 ? `${Math.round(gb)} GB` : `${gb.toFixed(1)} GB`;
}

const MAX_INLINE_SEGMENTS = 18;
const WINDOW_DONE_TAIL = 3;
const WINDOW_PENDING_HEAD = 4;
const MAX_ACTIVE_SPAN = 10;

type SegmentWindow = {
  windowed: boolean;
  doneCount: number;
  totalCount: number;
  activeSegments: ExportSegment[];
  hiddenBeforeDone: number;
  hiddenBeforeOther: number;
  visible: ExportSegment[];
  hiddenAfter: number;
};

function computeSegmentWindow(segments: ExportSegment[]): SegmentWindow {
  const totalCount = segments.length;
  const doneCount = segments.filter((s) => s.status === 'done').length;
  const activeSegments = segments.filter((s) => s.status === 'active');

  if (totalCount <= MAX_INLINE_SEGMENTS) {
    return {
      windowed: false,
      doneCount,
      totalCount,
      activeSegments,
      hiddenBeforeDone: 0,
      hiddenBeforeOther: 0,
      visible: segments,
      hiddenAfter: 0,
    };
  }

  let focusStart = segments.findIndex((s) => s.status === 'active');
  let focusEnd = -1;
  for (let i = totalCount - 1; i >= 0; i--) {
    if (segments[i].status === 'active') {
      focusEnd = i;
      break;
    }
  }
  if (focusStart < 0) {
    const firstPending = segments.findIndex((s) => s.status !== 'done');
    focusStart = firstPending >= 0 ? firstPending : Math.max(0, totalCount - 1);
    focusEnd = focusStart;
  }
  if (focusEnd - focusStart + 1 > MAX_ACTIVE_SPAN) {
    focusEnd = focusStart + MAX_ACTIVE_SPAN - 1;
  }

  const winStart = Math.max(0, focusStart - WINDOW_DONE_TAIL);
  const winEnd = Math.min(totalCount - 1, focusEnd + WINDOW_PENDING_HEAD);

  let hiddenBeforeDone = 0;
  let hiddenBeforeOther = 0;
  for (let i = 0; i < winStart; i++) {
    if (segments[i].status === 'done') hiddenBeforeDone++;
    else hiddenBeforeOther++;
  }

  return {
    windowed: true,
    doneCount,
    totalCount,
    activeSegments,
    hiddenBeforeDone,
    hiddenBeforeOther,
    visible: segments.slice(winStart, winEnd + 1),
    hiddenAfter: Math.max(0, totalCount - 1 - winEnd),
  };
}

function StageProgressBar({
  exportPhase,
  prepareRatio,
  playhead,
  progressPercent,
  segments,
  etaText,
  message,
}: {
  exportPhase: 'prepare' | 'render' | 'finalize' | null;
  prepareRatio: number;
  playhead: number;
  progressPercent: number;
  segments: ExportSegment[];
  etaText: string | null;
  message: string;
}) {
  const preparing = exportPhase === 'prepare';
  const finalizing = exportPhase === 'finalize';
  const preparePct = Math.round(Math.min(1, Math.max(0, prepareRatio)) * 100);
  const prepareIndeterminate = preparing && prepareRatio <= 0;
  const hasSegments = !preparing && segments.length > 1;
  const segWin = hasSegments ? computeSegmentWindow(segments) : null;
  const allSegmentsDone = Boolean(segWin && segWin.doneCount >= segWin.totalCount);
  const donePct = segWin ? (segWin.doneCount / Math.max(1, segWin.totalCount)) * 100 : 0;
  const activeFracPct = segWin
    ? (segWin.activeSegments.reduce(
        (acc, seg) => acc + Math.min(seg.total, seg.done) / Math.max(1, seg.total),
        0,
      ) /
        Math.max(1, segWin.totalCount)) *
      100
    : 0;
  const activeBandPct = segWin
    ? Math.max(activeFracPct, (segWin.activeSegments.length / Math.max(1, segWin.totalCount)) * 100)
    : 0;

  return (
    <div className="stagebar-wrap" aria-label="导出进度">
      <div className={`stagebar-meta ${style({font: 'detail-sm', color: 'neutral-subdued'})}`}>
        <div className="stagebar-meta-left">
          <span className="stagebar-msg">{message || (preparing ? '导出相机数据' : '渲染中')}</span>
          {segWin ? (
            <span className="stage-count-pill" title={`已完成 ${segWin.doneCount} / 共 ${segWin.totalCount} 段`}>
              <span className={`stage-count-dot${allSegmentsDone ? ' is-done' : ''}`} aria-hidden="true" />
              {segWin.doneCount} / {segWin.totalCount} 段
            </span>
          ) : null}
          {segWin && !finalizing && segWin.activeSegments.length > 0 ? (
            <div className="stage-worker-chips" aria-label="当前分段进度">
              {segWin.activeSegments.slice(0, 4).map((seg) => {
                const segPct = Math.round((Math.min(seg.total, seg.done) / Math.max(1, seg.total)) * 100);
                return (
                  <span
                    key={seg.index}
                    className="stage-worker-chip"
                    title={`分段 #${seg.index + 1} · 第 ${seg.start}–${seg.end} 帧 (${seg.done}/${seg.total})`}>
                    #{seg.index + 1} · {seg.done}/{seg.total} ({segPct}%)
                  </span>
                );
              })}
              {segWin.activeSegments.length > 4 ? (
                <span className="stage-worker-chip">+{segWin.activeSegments.length - 4}</span>
              ) : null}
            </div>
          ) : null}
        </div>
        {etaText ? <span className="stagebar-eta">{etaText}</span> : null}
      </div>
      <div className="stagebar">
        {/* Stage 1: 导出相机 / 恢复配置 */}
        <div className={`stage-item${preparing ? ' is-active' : ' is-done'}`}>
          <span className="stage-label">{message.includes('恢复') ? '恢复配置' : '导出相机'}</span>
          {preparing ? (
            <>
              <div className="stage-track" role="progressbar" aria-label="导出相机" aria-valuenow={preparePct} aria-valuemin={0} aria-valuemax={100}>
                <div
                  className={`stage-fill${prepareIndeterminate ? ' is-indeterminate' : ''}`}
                  style={prepareIndeterminate ? undefined : {width: `${preparePct}%`}}
                />
              </div>
              {!prepareIndeterminate ? <span className="stage-pct">{preparePct}%</span> : null}
            </>
          ) : (
            <span className="stage-check" aria-label="已完成">✓</span>
          )}
        </div>

        {/* Stage 2: 渲染（单段进度条或弹性聚焦分段轨道） */}
        <div className={`stage-item${preparing ? ' is-pending' : ' is-active'}`}>
          <span className="stage-label">渲染</span>
          {preparing ? (
            <span className="stage-dot" aria-hidden="true" />
          ) : segWin && !finalizing && !allSegmentsDone ? (
            <>
              <div className="stage-segments" aria-label="分段渲染进度">
                {segWin.hiddenBeforeDone + segWin.hiddenBeforeOther > 0 ? (
                  <span
                    className={`stage-overflow-pill${segWin.hiddenBeforeOther === 0 ? ' is-done' : ''}`}
                    title={`前面已完成 ${segWin.hiddenBeforeDone} 段`}>
                    {segWin.hiddenBeforeDone}✓
                  </span>
                ) : null}
                {segWin.visible.map((seg, i) => {
                  const segPct = Math.round((Math.min(seg.total, seg.done) / Math.max(1, seg.total)) * 100);
                  const cls =
                    seg.status === 'active'
                      ? ' is-active'
                      : seg.status === 'done'
                        ? ' is-done'
                        : '';
                  // Edge dots gently fade toward the overflow pills to convey a sliding rail.
                  let edgeOpacity: number | undefined;
                  if (segWin.windowed && seg.status !== 'active') {
                    if (segWin.hiddenBeforeDone + segWin.hiddenBeforeOther > 0 && i < WINDOW_DONE_TAIL) {
                      edgeOpacity = [0.42, 0.68, 0.9][i] ?? 1;
                    } else if (segWin.hiddenAfter > 0 && i >= segWin.visible.length - WINDOW_PENDING_HEAD) {
                      const fromEnd = segWin.visible.length - 1 - i;
                      edgeOpacity = [0.3, 0.5, 0.72, 0.9][fromEnd] ?? 1;
                    }
                  }
                  return (
                    <div
                      key={seg.index}
                      className={`stage-seg${cls}`}
                      style={edgeOpacity != null ? {opacity: edgeOpacity} : undefined}
                      title={`分段 #${seg.index + 1} · 第 ${seg.start}–${seg.end} 帧 (${seg.done}/${seg.total})`}
                      role="progressbar"
                      aria-label={`分段 ${seg.index + 1}`}
                      aria-valuenow={segPct}
                      aria-valuemin={0}
                      aria-valuemax={100}>
                      {seg.status === 'active' ? (
                        <div className="stage-seg-fill" style={{width: `${Math.max(6, segPct)}%`}} />
                      ) : null}
                    </div>
                  );
                })}
                {segWin.hiddenAfter > 0 ? (
                  <span className="stage-overflow-pill is-pending" title={`后续还有 ${segWin.hiddenAfter} 段待渲染`}>
                    +{segWin.hiddenAfter}
                  </span>
                ) : null}
              </div>
              <span className="stage-pct">{progressPercent}%</span>
            </>
          ) : (
            <>
              <div className="stage-track" role="progressbar" aria-label="渲染" aria-valuenow={progressPercent} aria-valuemin={0} aria-valuemax={100}>
                <div
                  className={`stage-fill${finalizing ? ' is-indeterminate' : ''}`}
                  style={finalizing ? undefined : {width: `${Math.round(playhead * 100)}%`}}
                />
              </div>
              <span className="stage-pct">{progressPercent}%</span>
            </>
          )}
        </div>
      </div>
      {segWin && segWin.windowed && !finalizing ? (
        <div
          className="stage-macro-track"
          aria-hidden="true"
          title={`总分段进度：已完成 ${segWin.doneCount} / ${segWin.totalCount} 段`}>
          <div className="stage-macro-done" style={{width: `${Math.min(100, donePct)}%`}} />
          <div
            className="stage-macro-active"
            style={{
              left: `${Math.min(100, donePct)}%`,
              width: `${Math.min(100 - Math.min(100, donePct), Math.max(1.5, activeBandPct))}%`,
            }}
          />
        </div>
      ) : null}
    </div>
  );
}

function SettingsSection({
  title,
  defaultExpanded,
  children
}: {
  title: string;
  defaultExpanded?: boolean;
  children: ReactNode;
}) {
  return (
    <Disclosure
      defaultExpanded={defaultExpanded}
      size="S"
      density="compact"
      isQuiet
      styles={style({width: 'full'})}>
      <DisclosureTitle>{title}</DisclosureTitle>
      <DisclosurePanel>
        <div className="settings-fields">{children}</div>
      </DisclosurePanel>
    </Disclosure>
  );
}

function OverrideNumber({
  label,
  checked,
  onChecked,
  value,
  onChange,
  disabled,
  min,
  max,
  formatOptions
}: {
  label: string;
  checked: boolean;
  onChecked: (next: boolean) => void;
  value: number;
  onChange: (next: number) => void;
  disabled?: boolean;
  min?: number;
  max?: number;
  formatOptions?: Intl.NumberFormatOptions;
}) {
  return (
    <div className="override-row">
      <Checkbox size="S" isSelected={checked} onChange={onChecked} isDisabled={disabled}>
        {label}
      </Checkbox>
      <NumberField
        aria-label={label}
        size="S"
        value={value}
        onChange={onChange}
        isDisabled={!checked || disabled}
        hideStepper
        minValue={min}
        maxValue={max}
        formatOptions={formatOptions}
      />
    </div>
  );
}

export function ExportPage() {
  const app = useApp();
  const {
    blend,
    setBlend,
    scene,
    hasScene,
    samplingLocked,
    canRR,
    inspecting,
    inspectError,
    inspectBlend,
    pins,
    setPin,
    mode,
    setMode,
    quality,
    setQuality,
    percentage,
    setPercentage,
    frameStart,
    setFrameStart,
    frameEnd,
    setFrameEnd,
    adaptive,
    setAdaptive,
    noiseThreshold,
    setNoiseThreshold,
    samples,
    setSamples,
    minSamples,
    setMinSamples,
    timeLimit,
    setTimeLimit,
    useDenoising,
    setUseDenoising,
    denoiser,
    setDenoiser,
    windowSize,
    setWindowSize,
    cacheLimitGb,
    setCacheLimitGb,
    defaultCacheGb,
    maxCacheGb,
    effectiveCacheLimitGb,
    winfspOk,
    exportSegments,
    probe,
    nativeResBuffers,
    setNativeResBuffers,
    nativeResEnabled,
    nrBuffer,
    setNrBuffer,
    perfPersistent,
    setPerfPersistent,
    perfHourlyRecycle,
    setPerfHourlyRecycle,
    perfCameraCull,
    setPerfCameraCull,
    perfCameraCullMarginOverride,
    setPerfCameraCullMarginOverride,
    perfCameraCullMargin,
    setPerfCameraCullMargin,
    perfDistanceCull,
    setPerfDistanceCull,
    perfDistanceCullMarginOverride,
    setPerfDistanceCullMarginOverride,
    perfDistanceCullMargin,
    setPerfDistanceCullMargin,
    perfTileSize,
    setPerfTileSize,
    parallelSegments,
    setParallelSegments,
    fgEnabled,
    fgMultiplier,
    setFg,
    rrLocksDenoise,
    outputWidth,
    setOutputWidth,
    outputHeight,
    setOutputHeight,
    outputFormat,
    setOutputFormat,
    exportDir,
    setExportDir,
    filenameTemplate,
    setFilenameTemplate,
    outputVersion,
    status,
    busy,
    message,
    error,
    exportPhase,
    prepareRatio,
    playhead,
    frameEnd: jobFrameEnd,
    frameStart: jobFrameStart,
    outputFrames,
    progressPercent,
    etaText,
    registerPreviewCanvas,
    previewAvailable,
    ngxWarning
  } = app;

  const locked = busy || inspecting;
  const sceneDeviceMeta = cyclesDeviceMeta(scene?.cycles?.device, scene?.cycles_compute?.compute_device_type);
  const sceneDenoiseMeta = cyclesDenoiseMeta(scene?.cycles);

  const progressLabel = error
    ? error
    : inspecting
      ? '读取 Blender 场景中…'
      : message && message !== '就绪'
        ? message
        : `${outputFrames} 帧（Blender ${jobFrameStart}–${jobFrameEnd}） · ${formatLabel(outputFormat)} · ${outputWidth}×${outputHeight}`;
  // 任务中的进度按准备、渲染和视频收尾显示；
  // 空闲与出错时回退到单条 ProgressBar（任务进度 / 错误文案）。

  return (
    <Workbench name="export">
      <aside className="export-settings">
        <SettingsSection title="Blend 文件" defaultExpanded>
          <div className="field-with-action">
            <TextField label="Blend" size="S" value={blend} onChange={setBlend} isDisabled={locked} />
            <ActionButton
              size="S"
              isDisabled={!blend || locked}
              onPress={() => void inspectBlend(blend)}>
              {inspecting ? '读取中…' : '读取'}
            </ActionButton>
          </div>
          {inspectError ? (
            <span className={style({font: 'detail-sm', color: 'negative'})}>{inspectError}</span>
          ) : hasScene ? (
            <div className="scene-meta">
              <span className={style({font: 'detail-sm', color: 'neutral-subdued'})}>
                {scene?.resolution_x}×{scene?.resolution_y} · {scene?.fps} fps · {engineLabel(scene?.engine ?? '')}
                {sceneDeviceMeta ? ` · ${sceneDeviceMeta}` : ''}
                {sceneDenoiseMeta ? ` · ${sceneDenoiseMeta}` : ''}
              </span>
              <span className={style({font: 'detail-sm', color: 'neutral-subdued'})}>
                时间轴 {scene?.frame_start}–{scene?.frame_end} · File Output {scene?.file_output_count}
              </span>
            </div>
          ) : null}
          <OverrideNumber
            label="起始帧"
            checked={pins.frameStart}
            onChecked={(next) => setPin('frameStart', next)}
            value={frameStart}
            onChange={setFrameStart}
            disabled={!hasScene || locked}
          />
          <OverrideNumber
            label="结束帧"
            checked={pins.frameEnd}
            onChecked={(next) => setPin('frameEnd', next)}
            value={frameEnd}
            onChange={setFrameEnd}
            disabled={!hasScene || locked}
          />
          <div className="override-row">
            <Checkbox
              size="S"
              isSelected={pins.adaptive}
              onChange={(next) => setPin('adaptive', next)}
              isDisabled={samplingLocked || locked}>
              Adaptive 采样
            </Checkbox>
            <Switch
              aria-label="Adaptive 采样值"
              size="S"
              isSelected={adaptive}
              onChange={setAdaptive}
              isDisabled={!pins.adaptive || samplingLocked || locked}>
              {adaptive ? '开' : '关'}
            </Switch>
          </div>
          <OverrideNumber
            label="Noise Threshold"
            checked={pins.noiseThreshold}
            onChecked={(next) => setPin('noiseThreshold', next)}
            value={noiseThreshold}
            onChange={setNoiseThreshold}
            disabled={samplingLocked || locked}
            min={0}
            formatOptions={{minimumFractionDigits: 2, maximumFractionDigits: 4}}
          />
          <OverrideNumber
            label="Max Samples"
            checked={pins.samples}
            onChecked={(next) => setPin('samples', next)}
            value={samples}
            onChange={setSamples}
            disabled={samplingLocked || locked}
            min={1}
          />
          <OverrideNumber
            label="Min Samples"
            checked={pins.minSamples}
            onChecked={(next) => setPin('minSamples', next)}
            value={minSamples}
            onChange={setMinSamples}
            disabled={samplingLocked || locked}
            min={0}
          />
          <OverrideNumber
            label="Time Limit"
            checked={pins.timeLimit}
            onChecked={(next) => setPin('timeLimit', next)}
            value={timeLimit}
            onChange={setTimeLimit}
            disabled={samplingLocked || locked}
            min={0}
          />
          <div className="override-row">
            <Checkbox
              size="S"
              isSelected={!rrLocksDenoise && pins.denoise}
              onChange={(next) => setPin('denoise', next)}
              isDisabled={rrLocksDenoise || samplingLocked || locked}>
              Denoise
            </Checkbox>
            <Switch
              aria-label="Denoise 值"
              size="S"
              isSelected={!rrLocksDenoise && useDenoising}
              onChange={setUseDenoising}
              isDisabled={rrLocksDenoise || !pins.denoise || samplingLocked || locked}>
              {rrLocksDenoise ? 'RR · 关' : useDenoising ? '开' : '关'}
            </Switch>
          </div>
          {!rrLocksDenoise && useDenoising ? (
            <Picker
              label="降噪器"
              size="S"
              value={denoiser}
              onChange={(value) => setDenoiser(String(value))}
              isDisabled={!pins.denoise || samplingLocked || locked}
              styles={style({width: 'full'})}>
              <PickerItem id="OPENIMAGEDENOISE">OIDN</PickerItem>
              <PickerItem id="OPTIX">OptiX</PickerItem>
            </Picker>
          ) : null}
        </SettingsSection>
        <SettingsSection title="性能">
          <Switch
            size="S"
            isSelected={parallelSegments >= 2}
            onChange={(next) => {
              if (next && mode === 'sr') setNativeResBuffers(false);
              setParallelSegments(next ? 2 : 0);
            }}
            isDisabled={locked}>
            滚动并行渲染
          </Switch>
          {parallelSegments >= 2 ? (
            <NumberField
              label="Blender 进程数"
              size="S"
              value={parallelSegments}
              onChange={(next) => setParallelSegments(Math.max(2, Math.min(6, Math.trunc(next) || 2)))}
              minValue={2}
              maxValue={6}
              hideStepper
              isDisabled={locked}
            />
          ) : null}
          <Switch size="S" isSelected={perfPersistent} onChange={setPerfPersistent} isDisabled={locked}>
            持久化数据
          </Switch>
          <Switch
            size="S"
            isSelected={perfHourlyRecycle}
            onChange={setPerfHourlyRecycle}
            isDisabled={locked}>
            每小时重启 Blender 实例
          </Switch>
          <Switch size="S" isSelected={perfCameraCull} onChange={setPerfCameraCull} isDisabled={locked}>
            相机剔除
          </Switch>
          <OverrideNumber
            label="相机边距"
            checked={perfCameraCullMarginOverride}
            onChecked={setPerfCameraCullMarginOverride}
            value={perfCameraCullMargin}
            onChange={setPerfCameraCullMargin}
            disabled={!perfCameraCull || locked}
            min={0}
            formatOptions={{minimumFractionDigits: 0, maximumFractionDigits: 2}}
          />
          <Switch size="S" isSelected={perfDistanceCull} onChange={setPerfDistanceCull} isDisabled={locked}>
            距离剔除
          </Switch>
          <OverrideNumber
            label="距离边距"
            checked={perfDistanceCullMarginOverride}
            onChecked={setPerfDistanceCullMarginOverride}
            value={perfDistanceCullMargin}
            onChange={setPerfDistanceCullMargin}
            disabled={!perfDistanceCull || locked}
            min={0}
            formatOptions={{minimumFractionDigits: 0, maximumFractionDigits: 1}}
          />
          <NumberField
            label="Tile 大小"
            size="S"
            value={perfTileSize}
            onChange={setPerfTileSize}
            minValue={1}
            maxValue={8192}
            hideStepper
            isDisabled={locked}
          />
        </SettingsSection>
        <SettingsSection title="DLSS" defaultExpanded>
          <Picker
            label="模式"
            size="S"
            value={mode}
            onChange={(value) => setMode(String(value))}
            isDisabled={locked}
            styles={style({width: 'full'})}>
            <PickerItem id="sr">SR 超分辨率</PickerItem>
            <PickerItem id="rr" isDisabled={!canRR}>
              RR 光线重建
            </PickerItem>
          </Picker>
          <Picker
            label="质量"
            size="S"
            value={quality}
            onChange={(value) => setQuality(String(value))}
            isDisabled={locked}
            styles={style({width: 'full'})}>
            {QUALITY_OPTIONS.filter(
              (item) => mode !== 'rr' || (RR_QUALITY_IDS as readonly string[]).includes(item.id),
            ).map((item) => (
              <PickerItem key={item.id} id={item.id}>
                {item.label}
              </PickerItem>
            ))}
          </Picker>
          {mode !== 'rr' ? (
            <>
              <OverrideNumber
                label="渲染百分比"
                checked={pins.percentage}
                onChecked={(next) => setPin('percentage', next)}
                value={percentage}
                onChange={setPercentage}
                disabled={!hasScene || locked}
                min={1}
                max={100}
              />
              {ngxWarning && pins.percentage ? (
                <span className={style({font: 'detail-sm', color: 'negative'})}>{ngxWarning}</span>
              ) : (
                <span className={style({font: 'detail-sm', color: 'neutral-subdued'})}>
                  建议 {RECOMMENDED_PERCENT[quality] ?? 58}%
                </span>
              )}
            </>
          ) : null}
          {nativeResEnabled ? (
            <Checkbox
              size="S"
              isSelected={nativeResBuffers}
              onChange={setNativeResBuffers}
              isDisabled={locked || (mode === 'sr' && parallelSegments >= 2 && !nativeResBuffers)}>
              原生分辨率缓冲
            </Checkbox>
          ) : null}
          <Picker
            label="帧生成"
            size="S"
            value={fgEnabled && fgMultiplier >= 2 && !nrBuffer ? `${fgMultiplier}x` : 'off'}
            onChange={(value) => setFg(value === 'off' ? 0 : Number(String(value).replace('x', '')))}
            isDisabled={!fgEnabled || locked || nrBuffer}
            styles={style({width: 'full'})}>
            {FG_OPTIONS.map((item) => (
              <PickerItem key={item.id} id={item.id}>
                {item.label}
              </PickerItem>
            ))}
          </Picker>
          <Switch
            size="S"
            isSelected={nrBuffer}
            onChange={setNrBuffer}
            isDisabled={locked}>
            导出 NR 引导视频（MKV）
          </Switch>
          <span className={style({font: 'detail-sm', color: 'neutral-subdued'})}>
            色彩 {hasScene ? scene?.view_transform || '—' : '—'}
          </span>
        </SettingsSection>
        <SettingsSection title="导出" defaultExpanded>
          <div className="row-2">
            <NumberField label="宽" size="S" value={outputWidth} onChange={setOutputWidth} hideStepper isDisabled={locked} />
            <NumberField label="高" size="S" value={outputHeight} onChange={setOutputHeight} hideStepper isDisabled={locked} />
          </div>
          <Picker
            label="编码"
            size="S"
            value={outputFormat}
            onChange={(value) => setOutputFormat(String(value))}
            isDisabled={locked}
            styles={style({width: 'full'})}>
            {OUTPUT_FORMATS.map((item) => (
              <PickerItem key={item.id} id={item.id}>
                {item.label}
              </PickerItem>
            ))}
          </Picker>
          <TextField label="文件名模板" size="S" value={filenameTemplate} onChange={setFilenameTemplate} isDisabled={locked} />
          <span className={style({font: 'detail-sm', color: 'neutral-subdued'})}>
            v{outputVersion} · {'{job} {version} {frame} {mode}'}
          </span>
          <div className="field-with-action">
            <TextField label="目录" size="S" value={exportDir} onChange={setExportDir} isDisabled={locked} />
            <ChooseDirButton onPick={setExportDir} isDisabled={locked} />
          </div>
          {!winfspOk ? (
            <span className={style({font: 'detail-sm', color: 'negative'})}>
              未检测到 WinFsp 内存缓存驱动（请在「设置」中安装）
            </span>
          ) : null}
        </SettingsSection>
        <SettingsSection title="高级">
          <NumberField
            label="消费窗口"
            size="S"
            minValue={4}
            maxValue={8}
            value={windowSize}
            onChange={setWindowSize}
            isDisabled={locked}
          />
          <NumberField
            label="内存缓存上限 (GB)"
            size="S"
            minValue={1}
            maxValue={maxCacheGb}
            value={effectiveCacheLimitGb}
            onChange={(val) => setCacheLimitGb(val)}
            isDisabled={locked}
            hideStepper
          />
          <div style={{display: 'flex', alignItems: 'center', justifyContent: 'space-between', gap: 8}}>
            <span className={style({font: 'detail-sm', color: 'neutral-subdued'})}>
              {cacheLimitGb == null
                ? `自动 10%（${defaultCacheGb} GB${probe?.memory ? ` / ${formatGb(probe.memory.totalBytes)}` : ''}）`
                : `手动分配（可用 ${probe?.memory ? formatGb(probe.memory.availBytes) : '--'}）`}
            </span>
            {cacheLimitGb != null ? (
              <Button size="S" variant="secondary" isDisabled={locked} onPress={() => setCacheLimitGb(null)}>
                默认 10%
              </Button>
            ) : null}
          </div>
        </SettingsSection>
      </aside>

      <section className="preview-col">
        <div className={`preview-well ${style({backgroundColor: 'layer-1', borderRadius: 'lg'})}`}>
          <div className="preview-frame">
            <canvas ref={registerPreviewCanvas} className="preview-image" aria-label="当前预览帧" />
            {!previewAvailable && <div className={`preview-placeholder ${style({font: 'body', color: 'neutral-subdued'})}`}>
              {busy ? '等待首帧…' : inspecting ? '读取场景中…' : '暂无预览'}
            </div>}
          </div>
          <div className={`preview-progress ${style({backgroundColor: 'layer-2', borderRadius: 'lg'})}`}>
            {busy ? (
              <StageProgressBar
                exportPhase={exportPhase}
                prepareRatio={prepareRatio}
                playhead={playhead}
                progressPercent={progressPercent}
                segments={exportSegments}
                etaText={etaText}
                message={message}
              />
            ) : (
              <GlowProgressBar
                ariaLabel="导出进度"
                label={progressLabel}
                value={inspecting ? 0 : status === 'done' ? 100 : progressPercent}
                indeterminate={inspecting}
                tone={error ? 'error' : status === 'done' ? 'done' : 'active'}
                showPercent={!inspecting && (status === 'done' || progressPercent > 0)}
              />
            )}
          </div>
        </div>
      </section>
    </Workbench>
  );
}

function ChooseDirButton({
  onPick,
  isDisabled
}: {
  onPick: (dir: string) => void;
  isDisabled?: boolean;
}) {
  return (
    <Button
      variant="secondary"
      size="S"
      isDisabled={isDisabled}
      onPress={() => {
        void window.dlss.chooseExportDir().then((picked) => {
          if (picked) onPick(picked);
        });
      }}>
      <FolderOpen />
      <Text>选择</Text>
    </Button>
  );
}
