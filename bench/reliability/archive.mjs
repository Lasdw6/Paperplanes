import { execFile } from 'node:child_process';
import { createHash } from 'node:crypto';
import { createReadStream, createWriteStream, readFileSync, renameSync, statSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { pipeline } from 'node:stream/promises';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';
import { createGzip } from 'node:zlib';

const git = promisify(execFile);
const cwd = fileURLToPath(new URL('../../', import.meta.url));
const sourcePaths = ['bench/reliability', 'bench/density', 'clients/node', 'profiles'];
const sha256 = (data) => createHash('sha256').update(data).digest('hex');
const privateField = /token|password|passphrase|credential|(?:private|api|access)[_-]?key|secret|authorization/i;
const credentials = new Set(['PP_BENCH_OPERATE_TOKEN', 'PP_BENCH_ADMIN_TOKEN']
  .map((name) => process.env[name]).filter(Boolean));

function redactText(value) {
  for (const credential of credentials) value = value.replaceAll(credential, '[redacted]');
  return value
    .replace(/(https?:\/\/)[^\s/]+:[^\s/]+@/gi, '$1[redacted]@')
    .replace(/\b(Bearer|Basic)\s+[\w.+/=-]{8,}/gi, '$1 [redacted]')
    .replace(/\b(?:gh[pousr]_[\w]+|github_pat_[\w]+|(?:AKIA|ASIA)[A-Z0-9]{16})\b/g, '[redacted]');
}

export function redactEvidence(value) {
  if (typeof value === 'string') {
    return redactText(value).replace(/-----BEGIN [A-Z ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z ]*PRIVATE KEY-----/g,
      '[redacted private key]');
  }
  if (Array.isArray(value)) return value.map(redactEvidence);
  if (value && typeof value === 'object') {
    return Object.fromEntries(Object.entries(value).map(([key, child]) =>
      [key, privateField.test(key) ? '[redacted]' : redactEvidence(child)]));
  }
  return value;
}

function readInputFile(path, limit) {
  try {
    const info = statSync(path);
    if (info.isFile() && info.size <= limit) return readFileSync(path);
  } catch {
    // Hook arguments can name files on a different host.
  }
}

function redactHookInput(value) {
  if (Array.isArray(value)) return value.map(redactHookInput);
  if (value && typeof value === 'object') {
    return Object.fromEntries(Object.keys(value).sort().map((key) => {
      const input = value[key];
      const publicDigest = typeof input === 'string' && ['checksums_sha256', 'installer_sha256'].includes(key) &&
        /^[a-f0-9]{64}$/i.test(input);
      const publicRelease = typeof input === 'string' && key === 'release' &&
        /^v?\d+\.\d+\.\d+(-[a-z]+\.\d+)?$/i.test(input);
      if (privateField.test(key) && typeof input === 'string' && input.length >= 4) credentials.add(input);
      return [key, privateField.test(key) ? '[redacted]' : publicDigest || publicRelease ? input : redactHookInput(input)];
    }));
  }
  return typeof value === 'string' ? '[redacted]' : value;
}

export function hookEvidence([executable, ...args]) {
  const redacted = args.map((arg, index) => {
    const previous = args[index - 1];
    const equals = arg.indexOf('=');
    const flag = equals > 0 && arg.startsWith('-') ? arg.slice(0, equals) : undefined;
    if (flag && privateField.test(flag)) {
      const value = arg.slice(equals + 1);
      if (value) credentials.add(value);
      return '[redacted]';
    }
    if (previous?.startsWith('-') && !previous.includes('=') && privateField.test(previous)) {
      if (arg) credentials.add(arg);
      return '[redacted]';
    }
    if (['window', 'runner', 'spot', 'upgrade', 'crash'].includes(arg)) return arg;
    const contents = arg.endsWith('.json') && readInputFile(arg, 1024 * 1024);
    if (contents) {
      try {
        return redactHookInput(JSON.parse(contents));
      } catch {
        return '[redacted]';
      }
    }
    const script = /\.(?:mjs|js|py|sh)$/.test(arg) && readInputFile(arg, 1024 * 1024);
    if (script) return { script_sha256: sha256(script) };
    return '[redacted]';
  });
  const program = readInputFile(executable, 32 * 1024 * 1024);
  return { executable_sha256: program ? sha256(program) : null,
    redacted_inputs_sha256: sha256(JSON.stringify(redacted)), input_count: args.length };
}

function redactPatch(patch) {
  let privateKey = false;
  return redactText(patch).split('\n').map((line) => {
    if (!/^[ +\-]/.test(line) || /^(---|\+\+\+) /.test(line)) return line;
    if (/-----BEGIN .*PRIVATE KEY-----/.test(line)) privateKey = true;
    if (privateKey) {
      if (/-----END .*PRIVATE KEY-----/.test(line)) privateKey = false;
      return line[0] + '[redacted private key]';
    }
    const assignment = line.match(/^([ +\-]\s*(?:export\s+)?([A-Z_]\w*)\s*=\s*).+/i);
    if (assignment && privateField.test(assignment[2])) return assignment[1] + '[redacted]';
    return line.replace(/([\w"'-]+)(\s*[:=]\s*)["'][^"']*["']/g, (whole, key, separator) =>
      privateField.test(key) ? key + separator + '"[redacted]"' : whole);
  }).join('\n');
}

export async function archiveInputs(out, inputs, sourceDirectory = cwd) {
  let harness = { revision: null, dirty: null };
  const runGit = (args) => git('git', args, { cwd: sourceDirectory, maxBuffer: 32 * 1024 * 1024 });
  const revision = await runGit(['rev-parse', 'HEAD']).then(({ stdout }) => stdout.trim(), () => null);
  if (revision) {
    const { stdout: tracked } = await runGit(['diff', '--no-ext-diff', '--no-textconv', 'HEAD', '--', ...sourcePaths]);
    const { stdout: otherFiles } = await runGit(['ls-files', '--others', '--exclude-standard', '-z', '--', ...sourcePaths]);
    const untracked = otherFiles.split('\0').filter((path) => /\.(?:m?[jt]s|py|sh)$/.test(path));
    const additions = await Promise.all(untracked.map((path) =>
      runGit(['diff', '--no-ext-diff', '--no-textconv', '--no-index', '--', '/dev/null', path])
        .then(({ stdout }) => stdout, (error) => {
          if (error.code !== 1) throw error;
          return error.stdout;
        })));
    const patch = tracked + additions.join('');
    harness = { revision, dirty: Boolean(tracked || otherFiles) };
    if (patch) {
      const redacted = redactPatch(patch);
      writeFileSync(join(out, 'harness.patch'), redacted, { mode: 0o600 });
      harness.patch = 'harness.patch';
      harness.patch_sha256 = sha256(redacted);
    }
  }
  writeFileSync(join(out, 'run-inputs.json'),
    JSON.stringify(redactEvidence({ ...inputs, harness, node_version: process.version }), null, 2) + '\n', { mode: 0o600 });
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
