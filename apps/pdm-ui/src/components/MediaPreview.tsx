import { useEffect, useState, type ReactNode } from 'react';
import { daemonClient } from '../lib/daemonClient';
import { VideoClipIcon } from '../lib/icons';
import { videoSite } from '../lib/media';
import { useI18n } from '../i18n';

const cache = new Map<string, Promise<string>>();
export function loadThumbnail(id: string) {
  const existing = cache.get(id);
  if (existing) cache.delete(id);
  const pending = existing ?? daemonClient.getThumbnailDataUrl(id).then(url => {
    if (!/^data:image\/[a-z0-9.+-]+;base64,/i.test(url)) throw new Error('THUMBNAIL_INVALID');
    return url;
  }).catch(error => {
    if (cache.get(id) === pending) cache.delete(id);
    throw error;
  });
  cache.set(id, pending);
  if (cache.size > 64) cache.delete(cache.keys().next().value!);
  return pending;
}

export function Thumbnail({ id, fallback }: { id?: string | null; fallback: ReactNode }) {
  const [image, setImage] = useState<{ id: string; url: string }>();
  useEffect(() => {
    let active = true;
    if (id) loadThumbnail(id).then(url => { if (active) setImage({ id, url }); }).catch(() => {});
    return () => { active = false; };
  }, [id]);
  if (!id || image?.id !== id) return fallback;
  return <img alt="" className="aspect-video w-full rounded-md object-cover" src={image.url} onError={() => setImage(undefined)} />;
}

export function MediaPreview({ title, site, duration, thumbnail, thumbnailUrl }: {
  title: string; site: string; duration?: number | null; thumbnail?: string | null; thumbnailUrl?: string;
}) {
  const { t, eta } = useI18n();
  const [unavailable, setUnavailable] = useState(false);
  const provider = videoSite(site) ?? site;
  return <div className="flex min-w-0 items-center gap-3 rounded-xl bg-grouped p-2.5">
    <div className="flex aspect-video w-[25%] max-w-[128px] shrink-0 items-center justify-center rounded-md bg-media-tint text-media-text">
      <Thumbnail id={thumbnail} fallback={thumbnailUrl?.startsWith('https://') && !unavailable
        ? <img alt="" className="aspect-video w-full rounded-md object-cover" referrerPolicy="no-referrer" src={thumbnailUrl} onError={() => setUnavailable(true)} />
        : <VideoClipIcon size={24} />} />
    </div>
    <div className="min-w-0">
      <h3 className="line-clamp-2 text-title3 [overflow-wrap:anywhere]" title={title}>{title}</h3>
      <p className="mt-1 truncate text-meta text-fg-secondary">{provider === 'bili' || /^bilibili$/i.test(provider) ? t('bili') : provider}{duration != null && ' · ' + eta(duration)}</p>
    </div>
  </div>;
}
