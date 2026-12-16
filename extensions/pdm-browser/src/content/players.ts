import { SNIFFER_DEFAULTS } from '@/config/defaults';
import type { SafeMediaItem } from '@/shared/types';

const mainSelector = '#movie_player video, ytd-reel-video-renderer[is-active] video, .bpx-player-video-wrap video, #bilibili-player video';
const adSelector = '.ad-showing, .ima-ad-container, .ytp-ad-player-overlay, [class*="ad-overlay"], [id*="google_ads_iframe"], [data-ad-slot]';

export function pruneVideos(videos: Set<HTMLVideoElement>, ...observers: Pick<ResizeObserver, 'unobserve'>[]) {
  for (const video of videos) {
    if (video.isConnected) continue;
    videos.delete(video);
    for (const observer of observers) observer.unobserve(video);
  }
}

export function scorePlayer(video: HTMLVideoElement, pageId: string | null, interacted: boolean, hovered: boolean, ratio?: number) {
  if (!video.isConnected || video.closest(adSelector) || video.closest('ytd-reel-video-renderer:not([is-active])')) return -1;
  const r = video.getBoundingClientRect();
  if (r.width < SNIFFER_DEFAULTS.MIN_VIDEO_WIDTH_PX || r.height < SNIFFER_DEFAULTS.MIN_VIDEO_HEIGHT_PX) return -1;
  if (video.loop && video.muted && r.width * r.height < 50000 && !video.controls) return -1;
  if (!video.checkVisibility({ checkOpacity: true, checkVisibilityCSS: true })) return -1;
  const width = Math.max(0, Math.min(innerWidth, r.right) - Math.max(0, r.left));
  const height = Math.max(0, Math.min(innerHeight, r.bottom) - Math.max(0, r.top));
  const area = width * height;
  if (area === 0 || (ratio ?? area / (r.width * r.height)) < SNIFFER_DEFAULTS.MIN_INTERSECTION_RATIO) return -1;
  const container = video.closest('[data-video-id],[video-id],[data-bvid]');
  const id = container?.getAttribute('data-video-id') || container?.getAttribute('video-id') || container?.getAttribute('data-bvid');
  if (id && pageId && !pageId.split(':').includes(id)) return -1;
  return (video.matches(mainSelector) ? 160 : 0) + (!video.paused && !video.ended ? 80 : 0) +
    (id && pageId ? 60 : 0) + (interacted ? 45 : 0) + (hovered ? 28 : 0) + 32 * area / (innerWidth * innerHeight);
}

export function bindPlayer(video: HTMLVideoElement, items: SafeMediaItem[], pageId: string | null,
  cid: string | undefined, previous: string | undefined, playerCount: number) {
  const src = video.currentSrc || video.src;
  const videoCid = video.closest('[data-cid]')?.getAttribute('data-cid') || cid;
  const eligible = items.filter(item => {
    const group = item.siteGroupKey;
    if (!group || !/^(bili|yt):/.test(group) || !pageId) return true;
    if (group.split(':cid:')[0] !== pageId) return false;
    return !videoCid || !group.includes(':cid:') || group.endsWith(':cid:' + videoCid);
  });
  const matching = pageId ? eligible.filter(x => x.siteGroupKey?.split(':cid:')[0] === pageId) : [];
  const identified = videoCid ? matching.find(x => x.siteGroupKey?.endsWith(':cid:' + videoCid)) : undefined;
  const exact = eligible.filter(x => src && (x.url === src || x.activeVariantUrl === src));
  const bound = eligible.find(x => x.mediaKey === previous);
  const frameMatches = eligible.filter(x => x.frameOrigin === video.ownerDocument.location.origin &&
    (!src || src.startsWith('blob:') || x.protocol !== 'progressive'));
  const frameItem = playerCount === 1 && frameMatches.length === 1 ? frameMatches[0] : undefined;
  const item = identified ?? (matching.length === 1 ? matching[0] : undefined) ??
    (exact.length === 1 ? exact[0] : undefined) ?? bound ?? frameItem;
  return { item, candidates: item ? [] : eligible, ambiguous: !item && (playerCount > 1 || eligible.length > 1) };
}
