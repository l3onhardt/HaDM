import { useEffect, useState } from 'react';
import { useI18n } from '../i18n';
import { daemonClient } from '../lib/daemonClient';
import { categories, defaultRouting, fullPath } from '../lib/destination';
import type { PdmStore } from '../store/usePdmStore';
import type { CategoryDirectory, DestinationInput, Preview, Rules, TaskCategory } from '../types/ipc';
import { DirectoryField } from './DirectoryField';

export function useDestination(input: DestinationInput) {
  const [state, set] = useState<{ key: string; value?: Preview; error?: unknown }>();
  const key = JSON.stringify(input);
  useEffect(() => {
    let alive = true;
    const timer = setTimeout(
      () =>
        daemonClient.destination(JSON.parse(key)).then(
          (value) => {
            if (alive) set({ key, value });
          },
          (error) => {
            if (alive) set({ key, error });
          },
        ),
      100,
    );
    return () => {
      alive = false;
      clearTimeout(timer);
    };
  }, [key]);
  return state?.key === key ? state : undefined;
}
export function CategorySelect({
  value,
  onChange,
}: {
  value: TaskCategory;
  onChange: (category: TaskCategory) => void;
}) {
  const { locale, t } = useI18n();
  return (
    <select
      aria-label={locale === 'zh-CN' ? '分类' : 'Category'}
      value={value}
      onChange={(e) => onChange(e.target.value as TaskCategory)}
    >
      {categories.map((key) => (
        <option value={key} key={key}>
          {t(key)}
        </option>
      ))}
    </select>
  );
}
function categoriesChanged(
  a: Partial<Record<TaskCategory, CategoryDirectory>>,
  b: Partial<Record<TaskCategory, CategoryDirectory>>,
) {
  return categories.some((key) => {
    const x = a[key],
      y = b[key];
    if (x?.mode !== y?.mode) return true;
    if (x?.mode === 'absolute' && y?.mode === 'absolute') return x.path !== y.path;
    return x?.mode === 'subdirectory' && y?.mode === 'subdirectory' && x.name !== y.name;
  });
}
export function RulesView({ store }: { store: PdmStore }) {
  const { t, locale, errorText } = useI18n();
  const zh = locale === 'zh-CN';
  const [data, setData] = useState<{ rev: number; value: Rules }>();
  const settings = store.settingsView?.value;
  const [routing, setRouting] = useState(settings?.category_routing ?? defaultRouting);
  const [root, setRoot] = useState(settings?.default_dir ?? '');
  const [sample, setSample] = useState('https://example.org/report.csv');
  const [mime, setMime] = useState('');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  useEffect(() => {
    daemonClient
      .getRules()
      .then(setData)
      .catch((e) => setError(errorText(e)));
  }, [errorText]);
  const rules = data?.value;
  const filename = sample.split(/[?#]/)[0].split('/').pop() || 'download.bin';
  const result = useDestination({ filename, url: sample, mime, rules, routing, root });
  const dest = result?.value?.destination;
  const [extensions, setExtensions] = useState<Preview['extensions']>([]);
  useEffect(() => {
    if (result?.value) setExtensions(result.value.extensions);
  }, [result]);
  if (!data || !rules || !settings) return <p className="p-5">{error || t('starting')}</p>;
  const update = (value: Partial<Rules>) => setData({ ...data, value: { ...rules, ...value } });
  const change = (key: TaskCategory, value: CategoryDirectory) =>
    setRouting({ ...routing, directories: { ...routing.directories, [key]: value } });
  const remove = (fn: () => void) => (
    <button type="button" className="btn" onClick={fn}>
      {zh ? '移除' : 'Remove'}
    </button>
  );
  const save = async () => {
    setBusy(true);
    setError('');
    try {
      const categories = rules.categories.map((rule) => ({
        ...rule,
        match: Object.fromEntries(Object.entries(rule.match).filter(([, v]) => v?.trim())),
      }));
      if (categories.some((rule) => !Object.keys(rule.match).length)) throw new Error('EMPTY_RULE');
      const saved = await daemonClient.putRules({ ...rules, categories }, data.rev);
      setData(saved);
      await store.updateSettings({ category_routing: routing, default_dir: root });
      const applied = (await daemonClient.getSettings()).value;
      const differs = categoriesChanged(routing.directories, applied.category_routing?.directories ?? {});
      if (differs || applied.default_dir !== root || applied.category_routing?.enabled !== routing.enabled)
        throw new Error('SAVE_FAILED');
      store.showToast(zh ? '规则已保存' : 'Rules saved');
    } catch (e) {
      setError(
        e instanceof Error && e.message === 'EMPTY_RULE'
          ? zh
            ? '请填写匹配条件'
            : 'Enter a match condition'
          : errorText(e),
      );
    } finally {
      setBusy(false);
    }
  };
  return (
    <form
      className="fields scroll-quiet flex-1 overflow-y-auto"
      onSubmit={(e) => {
        e.preventDefault();
        void save();
      }}
    >
      <fieldset disabled={busy} className="mx-auto max-w-[980px] min-w-0 space-y-4 px-5 pb-8">
        <header className="sticky top-0 z-10 flex items-center justify-between gap-3 bg-canvas py-4">
          <h1 className="text-title1">{t('rules')}</h1>
          <span role="alert" className="text-danger-text">
            {error || (result?.error ? errorText(result.error) : '')}
          </span>
          <button className="btn primary" disabled={!dest}>
            {t('save')}
          </button>
        </header>
        <section className="panel space-y-3">
          <h2>{zh ? '实时规则测试' : 'Test rules'}</h2>
          <div className="flex gap-2">
            <input
              className="min-w-0 flex-1"
              aria-label={zh ? '链接或文件名' : 'URL or filename'}
              value={sample}
              onChange={(e) => setSample(e.target.value)}
            />
            <input
              className="w-36"
              aria-label="MIME"
              placeholder="MIME"
              value={mime}
              onChange={(e) => setMime(e.target.value)}
            />
          </div>
          <output className="block break-all text-accent-text">
            {dest &&
              [
                t(dest.category),
                fullPath(dest.directory, dest.filename),
                dest.max_connections && t('maxConnections') + ' ' + dest.max_connections,
              ]
                .filter(Boolean)
                .join(' · ')}
          </output>
        </section>
        <section className="panel space-y-3">
          <h2>{zh ? '分类与保存目录' : 'Categories and folders'}</h2>
          <label className="setting-row">
            {zh ? '按文件格式自动分类保存到子目录' : 'Organize downloads by file type'}
            <input
              type="checkbox"
              role="switch"
              checked={routing.enabled}
              onChange={(e) => setRouting({ ...routing, enabled: e.target.checked })}
            />
          </label>
          <p>{t('defaultDir')}</p>
          <DirectoryField label={t('defaultDir')} value={root} onChange={setRoot} onError={store.report} />
          {categories.map((key) => {
            const dir = routing.directories[key] ?? { mode: 'inherit' };
            return (
              <div
                key={key}
                className="grid grid-cols-[minmax(105px,1fr)_140px_minmax(120px,1.3fr)] items-center gap-3 border-t border-separator pt-3"
              >
                <div>
                  <strong>{t(key)}</strong>
                  <small className="block text-fg-secondary">{extensions.find(([k]) => k === key)?.[1]}</small>
                </div>
                <select
                  aria-label={t(key)}
                  value={dir.mode}
                  onChange={(e) =>
                    change(
                      key,
                      e.target.value === 'absolute'
                        ? { mode: 'absolute', path: root }
                        : e.target.value === 'subdirectory'
                          ? { mode: 'subdirectory', name: t(key) }
                          : { mode: 'inherit' },
                    )
                  }
                >
                  <option value="inherit">{zh ? '跟随默认目录' : 'Default folder'}</option>
                  <option value="subdirectory">{zh ? '子目录名' : 'Subfolder'}</option>
                  <option value="absolute">{zh ? '自定义绝对路径' : 'Custom path'}</option>
                </select>
                {dir.mode === 'subdirectory' && (
                  <input
                    required
                    aria-label={t(key)}
                    value={dir.name}
                    onChange={(e) => change(key, { ...dir, name: e.target.value })}
                  />
                )}
                {dir.mode === 'absolute' && (
                  <DirectoryField
                    label={t(key)}
                    value={dir.path}
                    onChange={(path) => change(key, { ...dir, path })}
                    onError={store.report}
                  />
                )}
              </div>
            );
          })}
        </section>
        <section className="panel space-y-2">
          <h2>{zh ? '自定义分类规则' : 'Custom categories'}</h2>
          {rules.categories.map((rule, i) => (
            <div key={i} className="flex gap-2">
              {(['site', 'mime', 'extension'] as const).map((k, j) => (
                <input
                  key={k}
                  className="min-w-0 flex-1"
                  aria-label={k}
                  placeholder={['*.example.org', 'video/*', '.mp4'][j]}
                  value={rule.match[k] ?? ''}
                  onChange={(e) =>
                    update({
                      categories: rules.categories.map((r, n) =>
                        n !== i ? r : { ...r, match: { ...r.match, [k]: e.target.value || undefined } },
                      ),
                    })
                  }
                />
              ))}
              <CategorySelect
                value={rule.category}
                onChange={(category) =>
                  update({ categories: rules.categories.map((r, n) => (n === i ? { ...r, category } : r)) })
                }
              />
              {remove(() => update({ categories: rules.categories.filter((_, n) => i !== n) }))}
            </div>
          ))}
          <button
            type="button"
            className="link"
            onClick={() => update({ categories: [...rules.categories, { match: {}, category: 'documents' }] })}
          >
            + {zh ? '添加分类规则' : 'Add category rule'}
          </button>
        </section>
        <section className="panel space-y-2">
          <h2>{zh ? '站点连接数规则' : 'Site connection limits'}</h2>
          {rules.hosts.map((rule, i) => (
            <div key={i} className="flex gap-2">
              <input
                required
                className="min-w-0 flex-1"
                placeholder="*.example.org"
                value={rule.site}
                onChange={(e) =>
                  update({ hosts: rules.hosts.map((r, n) => (n === i ? { ...r, site: e.target.value } : r)) })
                }
              />
              <input
                required
                aria-label={t('maxConnections')}
                type="number"
                min="1"
                max="32"
                value={rule.max_connections}
                onChange={(e) =>
                  update({
                    hosts: rules.hosts.map((r, n) => (n === i ? { ...r, max_connections: Number(e.target.value) } : r)),
                  })
                }
              />
              {remove(() => update({ hosts: rules.hosts.filter((_, n) => i !== n) }))}
            </div>
          ))}
          <button
            type="button"
            className="link"
            onClick={() => update({ hosts: [...rules.hosts, { site: '', max_connections: 4 }] })}
          >
            + {zh ? '添加站点' : 'Add site'}
          </button>
        </section>
      </fieldset>
    </form>
  );
}
