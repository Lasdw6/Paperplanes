#!/usr/bin/env node
import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { once } from "node:events";
import fs from "node:fs";
import http from "node:http";
import path from "node:path";
import { setTimeout as sleep } from "node:timers/promises";

// Run in a disposable root-owned mount and network namespace. See README.md.
const [runtime, apiFixture, work, assets, firecracker, jailer] = process.argv.slice(2);
assert.ok(jailer, "expected runtime, API test binary, disk directory, assets, Firecracker, and jailer");
const control = { port: 18081 };
const standalone = { port: 18080 };
const state = fs.mkdtempSync("/run/hosted-lease-");
const nodeSocket = path.join(state, "node.sock");
const proxySocket = path.join(state, "proxy.sock");
const nodeToken = "kvm-node";
const account = { account_id: "kvm-account", host_id: "kvm-host" };
const liveChildren = new Set();
const profiles = path.join(state, "profiles");
const sandboxDir = path.join(work, "disks");
let node;
let api;
let killBeforeLeaseReply;

fs.mkdirSync(profiles);
fs.mkdirSync(sandboxDir);
fs.mkdirSync(path.join(work, "node"));
fs.writeFileSync(path.join(state, "node.token"), nodeToken, { mode: 0o600 });
fs.writeFileSync(path.join(state, "enrollment.json"), JSON.stringify({
  ...account,
  data_origin: "https://kvm.example",
  trust_root_id: "kvm-root",
  profiles: { agent: { revision: "rev-1", lease: { default_seconds: 15, maximum_seconds: 120 } } },
}));
const profile = JSON.parse(fs.readFileSync("profiles/agent.json", "utf8"));
profile.start = { mode: "cold" };
profile.resources.memory_mb = 256;
fs.writeFileSync(path.join(profiles, "agent.json"), JSON.stringify(profile));

function launch(label, executable, args) {
  const fd = fs.openSync(path.join(work, label + ".log"), "a");
  const child = spawn(executable, args, {
    env: { ...process.env, PP_LEASE_KVM_DIR: state },
    stdio: ["ignore", fd, fd],
  });
  liveChildren.add(child);
  child.once("exit", () => liveChildren.delete(child));
  fs.closeSync(fd);
  return child;
}

function startNode() {
  fs.rmSync(nodeSocket, { force: true });
  return launch("node", "systemd-socket-activate", [
    `--listen=${nodeSocket}`, "--fdname=node", runtime, "node",
    "--assets", assets, "--state", path.join(work, "node"), "--sandbox-dir", sandboxDir,
    "--database-dir", state, "--token-file", path.join(state, "node.token"), "--profiles-dir", profiles,
    "--firecracker", firecracker, "--jailer", jailer, "--network-pool-size", "0",
    "--memory-reserve-mib", "128", "--disk-reserve-mib", "0",
  ]);
}

function startApi() {
  return launch("api", apiFixture, ["--ignored", "--exact", "serve_lifecycle_kvm", "--nocapture"]);
}

async function stop(child, signal = "SIGKILL") {
  if (child?.exitCode === null && child?.signalCode === null) {
    const exited = once(child, "exit");
    child.kill(signal);
    await exited;
  }
}

function request(address, method, endpoint, payload, bearer) {
  return new Promise((resolve, reject) => {
    const body = payload === undefined ? undefined : Buffer.from(JSON.stringify(payload));
    const headers = bearer ? { authorization: `Bearer ${bearer}` } : {};
    if (body) Object.assign(headers, { "content-type": "application/json", "content-length": body.length });
    const req = http.request({ host: "127.0.0.1", agent: false, ...address, method, path: endpoint, headers },
      async reply => {
        try {
          const chunks = [];
          for await (const chunk of reply) chunks.push(chunk);
          const buffer = Buffer.concat(chunks);
          resolve({ status: reply.statusCode, body: buffer.length ? JSON.parse(buffer) : undefined });
        } catch (error) {
          reject(error);
        }
      });
    req.on("error", reject);
    req.setTimeout(35_000, () => req.destroy(new Error("request timeout")));
    req.end(body);
  });
}

async function poll(read, accepts, message, timeout = 20_000) {
  const deadline = Date.now() + timeout;
  while (Date.now() < deadline) {
    let value;
    try {
      value = await read();
    } catch (error) {
      if (!["ECONNREFUSED", "ECONNRESET", "ENOENT"].includes(error.code)) throw error;
    }
    if (accepts(value)) return value;
    await sleep(40);
  }
  throw new Error(message);
}

async function waitForApi() {
  await poll(() => request(standalone, "GET", "/healthz"), reply => reply?.status === 200, "API did not start");
}

const proxy = http.createServer(async (incoming, outgoing) => {
  try {
    const chunks = [];
    for await (const chunk of incoming) chunks.push(chunk);
    const body = JSON.parse(Buffer.concat(chunks));
    const reply = await request({ socketPath: nodeSocket }, "POST", "/node", body, nodeToken);
    if (killBeforeLeaseReply && body.message.operation === "set_hosted_lease") {
      const child = killBeforeLeaseReply;
      killBeforeLeaseReply = undefined;
      assert.equal(reply.body?.message?.result, "lease_updated");
      assert.equal(reply.body.message.value, true, "lease update must be durable before fault injection");
      child.kill("SIGKILL");
      outgoing.destroy();
      return;
    }
    outgoing.writeHead(reply.status, { "content-type": "application/json", connection: "close" });
    outgoing.end(JSON.stringify(reply.body));
  } catch {
    outgoing.writeHead(502, { connection: "close" }).end();
  }
});

const budget = () => ({ deadline_ms: Date.now() + 25_000, remaining_ms: 25_000 });
const manage = (method, route, body, bearer = "kvm-lifecycle") =>
  request(control, method, "/hosted/v1" + route, body, bearer);
const create = (key, timeout_seconds) => ({
  attempt: { ...account, attempt_key: key, operation_id: key },
  profile_id: "agent", profile_revision: "rev-1", metadata: {}, budget: budget(), timeout_seconds,
});
const lookup = attempt => manage("POST", "/create-status", { attempt });
const get = target => manage("POST", "/sandboxes/get", { target });

async function diagnostics() {
  const reply = await request({ socketPath: nodeSocket }, "POST", "/node",
    { node_protocol_version: "v2", message: { operation: "diagnostics" } }, nodeToken);
  assert.equal(reply.status, 200);
  return reply.body.message.value;
}

function retained(target) {
  return JSON.parse(fs.readFileSync(path.join(sandboxDir, "retained", target.sandbox_id, "retain.json")));
}

function trackedInstances() {
  return diagnostics().then(reply => reply.instances.filter(vm => !vm.internal));
}

function networkCount() {
  return execFileSync("ip", ["netns", "list"], { encoding: "utf8" }).split("\n").filter(Boolean).length;
}

async function remove(target) {
  const payload = { target, budget: budget(), operation_id: target.sandbox_id, originating_key_id: "kvm-key" };
  assert.equal((await manage("POST", "/sandboxes/delete", payload)).status, 403);
  const reply = await manage("POST", "/sandboxes/delete", payload, "kvm-delete");
  assert.equal(reply.body.state, "absent");
  assert.deepEqual((await manage("POST", "/sandboxes/delete", payload, "kvm-delete")).body, reply.body);
}

async function restartedNode() {
  node = startNode();
  await poll(() => fs.existsSync(nodeSocket), Boolean, "node socket did not start");
}

try {
  proxy.listen(proxySocket);
  await once(proxy, "listening");
  await restartedNode();
  api = startApi();
  await waitForApi();

  const baseline = await diagnostics();
  const first = create("api-killed", 5);
  // Give the create to the runtime without reading its response. The node
  // should still arm the lease and exactly one reservation should be published.
  await new Promise(resolve => {
    const body = Buffer.from(JSON.stringify(first));
    const req = http.request({
      host: "127.0.0.1", port: control.port, path: "/hosted/v1/sandboxes", method: "POST",
      headers: { authorization: "Bearer kvm-lifecycle", "content-type": "application/json", "content-length": body.length },
    });
    req.on("error", () => {});
    req.end(body, () => setTimeout(() => { req.destroy(); resolve(); }, 25));
  });
  const ready = (await poll(() => lookup(first.attempt), reply => reply?.body?.state === "ready", "lost create did not reconcile")).body;
  const firstTarget = ready.sandbox.target;
  assert.equal((await manage("POST", "/sandboxes", first)).body.sandbox.target.sandbox_id, firstTarget.sandbox_id);
  const after = await diagnostics();
  assert.equal(after.instances.length, 1);
  assert.equal(networkCount(), 1);
  assert.equal(after.launch_credits.granted_mib - baseline.launch_credits.granted_mib, after.instances[0].disk_credit_mib);
  assert.equal((await manage("POST", "/sandboxes", create("capacity", 10))).body.reason, "capacity");

  await stop(api);
  const expiresAt = Date.parse(ready.sandbox.lease.expires_at);
  assert.ok(Date.now() < expiresAt);
  assert.equal((await trackedInstances()).length, 1);
  await sleep(Math.max(0, expiresAt - Date.now()));
  await poll(trackedInstances, machines => machines?.length === 0, "VM stayed active past the lease with the API killed", 2_000);
  await poll(() => fs.existsSync(path.join(sandboxDir, "retained", firstTarget.sandbox_id, "retain.json")),
    Boolean, "expired guest disk was not retained", 2_000);
  assert.equal(networkCount(), 0);
  assert.ok(retained(firstTarget).expired);
  const retired = await diagnostics();
  assert.equal(retired.launch_credits.granted_mib, after.launch_credits.granted_mib);
  api = startApi();
  await waitForApi();
  assert.equal((await get(firstTarget)).body.state, "expired");
  console.log("API killed: lease stopped the VM and released its network slot while retaining disk.");

  const second = create("node-offline", 4);
  const secondSandbox = (await manage("POST", "/sandboxes", second)).body.sandbox;
  assert.ok(secondSandbox, "the first expired VM released its admission slot");
  await remove(firstTarget);
  await stop(node);
  await sleep(Math.max(0, Date.parse(secondSandbox.lease.expires_at) - Date.now() + 100));
  await restartedNode();
  await diagnostics();
  await poll(() => get(secondSandbox.target), reply => reply?.body?.state === "expired", "startup did not reconcile the overdue lease");
  assert.ok(retained(secondSandbox.target).expired);
  assert.equal(networkCount(), 0);
  await remove(secondSandbox.target);
  console.log("Node restart after deadline: overdue guest was stopped and disk was retained until scoped deletion.");

  const liveSandbox = (await manage("POST", "/sandboxes", create("extension-api-restart", 6))).body.sandbox;
  const livePatch = {
    target: liveSandbox.target, budget: budget(), expected_revision: liveSandbox.revision,
    mutation_id: "live-extension", expires_at: new Date(Date.now() + 25_000).toISOString(),
    metadata: { renewed: "true" },
  };
  killBeforeLeaseReply = api;
  const apiExit = once(api, "exit", { signal: AbortSignal.timeout(10_000) });
  const lostAtApi = manage("PATCH", "/sandboxes", livePatch).catch(error => {
    if (error.code !== "ECONNRESET") throw error;
  });
  await apiExit;
  await lostAtApi;
  await sleep(Math.max(0, Date.parse(liveSandbox.lease.expires_at) - Date.now() + 100));
  assert.equal((await trackedInstances()).length, 1, "the durable extension kept compute past the original cutoff");
  api = startApi();
  await waitForApi();
  const recoveredLive = await manage("PATCH", "/sandboxes", { ...livePatch, budget: budget() });
  assert.equal(recoveredLive.body.state, "applied");
  assert.equal(Date.parse(recoveredLive.body.sandbox.lease.expires_at), Date.parse(livePatch.expires_at));
  assert.equal(recoveredLive.body.sandbox.revision, liveSandbox.revision + 1);
  assert.deepEqual(recoveredLive.body.sandbox.metadata, livePatch.metadata);
  await remove(liveSandbox.target);

  const thirdSandbox = (await manage("POST", "/sandboxes", create("extension-node-restart", 25))).body.sandbox;
  const expires_at = new Date(Date.now() + 50_000).toISOString();
  const extend = {
    target: thirdSandbox.target, budget: budget(), expected_revision: thirdSandbox.revision,
    mutation_id: "extend-before-lost-reply", expires_at, metadata: { renewed: "true" },
  };
  const [physical] = await trackedInstances();
  const cgroup = path.join("/sys/fs/cgroup/paperplanes-vms", physical.instance_id, "cgroup.procs");
  assert.ok(fs.readFileSync(cgroup, "utf8").trim(), "the original process is running");
  killBeforeLeaseReply = node;
  const nodeExit = once(node, "exit", { signal: AbortSignal.timeout(10_000) });
  const lost = manage("PATCH", "/sandboxes", extend);
  await nodeExit;
  await poll(() => fs.readFileSync(cgroup, "utf8").trim(), value => value === "",
    "hosted VM survived loss of the node", 2_000);
  await restartedNode();
  await lost;
  await diagnostics();
  const recovered = await manage("PATCH", "/sandboxes", { ...extend, budget: budget() });
  assert.equal(recovered.body.state, "rejected");
  assert.equal(recovered.body.reason, "invalid_state");
  const stopped = (await poll(() => get(thirdSandbox.target), reply => reply?.body?.state === "stopped",
    "node did not reconcile the stopped VM")).body;
  assert.equal(stopped.lease.expires_at, thirdSandbox.lease.expires_at);
  assert.deepEqual(stopped.metadata, thirdSandbox.metadata);
  assert.equal(retained(thirdSandbox.target).expired, false);
  await remove(thirdSandbox.target);
  console.log("Lost extension replies reconcile a live VM and reject an extension interrupted by early VM shutdown.");

  const v0 = await request(standalone, "POST", "/v0/sandboxes/create-and-exec",
    { sandbox: { profile_id: "agent" }, exec: { argv: ["/bin/true"] } }, "kvm-standalone");
  assert.equal(v0.status, 201);
  assert.equal(v0.body.exec.status, "completed");
  assert.equal(v0.body.exec.result.exit_code, 0);
  assert.equal((await request(standalone, "DELETE", `/v0/sandboxes/${v0.body.sandbox.id}`, undefined, "kvm-standalone")).status, 204);
  assert.deepEqual(await trackedInstances(), []);
  console.log("Standalone v0 create-and-exec and cleanup still work.");
} catch (error) {
  for (const name of ["api", "node"]) {
    const log = path.join(work, name + ".log");
    if (fs.existsSync(log)) process.stderr.write(fs.readFileSync(log, "utf8").split("\n").slice(-18).join("\n") + "\n");
  }
  throw error;
} finally {
  proxy.close();
  for (const child of [...liveChildren].reverse()) await stop(child, "SIGTERM");
}
