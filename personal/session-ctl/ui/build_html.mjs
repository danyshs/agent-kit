import { execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const uiDir = path.dirname(fileURLToPath(import.meta.url));
const htmlTpl = fs.readFileSync(path.join(uiDir, 'src', 'index.html'), 'utf8');
const css = fs.readFileSync(path.join(uiDir, 'src', 'styles.css'), 'utf8');
const js = fs.readFileSync(path.join(uiDir, 'dist', 'app.js'), 'utf8');

const safeJs = js.replaceAll('</script>', '<\\/script>');
// Function replacers avoid JS String.replace $& / $` / $' pattern expansion corrupting minified code.
const bundled = htmlTpl
  .replace('/*__INLINE_CSS__*/', () => css)
  .replace('/*__INLINE_JS__*/', () => safeJs);

if (bundled.includes('/*__INLINE_CSS__*/') || bundled.includes('/*__INLINE_JS__*/')) {
  throw new Error('Inline placeholder remained unexpanded in dashboard.html');
}

// Verify extracted inline module parses cleanly under Node before writing asset.
const match = /<script type="module">([\s\S]*)<\/script>/.exec(bundled);
if (!match) throw new Error('Missing inline module script in bundled dashboard.html');
const tmpScript = path.join(os.tmpdir(), `session-ctl-ui-check-${process.pid}.mjs`);
try {
  fs.writeFileSync(tmpScript, match[1], 'utf8');
  execFileSync(process.execPath, ['--check', tmpScript], { stdio: 'pipe' });
} finally {
  if (fs.existsSync(tmpScript)) fs.unlinkSync(tmpScript);
}

const outPath = path.join(uiDir, '..', 'assets', 'dashboard.html');
fs.mkdirSync(path.dirname(outPath), { recursive: true });
fs.writeFileSync(outPath, bundled, 'utf8');
const bytes = Buffer.byteLength(bundled, 'utf8');
if (bytes >= 524288) {
  throw new Error(`dashboard.html exceeded 512 KiB budget (${bytes} bytes)`);
}
console.log(`Built ${outPath} (${bytes} bytes, syntax verified)`);
