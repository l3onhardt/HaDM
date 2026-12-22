import type { SettingsUpdate } from './types';

export type Locale = SettingsUpdate['locale'];
export const messages = {
  brandShort: ['哈DM', 'HaDM'], brandFull: ['哈基米 Download Manager', 'Hakimi Download Manager'],
  download: ['下载', 'Download'], video: ['视频', 'Video'], audio: ['音频', 'Audio'],
  downloadVideo: ['下载视频', 'Download video'], resolving: ['正在获取画质…', 'Getting quality options…'],
  choose: ['选择视频', 'Choose video'], retry: ['重新解析', 'Resolve again'], ready: ['画质已就绪', 'Quality options ready'],
  login: ['需要登录', 'Sign in required'], protected: ['受保护内容', 'Protected content'],
  launch: ['启动 哈DM', 'Start HaDM'], open: ['在 哈DM 查看', 'View in HaDM'], folder: ['打开文件夹', 'Show in folder'],
  original: ['原画', 'Original'], hd: ['高清', 'HD'], uhd: ['超高清', 'UHD'], sd: ['标清', 'SD'],
  fps: ['帧', ' fps'], approx: ['约 ', 'About '], more: ['显示更多编码/容器', 'More codecs and containers'],
  onlyAudio: ['仅下载音频 · 原始音质', 'Audio only · Original quality'], onlyVideo: ['仅视频（无声）', 'Video only (silent)'],
  track: ['音轨', 'Audio track'], remember: ['记住此画质偏好', 'Remember this quality'],
  hide: ['隐藏此按钮', 'Hide button'], thisVideo: ['当前视频', 'This video'], thisSite: ['此站点', 'This site'],
  everywhere: ['所有站点', 'All sites'], hidden: ['已隐藏下载按钮', 'Download button hidden'], undo: ['撤销', 'Undo'],
  close: ['关闭', 'Close'], quality: ['画质', 'Quality'], sending: ['正在提交…', 'Sending…'],
  waitingBadge: ['待确认', 'WAIT'],
  waiting: ['已发送到哈DM · 等待确认', 'Sent to HaDM · Waiting for confirmation'],
  retryLogin: ['使用当前网站登录态重试', 'Retry with site cookies'],
  getTools: ['打开哈DM一键补齐组件', 'Install missing tools in HaDM'],
  lowQuality: ['登录后可能有更高清晰度', 'Sign in for higher quality'],
  downloading: ['正在下载', 'Downloading'], remaining: ['剩余', 'Remaining'], completed: ['下载完成', 'Download complete'],
  queued: ['排队中', 'Queued'], probing: ['正在检查', 'Checking'], running: ['正在下载', 'Downloading'],
  pausing: ['正在暂停', 'Pausing'], paused: ['已暂停', 'Paused'], verifying: ['正在校验', 'Verifying'],
  muxing: ['正在合并', 'Merging'], finalizing: ['正在保存', 'Saving'], failed: ['下载失败', 'Download failed'],
  canceled: ['已取消', 'Canceled'], deleting: ['正在删除', 'Deleting'], tasks: ['下载任务', 'Downloads'],
  connecting: ['正在连接', 'Connecting'], connected: ['已连接', 'Connected'], offline: ['未连接', 'Disconnected'],
  settings: ['扩展设置', 'Extension settings'], welcome: ['欢迎使用 哈DM', 'Welcome to HaDM'],
  check: ['重新检测', 'Check again'], copy: ['复制诊断信息', 'Copy diagnostics'], copied: ['已复制', 'Copied'],
  desktopVersion: ['桌面端 ', 'Desktop '],
  connectedHelp: ['刷新安装前已打开的网页即可使用。按住 Alt 点击链接可临时使用浏览器下载。', 'Refresh tabs opened before installation. Hold Alt and click to download in the browser.'],
  copyFailed: ['复制失败，请检查剪贴板权限后重试。', 'Check clipboard permissions and try again.'],
  language: ['语言', 'Language'], smart: ['智能推荐 · 1080P', 'Smart · 1080P'], highest: ['最高画质', 'Highest quality'],
  pill: ['显示悬浮下载条', 'Show floating button'], quiet: ['低干扰模式', 'Low distraction mode'],
  cookies: ['允许解析时使用当前站点的 Cookie', 'Allow current-site cookies for media resolution'],
  compat: ['优先兼容性', 'Prefer compatible codecs'], hdr: ['优先选择 HDR', 'Prefer HDR'],
  fast: ['优先选择 60 帧', 'Prefer 60 fps'], shortcuts: ['自定义快捷键', 'Customize shortcuts'],
  private: ['管理无痕模式权限', 'Manage incognito access'], force: ['Shift + Alt + 点击强制接管', 'Force capture with Shift + Alt + click'],
  magnet: ['接管磁力链接', 'Capture magnet links'], tips: ['按住 Alt 点击下载链接可使用浏览器下载。', 'Hold Alt while clicking a link to download in the browser.'],
  sitePill: ['在此站点显示悬浮条', 'Show button on this site'], intercept: ['接管此站点的下载', 'Capture downloads on this site'],
  pause: ['暂停接管', 'Pause capture'], resume: ['恢复接管', 'Resume capture'], minutes: ['分钟', ' min'],
  until: ['本次浏览器会话', 'Until browser restart'], onPage: ['当前页面', 'On this page'],
  empty: ['播放视频或点击解析以获取画质', 'Play a video or resolve this page'], resolve: ['解析当前页面', 'Resolve this page'],
  all: ['全部', 'All'], archives: ['压缩包', 'Archives'], documents: ['文档', 'Documents'], images: ['图片', 'Images'],
  software: ['软件', 'Software'], other: ['其他', 'Other'], batch: ['批量下载链接', 'Download links'],
  filter: ['按文件名或网址筛选', 'Filter by filename or URL'], none: ['没有匹配的链接', 'No matching links'],
  select: ['全选当前列表', 'Select visible'], clear: ['清空', 'Clear'], cancel: ['取消', 'Cancel'], selected: ['已选', 'Selected'],
  linkMenu: ['使用 哈DM 下载链接', 'Download link with HaDM'], mediaMenu: ['使用 哈DM 下载视频或音频', 'Download video or audio with HaDM'],
  magnetMenu: ['使用 哈DM 下载磁力链接', 'Download magnet with HaDM'], batchMenu: ['使用 哈DM 批量下载…', 'Download links with HaDM…'],
  authHelp: ['请在此站点登录，允许使用站点 Cookie 后重新解析。', 'Sign in on this site, allow site cookies and retry.'],
  drmHelp: ['此内容受加密保护，请使用站点提供的离线功能。', 'Protected content. Use the site’s offline option.'],
  toolHelp: ['请在 哈DM 设置中安装或更新媒体解析器。', 'Install or update the media resolver in HaDM settings.'],
  ffmpegHelp: ['请在 哈DM 设置中安装 FFmpeg 以合并音视频。', 'Install FFmpeg in HaDM settings to merge tracks.'],
  runtimeHelp: ['请在 哈DM 设置中检查 JavaScript 运行时及解析组件。', 'Check the JavaScript runtime and resolver components in HaDM settings.'],
  stale: ['画质信息已过期，请重新解析。', 'Quality options expired. Resolve again.'],
  unsupported: ['暂无可用画质，请播放视频后重试。', 'No quality options yet. Play the video and retry.'],
  hostMissing: ['未找到浏览器连接组件，请在 哈DM 中修复浏览器集成。', 'Native host missing. Repair browser integration in HaDM.'],
  forbidden: ['连接被拒绝，请在 哈DM 中检查浏览器授权。', 'Connection denied. Check browser authorization in HaDM.'],
  offlineHelp: ['请启动 哈DM 后重试。', 'Start HaDM and retry.'],
  timeout: ['请求超时，请检查网络和 哈DM 任务列表。', 'Request timed out. Check your connection and HaDM tasks.'],
  disk: ['请检查保存目录权限和剩余空间。', 'Check folder permissions and available space.'],
  generic: ['操作失败，请检查连接后重试。', 'Operation failed. Check your connection and retry.'],
} as const satisfies Record<string, readonly [string, string]>;
export type MessageKey = keyof typeof messages;
let locale: Locale = 'zh-CN';
export function setLocale(next: Locale) { locale = next; }
export function t(key: MessageKey, lang = locale): string {
  return messages[key][lang === 'en-US' ? 1 : 0];
}
export function errorKey(code = ''): MessageKey {
  if (/AUTH|LOGIN|COOKIE|SIGN_IN/.test(code)) return 'authHelp';
  if (/DRM|ENCRYPT|PROTECTED/.test(code)) return 'drmHelp';
  if (/FFMPEG|MUXER/.test(code)) return 'ffmpegHelp';
  if (/JS_RUNTIME|RESOLVER_RUNTIME|DENO|EJS/.test(code)) return 'runtimeHelp';
  if (/RESOLVER_MISSING|RESOLVER_UNAVAILABLE|YTDLP|YT_DLP/.test(code)) return 'toolHelp';
  if (/STALE|EXPIRED|REVISION|RESOLUTION_NOT_FOUND/.test(code)) return 'stale';
  if (/UNSUPPORTED|NO_FORMAT|NO_VARIANT|NO_MEDIA/.test(code)) return 'unsupported';
  if (code === 'HOST_NOT_FOUND') return 'hostMissing';
  if (code === 'HOST_FORBIDDEN') return 'forbidden';
  if (/DAEMON|HOST_EXITED|DISCONNECT/.test(code)) return 'offlineHelp';
  if (/TIMEOUT|RATE_LIMIT/.test(code)) return 'timeout';
  if (/DISK|SPACE|DIRECTORY|PERMISSION/.test(code)) return 'disk';
  return 'generic';
}
export function errorText(error?: string | { code?: string }) {
  return t(errorKey(typeof error === 'string' ? error : error?.code));
}
export function localizePage(lang: Locale) {
  setLocale(lang);
  document.documentElement.lang = lang;
  for (const el of document.querySelectorAll<HTMLElement>('[data-i18n]')) {
    el.textContent = t(el.dataset.i18n as MessageKey);
  }
}
