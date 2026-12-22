import type { PillSlot } from '@/config/defaults';
import { DEFAULT_INTERCEPTION_RULES } from '@/shared/rules';
import type {
  ExtensionSettings,
  LocalPauseState,
  PendingHandoffJournalEntry,
  RulesSync,
  SafeMediaItem,
  SentTaskRecord,
  SiteOverride,
} from '@/shared/types';
import { uuidv4 } from '@/shared/etld1';

export const DEFAULT_SETTINGS: ExtensionSettings = {
  locale: 'zh-CN',
  lowInterference: false,
  allowSiteCookies: false,
  qualityHeight: 1080,
  preferFps60: true,
  container: 'original',
  pillMode: 'smart',
  interceptIncognito: false,
  forceShiftAlt: true,
  interceptMagnet: true,
  toast: {
    pillSends: true,
    otherSends: true,
  },
  codecPreference: 'compatibility',
  preferHdr: false,
};

const MAX_SITE_OVERRIDES = 400;
const MAX_SENT_RECORDS = 10;

export async function getOrCreateProfileId(): Promise<string> {
  const res = await chrome.storage.local.get('profile_id');
  if (typeof res.profile_id === 'string' && res.profile_id.length === 36) {
    return res.profile_id;
  }
  const id = uuidv4();
  await chrome.storage.local.set({ profile_id: id });
  return id;
}

export async function loadSettings(): Promise<ExtensionSettings> {
  const res = await chrome.storage.sync.get('settings');
  const raw = (res.settings ?? {}) as Partial<ExtensionSettings>;
  return {
    ...DEFAULT_SETTINGS,
    ...raw,
    toast: {
      ...DEFAULT_SETTINGS.toast,
      ...(raw.toast ?? {}),
    },
  };
}

let settingsQueue = Promise.resolve();
export function saveSettings(patch: Partial<ExtensionSettings>): Promise<ExtensionSettings> {
  const next = settingsQueue.then(() => writeSettings(patch));
  settingsQueue = next.then(() => {}, () => {});
  return next;
}

async function writeSettings(patch: Partial<ExtensionSettings>): Promise<ExtensionSettings> {
  const current = await loadSettings();
  // A repeated backend snapshot after reconnect must preserve explicit local choices.
  if (patch.mediaPreferences) {
    const old = current.mediaPreferences;
    const prefs = patch.mediaPreferences;
    patch = { ...patch };
    if (old?.max_height === prefs.max_height && old?.quality_preset === prefs.quality_preset) delete patch.qualityHeight;
    if (old?.prefer_fps60 === prefs.prefer_fps60) delete patch.preferFps60;
    if (old?.prefer_hdr === prefs.prefer_hdr) delete patch.preferHdr;
    if (old?.default_container === prefs.default_container) delete patch.container;
    if (patch.backendLocale === current.backendLocale) delete patch.locale;
  }
  const next: ExtensionSettings = {
    ...current,
    ...patch,
    toast: {
      ...current.toast,
      ...(patch.toast ?? {}),
    },
  };
  await chrome.storage.sync.set({ settings: next });
  return next;
}

export async function loadSiteOverrides(): Promise<Record<string, SiteOverride>> {
  const res = await chrome.storage.sync.get('siteOverrides');
  return (res.siteOverrides ?? {}) as Record<string, SiteOverride>;
}

export async function setSiteOverride(etld1: string, patch: Partial<SiteOverride>): Promise<Record<string, SiteOverride>> {
  const map = await loadSiteOverrides();
  const prev = map[etld1] ?? {};
  map[etld1] = { ...prev, ...patch, updatedAt: Date.now() };
  // LRU cap at 400 entries per media-extension-ux.md §8
  const keys = Object.keys(map);
  if (keys.length > MAX_SITE_OVERRIDES) {
    keys.sort((a, b) => (map[a].updatedAt ?? 0) - (map[b].updatedAt ?? 0));
    for (const k of keys.slice(0, keys.length - MAX_SITE_OVERRIDES)) {
      delete map[k];
    }
  }
  await chrome.storage.sync.set({ siteOverrides: map });
  return map;
}

export async function loadCachedRules(): Promise<RulesSync> {
  const res = await chrome.storage.local.get('rules.cached');
  const cached = res['rules.cached'] as RulesSync | undefined;
  if (cached && typeof cached.rev === 'number' && cached.interception) {
    return cached;
  }
  return { rev: 1, interception: DEFAULT_INTERCEPTION_RULES };
}

export async function saveCachedRules(rules: RulesSync): Promise<void> {
  await chrome.storage.local.set({ 'rules.cached': rules });
}

export async function loadPendingHandoffs(): Promise<Record<string, PendingHandoffJournalEntry>> {
  const res = await chrome.storage.local.get('handoffs.pending');
  return (res['handoffs.pending'] ?? {}) as Record<string, PendingHandoffJournalEntry>;
}

/** Persists ONLY capture_id -> { browser_download_id, created_ms, phase } (ZERO URLs/cookies/headers!). */
// Serialise read-modify-write updates so concurrent downloads cannot lose a peer's journal.
let journalQueue = Promise.resolve();
function updateJournal(id: string, entry?: PendingHandoffJournalEntry): Promise<void> {
  const write = journalQueue.then(async () => {
    const map = await loadPendingHandoffs();
    if (entry) map[id] = entry;
    else delete map[id];
    await chrome.storage.local.set({ 'handoffs.pending': map });
  });
  journalQueue = write.catch(() => {});
  return write;
}

export function upsertPendingHandoff(id: string, entry: PendingHandoffJournalEntry) {
  return updateJournal(id, entry);
}

export function removePendingHandoff(id: string) {
  return updateJournal(id);
}

export async function loadPillPositions(): Promise<Record<string, PillSlot>> {
  const res = await chrome.storage.local.get('pill.pos');
  return (res['pill.pos'] ?? {}) as Record<string, PillSlot>;
}

export async function savePillPosition(etld1: string, slot: PillSlot): Promise<void> {
  const map = await loadPillPositions();
  map[etld1] = slot;
  await chrome.storage.local.set({ 'pill.pos': map });
}

export async function loadLocalPause(): Promise<LocalPauseState | null> {
  const res = await chrome.storage.session.get('pause.local');
  const state = res['pause.local'] as LocalPauseState | undefined;
  if (!state) return null;
  if (state.until_ms !== null && state.until_ms <= Date.now()) {
    await chrome.storage.session.remove('pause.local');
    return null;
  }
  return state;
}

export async function saveLocalPause(state: LocalPauseState | null): Promise<void> {
  if (!state) {
    await chrome.storage.session.remove('pause.local');
  } else {
    await chrome.storage.session.set({ 'pause.local': state });
  }
}

export async function loadDismissedKeys(): Promise<string[]> {
  const res = await chrome.storage.session.get(null);
  const out: string[] = [];
  for (const [k, v] of Object.entries(res)) {
    if (k.startsWith('dismissed.') && v === true) {
      out.push(k.slice('dismissed.'.length));
    }
  }
  return out;
}

export async function setMediaDismissed(mediaKey: string, dismissed: boolean): Promise<void> {
  const key = `dismissed.${mediaKey}`;
  if (dismissed) {
    await chrome.storage.session.set({ [key]: true });
  } else {
    await chrome.storage.session.remove(key);
  }
}

export async function loadSentTasks(): Promise<SentTaskRecord[]> {
  const res = await chrome.storage.session.get('sent.tasks');
  return (res['sent.tasks'] ?? []) as SentTaskRecord[];
}

let historyQueue = Promise.resolve();
export function removeSentTask(id: string) {
  const write = historyQueue.then(async () => {
    const next = (await loadSentTasks()).filter(t => t.task_id !== id);
    await chrome.storage.session.set({ 'sent.tasks': next });
    return next;
  });
  historyQueue = write.then(() => {}, () => {});
  return write;
}
export function recordSentTask(rec: SentTaskRecord): Promise<SentTaskRecord[]> {
  const write = historyQueue.then(async () => {
    const list = await loadSentTasks();
    const next = [rec, ...list.filter(r => r.task_id !== rec.task_id)].slice(0, MAX_SENT_RECORDS);
    await chrome.storage.session.set({ 'sent.tasks': next });
    return next;
  });
  historyQueue = write.then(() => {}, () => {});
  return write;
}

export interface PopupTabSnapshot {
  tabId: number;
  url: string;
  etld1: string;
  items: SafeMediaItem[];
  sentTasks: SentTaskRecord[];
  updatedMs: number;
}

export async function savePopupSnapshot(snap: PopupTabSnapshot): Promise<void> {
  const key = `popup.snapshot.${snap.tabId}`;
  // Cap snapshot size <= 64 KiB per tab (§8)
  let trimmed = snap;
  let serialized = JSON.stringify(trimmed);
  if (serialized.length > 60_000) {
    trimmed = { ...snap, items: snap.items.slice(0, 12) };
    serialized = JSON.stringify(trimmed);
    if (serialized.length > 60_000) {
      trimmed = { ...trimmed, items: trimmed.items.slice(0, 4) };
    }
  }
  await chrome.storage.session.set({ [key]: trimmed });
}

export async function loadPopupSnapshot(tabId: number): Promise<PopupTabSnapshot | null> {
  const key = `popup.snapshot.${tabId}`;
  const res = await chrome.storage.session.get(key);
  return (res[key] as PopupTabSnapshot | undefined) ?? null;
}

export async function clearPopupSnapshot(tabId: number): Promise<void> {
  await chrome.storage.session.remove(`popup.snapshot.${tabId}`);
}
