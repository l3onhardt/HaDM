import type { DestinationInput, Preview, Routing, Rules, Settings, TaskCategory } from '../types/ipc';
export const categories: TaskCategory[] = ['video', 'audio', 'archives', 'documents', 'software', 'images', 'other'];
const names = ['视频', '音乐', '压缩包', '文档', '程序', '图片'];
export const defaultRouting: Routing = {
  enabled: true,
  directories: Object.fromEntries(
    categories.map((key, i) => [key, names[i] ? { mode: 'subdirectory', name: names[i] } : { mode: 'inherit' }]),
  ),
};
export function fullPath(dir: string, filename: string) {
  return dir.replace(/[\\/]+$/, '') + (dir.startsWith('/') ? '/' : '\\') + filename;
}
// Browser-only preview client. Native windows always use the daemon's matcher.
const extensions: Preview['extensions'] = [
  ['video', 'mp4 mkv webm mov avi m3u8 mpd ts flv m4v mpg mpeg wmv 3gp m2ts'],
  ['audio', 'mp3 m4a flac wav ogg opus aac wma alac aiff'],
  ['archives', 'zip rar 7z tar gz xz zst bz2 tgz cab'],
  ['documents', 'pdf doc docx xls xlsx ppt pptx txt md epub csv rtf odt ods mobi'],
  ['software', 'exe msi msix dmg deb rpm apk iso appx appxbundle msixbundle pkg'],
  ['images', 'png jpg jpeg gif webp avif svg bmp psd tif tiff heic ico'],
  ['other', ''],
];
export function previewLocal(input: DestinationInput, settings: Settings, saved: Rules): Preview {
  const rules = input.rules ?? saved;
  const host = URL.canParse(input.url ?? '') ? new URL(input.url!).hostname : '';
  const matches = (site: string) => (site.startsWith('*.') ? host.endsWith(site.slice(1)) : host === site);
  const ext = input.filename.split('.').pop()!.toLowerCase();
  const hit = rules.categories.find(
    ({ match: m }) =>
      (!m.site || matches(m.site)) &&
      (!m.extension || m.extension.replace(/^\./, '').toLowerCase() === ext) &&
      (!m.mime || (m.mime.endsWith('*') ? input.mime?.startsWith(m.mime.slice(0, -1)) : input.mime === m.mime)),
  );
  const category =
    input.category ??
    hit?.category ??
    extensions.find(([, list]) => list.split(' ').includes(ext))?.[0] ??
    (input.is_media ? 'video' : 'other');
  const routing = input.routing ?? settings.category_routing ?? defaultRouting;
  const root = input.root ?? settings.default_dir;
  const target = routing.enabled && routing.directories[category];
  const directory =
    input.directory ??
    (!target || target.mode === 'inherit'
      ? root
      : target.mode === 'absolute'
        ? target.path
        : fullPath(root, target.name));
  return {
    destination: {
      category,
      filename: input.filename,
      directory,
      max_connections: rules.hosts.find((h) => matches(h.site))?.max_connections,
    },
    extensions,
    free_bytes: null,
  };
}
