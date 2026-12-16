import type { TaskRow, SwToContentMessage } from '@/shared/types';
import type { NativeClient } from './native-client';
import { recordSentTask } from '@/shared/storage';

export class TaskUpdates {
  private owners = new Map<string, number>();
  private rows = new Map<string, TaskRow>();
  constructor(private native: NativeClient) {}

  async restore() {
    const saved = await chrome.storage.session.get(null);
    for (const [k,v] of Object.entries(saved)) {
      if (k.startsWith('task.owner.') && typeof v === 'number') this.owners.set(k.slice(11), v);
    }
  }
  reconnect() {
    for (const id of this.owners.keys()) this.refresh(id);
  }
  private refresh(id: string) {
    void this.native.taskStatus(id).then(row => this.update(row)).catch(() => {});
  }
  private send(tabId: number, message: SwToContentMessage) {
    void chrome.tabs.sendMessage(tabId, message, { frameId: 0 }).catch(() => {});
    void chrome.runtime.sendMessage({ ...message, tabId }).catch(() => {});
  }
  attach(tabId: number, id: string, filename: string) {
    this.owners.set(id, tabId);
    void chrome.storage.session.set({ ['task.owner.' + id]: tabId }).catch(() => {});
    this.send(tabId, { type: 'sw.started', id, filename });
    this.refresh(id);
    void recordSentTask({ task_id: id, filename, sent_at_ms: Date.now() }).then(sentTasks =>
      chrome.runtime.sendMessage({ type: 'popup.history', tabId, sentTasks })
    ).catch(() => {});
  }
  update(task: TaskRow) {
    const tabId = this.owners.get(task.id);
    const prev = this.rows.get(task.id);
    if (tabId == null || (prev && (task.rev < prev.rev || task.rev === prev.rev && task.updated_ms < prev.updated_ms))) return;
    this.rows.set(task.id, task);
    this.send(tabId, { type: 'sw.task', task });
    if (['completed', 'failed', 'canceled', 'deleting'].includes(task.status)) {
      this.owners.delete(task.id);
      void chrome.storage.session.remove('task.owner.' + task.id).catch(() => {});
      if (this.rows.size > 64) this.rows.delete(this.rows.keys().next().value!);
    }
  }
  list() { return [...this.rows.values()]; }
  clear(tabId: number) {
    for (const [id, owner] of this.owners) {
      if (owner !== tabId) continue;
      this.owners.delete(id);
      this.rows.delete(id);
      void chrome.storage.session.remove('task.owner.' + id).catch(() => {});
    }
  }
}
