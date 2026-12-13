import { execFile } from 'node:child_process';
import { createHash } from 'node:crypto';
import { copyFileSync, createReadStream, mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { promisify } from 'node:util';

const execute = promisify(execFile);
const repo = 'Lasdw6/paperplanes-pilot';
const packageName = 'pilot-linux-x86_64';

export async function verifyPilotArtifact(archive, running, env) {
  const { version, binary_sha256 } = running;
  if (!/^v\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?$/.test(version) || !/^[0-9a-f]{64}$/.test(binary_sha256)) {
    throw new Error('Expected a version and SHA-256 from the running Pilot');
  }
  const directory = mkdtempSync(join(tmpdir(), 'paperplanes-pilot-'));
  try {
    // Verify and inspect the same bytes even if the supplied archive is replaced during the run.
    const snapshot = join(directory, packageName + '.tar.gz');
    copyFileSync(archive, snapshot);
    const { stdout } = await execute('gh', ['api', `repos/${repo}/commits/${version}`, '--jq', '.sha'],
      { env, timeout: 30_000 });
    const commit = stdout.trim();
    if (!/^[0-9a-f]{40}$/.test(commit)) throw new Error('Pilot tag did not resolve to a commit');
    await execute('gh', ['attestation', 'verify', snapshot, '--repo', repo,
      '--signer-workflow', `${repo}/.github/workflows/release.yml`, '--source-ref', `refs/tags/${version}`,
      '--source-digest', commit, '--deny-self-hosted-runners'], { env, timeout: 60_000 });

    const { stdout: binary } = await execute('tar', ['-xOzf', snapshot, `${packageName}/pilot`],
      { env, encoding: 'buffer', maxBuffer: 64 * 1024 * 1024, timeout: 30_000 });
    if (createHash('sha256').update(binary).digest('hex') !== binary_sha256) {
      throw new Error('The attested Pilot archive does not contain the running executable');
    }
    const archiveHash = createHash('sha256');
    for await (const chunk of createReadStream(snapshot)) archiveHash.update(chunk);
    return { version, commit, binary_sha256, artifact_sha256: archiveHash.digest('hex') };
  } finally {
    rmSync(directory, { recursive: true, force: true });
  }
}
