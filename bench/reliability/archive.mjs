import { execFile } from 'node:child_process';
import { createReadStream, createWriteStream, renameSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { pipeline } from 'node:stream/promises';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import { createGzip } from 'node:zlib';

const git = promisify(execFile);
const cwd = fileURLToPath(new URL('../../', import.meta.url));

export async function archiveInputs(out, inputs) {
  let harness = { revision: null, dirty: null };
  try {
    const { stdout: revision } = await git('git', ['rev-parse', 'HEAD'], { cwd });
    const { stdout: changes } = await git('git', ['status', '--porcelain', '--',
      'bench/reliability', 'bench/density', 'clients/node', 'profiles'], { cwd });
    harness = { revision: revision.trim(), dirty: Boolean(changes) };
  } catch {
    // The harness can also run from an exported source tree.
  }
  writeFileSync(join(out, 'run-inputs.json'),
    JSON.stringify({ ...inputs, harness, node_version: process.version }, null, 2) + '\n', { mode: 0o600 });
  writeFileSync(join(out, 'events.jsonl'), '', { mode: 0o600 });
  writeFileSync(join(out, 'host.jsonl'), '', { mode: 0o600 });
}

export async function archiveLogs(out) {
  for (const file of ['events.jsonl', 'host.jsonl']) {
    const path = join(out, file);
    const target = path + '.gz';
    const temporary = target + '.tmp';
    await pipeline(createReadStream(path), createGzip(), createWriteStream(temporary, { mode: 0o600 }));
    renameSync(temporary, target);
  }
}
