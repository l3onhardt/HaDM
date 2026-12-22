import { errorText, t, localizePage } from '@/shared/i18n';
import { loadSettings } from '@/shared/storage';
import type { BatchLinkItem, ContentToSwMessage, SwToContentMessage, TaskCategory } from '@/shared/types';

const CATEGORIES = ['all', 'video', 'audio', 'archives', 'documents', 'images', 'software', 'other'] as const;

const elSearch = document.getElementById('search') as HTMLInputElement;
const elChips = document.getElementById('chips') as HTMLDivElement;
const elList = document.getElementById('link-list') as HTMLDivElement;
const elSummary = document.getElementById('summary') as HTMLSpanElement;
const elSelectAll = document.getElementById('select-all') as HTMLButtonElement;
const elSelectNone = document.getElementById('select-none') as HTMLButtonElement;
const elCancel = document.getElementById('cancel-btn') as HTMLButtonElement;
const elSubmit = document.getElementById('submit-btn') as HTMLButtonElement;

let allLinks: BatchLinkItem[] = [];
let pageTitle = '';
let pageOrigin = '';
let activeCategory: 'all' | TaskCategory = 'all';
let query = '';

function filteredLinks(): BatchLinkItem[] {
  const q = query.trim().toLowerCase();
  return allLinks.filter((l) => {
    if (activeCategory !== 'all' && l.category !== activeCategory) return false;
    if (q && !l.filename.toLowerCase().includes(q) && !l.url.toLowerCase().includes(q)) return false;
    return true;
  });
}

function renderChips(): void {
  while (elChips.firstChild) elChips.removeChild(elChips.firstChild);
  for (const c of CATEGORIES) {
    const count = c === 'all' ? allLinks.length : allLinks.filter((l) => l.category === c).length;
    if (c !== 'all' && count === 0) continue;
    const btn = document.createElement('button');
    btn.type = 'button';
    btn.className = `chip${activeCategory === c ? ' active' : ''}`;
    btn.textContent = `${t(c)} (${count})`;
    btn.addEventListener('click', () => {
      activeCategory = c;
      render();
    });
    elChips.appendChild(btn);
  }
}

function renderList(): void {
  while (elList.firstChild) elList.removeChild(elList.firstChild);
  const visible = filteredLinks();
  if (visible.length === 0) {
    const empty = document.createElement('div');
    empty.style.padding = '24px';
    empty.style.textAlign = 'center';
    empty.style.color = 'var(--label-2)';
    empty.textContent = t('none');
    elList.appendChild(empty);
  } else {
    for (const item of visible) {
      const row = document.createElement('label');
      row.className = 'link-row';
      const cb = document.createElement('input');
      cb.type = 'checkbox';
      cb.checked = item.selected;
      cb.addEventListener('change', () => {
        item.selected = cb.checked;
        updateSummary();
      });
      const name = document.createElement('span');
      name.className = 'link-name';
      name.textContent = item.filename;
      const url = document.createElement('span');
      url.className = 'link-url';
      url.textContent = item.url;
      row.appendChild(cb);
      row.appendChild(name);
      row.appendChild(url);
      if (item.extension) {
        const ext = document.createElement('span');
        ext.className = 'link-ext';
        ext.textContent = item.extension;
        row.appendChild(ext);
      }
      elList.appendChild(row);
    }
  }
  updateSummary();
}

function updateSummary(): void {
  const count = allLinks.filter((l) => l.selected).length;
  elSummary.textContent = t('selected') + ' ' + count;
  elSubmit.disabled = count === 0;
  elSubmit.textContent = t('download') + (count ? ' · ' + count : '');
}

function render(): void {
  renderChips();
  renderList();
}

elSearch.addEventListener('input', () => {
  query = elSearch.value;
  renderList();
});

elSelectAll.addEventListener('click', () => {
  for (const l of filteredLinks()) l.selected = true;
  renderList();
});

elSelectNone.addEventListener('click', () => {
  for (const l of allLinks) l.selected = false;
  renderList();
});

elCancel.addEventListener('click', () => window.close());

elSubmit.addEventListener('click', async () => {
  const chosen = allLinks.filter((l) => l.selected).map((l) => ({ url: l.url, filename: l.filename }));
  if (chosen.length === 0) return;
  elSubmit.disabled = true;
  elSubmit.textContent = t('sending');
  const response = await chrome.runtime.sendMessage({
    type: 'batch.submit',
    items: chosen,
    pageTitle,
    pageOrigin,
  } satisfies ContentToSwMessage).catch(() => null);
  if (response?.ok) window.close();
  else {
    if (response?.failures?.length) {
      const failed = new Set(response.failures.map((item: {url:string}) => item.url));
      for (const item of allLinks) item.selected = failed.has(item.url);
      renderList();
    }
    updateSummary();
    elSummary.textContent = errorText(response?.error);
  }
});

window.addEventListener('keydown', (e) => {
  if ((e.ctrlKey || e.metaKey) && e.key.toLowerCase() === 'a' && document.activeElement !== elSearch) {
    e.preventDefault();
    for (const l of filteredLinks()) l.selected = true;
    renderList();
  } else if (e.key === 'Enter' && !elSubmit.disabled && document.activeElement !== elSearch) {
    e.preventDefault();
    elSubmit.click();
  } else if (e.key === 'Escape') {
    window.close();
  }
});

async function init(): Promise<void> {
  const params = new URLSearchParams(location.search);
  const tabId = parseInt(params.get('tabId') ?? '-1', 10);
  const selectionOnly = params.get('selection') === '1';
  if (tabId >= 0) {
    const res = (await chrome.tabs
      .sendMessage(tabId, { type: 'sw.collect_links', selectionOnly } satisfies SwToContentMessage)
      .catch(() => null)) as { links?: BatchLinkItem[]; pageTitle?: string; pageOrigin?: string } | null;
    if (res?.links) {
      allLinks = res.links;
      pageTitle = res.pageTitle ?? '';
      pageOrigin = res.pageOrigin ?? '';
    }
  }
  render();
}

async function translate() {
  const settings = await loadSettings();
  localizePage(settings.locale);
  elSearch.placeholder = t('filter');
  render();
}
chrome.storage.onChanged.addListener((changes, area) => {
  if (area === 'sync' && changes.settings) void translate();
});
void translate().then(init);
