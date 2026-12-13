import { execFile } from 'node:child_process';
import { createHash } from 'node:crypto';
import { chmodSync, createReadStream, existsSync, mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { isDeepStrictEqual, promisify } from 'node:util';

const execute = promisify(execFile);
const repo = 'Lasdw6/Paperplanes';
export const runtimeVersionPattern = /^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)(?:-([0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*))?$/;
export const stagedBaselinePattern = /^(v[0-9A-Za-z.-]{1,64})@([0-9a-f]{40}):([0-9a-f]{64})$/;
export const publishedAtPattern = /^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}Z$/;
const sha256 = /^[0-9a-f]{64}$/;
const nodeProtocol = /^[0-9A-Za-z.-]{1,64}$/;
const reattach = (build) => /^v2-reattach-[0-9A-Za-z.-]+$/.test(build.node_protocol);

function compareVersion(a, b) {
  const [, majorA, minorA, patchA, preA] = runtimeVersionPattern.exec(a);
  const [, majorB, minorB, patchB, preB] = runtimeVersionPattern.exec(b);
  for (const [left, right] of [[majorA, majorB], [minorA, minorB], [patchA, patchB]]) {
    if (left !== right) return BigInt(left) < BigInt(right) ? -1 : 1;
  }
  if (!preA || !preB) return Number(!preA) - Number(!preB);
  const left = preA.split('.');
  const right = preB.split('.');
  for (let i = 0; i < Math.min(left.length, right.length); i++) {
    if (left[i] === right[i]) continue;
    const numberA = /^\d+$/.test(left[i]);
    const numberB = /^\d+$/.test(right[i]);
    if (numberA !== numberB) return numberA ? -1 : 1;
    if (numberA) {
      if (BigInt(left[i]) !== BigInt(right[i])) return BigInt(left[i]) < BigInt(right[i]) ? -1 : 1;
    } else return left[i] < right[i] ? -1 : 1;
  }
  return left.length - right.length;
}

function publishedPredecessors(releases, version) {
  if (!Array.isArray(releases) || !releases.every((row) => row && typeof row.version === 'string' &&
      runtimeVersionPattern.test(row.version) && typeof row.draft === 'boolean' &&
      (row.published_at === null ||
        typeof row.published_at === 'string' && publishedAtPattern.test(row.published_at)))) return;
  const versions = new Set(releases.map((row) => row.version));
  if (versions.size !== releases.length || !versions.has(version)) return;
  return releases.filter((row) => !row.draft && row.published_at && compareVersion(row.version, version) < 0)
    .map((row) => row.version).sort((a, b) => compareVersion(b, a));
}

function validBuild(build) {
  if (!build || !runtimeVersionPattern.test(build.version ?? '') || !/^[0-9a-f]{40}$/.test(build.commit ?? '') ||
      !sha256.test(build.binary_sha256 ?? '') || !nodeProtocol.test(build.node_protocol ?? '')) return false;
  const { compatibility, state_schema } = build;
  if (!reattach(build)) return compatibility === undefined;
  return Number.isSafeInteger(state_schema) && state_schema > 0 &&
    /^\d+$/.test(compatibility?.guest_protocol ?? '') && sha256.test(compatibility?.kernel_sha256 ?? '') &&
    /^v?\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/.test(compatibility?.firecracker_version ?? '');
}

function compatible(candidate, previous) {
  return reattach(candidate) && candidate.node_protocol === previous.node_protocol &&
    candidate.state_schema === previous.state_schema && isDeepStrictEqual(candidate.compatibility, previous.compatibility);
}

function stagedBaselinePin(value) {
  const [, version, commit, binary_sha256] = stagedBaselinePattern.exec(value ?? '') ?? [];
  if (version && runtimeVersionPattern.test(version)) return { version, commit, binary_sha256 };
}

const stagedDraft = (releases, version) => releases.some((row) => row.version === version && row.draft && row.published_at === null);

export function releasePredecessor(catalog, stagedPin) {
  const { releases, candidate, predecessors, staged_baseline } = catalog ?? {};
  if (!validBuild(candidate) || !Array.isArray(predecessors)) return;
  const prior = publishedPredecessors(releases, candidate.version);
  if (!prior) return;
  if (!reattach(candidate)) return predecessors.length === 0 && stagedPin === undefined && !staged_baseline ? { candidate } : undefined;
  for (const [index, version] of prior.entries()) {
    const predecessor = predecessors[index];
    if (!validBuild(predecessor) || predecessor.version !== version) return;
    if (compatible(candidate, predecessor)) {
      if (predecessors.length !== index + 1 || stagedPin !== undefined || staged_baseline) return;
      return { candidate, predecessor };
    }
  }
  if (predecessors.length !== prior.length) return;
  if (stagedPin === undefined && !staged_baseline) return { candidate };
  const pin = stagedBaselinePin(stagedPin);
  if (!pin || !validBuild(staged_baseline) || !stagedDraft(releases, pin.version) ||
      compareVersion(pin.version, candidate.version) >= 0 || !compatible(candidate, staged_baseline) ||
      staged_baseline.binary_sha256 === candidate.binary_sha256 || !Object.entries(pin).every(([key, value]) =>
        staged_baseline[key] === value)) return;
  return { candidate, predecessor: staged_baseline, stagedBaseline: true };
}

async function binaryProtocol(binary, env) {
  try {
    const { stdout } = await execute(binary, ['version', '--upgrade-compat'], { env, timeout: 10_000 });
    const { node_protocol, state_schema } = JSON.parse(stdout);
    return { node_protocol, state_schema };
  } catch (error) {
    if (!error.stderr?.includes("unexpected argument '--upgrade-compat'")) throw error;
    const { stdout } = await execute(binary, ['version'], { env, timeout: 10_000 });
    const match = /^paperplanes [^ ]+ \(runtime API [^,]+, node protocol ([^)]+)\)$/.exec(stdout.trim());
    if (!match || match[1].startsWith('v2-reattach-')) throw new Error('Unsupported legacy runtime version output');
    return { node_protocol: match[1] };
  }
}

async function releaseBuild(version, env) {
  const directory = mkdtempSync(join(tmpdir(), 'paperplanes-runtime-'));
  const gh = (argv) => execute('gh', argv, { env, timeout: 120_000 });
  try {
    const { stdout } = await gh(['api', `repos/${repo}/commits/${version}`, '--jq', '.sha']);
    const commit = stdout.trim();
    if (!/^[0-9a-f]{40}$/.test(commit)) throw new Error('Runtime tag did not resolve to a commit');
    await gh(['release', 'download', version, '--repo', repo, '--dir', directory,
      '--pattern', 'paperplanes', '--pattern', 'upgrade-compat.json']);
    const attest = (path) => gh(['attestation', 'verify', path, '--repo', repo,
      '--signer-workflow', `${repo}/.github/workflows/release.yml`, '--source-ref', `refs/tags/${version}`,
      '--source-digest', commit, '--deny-self-hosted-runners']);
    const binary = join(directory, 'paperplanes');
    const manifest = join(directory, 'upgrade-compat.json');
    await attest(binary);
    const hash = createHash('sha256');
    for await (const chunk of createReadStream(binary)) hash.update(chunk);
    chmodSync(binary, 0o700);
    const measured = await binaryProtocol(binary, env);
    const build = { version, commit, binary_sha256: hash.digest('hex'), ...measured };
    if (existsSync(manifest)) {
      await attest(manifest);
      const { node_protocol, state_schema, guest_protocol, kernel_sha256, firecracker_version } =
        JSON.parse(readFileSync(manifest, 'utf8'));
      if (node_protocol !== measured.node_protocol || state_schema !== measured.state_schema) {
        throw new Error('Attested compatibility manifest disagrees with its runtime executable');
      }
      build.compatibility = { guest_protocol, kernel_sha256, firecracker_version };
    }
    if (!validBuild(build)) throw new Error('Runtime release has invalid or missing compatibility evidence');
    return build;
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
}

export async function verifyRuntimeReleases(version, env, stagedPin) {
  const { stdout } = await execute('gh', ['api', `repos/${repo}/releases?per_page=100`, '--paginate',
    '--jq', '.[] | [.tag_name, .draft, (.published_at // "")] | @tsv'], { env, timeout: 30_000 });
  const releases = stdout.split(/\r?\n/).filter(Boolean).flatMap((line) => {
    const [tag, draft, published_at] = line.split('\t');
    if (!runtimeVersionPattern.test(tag)) return [];
    if (!['true', 'false'].includes(draft) || published_at === undefined) throw new Error('Invalid runtime release state');
    return [{ version: tag, draft: draft === 'true', published_at: published_at || null }];
  });
  const prior = publishedPredecessors(releases, version);
  if (!prior) throw new Error('The expected runtime release is absent from the authenticated release catalog');
  const candidate = await releaseBuild(version, env);
  const predecessors = [];
  if (reattach(candidate)) {
    for (const tag of prior) {
      const predecessor = await releaseBuild(tag, env);
      predecessors.push(predecessor);
      if (compatible(candidate, predecessor)) break;
    }
  }
  const catalog = { releases, candidate, predecessors };
  if (stagedPin === undefined) return catalog;
  if (releasePredecessor(catalog)?.predecessor) throw new Error('A published compatible runtime predecessor already exists');
  const pin = stagedBaselinePin(stagedPin);
  if (!pin || !reattach(candidate) || compareVersion(pin.version, version) >= 0 ||
      !stagedDraft(releases, pin.version)) {
    throw new Error('The staged baseline must pin an older draft tag, commit and binary SHA-256');
  }
  catalog.staged_baseline = await releaseBuild(pin.version, env);
  if (!releasePredecessor(catalog, stagedPin)) throw new Error('The attested staged baseline does not match its pin or candidate');
  return catalog;
}
