import { execFile } from 'node:child_process';
import { createHash } from 'node:crypto';
import { connect, isIPv4 } from 'node:net';
import { fileURLToPath } from 'node:url';
import { promisify } from 'node:util';

const execute = promisify(execFile);
const sampleCount = 20;
export const maxRunnerRttMs = 5;
const placementFields = ['instance_id', 'region', 'availability_zone', 'vpc_id'];
const instanceId = /^i-(?:[0-9a-f]{8}|[0-9a-f]{17})$/;
const vpcId = /^vpc-(?:[0-9a-f]{8}|[0-9a-f]{17})$/;
const region = /^[a-z]{2}(?:-[a-z0-9]+)+-\d+$/;

function privateIPv4(address) {
  if (!isIPv4(address)) return false;
  const [a, b] = address.split('.').map(Number);
  return a === 10 || (a === 172 && b >= 16 && b <= 31) || (a === 192 && b === 168);
}

function colocated(runner, fixture) {
  const valid = (host) => instanceId.test(host?.instance_id) && vpcId.test(host?.vpc_id) &&
    region.test(host?.region) && typeof host.availability_zone === 'string' &&
    host.availability_zone.startsWith(host.region) && /^[a-z]$/.test(host.availability_zone.slice(host.region.length));
  return valid(runner) && valid(fixture) && runner.instance_id !== fixture.instance_id &&
    ['region', 'availability_zone', 'vpc_id'].every((key) => runner[key] === fixture[key]);
}

export function runnerRtt(evidence) {
  const samples = evidence?.tcp_rtt_ms;
  if (!Array.isArray(samples) || samples.length !== sampleCount ||
      samples.some((sample) => !Number.isFinite(sample) || sample <= 0)) return;
  const ordered = [...samples].sort((a, b) => a - b);
  return { p50: ordered[Math.ceil(ordered.length * 0.5) - 1], p95: ordered[Math.ceil(ordered.length * 0.95) - 1] };
}

export function describeRunnerNetwork(evidence) {
  const rtt = runnerRtt(evidence);
  if (evidence?.kind === 'ec2-private' && colocated(evidence.runner, evidence.fixture) && rtt) return [
    `EC2 ${evidence.runner.availability_zone} · runner ${evidence.runner.instance_id} · fixture ${evidence.fixture.instance_id}`,
    `TCP RTT p50 / p95 ${rtt.p50.toFixed(3)} / ${rtt.p95.toFixed(3)} ms`,
  ].join(' · ');
}

export function qualifiedRunnerNetwork(evidence) {
  return evidence?.kind === 'ec2-private' && /^[0-9a-f]{64}$/.test(evidence.endpoint_sha256) &&
    colocated(evidence.runner, evidence.fixture) && (runnerRtt(evidence)?.p95 ?? Infinity) <= maxRunnerRttMs;
}

export function sameRunnerNetwork(first, second) {
  return qualifiedRunnerNetwork(first) && qualifiedRunnerNetwork(second) &&
    first.endpoint_sha256 === second.endpoint_sha256 &&
    ['runner', 'fixture'].every((role) => placementFields.every((key) => first[role][key] === second[role][key]));
}

async function localPlacement() {
  const script = fileURLToPath(new URL('./host.py', import.meta.url));
  const { stdout } = await execute('python3', ['-B', script, '--ec2-placement'], { timeout: 12_000 });
  return JSON.parse(stdout);
}

function tcpHandshake({ host, port, localAddress }) {
  return new Promise((resolve, reject) => {
    const start = performance.now();
    const socket = connect({ host, port, localAddress, family: 4 });
    socket.setTimeout(2_000);
    socket.once('timeout', () => socket.destroy(new Error('TCP handshake timed out')));
    socket.once('error', reject);
    socket.once('connect', () => {
      const elapsed = performance.now() - start;
      const direct = socket.localAddress === localAddress && socket.remoteAddress === host;
      socket.destroy();
      if (direct) resolve(elapsed);
      else reject(new Error('Unexpected TCP endpoints'));
    });
  });
}

export async function measureRunnerNetwork(rawUrl, readFixture, { readRunner = localPlacement, probe = tcpHandshake } = {}) {
  const url = new URL(rawUrl);
  if (url.protocol !== 'https:' || !privateIPv4(url.hostname) || url.username || url.password) {
    throw new Error('Release measurements require HTTPS to the fixture’s private IPv4 address');
  }
  const [runner, fixture] = await Promise.all([readRunner(), readFixture()]);
  if (!colocated(runner, fixture) || !privateIPv4(runner.private_ip) ||
      runner.private_ip === fixture.private_ip || url.hostname !== fixture.private_ip) {
    throw new Error('The release runner and API fixture must be distinct EC2 instances in the same AZ and VPC');
  }
  const placement = (host) => Object.fromEntries(placementFields.map((key) => [key, host[key]]));
  const evidence = { kind: 'ec2-private', runner: placement(runner), fixture: placement(fixture),
    endpoint_sha256: createHash('sha256').update(url.origin).digest('hex'), tcp_rtt_ms: [] };
  const endpoint = { host: url.hostname, port: Number(url.port || 443), localAddress: runner.private_ip };
  for (let i = 0; i < sampleCount; i++) evidence.tcp_rtt_ms.push(await probe(endpoint));
  return evidence;
}

export function requireQualifiedRunnerNetwork(evidence) {
  if (!qualifiedRunnerNetwork(evidence)) {
    const rtt = runnerRtt(evidence)?.p95;
    throw new Error(`Release runner-to-fixture TCP RTT p95 must be at most ${maxRunnerRttMs} ms (observed ${rtt?.toFixed(3) ?? 'unavailable'} ms)`);
  }
}
