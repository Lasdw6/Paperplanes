// Workload sizes and the DAX revision match the existing ComputeSDK setup.
const shell = (source) => ['/bin/bash', '-euc', source];

const smallFixture = shell(String.raw`
  mkdir -p /tmp/pp-density/package /tmp/pp-density/install
  cd /tmp/pp-density/package
  node -e '
    const fs = require("node:fs");
    fs.writeFileSync("package.json", JSON.stringify({name:"density-fixture",version:"1.0.0"}));
    for (let i = 0; i < 128; i++) {
      fs.writeFileSync("module-" + i + ".js", "module.exports = " + JSON.stringify("x".repeat(8192)) + "\n");
    }
  '
  node /tmp/pp-density/npm/bin/npm-cli.js pack --offline --ignore-scripts --pack-destination /tmp/pp-density --silent
`);
const cpuLoop = ['node', '-e', String.raw`
  const { Worker } = require('node:worker_threads');
  for (let i = 0; i < 2; i++) {
    new Worker('require("node:crypto").pbkdf2Sync("density", "fixed", 12000000, 32, "sha256")', {
      eval: true,
    }).on('error', (error) => { throw error; });
  }
`];
const smallInstall = shell(String.raw`
  cd /tmp/pp-density/install
  rm -rf node_modules package.json package-lock.json ../npm-cache
  node /tmp/pp-density/npm/bin/npm-cli.js install --cache ../npm-cache --offline --ignore-scripts --no-audit --no-fund \
    --silent /tmp/pp-density/density-fixture-1.0.0.tgz
  test -f node_modules/density-fixture/module-127.js
`);

// The stock guest has Node and dpkg, but does not bundle npm. Install a
// deterministic local package with the OS package manager and check its bytes.
const agentFixture = shell(String.raw`
  mkdir -p /tmp/pp-density/deb/DEBIAN /tmp/pp-density/deb/opt/pp-density
  printf 'Package: pp-density-fixture\nVersion: 1.0\nArchitecture: all\nMaintainer: Paperplanes\nDescription: Offline density fixture\n' \
    > /tmp/pp-density/deb/DEBIAN/control
  node -e 'require("node:fs").writeFileSync("/tmp/pp-density/deb/opt/pp-density/data", Buffer.alloc(1048576, 120))'
  dpkg-deb --build --root-owner-group -Znone /tmp/pp-density/deb /tmp/pp-density/fixture.deb
`);
const agentInstall = shell(String.raw`
  dpkg -i /tmp/pp-density/fixture.deb
  cmp /tmp/pp-density/deb/opt/pp-density/data /opt/pp-density/data
`);

const daxFixture = shell(String.raw`
  mkdir -p /tmp/pp-density/bin /tmp/pp-density/repo
  cd /tmp/pp-density
  curl --fail --silent --show-error --location --max-time 120 \
    https://github.com/oven-sh/bun/releases/download/bun-v1.3.14/bun-linux-x64-baseline.zip -o bun.zip
  unzip -qj bun.zip bun-linux-x64-baseline/bun -d bin
  test "$(bin/bun --version)" = 1.3.14
  cd repo
  git init -q
  git remote add origin https://github.com/anomalyco/opencode.git
  git fetch -q --depth=1 origin 08fb47373509ba64b13441061314eeacf4264f51
  git checkout -q --detach FETCH_HEAD
`);
const daxInstall = shell(String.raw`
  cd /tmp/pp-density/repo
  git clean -qffdx
  rm -rf ../bun-cache
  export PATH=/tmp/pp-density/bin:$PATH
  BUN_INSTALL_CACHE_DIR=/tmp/pp-density/bun-cache bun install
  git diff --exit-code -- bun.lock package.json
`);
const daxTypecheckConcurrency = 2;
const daxTypecheck = shell(String.raw`
  cd /tmp/pp-density/repo
  export PATH=/tmp/pp-density/bin:$PATH
  bun turbo typecheck --concurrency=${daxTypecheckConcurrency}
`);

export function minimumWorkload(memory, light) {
  const heapMib = memory / 8;
  const probe = ['node', '--max-old-space-size=' + heapMib, '-e',
    'if (require("node:fs").readFileSync("/tmp/pp-density-probe", "utf8") !== "density-ready") process.exit(1)'];
  return {
    profile: 'agent-min-' + memory, memory, vcpu: 1, disk: 4096, mode: 'warm',
    fileRoundTrip: true, paced: true,
    phases: light ? [['read', probe]] : [],
    cycle: light ? ['read', 'exec'] : undefined,
    metrics: light ? ['create', 'exec', 'cycle'] : ['create', 'exec'],
    lightHeapMib: light ? heapMib : undefined,
  };
}

export const workloads = {
  agent: {
    profile: 'agent', vcpu: 1, memory: 1024, disk: 4096, mode: 'warm',
    prepare: agentFixture, phases: [['install', agentInstall], ['test', cpuLoop]],
    cycle: ['install', 'test'],
    metrics: ['create', 'exec', 'fixture', 'install', 'test'],
  },
  idle: {
    profile: 'agent-burst', vcpu: 2, memory: 2048, disk: 4096, mode: 'warm',
    phases: [], metrics: ['create', 'exec'],
  },
  small: {
    profile: 'agent-burst', vcpu: 2, memory: 2048, disk: 4096, mode: 'warm',
    prepare: smallFixture, phases: [['cpu', cpuLoop], ['npm', smallInstall]],
    cycle: ['cpu', 'npm', 'exec'], metrics: ['create', 'exec', 'cycle'],
  },
  large: {
    profile: 'agent-dax', vcpu: 8, memory: 16384, disk: 20480, mode: 'cold',
    typecheckConcurrency: daxTypecheckConcurrency,
    prepare: daxFixture, phases: [['install', daxInstall], ['typecheck', daxTypecheck]],
    cycle: ['install', 'typecheck'], metrics: ['create', 'exec', 'cycle'],
  },
};
