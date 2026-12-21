import { readFileSync, writeFileSync } from 'node:fs';

const { version } = JSON.parse(readFileSync(new URL('../package.json', import.meta.url), 'utf8'));
const module = new URL('../dist/version.js', import.meta.url);
const compiled = readFileSync(module, 'utf8');
const marker = "'__PAPERPLANES_PACKAGE_VERSION__'";
if (!/^\d+\.\d+\.\d+(?:[-+][\w.+-]+)?$/.test(version) || !compiled.includes(marker)) {
  throw new Error('Could not embed the npm package version');
}
writeFileSync(module, compiled.replace(marker, JSON.stringify(version)));
