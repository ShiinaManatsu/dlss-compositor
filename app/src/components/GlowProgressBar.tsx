import {style} from '@react-spectrum/s2/style' with {type: 'macro'};

export type GlowBarTone = 'active' | 'done' | 'paused' | 'error';

export function GlowProgressBar({
  label,
  ariaLabel,
  value = 0,
  indeterminate = false,
  tone = 'active',
  animated = false,
  showPercent = false,
  compact = false,
}: {
  label?: string;
  ariaLabel: string;
  value?: number;
  indeterminate?: boolean;
  tone?: GlowBarTone;
  animated?: boolean;
  showPercent?: boolean;
  compact?: boolean;
}) {
  const clamped = Math.max(0, Math.min(100, Math.round(Number.isFinite(value) ? value : 0)));
  const hasFill = indeterminate || clamped > 0;
  const fillWidth = clamped > 0 ? Math.max(3, clamped) : 0;

  return (
    <div className={`glowbar-wrap${compact ? ' is-compact' : ''} is-${tone}`}>
      {label || showPercent ? (
        <div className={`glowbar-head ${style({font: 'detail-sm', color: 'neutral-subdued'})}`}>
          <span className={`glowbar-label${tone === 'error' ? ' is-error' : ''}`}>{label ?? ''}</span>
          {showPercent && !indeterminate ? <span className="glowbar-pct">{clamped}%</span> : null}
        </div>
      ) : null}
      <div
        className={`glowbar-track${hasFill ? ' has-fill' : ''}`}
        role="progressbar"
        aria-label={ariaLabel}
        aria-valuenow={indeterminate ? undefined : clamped}
        aria-valuemin={0}
        aria-valuemax={100}>
        {hasFill ? (
          <div
            className={`glowbar-fill${indeterminate ? ' is-indeterminate' : ''}${animated && !indeterminate ? ' is-shimmer' : ''}`}
            style={indeterminate ? undefined : {width: `${fillWidth}%`}}
          />
        ) : null}
      </div>
    </div>
  );
}
