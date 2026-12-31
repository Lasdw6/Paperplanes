// Runs inside each Linux sandbox. The same bytes are uploaded for every sample.
const { createHash, pbkdf2Sync, randomBytes } = require('node:crypto');
const { spawn, spawnSync } = require('node:child_process');
const { readFileSync, statfsSync, unlinkSync } = require('node:fs');
const net = require('node:net');
const { join } = require('node:path');

const [operation, path, workers] = process.argv.slice(2);
const iterations = 1_000_000;
const diskBytes = 64 * 1024 * 1024;

function hash(bytes) {
  return createHash('sha256').update(bytes).digest('hex');
}

function loadCpu() {
  return pbkdf2Sync('paperplanes-bench', 'shared-cpu-task', iterations, 32, 'sha256').toString('hex');
}

function processOutput(bin, args, options) {
  const result = spawnSync(bin, args, { encoding: 'utf8', ...options });
  if (result.status !== 0 || result.error) throw new Error(bin + ' failed');
  return result.stdout.trim();
}

function diskTask(directory) {
  // Non-sparse deterministic bytes, generated off-disk and outside the guest I/O interval.
  const bytes = Buffer.allocUnsafe(diskBytes);
  let state = 0x6d2b79f5;
  for (let offset = 0; offset < bytes.length; offset += 4) {
    state ^= state << 13;
    state ^= state >>> 17;
    state ^= state << 5;
    bytes.writeUInt32LE(state >>> 0, offset);
  }
  const expected = hash(bytes);
  const file = join(directory, 'disk');
  try {
    const start = performance.now();
    processOutput('/usr/bin/dd', ['of=' + file, 'bs=1M', 'iflag=fullblock', 'oflag=direct', 'conv=fdatasync', 'status=none'], { input: bytes });
    const writeMs = performance.now() - start;
    const readStart = performance.now();
    const read = spawnSync('/usr/bin/dd', ['if=' + file, 'bs=1M', 'iflag=direct', 'status=none'], { maxBuffer: diskBytes + 1024 });
    const readMs = performance.now() - readStart;
    if (read.status !== 0 || read.error || read.stdout.length !== diskBytes || hash(read.stdout) !== expected) {
      throw new Error('Direct disk read failed verification');
    }
    return { writeMs, readMs, bytes: diskBytes, sha256: expected };
  } finally {
    try {
      unlinkSync(file);
    } catch (error) {
      if (error.code !== 'ENOENT') throw error;
    }
  }
}

function readMemory(socketPath) {
  return new Promise((resolve, reject) => {
    let response = '';
    const socket = net.createConnection(socketPath);
    socket.setTimeout(2500, () => socket.destroy(new Error('Memory probe timed out')));
    socket.setEncoding('utf8');
    socket.on('data', data => { response += data; });
    socket.on('end', () => resolve(JSON.parse(response)));
    socket.on('error', reject);
  });
}

function monotonicMs() {
  return Number(process.hrtime.bigint() / 1_000_000n);
}

async function dutyCycle() {
  const startedAt = monotonicMs();
  const start = performance.now();
  const baseline = process.cpuUsage();
  let value = 1234;
  for (let slice = 0; slice < 150; slice++) {
    const used = process.cpuUsage(baseline);
    const targetMicros = (slice + 1) * 40_000;
    let consumed = used.user + used.system;
    // Limit both CPU and wall time in each slice. Shortfalls are recorded by the caller.
    const deadline = start + (slice + 1) * 100;
    while (consumed < targetMicros && performance.now() < deadline) {
      for (let index = 0; index < 2048; index++) value = Math.imul(value ^ index, 1664525) + 1013904223 | 0;
      const current = process.cpuUsage(baseline);
      consumed = current.user + current.system;
    }
    await new Promise(resolve => setTimeout(resolve, Math.max(0, deadline - performance.now())));
  }
  const cpu = process.cpuUsage(baseline);
  return { startedAt, finishedAt: monotonicMs(), wallMs: performance.now() - start, cpuMs: (cpu.user + cpu.system) / 1000, value };
}
async function main() {
  switch (operation) {
    case 'inspect': {
      const files = [process.execPath, '/bin/sh', '/usr/bin/dd', '/etc/os-release'];
      return {
        fingerprints: files.map(file => hash(readFileSync(file))),
        vcpus: Number(processOutput('/usr/bin/getconf', ['_NPROCESSORS_ONLN'])),
        memoryKiB: Number(readFileSync('/proc/meminfo', 'utf8').match(/MemTotal:\s+(\d+)/)[1]),
        fsType: statfsSync(path).type.toString(16),
      };
    }
    case 'cpu':
      return Promise.all(Array.from({ length: Number(workers) }, () => new Promise((resolve, reject) => {
        const child = spawn(process.execPath, [__filename, 'cpu-worker'], { stdio: ['ignore', 'pipe', 'ignore'] });
        let output = '';
        child.stdout.on('data', data => { output += data; });
        child.on('error', reject);
        child.on('close', code => code === 0 ? resolve(JSON.parse(output)) : reject(new Error('CPU worker failed')));
      })));
    case 'cpu-worker':
      return loadCpu();
    case 'clock':
      return monotonicMs();
    case 'duty-cycle':
      return dutyCycle();
    case 'disk':
      return diskTask(path);
    case 'memory-serve': {
      // Neither the secret nor the sequence number is persisted. A stale socket
      // inode cannot answer and a newly started daemon generates a new secret.
      const memory = { nonce: randomBytes(32).toString('hex'), sequence: 0 };
      net.createServer(socket => {
        memory.sequence += 1;
        socket.end(JSON.stringify(memory));
      }).listen(path);
      return undefined;
    }
    case 'memory-start': {
      const child = spawn(process.execPath, [__filename, 'memory-serve', path], { detached: true, stdio: 'ignore' });
      child.unref();
      for (let attempt = 0; attempt < 50; attempt++) {
        try {
          return await readMemory(path);
        } catch {
          await new Promise(resolve => setTimeout(resolve, 50));
        }
      }
      throw new Error('Memory probe never became ready');
    }
    case 'memory-read':
      return readMemory(path);
    default:
      throw new Error('Unknown operation');
  }
}

main().then(result => {
  if (result !== undefined) console.log(JSON.stringify(result));
}).catch(error => {
  console.error(error.message);
  process.exitCode = 1;
});
