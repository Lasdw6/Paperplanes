#!/usr/bin/env node
const required = '22.19.0';
const current = process.versions.node;
const [major, minor, patch] = current.split('.').map(Number);
const [minMajor, minMinor, minPatch] = required.split('.').map(Number);

if (major < minMajor || (major === minMajor && (minor < minMinor || (minor === minMinor && patch < minPatch)))) {
  process.stderr.write('ppr requires Node.js ' + required + ' or newer (current ' + current + ').\n');
  process.exitCode = 2;
} else {
  await import('./cli-main.js');
}
