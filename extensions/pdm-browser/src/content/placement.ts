import {
  PILL_TIMING,
  SITE_PROFILES,
  SLOT_ORDER,
  type PillSlot,
} from '@/config/defaults';

export interface SlotCoordinates {
  x: number;
  y: number;
  slot: PillSlot;
  crowded: boolean;
}

const INSET = 12;
const LOW_OFFSET = 56;
const MID_RATIO = 0.38;

/** Computes viewport (fixed) coordinates for a slot relative to a video rect, enforcing bottom-25% forbidden zone (§2.4). */
export function computeSlotCoords(
  videoRect: DOMRect,
  pillWidth: number,
  pillHeight: number,
  slot: PillSlot
): { x: number; y: number } {
  const maxSafeBottom = videoRect.top + videoRect.height * (1 - PILL_TIMING.FORBIDDEN_BOTTOM_RATIO) - pillHeight;
  const minTop = videoRect.top + INSET;

  const rightX = Math.max(videoRect.left + INSET, videoRect.right - INSET - pillWidth);
  const leftX = videoRect.left + INSET;

  let x = rightX;
  let y = minTop;

  switch (slot) {
    case 'TR':
      x = rightX;
      y = minTop;
      break;
    case 'TL':
      x = leftX;
      y = minTop;
      break;
    case 'TR-low':
      x = rightX;
      y = videoRect.top + LOW_OFFSET;
      break;
    case 'TL-low':
      x = leftX;
      y = videoRect.top + LOW_OFFSET;
      break;
    case 'R-mid':
      x = rightX;
      y = videoRect.top + videoRect.height * MID_RATIO;
      break;
    case 'L-mid':
      x = leftX;
      y = videoRect.top + videoRect.height * MID_RATIO;
      break;
  }

  // Strictly enforce bottom-25% forbidden zone
  y = Math.max(minTop, Math.min(y, maxSafeBottom));
  // Clamp within viewport
  x = Math.max(8, Math.min(x, window.innerWidth - pillWidth - 8));
  y = Math.max(8, Math.min(y, window.innerHeight - pillHeight - 8));

  return { x: Math.round(x), y: Math.round(y) };
}

function isInteractiveObstacle(el: Element, hostTag: string): boolean {
  if (el.tagName.toLowerCase() === hostTag) return false;
  if (el.tagName.toLowerCase() === 'video') return false;
  const interactive = el.closest('button, a[href], input, [role="button"], [tabindex]:not([tabindex="-1"])');
  if (!interactive) return false;
  const style = window.getComputedStyle(interactive);
  if (style.visibility === 'hidden' || style.display === 'none') return false;
  const op = parseFloat(style.opacity || '1');
  return Number.isNaN(op) || op >= 0.1;
}

function slotCollides(x: number, y: number, w: number, h: number, hostTag: string): boolean {
  if (!document.elementsFromPoint) return false;
  const pad = 6;
  const points: Array<[number, number]> = [
    [x - pad, y - pad],
    [x + w + pad, y - pad],
    [x - pad, y + h + pad],
    [x + w + pad, y + h + pad],
    [x + w / 2, y + h / 2],
    [x + 8, y + h / 2],
    [x + w - 8, y + h / 2],
  ];
  for (const [px, py] of points) {
    if (px < 0 || py < 0 || px >= window.innerWidth || py >= window.innerHeight) continue;
    const hits = document.elementsFromPoint(px, py);
    for (const el of hits) {
      if (isInteractiveObstacle(el, hostTag)) return true;
      if (el.tagName.toLowerCase() === 'video') break;
    }
  }
  return false;
}

/** Chooses the best non-colliding slot in preference order: savedSlot -> site profile -> SLOT_ORDER (§2.4). */
export function selectBestSlot(opts: {
  videoRect: DOMRect;
  pillWidth: number;
  pillHeight: number;
  etld1: string;
  savedSlot: PillSlot | null;
  hostTag?: string;
}): SlotCoordinates {
  const hostTag = opts.hostTag ?? 'pdm-sniffer';
  const order: PillSlot[] = [];
  if (opts.savedSlot) order.push(opts.savedSlot);
  const profile = SITE_PROFILES[opts.etld1];
  if (profile && !order.includes(profile.preferredSlot)) {
    order.push(profile.preferredSlot);
  }
  for (const s of SLOT_ORDER) {
    if (!order.includes(s)) order.push(s);
  }

  for (const slot of order) {
    const { x, y } = computeSlotCoords(opts.videoRect, opts.pillWidth, opts.pillHeight, slot);
    if (!slotCollides(x, y, opts.pillWidth, opts.pillHeight, hostTag)) {
      return { x, y, slot, crowded: false };
    }
  }

  // Keep the bar visible below the top control row when every slot is occupied.
  const fallback = computeSlotCoords(opts.videoRect, opts.pillWidth, opts.pillHeight, 'TR-low');
  return { x: fallback.x, y: fallback.y, slot: 'TR-low', crowded: true };
}

/** Snaps a dragged pointer position (constrained to top 75% of video) to the nearest allowed slot. */
export function snapToNearestSlot(
  videoRect: DOMRect,
  pillX: number,
  pillY: number,
  pillWidth: number,
  pillHeight: number
): PillSlot {
  let bestSlot: PillSlot = 'TR';
  let bestDist = Infinity;
  for (const slot of SLOT_ORDER) {
    const c = computeSlotCoords(videoRect, pillWidth, pillHeight, slot);
    const d = Math.hypot(c.x - pillX, c.y - pillY);
    if (d < bestDist) {
      bestDist = d;
      bestSlot = slot;
    }
  }
  return bestSlot;
}

/** Computes flip-aware popover coordinates clamped within 8px of viewport (§2.8.1). */
export function computePopoverCoords(
  pillRect: { x: number; y: number; width: number; height: number },
  popoverWidth: number,
  popoverHeight: number
): { left: number; top: number; origin: string } {
  const margin = 8;
  const gap = 6;
  const spaceBelow = window.innerHeight - (pillRect.y + pillRect.height) - margin;
  const flipUp = spaceBelow < Math.min(popoverHeight, 240) && pillRect.y > spaceBelow;

  let top = flipUp ? pillRect.y - popoverHeight - gap : pillRect.y + pillRect.height + gap;
  top = Math.max(margin, Math.min(top, window.innerHeight - popoverHeight - margin));

  const alignRight = pillRect.x + pillRect.width > window.innerWidth / 2;
  let left = alignRight ? pillRect.x + pillRect.width - popoverWidth : pillRect.x;
  left = Math.max(margin, Math.min(left, window.innerWidth - popoverWidth - margin));

  const origin = `${alignRight ? 'right' : 'left'} ${flipUp ? 'bottom' : 'top'}`;
  return { left: Math.round(left), top: Math.round(top), origin };
}

/** Checks whether CSS Anchor Positioning (Strategy A) is supported on Chrome >= 125. */
export function supportsCssAnchorPositioning(): boolean {
  return typeof CSS !== 'undefined' && typeof CSS.supports === 'function' && CSS.supports('anchor-name: --pdm-a');
}
