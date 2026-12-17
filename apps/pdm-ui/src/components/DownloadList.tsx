import { useI18n } from '../i18n';
import { useLayoutEffect, useEffect, useRef } from 'react';
import { useVirtualizer } from '@tanstack/react-virtual';
import type { Row } from '../types/ipc';
import type { Density, NavView } from '../store/usePdmStore';
import { DownloadRow } from './DownloadRow';
import { SearchIcon, CheckCircleIcon, DownloadIcon, MagnetIcon, PlusIcon } from '../lib/icons';

interface DownloadListProps {
  ids: string[];
  onVisibleStart: (index: number) => void;
  rowsMap: Map<string, Row>;
  nav: NavView;
  density: Density;
  selectedIds: Set<string>;
  onSelect: (id: string, multi: boolean) => void;
  onInspect: (id: string) => void;
  onTogglePause: (row: Row) => void;
  onOpen: (id: string) => void;
  paste: () => void;
  connect: () => void;
  searching: boolean;
  clearSearch: () => void;
  viewAll: () => void;
  connected: boolean;
  onReveal: (id: string) => void;
  onRemove: (row: Row) => void;
  onContextMenu?: (row: Row, x: number, y: number) => void;
  onHoverChange: (inside: boolean) => void;
  onNewDownload: () => void;
}

export function DownloadList({
  ids,
  onVisibleStart,
  rowsMap,
  nav,
  density,
  selectedIds,
  onSelect,
  onInspect,
  onTogglePause,
  onOpen, paste, connect, searching, clearSearch, viewAll, connected,
  onReveal,
  onRemove,
  onContextMenu,
  onHoverChange,
  onNewDownload,
}: DownloadListProps) {
  const { t } = useI18n();
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const rowHeight = density === 'compact' ? 74 : 94;

  const virtualizer = useVirtualizer({
    count: ids.length,
    getScrollElement: () => scrollRef.current,
    estimateSize: () => rowHeight,
    overscan: 8,
    getItemKey: (idx) => ids[idx],
  });

  useLayoutEffect(() => { virtualizer.measure(); }, [virtualizer, rowHeight]);
  useLayoutEffect(() => { if (scrollRef.current) scrollRef.current.scrollTop = 0; }, [nav]);
  const start = virtualizer.getVirtualItems()[0]?.index ?? 0;
  useEffect(() => onVisibleStart(start), [start, onVisibleStart]);

  if (ids.length === 0) {
    const Icon = searching ? SearchIcon : nav === 'failed' ? CheckCircleIcon : nav === 'torrents' ? MagnetIcon : DownloadIcon;
    const title = searching ? 'noResults' : nav === 'active' ? 'emptyActive' : nav === 'failed' ? 'emptyFailed'
      : nav === 'paused' ? 'emptyPaused' : nav === 'completed' ? 'emptyCompleted' : nav === 'all' ? 'empty' : 'emptyFiltered';
    return <div className="scroll-quiet flex min-h-0 flex-1 flex-col overflow-y-auto p-5 text-center">
      <div className="mx-auto my-auto max-w-[410px] py-5">
        <div className="mx-auto mb-4 flex size-16 items-center justify-center rounded-3xl bg-accent-tint text-accent-text"><Icon size={32} /></div>
        <h2 className="text-title2">{t(title)}</h2>
        {searching ? <>
          <p className="mt-2 text-fg-secondary">{t('noResultsHint')}</p>
          <button className="btn mt-4" onClick={clearSearch}>{t('clearSearch')}</button>
        </> : <>
          {nav === 'all' && <p className="mt-2 text-fg-secondary">{t('emptyHint')}</p>}
          <div className="my-4 flex flex-wrap justify-center gap-2">
            <button className="btn primary" onClick={onNewDownload}><PlusIcon size={15} />{t('newDownload')}</button>
            <button className="btn" onClick={paste}>{t('paste')}</button>
          </div>
          {nav !== 'all' ? <button className="link" onClick={viewAll}>{t('viewAll')}</button>
            : !connected && <button className="link" onClick={connect}>{t('connect')}</button>}
        </>}
      </div>
    </div>;
  }

  return (
    <div
      ref={scrollRef}
      role="listbox"
      aria-label={t('downloads')} aria-multiselectable="true"
      onMouseEnter={() => onHoverChange(true)}
      onMouseLeave={() => onHoverChange(false)}
      className="scroll-quiet min-h-0 min-w-0 flex-1 overflow-y-auto px-3 pt-1 pb-6"
    >
      <div
        className="relative w-full"
        style={{ height: `${virtualizer.getTotalSize()}px` }}
      >
        {virtualizer.getVirtualItems().map((vRow) => {
          const id = ids[vRow.index];
          const row = rowsMap.get(id);
          if (!row) return null;
          return (
            <div
              key={id}
              style={{
                position: 'absolute',
                top: 0,
                left: 0,
                width: '100%',
                height: `${rowHeight}px`,
                transform: `translateY(${vRow.start}px)`,
                contain: 'strict',
              }}
            >
              <DownloadRow
                row={row}
                selected={selectedIds.has(id)}
                density={density}
                onSelect={onSelect}
                onInspect={onInspect}
                onTogglePause={onTogglePause}
                onOpen={onOpen}
                onReveal={onReveal}
                onRemove={onRemove}
                onContextMenu={onContextMenu}
              />
            </div>
          );
        })}
      </div>
    </div>
  );
}
