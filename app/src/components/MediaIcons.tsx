import {forwardRef, type SVGProps} from 'react';
import {createIcon} from '@react-spectrum/s2/Icon';

const ICON_FILL = 'var(--iconPrimary, light-dark(rgb(41, 41, 41), rgb(219, 219, 219)))';

const PlaySolidSvg = forwardRef<SVGSVGElement, SVGProps<SVGSVGElement>>(function PlaySolidSvg(props, ref) {
  return (
    <svg xmlns="http://www.w3.org/2000/svg" width={20} height={20} viewBox="0 0 20 20" ref={ref} {...props}>
      <path
        fill={ICON_FILL}
        d="M5.75 4.9c0-1.06 1.15-1.72 2.07-1.18l8.14 4.79c.9.53.9 1.85 0 2.38l-8.14 4.79c-.92.54-2.07-.12-2.07-1.18V4.9z"
      />
    </svg>
  );
});

const PauseSolidSvg = forwardRef<SVGSVGElement, SVGProps<SVGSVGElement>>(function PauseSolidSvg(props, ref) {
  return (
    <svg xmlns="http://www.w3.org/2000/svg" width={20} height={20} viewBox="0 0 20 20" ref={ref} {...props}>
      <rect x={4.2} y={3.5} width={4.2} height={13} rx={1.5} fill={ICON_FILL} />
      <rect x={11.6} y={3.5} width={4.2} height={13} rx={1.5} fill={ICON_FILL} />
    </svg>
  );
});

const StopSolidSvg = forwardRef<SVGSVGElement, SVGProps<SVGSVGElement>>(function StopSolidSvg(props, ref) {
  return (
    <svg xmlns="http://www.w3.org/2000/svg" width={20} height={20} viewBox="0 0 20 20" ref={ref} {...props}>
      <rect x={4} y={4} width={12} height={12} rx={2.25} ry={2.25} fill={ICON_FILL} />
    </svg>
  );
});

export const PlaySolidIcon = createIcon(PlaySolidSvg);
export const PauseSolidIcon = createIcon(PauseSolidSvg);
export const StopSolidIcon = createIcon(StopSolidSvg);
