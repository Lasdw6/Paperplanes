import assert from 'node:assert/strict';
import test from 'node:test';
import { describeRunnerNetwork, measureRunnerNetwork, qualifiedRunnerNetwork,
  requireQualifiedRunnerNetwork, runnerRtt, sameRunnerNetwork } from './runner-network.mjs';

const placement = { region: 'us-east-2', availability_zone: 'us-east-2c', vpc_id: 'vpc-0123456789abcdef0' };
const runner = { ...placement, private_ip: '10.0.0.12', instance_id: 'i-0123456789abcdef0' };
const fixture = { ...placement, private_ip: '10.0.0.13', instance_id: 'i-0123456789abcdef1' };
const url = 'https://10.0.0.13:8443';

test('release RTT comes from fresh TCP handshakes on the private API route', async () => {
  const evidence = await measureRunnerNetwork(url, () => fixture, {
    readRunner: () => runner,
    probe: (endpoint) => {
      assert.deepEqual(endpoint, { host: fixture.private_ip, localAddress: runner.private_ip, port: 8443 });
      return [...Array(19).fill(5), 6];
    },
  });
  assert.equal(evidence.tcp_rtt_ms.length, 20);
  assert.deepEqual(runnerRtt(evidence), { p50: 5, p95: 5 });
  assert.equal(qualifiedRunnerNetwork(evidence), true);
  assert.ok(sameRunnerNetwork(evidence, structuredClone(evidence)));
  assert.match(describeRunnerNetwork(evidence), /us-east-2c.*5\.000 \/ 5\.000 ms/);
  assert.doesNotMatch(JSON.stringify(evidence), /10\.0\.0\./);
  evidence.tcp_rtt_ms[0] = 5.001;
  assert.throws(() => requireQualifiedRunnerNetwork(evidence), /observed 5\.001 ms/);
  evidence.tcp_rtt_ms.pop();
  assert.equal(qualifiedRunnerNetwork(evidence), false);
});

test('loopback, plaintext and unpaired fixture routes fail before the TCP probes', async () => {
  for (const [endpoint, observedFixture] of [
    ['http://10.0.0.13:8443', fixture],
    ['https://127.0.0.1:8443', fixture],
    ['https://10.0.0.99:8443', fixture],
    [url, runner],
    [url, { ...fixture, availability_zone: 'us-east-2a' }],
    [url, { ...fixture, vpc_id: 'vpc-0123456789abcdef1' }],
  ]) {
    await assert.rejects(measureRunnerNetwork(endpoint, () => observedFixture, {
      readRunner: () => runner,
      probe: () => assert.fail('must not connect to an unqualified endpoint'),
    }), /private IPv4|same AZ and VPC/);
  }
});
