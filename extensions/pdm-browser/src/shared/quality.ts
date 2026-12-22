import type { ContainerFmt, ContentToSwMessage, ExtensionSettings, SafeMediaItem, SessionView, TaskRow } from './types';
import { formatBytes, formatDuration } from './format';
import { t } from './i18n';

export interface Choice {
  recommended?: boolean;
  id: string;
  height: number;
  hdr: boolean;
  fps: number;
  codec: string;
  containers: string[];
  bytes: number | null;
  kind: 'audio' | 'video' | 'silent';
  audio: { id: string; label: string }[];
  message: (audio?: string, container?: string) => ContentToSwMessage;
}

export function qualityName(height: number) {
  if (height >= 4320) return '8K';
  if (height >= 2160) return '4K';
  return height ? height + 'P' : t('original');
}

function heightOf(width: number | null, height: number | null, label = '') {
  if (height) return Math.min(width || height, height);
  if (/4k/i.test(label)) return 2160;
  return Number(/(\d{3,4})p/i.exec(label)?.[1] ?? 0);
}

export function choicesFor(session?: SessionView, item?: SafeMediaItem): Choice[] {
  const result = session?.result;
  const plan = result?.plan;
  if (result?.status === 'ready' && plan?.variants.length) {
    const resolved = plan.variants.map<Choice>(v => {
      const audio = v.audio_ids.flatMap(id => {
        const track = plan.audio_tracks.find(x => x.id === id);
        if (!track) return [];
        const rate = track.bitrate_bps && Math.round(track.bitrate_bps / 1000) + ' kbps';
        return [{ id, label: [track.language, track.codec, rate].filter(Boolean).join(' · ') || id }];
      });
      return {
        recommended: result.recommended_variant_id === v.id,
        id: v.id, height: heightOf(v.width, v.height, v.quality_label), hdr: v.hdr, fps: v.fps ?? 0,
        codec: v.audio_only ? v.quality_label || v.codec : v.codec, containers: [...new Set([v.container, ...(v.audio_only ? ['m4a'] : ['mp4']), 'mkv'])].filter(c => ['original','mp4','webm','m4a','mkv'].includes(c)), bytes: v.estimated_bytes, audio,
        kind: v.audio_only ? 'audio' : v.has_audio || audio.length ? 'video' : 'silent',
        message: audio_id => ({ type: 'resolve.download', request: {
          resolution_id: result.resolution_id, revision: result.revision, variant_id: v.id, audio_id,
        } }),
      };
    });
    if (item && !resolved.some(c => c.kind === 'audio')) {
      resolved.push(...choicesFor(undefined, item).filter(c => c.kind === 'audio'));
    }
    return resolved;
  }
  const manifest = item?.manifest;
  if (!item || item.drmScheme || !manifest) return [];
  const choices: Choice[] = [];
  for (const v of manifest.variants) {
    const track = manifest.tracks.find(x => x.id === v.primary_id);
    if (!track || track.encryption === 'drm' || track.encryption === 'unknown') continue;
    const audio = manifest.tracks.filter(x => x.role === 'audio' && v.audio_ids.includes(x.id) && x.encryption !== 'drm' && x.encryption !== 'unknown')
      .sort((a,b) => v.audio_ids.indexOf(a.id) - v.audio_ids.indexOf(b.id))
      .map(x => ({ id: x.id, label: [x.language, x.codec, x.bitrate_bps && Math.round(x.bitrate_bps / 1000) + ' kbps'].filter(Boolean).join(' · ') || x.id }));
    choices.push({
      id: v.id, height: heightOf(track.width, track.height, track.label ?? ''), fps: (track.fps_milli ?? 0) / 1000,
      hdr: !!track.hdr, codec: track.codec ?? '', containers: v.containers, bytes: v.estimated_bytes, audio,
      kind: track.role === 'audio' ? 'audio' : track.role === 'muxed' || audio.length ? 'video' : 'silent',
      message: (audio_id, container) => ({ type: 'media.download_item', mediaKey: item.mediaKey, selection: {
        fingerprint: manifest.fingerprint, variant_id: v.id, primary_id: v.primary_id,
        audio_id: audio_id ?? null, container: (container ?? v.containers[0] ?? 'original') as ContainerFmt,
      } }),
    });
  }
  return choices;
}

export function rank(choices: Choice[], settings: ExtensionSettings) {
  const score = (c: Choice) => Number(c.hdr === settings.preferHdr) * 8 +
    Number(settings.preferFps60 && c.fps >= 59) * 4 + Number(c.containers.includes(settings.container)) * 2 +
    Number((settings.codecPreference === 'compatibility' ? /avc|h264/i : /av01|hevc|vp9/i).test(c.codec));
  const all = choices.slice().sort((a, b) => b.height - a.height || score(b) - score(a));
  const video = all.filter(c => c.kind === 'video');
  const tiers = video.filter((v, i) => video.findIndex(x => x.height === v.height) === i);
  const preferred = all.find(v => v.recommended && v.kind !== 'silent');
  const best = preferred ?? tiers.find(v => !settings.qualityHeight || v.height > 0 && v.height <= settings.qualityHeight) ??
    tiers.filter(v => v.height).at(-1) ?? tiers.at(0);
  return { all, tiers, best, audio: all.filter(c => c.kind === 'audio') };
}

export function choiceText(c: Choice) {
  const quality = qualityName(c.height);
  const level = c.height >= 2160 ? t('uhd') : c.height >= 1080 ? t('hd') : c.height >= 720 ? t('sd') : '';
  const title = c.kind === 'audio' ? t('onlyAudio') : [quality, level].filter(Boolean).join(' ');
  return [c.kind === 'silent' && t('onlyVideo'), title, c.codec, c.hdr && 'HDR', c.fps >= 50 && Math.round(c.fps) + t('fps'),
    c.bytes && t('approx') + formatBytes(c.bytes)].filter(Boolean).join(' · ');
}

export function progress(task: TaskRow) {
  const fraction = task.fraction_ppm != null ? task.fraction_ppm / 1e6 : task.total_bytes ? task.done_bytes / task.total_bytes : null;
  const percent = task.status === 'completed' ? 100 : fraction == null ? null : Math.max(0, Math.min(100, fraction * 100));
  const detail = [percent == null ? formatBytes(task.done_bytes) : Math.floor(percent) + '%',
    task.speed_Bps > 0 && formatBytes(task.speed_Bps) + '/s',
    task.eta_ms && task.eta_ms > 0 && t('remaining') + ' ' + formatDuration(task.eta_ms)].filter(Boolean).join(' · ');
  return { percent, detail };
}

export function downloadMessage(choice: Choice, settings: ExtensionSettings, audioId?: string, container?: string) {
  const audio = choice.audio.find(a => a.id === audioId) ?? choice.audio[0];
  const preferred = choice.containers.includes(settings.container) ? settings.container : choice.containers[0];
  const message = choice.message(audio?.id, container ?? preferred);
  if (message.type === 'resolve.download' && (container || (settings.container !== 'original' && choice.kind === 'video'))) {
    message.request.container = (container ?? settings.container) as ContainerFmt;
  }
  return message;
}
