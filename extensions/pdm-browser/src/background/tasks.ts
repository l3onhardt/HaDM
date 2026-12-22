import type { TaskRow, SwToContentMessage } from '@/shared/types';
import type { NativeClient } from './native-client';
import { loadSentTasks, recordSentTask, removeSentTask } from '@/shared/storage';

export class TaskUpdates {
  private waiting = new Set<string>();
  isWaiting(id: string) {
    return this.waiting.has(id);
  }
  hasWaiting() {
    return this.waiting.size > 0;
  }
  removeDraft(id: string, confirmed: boolean) {
    if (confirmed) {
      this.waiting.delete(id);
      this.refresh(id);
    } else {
      this.waiting.delete(id);
      const tab = this.owners.get(id);
      if (tab != null) this.send(tab, { type: 'sw.draft_canceled', id });
      this.owners.delete(id);
      void chrome.storage.session.remove('task.owner.' + id);
      void removeSentTask(id)
        .then((sentTasks) => chrome.runtime.sendMessage({ type: 'popup.history', sentTasks }))
        .catch(() => {});
    }
  }
  private owners = new Map<string, number>();
  private rows = new Map<string, TaskRow>();
  constructor(private native: NativeClient) {}

  async restore() {
    const saved = await chrome.storage.session.get(null);
    for (const t of await loadSentTasks()) if (t.waiting) this.waiting.add(t.task_id);
    for (const [k, v] of Object.entries(saved)) {
      if (k.startsWith('task.owner.') && typeof v === 'number') this.owners.set(k.slice(11), v);
    }
  }
  async reconnect() {
    await Promise.all(Array.from(this.owners.keys(), (id) => this.refresh(id)));
  }
  private async refresh(id: string) {
    try {
      this.update(await this.native.taskStatus(id));
    } catch (e) {
      if (
        this.waiting.has(id) &&
        (e as { code?: string })?.code === 'NOT_FOUND' &&
        this.native.supports('download.draft')
      ) {
        this.removeDraft(id, false);
      }
    }
  }
  private send(tabId: number, message: SwToContentMessage) {
    if (tabId >= 0) void chrome.tabs.sendMessage(tabId, message, { frameId: 0 }).catch(() => {});
    void chrome.runtime.sendMessage({ ...message, tabId }).catch(() => {});
  }
  attach(tabId: number, id: string, filename: string, waiting = false, media = false) {
    if (waiting) this.waiting.add(id);
    this.owners.set(id, tabId);
    void chrome.storage.session.set({ ['task.owner.' + id]: tabId }).catch(() => {});
    this.send(tabId, { type: 'sw.started', id, filename, waiting, media });
    this.refresh(id);
    void recordSentTask({ task_id: id, waiting, filename, sent_at_ms: Date.now() })
      .then((sentTasks) => chrome.runtime.sendMessage({ type: 'popup.history', tabId, sentTasks }))
      .catch(() => {});
  }
  update(task: TaskRow) {
    const tabId = this.owners.get(task.id);
    const prev = this.rows.get(task.id);
    if (
      tabId == null ||
      (prev && (task.rev < prev.rev || (task.rev === prev.rev && task.updated_ms < prev.updated_ms)))
    )
      return;
    if (this.waiting.delete(task.id) || !prev)
      void recordSentTask({ task_id: task.id, filename: task.filename, sent_at_ms: Date.now() });
    this.rows.set(task.id, task);
    this.send(tabId, { type: 'sw.task', task });
    if (['completed', 'failed', 'canceled', 'deleting'].includes(task.status)) {
      this.owners.delete(task.id);
      void chrome.storage.session.remove('task.owner.' + task.id).catch(() => {});
      if (this.rows.size > 64) this.rows.delete(this.rows.keys().next().value!);
    }
  }
  list() {
    return [...this.rows.values()];
  }
  clear(tabId: number) {
    for (const [id, owner] of this.owners)
      if (owner === tabId) {
        this.owners.set(id, -1);
        void chrome.storage.session.set({ ['task.owner.' + id]: -1 });
      }
  }
}
