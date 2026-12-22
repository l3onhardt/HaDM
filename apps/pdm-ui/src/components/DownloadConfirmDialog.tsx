import { useEffect, useRef, useState } from 'react';

import { LocaleContext, useI18n } from '../i18n';
import { daemonClient, isTauriRuntime } from '../lib/daemonClient';
import { fullPath } from '../lib/destination';
import type { DownloadDraft, MediaContainer, TaskCategory } from '../types/ipc';
import { DirectoryField } from './DirectoryField';
import { CategorySelect, useDestination } from './RulesView';
import { Thumbnail } from './MediaPreview';
import { DismissIcon, VideoClipIcon } from '../lib/icons';

interface DraftEdits {
  name?: string;
  directory?: string;
  category?: TaskCategory;
  skip: boolean;
  limit: string;
  connections: string;
  variantId?: string;
  audio?: string;
  container: MediaContainer;
}

export function DownloadConfirmDialog() {
  const [locale, setLocale] = useState<'zh-CN' | 'en-US'>('zh-CN');
  const [drafts, setDrafts] = useState<DownloadDraft[]>([]);
  const edits = useRef(new Map<string, DraftEdits>());
  const [selected, select] = useState('');
  const [failure, fail] = useState('');
  const [busy, setBusy] = useState(false);
  const current = drafts.find((d) => d.id === selected) ?? drafts[0];
  const close = () => {
    if (isTauriRuntime())
      void import('@tauri-apps/api/window').then(({ getCurrentWindow }) => getCurrentWindow().close());
  };
  useEffect(() => {
    let live = true,
      seq = 0;
    let unlisten: (() => void) | undefined;
    const load = async (args: string[] = []) => {
      const request = ++seq;
      const task = args.includes('--task') ? args[args.indexOf('--task') + 1] : undefined;
      try {
        const list = await daemonClient.drafts();
        if (!live || request !== seq) return;
        setDrafts(list);
        for (const id of edits.current.keys()) if (!list.some((d) => d.id === id)) edits.current.delete(id);
        if (task) select(task);
        if (!list.length) close();
      } catch (e) {
        if (live) fail(String(e));
      }
    };
    const unsubscribe = daemonClient.subscribe((event) => {
      if (event.type.startsWith('draft.') || event.type === 'snapshot') void load();
      if (event.type === 'transport.closed')
        fail(locale === 'zh-CN' ? '连接已中断，请重试' : 'Connection lost. Retry.');
    });
    void (async () => {
      if (isTauriRuntime()) {
        const win = (await import('@tauri-apps/api/window')).getCurrentWindow();
        unlisten = await win.listen<string[]>('pdm-activate', (e) => void load(e.payload));
        if (!live) {
          unlisten();
          return;
        }
      }
      const settings = (await daemonClient.getSettings()).value;
      if (!live) return;
      setLocale(settings.locale ?? 'zh-CN');
      document.documentElement.lang = settings.locale ?? 'zh-CN';
      if (settings.theme !== 'system') document.documentElement.dataset.theme = settings.theme;
      const args = isTauriRuntime()
        ? await (await import('@tauri-apps/api/core')).invoke<string[]>('frontend_ready')
        : [];
      await load(args);
    })().catch((e) => {
      fail(String(e));
      if (isTauriRuntime()) void import('@tauri-apps/api/core').then(({ invoke }) => invoke('frontend_ready'));
    });
    return () => {
      live = false;
      unlisten?.();
      unsubscribe();
    };
  }, []);
  const run = async (work: () => Promise<void>) => {
    if (busy) return;
    setBusy(true);
    fail('');
    try {
      await work();
      const list = await daemonClient.drafts();
      setDrafts(list);
      for (const id of edits.current.keys()) if (!list.some((d) => d.id === id)) edits.current.delete(id);
      if (!list.length) close();
    } catch (e) {
      fail(String(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <LocaleContext.Provider value={locale}>
      <main className="fields flex h-full flex-col bg-canvas text-fg">
        <header data-tauri-drag-region className="flex shrink-0 items-center gap-3 border-b border-separator px-5 py-3">
          <strong className="pointer-events-none text-title3">
            {locale === 'zh-CN'
              ? current?.is_media
                ? '下载视频'
                : '下载文件信息'
              : current?.is_media
                ? 'Download video'
                : 'Download file'}
          </strong>
          {drafts.length > 1 && (
            <select
              disabled={busy}
              aria-label="Queue"
              className="min-w-0 flex-1"
              value={current.id}
              onChange={(e) => {
                select(e.target.value);
                fail('');
              }}
            >
              {drafts.map((d, index) => (
                <option key={d.id} value={d.id}>
                  {index + 1}/{drafts.length} · {d.filename}
                </option>
              ))}
            </select>
          )}
          <button
            type="button"
            aria-label={locale === 'zh-CN' ? '关闭' : 'Close'}
            className="icon-btn ml-auto"
            onClick={close}
          >
            <DismissIcon size={16} />
          </button>
        </header>
        {failure && (
          <div role="alert" className="break-all px-5 py-2 text-danger-text">
            {failure}{' '}
            <button className="link" onClick={() => location.reload()}>
              {locale === 'zh-CN' ? '重新加载' : 'Reload'}
            </button>
          </div>
        )}
        {current && (
          <DraftForm
            key={current.id}
            draft={current}
            drafts={drafts}
            edits={edits.current}
            busy={busy}
            run={run}
            fail={fail}
          />
        )}
      </main>
    </LocaleContext.Provider>
  );
}

function DraftForm({
  draft: d,
  drafts,
  edits,
  busy,
  run,
  fail,
}: {
  draft: DownloadDraft;
  drafts: DownloadDraft[];
  edits: Map<string, DraftEdits>;
  busy: boolean;
  run: (work: () => Promise<void>) => Promise<void>;
  fail: (msg: string) => void;
}) {
  const { t, locale, formatBytes, errorText } = useI18n();
  const zh = locale === 'zh-CN';
  const saved = edits.get(d.id);
  const [name, setName] = useState(saved?.name);
  const [directory, setDirectory] = useState(saved?.directory);
  const [category, setCategory] = useState(saved?.category);
  const [skip, setSkip] = useState(saved?.skip ?? false);
  const [limit, setLimit] = useState(saved?.limit ?? '');
  const [connections, setConnections] = useState(saved?.connections ?? String(d.max_connections ?? 8));
  const [variantId, setVariant] = useState(saved?.variantId ?? d.variant_id);
  const [audio, setAudio] = useState(saved ? saved.audio : d.audio_id);
  const [container, setContainer] = useState<MediaContainer>(saved?.container ?? d.container ?? 'original');
  useEffect(() => {
    edits.set(d.id, { name, directory, category, skip, limit, connections, variantId, audio, container });
  }, [edits, d.id, name, directory, category, skip, limit, connections, variantId, audio, container]);
  const input = useRef<HTMLInputElement>(null);
  const variants = d.plan?.variants ?? [];
  const variant = variants.find((v) => v.id === variantId);
  const audioId = variant?.audio_ids.find((id) => id === audio) ?? variant?.audio_ids[0];
  const suffix = container === 'original' ? variant?.container : container;
  const filename = name ?? d.filename;
  const size = variant?.estimated_bytes ?? d.size_bytes;

  const preview = useDestination({
    filename,
    category,
    directory,
    url: 'https://' + d.host,
    mime: d.mime,
    is_media: d.is_media,
  });
  const activeCategory = category ?? preview?.value?.destination.category ?? d.category;
  const path = directory ?? preview?.value?.destination.directory ?? d.directory;
  const free = preview?.value?.free_bytes ?? (directory ? null : d.free_bytes);
  const low = size != null && free != null && size > free;
  const rename = (ext?: string) => {
    if (ext && ext !== 'original') setName(filename.replace(/\.[^.]+$/, '') + '.' + ext);
  };
  const choose = (id: string) => {
    const v = variants.find((item) => item.id === id);
    if (!v) return;
    setVariant(id);
    setAudio(undefined);
    setContainer('original');
    rename(v.container);
    if (variant?.audio_only !== v.audio_only) setCategory(v.audio_only ? 'audio' : undefined);
  };
  useEffect(() => {
    if (input.current && (name === undefined || document.activeElement !== input.current)) {
      input.current.focus();
      input.current.setSelectionRange(0, filename.lastIndexOf('.') > 0 ? filename.lastIndexOf('.') : filename.length);
    }
  }, [d.filename]);
  const cancel = (browser = false) => run(() => daemonClient.cancelDraft(d.id, browser));
  const submit = (start: boolean, all = false) =>
    run(async () => {
      if (!input.current?.form?.reportValidity()) return;
      const items = all ? [d, ...drafts.filter((item) => item.id !== d.id)] : [d];
      for (const item of items) {
        const edit = edits.get(item.id);
        if (!edit) {
          await daemonClient.confirmDraft(item.id, { rev: item.rev, start });
          continue;
        }
        const filename = edit.name ?? item.filename;
        const { category, directory } = edit;
        const target =
          item === d && preview?.value
            ? preview.value
            : await daemonClient.destination({
                filename,
                category,
                directory,
                url: 'https://' + item.host,
                mime: item.mime,
                is_media: item.is_media,
              });
        const variant = item.plan?.variants.find((v) => v.id === edit.variantId);
        await daemonClient.confirmDraft(item.id, {
          rev: item.rev,
          start,
          filename,
          directory,
          category: target.destination.category,
          max_connections: Number(edit.connections),
          skip: edit.skip,
          speed_limit_bps: edit.limit ? Math.round(Number(edit.limit) * 1e6) : undefined,
          variant_id: edit.variantId,
          audio_id: variant?.audio_ids.find((id) => id === edit.audio) ?? variant?.audio_ids[0],
          container: variant ? edit.container : item.container,
        });
      }
    });
  return (
    <form
      className="flex min-h-0 flex-1 flex-col"
      onSubmit={(e) => {
        e.preventDefault();
        void submit(true);
      }}
      onKeyDown={(e) => {
        if (e.key === 'Escape') {
          e.preventDefault();
          void cancel();
        }
      }}
    >
      <fieldset disabled={busy} className="scroll-quiet min-h-0 flex-1 space-y-3 overflow-auto px-5 py-4">
        <div className="flex items-center gap-3">
          {d.is_media && (
            <div className="w-28 shrink-0">
              <Thumbnail id={d.plan?.metadata.thumbnail_id} fallback={<VideoClipIcon size={32} />} />
            </div>
          )}
          <div className="min-w-0">
            <div className="flex items-center gap-3">
              <span className="speed-pill px-2 py-1">
                {suffix?.toUpperCase() || filename.split('.').pop()?.toUpperCase().slice(0, 10)}
              </span>
              <strong className="text-title3">{size == null ? t('unknownSize') : formatBytes(size)}</strong>
            </div>
            <p className="mt-1 truncate text-meta text-fg-secondary">
              {d.host} · {zh ? '断点续传' : 'Resume'}{' '}
              {d.resumable == null ? '—' : d.resumable ? (zh ? '支持' : 'Yes') : zh ? '不支持' : 'No'}
            </p>
          </div>
        </div>
        {variant && (
          <section className="space-y-2 rounded-xl bg-grouped p-3">
            <div className="flex items-center justify-between">
              <strong>{t('quality')}</strong>
              {variants.some((v) => v.audio_only) && variants.some((v) => !v.audio_only) && (
                <label>
                  <input
                    type="checkbox"
                    checked={variant.audio_only}
                    onChange={(e) => choose(variants.find((v) => v.audio_only === e.target.checked)!.id)}
                  />{' '}
                  {t('audioOnly')}
                </label>
              )}
            </div>
            <div className="flex gap-2">
              <select
                className="min-w-0 flex-1"
                aria-label={t('quality')}
                value={variant.id}
                onChange={(e) => choose(e.target.value)}
              >
                {variants
                  .filter((v) => v.audio_only === variant.audio_only)
                  .map((v) => (
                    <option key={v.id} value={v.id}>
                      {v.quality_label.includes(' · ') || v.quality_label === v.codec
                        ? v.quality_label
                        : [v.quality_label, v.codec, v.fps && v.fps + ' FPS'].filter(Boolean).join(' · ')}
                    </option>
                  ))}
              </select>
              <select
                aria-label={t('container')}
                value={container}
                onChange={(e) => {
                  setContainer(e.target.value as MediaContainer);
                  rename(e.target.value === 'original' ? variant.container : e.target.value);
                }}
              >
                {(variant.audio_only ? ['original', 'm4a', 'mkv'] : ['original', 'mp4', 'mkv', 'webm']).map((c) => (
                  <option key={c} value={c}>
                    {c === 'original' ? t('original') : c.toUpperCase()}
                  </option>
                ))}
              </select>
            </div>
            {!!variant.audio_ids.length && (
              <label>
                {t('track')}
                <select value={audioId} onChange={(e) => setAudio(e.target.value)}>
                  {d.plan?.audio_tracks
                    .filter((a) => variant.audio_ids.includes(a.id))
                    .map((a) => (
                      <option key={a.id} value={a.id}>
                        {[a.language, a.codec, a.bitrate_bps && Math.round(a.bitrate_bps / 1000) + ' kb/s']
                          .filter(Boolean)
                          .join(' · ')}
                      </option>
                    ))}
                </select>
              </label>
            )}
          </section>
        )}
        <div className="grid grid-cols-[1fr_124px] gap-3">
          <label>
            {t('name')}
            <input ref={input} required value={filename} onChange={(e) => setName(e.target.value)} />
          </label>
          <label>
            {zh ? '分类' : 'Category'}
            <CategorySelect value={activeCategory} onChange={setCategory} />
          </label>
        </div>
        <div>
          <p className="mb-1">{t('directory')}</p>
          <DirectoryField
            label={t('directory')}
            value={path}
            onChange={setDirectory}
            onError={(e) => fail(errorText(e))}
          />
          <p className="mt-1 break-all text-meta text-fg-secondary">{fullPath(path, filename)}</p>
          <div className="flex items-center justify-between text-meta">
            <span className={low ? 'text-danger-text' : 'text-fg-secondary'}>
              {low ? (zh ? '空间不足 · ' : 'Insufficient space · ') : ''}
              {zh ? '可用空间' : 'Free space'} {free == null ? '—' : formatBytes(free)}
            </span>
            {directory !== undefined && (
              <button type="button" className="link" onClick={() => setDirectory(undefined)}>
                {zh ? '恢复自动分类目录' : 'Restore automatic folder'}
              </button>
            )}
          </div>
        </div>
        {preview?.error != null && (
          <span role="alert" className="text-danger-text">
            {errorText(preview.error)}
          </span>
        )}
        <details>
          <summary className="cursor-pointer">{zh ? '高级选项' : 'Advanced'}</summary>
          <div className="form-grid">
            <label>
              {t('maxConnections')}
              <input
                type="number"
                min="1"
                max="32"
                required
                value={connections}
                onChange={(e) => setConnections(e.target.value)}
              />
            </label>
            <label>
              {zh ? '限速' : 'Speed limit'} (MB/s)
              <input type="number" min="0.001" step="0.001" value={limit} onChange={(e) => setLimit(e.target.value)} />
            </label>
          </div>
        </details>
        <label className="flex items-center gap-2">
          <input type="checkbox" checked={skip} onChange={(e) => setSkip(e.target.checked)} />
          {zh ? '以后自动下载，不再弹窗询问' : 'Download automatically next time'}
        </label>
      </fieldset>
      <footer className="flex flex-wrap items-center justify-end gap-2 border-t border-separator p-4">
        {d.browser_retry && (
          <button type="button" disabled={busy} className="link mr-auto" onClick={() => cancel(true)}>
            {zh ? '改用浏览器下载' : 'Use browser'}
          </button>
        )}
        <button type="button" className="btn" disabled={busy} onClick={() => cancel()}>
          {t('cancel')}
        </button>
        <button type="button" className="btn" disabled={busy || !!preview?.error} onClick={() => submit(false)}>
          {t('later')}
        </button>
        {drafts.length > 1 && (
          <button type="button" className="btn" disabled={busy || !!preview?.error} onClick={() => submit(true, true)}>
            {zh ? '全部开始' : 'Start all'}
          </button>
        )}
        <button className="btn primary" disabled={busy || !filename.trim() || !path.trim() || !!preview?.error}>
          {t('now')}
        </button>
      </footer>
    </form>
  );
}
