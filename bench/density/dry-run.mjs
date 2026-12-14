import { randomUUID } from 'node:crypto';
import { once } from 'node:events';
import { appendFileSync } from 'node:fs';
import { createServer } from 'node:http';

export async function startDensityStub() {
  const fleet = new Map();
  const meta = {
    host: 'local density stub', cpu: { physical: 4, logical: 8 }, service_fd_limits: {},
    profile: { id: 'agent', resources: { vcpu: 1, memory_mb: 1024, disk_mb: 4096 },
      start: { mode: 'warm' }, lifecycle: { mode: 'delete' }, admission: { max_per_node: 16 } },
    services: { 'paperplanes-server': { flags: { '--max-sandboxes': 16 } } },
  };
  const server = createServer(async (req, res) => {
    const respond = (status, body) => {
      res.writeHead(status, { 'Content-Type': 'application/json' });
      res.end(body === undefined ? undefined : JSON.stringify(body));
    };
    const { pathname } = new URL(req.url, 'http://127.0.0.1');
    if (pathname === '/v0/sandboxes' && req.method === 'GET') {
      return respond(200, { items: [...fleet.values()] });
    }
    if (req.method === 'DELETE' && pathname.startsWith('/v0/sandboxes/')) {
      const id = pathname.split('/').at(-1);
      return respond(fleet.delete(id) ? 204 : 404);
    }
    if (req.method === 'POST') {
      const chunks = [];
      for await (const chunk of req) chunks.push(chunk);
      const body = JSON.parse(Buffer.concat(chunks).toString());
      if (pathname === '/v0/sandboxes') {
        const sandbox = { id: randomUUID(), labels: body.labels, state: 'running' };
        fleet.set(sandbox.id, sandbox);
        return respond(201, sandbox);
      }
      const match = /^\/v0\/sandboxes\/([^/]+)\/exec$/.exec(pathname);
      const sandbox = match && fleet.get(match[1]);
      if (sandbox) {
        if (sandbox.labels['bench.density.trial'] === 'baseline-10-attempt-1' && body.argv[0] === '/bin/bash') {
          return respond(200, { exit_code: 1, stdout: '', stderr: 'stubbed first-attempt fixture error' });
        }
        const stdout = { awk: '0', '/bin/echo': 'density-ready' }[body.argv[0]] ?? '';
        return respond(200, { exit_code: 0, guest_oom_kills: 0, stdout, stderr: '' });
      }
    }
    respond(404, { error: { message: 'Unknown density stub request' } });
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');

  return {
    url: `http://127.0.0.1:${server.address().port}`,
    close: () => new Promise((resolve, reject) => server.close((error) => error ? reject(error) : resolve())),
    launchSampler(logPath) {
      let seq = 0;
      let samples = [];
      appendFileSync(logPath, JSON.stringify({ meta }) + '\n', { flag: 'wx' });
      return {
        begin: () => { samples = []; },
        samples: () => samples,
        meta: () => meta,
        close: () => {},
        nextSample() {
          seq++;
          const sample = {
            seq, monotonic_ms: seq * 2000, network: {}, service_fds: {}, diskstats: Array(11).fill(0),
            disk_available_bytes: 16 * 1024 ** 3,
            psi_us: { cpu: { some: 0 }, memory: { full: 0 }, io: { full: 0 } },
            cpu_ticks: [0, 0, 0, seq * 200, 0, 0, 0, 0], vmstat: { oom_kill: 0, pswpin: 0 },
            memory_kib: { MemTotal: 8 * 1024 ** 2, MemAvailable: 7 * 1024 ** 2 },
            parent_cgroup: { mem_current: fleet.size * 1024 ** 2, mem_events: { oom_kill: 0 } },
            vms: Object.fromEntries([...fleet.keys()].map((id) => [id,
              { state: 'Running', rss_kib: { VmRSS: 1024, RssAnon: 512 } }])),
          };
          samples.push(sample);
          appendFileSync(logPath, JSON.stringify(sample) + '\n');
          return sample;
        },
      };
    },
  };
}
