import * as esbuild from 'esbuild';
import fs from 'node:fs';
import path from 'node:path';
import zlib from 'node:zlib';

const root = path.resolve(import.meta.dirname, '..');
const dist = path.join(root, 'dist');
const pub = path.join(root, 'public');
const watch = process.argv.includes('--watch');

function copyDir(src, dst) {
  if (!fs.existsSync(src)) return;
  fs.mkdirSync(dst, { recursive: true });
  for (const entry of fs.readdirSync(src, { withFileTypes: true })) {
    const s = path.join(src, entry.name);
    const d = path.join(dst, entry.name);
    if (entry.isDirectory()) {
      copyDir(s, d);
    } else {
      fs.copyFileSync(s, d);
    }
  }
}

fs.rmSync(dist, { recursive: true, force: true });
fs.mkdirSync(dist, { recursive: true });
copyDir(pub, dist);
const manifest = JSON.parse(fs.readFileSync(path.join(dist, 'manifest.json'), 'utf8'));
for (const language of [manifest.default_locale, 'en']) {
  const messages = JSON.parse(fs.readFileSync(path.join(dist, '_locales', language, 'messages.json'), 'utf8'));
  for (const [, name] of JSON.stringify(manifest).matchAll(/__MSG_(\w+?)__/g)) {
    if (!messages[name]?.message) throw new Error('Missing translation: ' + language + '/' + name);
  }
}

const common = {
  bundle: true,
  minify: !watch,
  sourcemap: watch ? 'inline' : false,
  target: ['chrome120'],
  logLevel: 'info',
  define: {
    'process.env.NODE_ENV': JSON.stringify(watch ? 'development' : 'production'),
  },
};

const builds = [
  {
    ...common,
    entryPoints: [path.join(root, 'src/background/index.ts')],
    outfile: path.join(dist, 'background.js'),
    format: 'esm',
  },
  {
    ...common,
    entryPoints: [path.join(root, 'src/content/main-world.ts')],
    outfile: path.join(dist, 'main-world.js'),
    format: 'iife',
  },
  {
    ...common,
    entryPoints: [path.join(root, 'src/content/index.ts')],
    outfile: path.join(dist, 'content.js'),
    format: 'iife',
  },
  {
    ...common,
    entryPoints: [path.join(root, 'src/popup/popup.ts')],
    outfile: path.join(dist, 'popup.js'),
    format: 'iife',
  },
  {
    ...common,
    entryPoints: [path.join(root, 'src/welcome/welcome.ts')],
    outfile: path.join(dist, 'welcome.js'),
    format: 'iife',
  },
  {
    ...common,
    entryPoints: [path.join(root, 'src/batch/batch.ts')],
    outfile: path.join(dist, 'batch.js'),
    format: 'iife',
  },
];

if (watch) {
  const contexts = await Promise.all(builds.map((cfg) => esbuild.context(cfg)));
  await Promise.all(contexts.map((ctx) => ctx.watch()));
  console.log('[pdm-browser] Watching for changes...');
} else {
  await Promise.all(builds.map((cfg) => esbuild.build(cfg)));

  // Copy HTML and CSS assets
  const pageAssets = [
    ['src/popup/popup.html', 'popup.html'],
    ['src/popup/popup.css', 'popup.css'],
    ['src/welcome/welcome.html', 'welcome.html'],
    ['src/welcome/welcome.css', 'welcome.css'],
    ['src/batch/batch.html', 'batch.html'],
    ['src/batch/batch.css', 'batch.css'],
  ];
  for (const [relSrc, relDst] of pageAssets) {
    const absSrc = path.join(root, relSrc);
    if (fs.existsSync(absSrc)) {
      fs.copyFileSync(absSrc, path.join(dist, relDst));
    }
  }

  // Report bundle & gzip sizes (spec budget: isolated + main-world <= 35 KiB gzip)
  const reportFiles = ['main-world.js', 'content.js', 'background.js', 'popup.js', 'welcome.js', 'batch.js'];
  let contentGzipTotal = 0;
  console.log('\n[pdm-browser] Bundle sizes:');
  for (const f of reportFiles) {
    const p = path.join(dist, f);
    if (!fs.existsSync(p)) continue;
    const raw = fs.readFileSync(p);
    const gz = zlib.gzipSync(raw, { level: 9 });
    if (f === 'main-world.js' || f === 'content.js') contentGzipTotal += gz.length;
    console.log(`  ${f.padEnd(16)} raw=${(raw.length / 1024).toFixed(2).padStart(6)} KiB  gzip=${(gz.length / 1024).toFixed(2).padStart(6)} KiB`);
  }
  console.log(`  Content total (main-world + content) gzip = ${(contentGzipTotal / 1024).toFixed(2)} KiB (budget <= 35.00 KiB)`);
  if (contentGzipTotal > 35 * 1024) {
    console.error('[pdm-browser] ERROR: Content script bundle exceeded 35 KiB gzip budget!');
    process.exit(1);
  }
}
