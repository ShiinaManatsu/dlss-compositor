import {copyFileSync, existsSync, mkdirSync, readdirSync, statSync} from 'node:fs';
import path from 'node:path';
import {fileURLToPath} from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const appDir = path.resolve(here, '..');
const repoRoot = path.resolve(appDir, '..');
const nsisDir = path.join(appDir, 'src-tauri', 'target', 'release', 'bundle', 'nsis');
const releaseDir = path.join(repoRoot, 'build', 'release');

if (!existsSync(nsisDir)) {
  console.error(`collect-release: 找不到 NSIS 产物目录 ${nsisDir}`);
  process.exit(1);
}

mkdirSync(releaseDir, {recursive: true});
let copied = 0;
for (const name of readdirSync(nsisDir)) {
  if (!name.toLowerCase().endsWith('.exe')) continue;
  const src = path.join(nsisDir, name);
  const dst = path.join(releaseDir, name);
  copyFileSync(src, dst);
  const mb = (statSync(dst).size / 1048576).toFixed(1);
  console.log(`collect-release: ${dst} (${mb} MB)`);
  copied++;
}
if (copied === 0) {
  console.error(`collect-release: ${nsisDir} 中没有 .exe 安装包`);
  process.exit(1);
}
