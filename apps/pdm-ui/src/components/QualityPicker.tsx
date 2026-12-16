import { useI18n } from '../i18n';
import type { MediaVariant, MediaContainer, AudioTrack } from '../types/ipc';
import { CheckCircleIcon, MusicNoteIcon } from '../lib/icons';

interface Props {
  variants: MediaVariant[];
  variant: MediaVariant;
  audioTracks: AudioTrack[];
  audioId?: string;
  containers: MediaContainer[];
  container: MediaContainer;
  onVariant: (id: string) => void;
  onAudio: (id: string) => void;
  onContainer: (value: MediaContainer) => void;
}

export function QualityPicker({ variants, variant, audioTracks, audioId, containers, container, onVariant, onAudio, onContainer }: Props) {
  const { t, formatBytes } = useI18n();
  function label(item: MediaVariant) {
    if (item.audio_only) return t('audioOnly');
    const resolution = item.height === 2160 ? t('ultra') : item.height ? item.height + 'P' : item.quality_label;
    return [resolution, item.fps && t('fps', { n: item.fps }), item.hdr && 'HDR'].filter(Boolean).join(' ');
  }
  return <section className="space-y-2">
    <h3 className="font-semibold">{t('quality')}</h3>
    <div className="grid grid-cols-[repeat(auto-fit,minmax(min(204px,100%),1fr))] gap-2">
      {variants.map(item => <button key={item.id} type="button" aria-pressed={variant.id === item.id}
        onClick={() => onVariant(item.id)} className="quality-card" title={item.quality_label}>
        <span className="flex items-center gap-1 font-semibold">
          {item.audio_only && <MusicNoteIcon size={15} />}{label(item)}
          {variant.id === item.id && <CheckCircleIcon className="ml-auto shrink-0" size={17} />}
        </span>
        <span className="mt-1 block truncate text-meta text-fg-secondary">
          {item.estimated_bytes == null ? t('unknownSize') : item.is_exact_size ? formatBytes(item.estimated_bytes) : t('estimated', { size: formatBytes(item.estimated_bytes) })}
          {item.codec && ' · ' + item.codec} {item.container.toUpperCase()}
        </span>
      </button>)}
    </div>
    <div className="form-grid">
      {variant.audio_ids.length > 0 && <label>{t('track')}
        <select value={audioId} onChange={event => onAudio(event.target.value)}>
          {variant.audio_ids.map(id => {
            const track = audioTracks.find(item => item.id === id);
            const bitrate = track?.bitrate_bps && Math.round(track.bitrate_bps / 1000) + ' kb/s';
            return <option key={id} value={id}>{[track?.language, track?.codec, bitrate, id].filter(Boolean).join(' · ')}</option>;
          })}
        </select>
      </label>}
      <label>{t('container')}
        <select value={container} onChange={event => onContainer(event.target.value as MediaContainer)}>
          {containers.map(value => <option key={value} value={value}>{value === 'original' ? t('original') : value.toUpperCase()}</option>)}
        </select>
      </label>
    </div>
  </section>;
}
