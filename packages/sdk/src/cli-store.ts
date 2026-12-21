import { execFileSync } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import {
  closeSync, fsyncSync, lstatSync, mkdirSync, openSync, readFileSync, readdirSync, renameSync, unlinkSync, writeFileSync,
} from 'node:fs';
import { homedir } from 'node:os';
import { isAbsolute, join } from 'node:path';
import { accountLocator, type CreateHandleState } from './create.js';
import { validSandboxId } from './runtime.js';

export interface Pins {
  [origin: string]: { ca?: string };
}

export interface Config {
  [field: string]: unknown;
  schemaVersion: 1;
  apiKey?: string;
  deleteKey?: string;
  baseUrl?: string;
  pins: Pins;
}

export interface SavedBinding {
  schemaVersion: 1;
  baseUrl: string;
  id: string;
  origin: string;
  grantId: string;
  pem: string;
}

export interface PendingCreate extends Omit<CreateHandleState, 'key'> {
  schemaVersion: 1;
  pem: string;
  cleanupPid?: number;
  ownerPid?: number;
  ownerSince?: number;
}

export interface CleanupRecord {
  schemaVersion: 1;
  sandboxId: string;
  ownerPid: number;
  ownerSince?: number;
  recordId?: string;
}

function validPid(value: unknown): value is number {
  return typeof value === 'number' && Number.isSafeInteger(value) && value > 0 && value <= 2_147_483_647;
}

export class CliError extends Error {}

function pidExists(pid: number): boolean {
  try {
    process.kill(pid, 0);
    return true;
  } catch (error) {
    return (error as NodeJS.ErrnoException).code !== 'ESRCH';
  }
}

export function isActive(pid: number | undefined, recordedAt?: number): boolean {
  if (!pid) return false;
  if (pid === process.pid) return true;
  if (!pidExists(pid)) return false;
  if (recordedAt === undefined) return true;
  try {
    const options = { encoding: 'utf8', windowsHide: true, timeout: 2_000 } as const;
    const start = process.platform === 'win32'
      ? Number(execFileSync(windowsShell(), ['-NoProfile', '-NonInteractive', '-Command',
        '([DateTimeOffset][Diagnostics.Process]::GetProcessById([int]$env:PPR_OWNER_PID).StartTime).ToUnixTimeMilliseconds()'],
        { ...options, env: { ...process.env, PPR_OWNER_PID: String(pid) }, stdio: ['ignore', 'pipe', 'ignore'] }).trim())
      : Date.parse(execFileSync('ps', ['-p', String(pid), '-o', 'lstart='],
        { ...options, env: { ...process.env, LC_ALL: 'C' }, stdio: ['ignore', 'pipe', 'ignore'] }).trim());
    if (Number.isFinite(start) && start > 0) return start <= recordedAt;
  } catch {
    // The process may have exited during inspection.
  }
  return pidExists(pid);
}

export function pendingId(record: Pick<CreateHandleState, 'idempotencyKey'>): string {
  return createHash('sha256').update(record.idempotencyKey).digest('hex');
}

const recordId = /^[0-9a-f]{64}$/;
const lockWait = new Int32Array(new SharedArrayBuffer(4));

function statTime(dir: string, name: string): number | undefined {
  try {
    return lstatSync(join(dir, name)).mtimeMs;
  } catch (error) {
    if (!missing(error)) throw error;
  }
}

function missing(error: unknown): boolean {
  return (error as NodeJS.ErrnoException).code === 'ENOENT';
}

function checkPrivate(path: string, directory: boolean, verifyAcl = true): void {
  const info = lstatSync(path);
  if ((directory ? !info.isDirectory() : !info.isFile()) || (process.platform !== 'win32' &&
      ((info.mode & 0o077) !== 0 || info.uid !== process.getuid?.()))) {
    throw new CliError('Expected a private ' + (directory ? 'directory at ' : 'file at ') + path);
  }
  if (!directory && verifyAcl && process.platform === 'win32') windowsAcl(path);
}

function privateJson(path: string): unknown {
  try {
    checkPrivate(path, false);
    return JSON.parse(readFileSync(path, 'utf8'));
  } catch (error) {
    if (missing(error)) return undefined;
    if (error instanceof SyntaxError) throw new CliError('Invalid JSON in ' + path);
    throw error;
  }
}

function object(raw: unknown): raw is Record<string, unknown> {
  return typeof raw === 'object' && raw !== null && !Array.isArray(raw);
}

function userDirectory(kind: 'config' | 'state'): string {
  const home = homedir();
  const windows = process.platform === 'win32';
  const mac = process.platform === 'darwin';
  const state = kind === 'state';
  const standard = windows ? join(home, 'AppData', state ? 'Local' : 'Roaming')
    : mac ? join(home, 'Library', 'Application Support') : state ? join(home, '.local', 'state') : join(home, '.config');
  const override = windows ? (state ? process.env.LOCALAPPDATA : process.env.APPDATA)
    : (state ? process.env.XDG_STATE_HOME : process.env.XDG_CONFIG_HOME);
  const parent = override && isAbsolute(override) ? override : standard;
  return join(parent, state ? 'paperplanes-state' : 'paperplanes');
}

// Pass paths as environment data to a fixed script. Use SIDs so ACL behavior
// is independent of localized account names and PowerShell output.
const aclScript = `
$ErrorActionPreference = 'Stop'
$identity = [Security.Principal.WindowsIdentity]::GetCurrent().User
$sidType = [Security.Principal.SecurityIdentifier]
function Check-Acl([string] $path, [bool] $write, [bool] $directory) {
    $type = if ($directory) { [IO.Directory] } else { [IO.File] }
    $acl = $type::GetAccessControl($path)
    $rules = @($acl.GetAccessRules($true, $true, $sidType))
    $privateDir = $directory -and $acl.AreAccessRulesProtected -and $acl.GetOwner($sidType) -eq $identity -and
        $rules.Count -eq 1 -and $rules[0].IdentityReference -eq $identity -and
        $rules[0].AccessControlType -eq 'Allow' -and $rules[0].FileSystemRights -eq 'FullControl' -and
        $rules[0].InheritanceFlags -eq 'ContainerInherit, ObjectInherit'
    if ($write -and !$privateDir) {
        if ($acl.GetOwner($sidType) -ne $identity) { $acl.SetOwner($identity) }
        $acl.SetAccessRuleProtection($true, $false)
        foreach ($rule in $acl.GetAccessRules($true, $false, $sidType)) {
            $acl.RemoveAccessRuleSpecific($rule)
        }
        $inherit = if ($directory) { 'ContainerInherit, ObjectInherit' } else { 'None' }
        $rule = [Security.AccessControl.FileSystemAccessRule]::new(
            $identity, 'FullControl', $inherit, 'None', 'Allow')
        $acl.AddAccessRule($rule)
        $type::SetAccessControl($path, $acl)
        $acl = $type::GetAccessControl($path)
    }
    $allowed = @($acl.GetAccessRules($true, $true, $sidType) |
        Where-Object AccessControlType -eq 'Allow')
    if ($acl.GetOwner($sidType) -ne $identity) { throw 'PprAclOwner' }
    if (($write -and !$acl.AreAccessRulesProtected) -or !$allowed.Count -or
        @($allowed | Where-Object IdentityReference -ne $identity).Count) {
        throw 'PprAclAccess'
    }
}
if ($env:PPR_ACL_DIRECTORY) {
    if ($env:PPR_ACL_TARGET) { Check-Acl $env:PPR_ACL_TARGET $false $false }
    Check-Acl $env:PPR_ACL_DIRECTORY $true $true
    Check-Acl $env:PPR_ACL_FILE $true $false
} else {
    Check-Acl $env:PPR_ACL_FILE $false $false
}
`;

function windowsShell(): string {
  return join(process.env.SystemRoot ?? 'C:/Windows', 'System32', 'WindowsPowerShell', 'v1.0', 'powershell.exe');
}

function windowsAcl(file: string, dir?: string, target?: string): void {
  try {
    execFileSync(windowsShell(), ['-NoProfile', '-NonInteractive', '-Command', aclScript], {
      env: { ...process.env, PPR_ACL_FILE: file, PPR_ACL_DIRECTORY: dir ?? '', PPR_ACL_TARGET: target ?? '' },
      stdio: 'pipe',
      windowsHide: true,
    });
  } catch (error) {
    const report = String((error as { stderr?: Buffer }).stderr ?? '');
    const reason = report.includes('PprAclOwner') ? ' (unexpected owner)'
      : report.includes('PprAclAccess') ? ' (unexpected access rules)' : '';
    throw new CliError('Expected owner-only Windows permissions at ' + file + reason);
  }
}

class Disk {
  constructor(readonly dir: string) {}

  #ensure(): void {
    mkdirSync(this.dir, { recursive: true, mode: 0o700 });
    checkPrivate(this.dir, true);
  }

  protected read(name: string): unknown {
    try {
      checkPrivate(this.dir, true);
    } catch (error) {
      if (missing(error)) return undefined;
      throw error;
    }
    return privateJson(join(this.dir, name));
  }

  protected write(name: string, value: unknown): void {
    const target = join(this.dir, name);
    let existing: string | undefined;
    if (process.platform === 'win32') {
      try {
        checkPrivate(target, false, false);
        existing = target;
      } catch (error) {
        if (!missing(error)) throw error;
      }
    }
    const temporary = join(this.dir, '.' + randomUUID() + '.tmp');
    const file = openSync(temporary, 'wx', 0o600);
    try {
      try {
        if (process.platform === 'win32') windowsAcl(temporary, this.dir, existing);
        writeFileSync(file, JSON.stringify(value, null, 2) + '\n');
        fsyncSync(file);
      } finally {
        closeSync(file);
      }
      renameSync(temporary, target);
      if (process.platform !== 'win32') {
        const directory = openSync(this.dir, 'r');
        try {
          fsyncSync(directory);
        } finally {
          closeSync(directory);
        }
      }
    } finally {
      this.remove(temporary);
    }
  }

  protected remove(path: string): void {
    try {
      unlinkSync(path);
    } catch (error) {
      if (!missing(error)) throw error;
    }
  }

  protected names(): string[] {
    try {
      checkPrivate(this.dir, true);
      return readdirSync(this.dir);
    } catch (error) {
      if (missing(error)) return [];
      throw error;
    }
  }

  protected change(action: () => void, key?: string): void {
    this.#ensure();
    const lock = join(this.dir, key ? '.write-' + key + '.lock' : '.write-lock');
    let fd: number;
    const deadline = performance.now() + 5_000;
    for (;;) {
      try {
        fd = openSync(lock, 'wx', 0o600);
        break;
      } catch (error) {
        if ((error as NodeJS.ErrnoException).code !== 'EEXIST') throw error;
        if (performance.now() >= deadline) {
          throw new CliError('Configuration is busy. Retry after the other ppr process exits. If it crashed during a write, remove ' + lock);
        }
        // SDK create progress callbacks are synchronous so the record is on
        // disk before the next request. Only wait while a file mutation holds the lock.
        Atomics.wait(lockWait, 0, 0, 25);
      }
    }
    try {
      action();
    } finally {
      closeSync(fd);
      unlinkSync(lock);
    }
  }
}

export class Store extends Disk {
  constructor() { super(userDirectory('config')); }

  #cached?: Config;

  config(): Config {
    return this.#cached ??= this.#load();
  }

  #load(): Config {
    const raw = this.read('config.json');
    if (raw === undefined) return { schemaVersion: 1, pins: {} };
    if (!object(raw)) throw new CliError('Invalid ppr configuration');
    if (typeof raw.schemaVersion === 'number' && raw.schemaVersion > 1) {
      throw new CliError('Configuration was written by a newer ppr. Upgrade ppr to read it.');
    }
    // Version zero was the same record without a required pins map.
    if (![undefined, 0, 1].includes(raw.schemaVersion as number) ||
        (raw.schemaVersion === 1 && !object(raw.pins)) ||
        ['apiKey', 'deleteKey', 'baseUrl'].some(field => raw[field] !== undefined && typeof raw[field] !== 'string')) {
      throw new CliError('Invalid ppr configuration');
    }
    const pins = raw.pins ?? {};
    if (!object(pins) || Object.values(pins).some(pin => !object(pin) ||
        (pin.ca !== undefined && typeof pin.ca !== 'string'))) {
      throw new CliError('Invalid runtime pins in ppr configuration');
    }
    return { ...raw, schemaVersion: 1, pins: pins as Pins };
  }

  update(action: (value: Config) => void): void {
    this.change(() => {
      // Reload under the lock to preserve another command's updates.
      const value = this.#load();
      action(value);
      this.write('config.json', value);
      this.#cached = value;
    });
  }
}

export class State extends Disk {
  constructor(baseUrl: string, key: string) {
    const account = accountLocator(key) ?? key;
    const scope = createHash('sha256').update(JSON.stringify([baseUrl, account])).digest('hex');
    super(join(userDirectory('state'), scope));
  }

  #readPending(name: string): PendingCreate | undefined {
    const raw = this.read(name);
    if (raw === undefined) return;
    if (!object(raw) || raw.schemaVersion !== 1 || typeof raw.pem !== 'string' ||
        typeof raw.idempotencyKey !== 'string' || !object(raw.request) ||
        (raw.resourceId !== undefined && !validSandboxId(raw.resourceId)) ||
        (raw.cleanupPid !== undefined && !validPid(raw.cleanupPid)) ||
        (raw.ownerPid !== undefined && !validPid(raw.ownerPid)) ||
        (raw.ownerSince !== undefined && !Number.isFinite(raw.ownerSince))) {
      throw new CliError('Unreadable pending create. Use a compatible ppr version to recover it.');
    }
    const record = { ...raw, ownerSince: raw.ownerSince ?? statTime(this.dir, name) } as unknown as PendingCreate;
    if (name !== 'pending-create.json' && name !== this.#pendingName(pendingId(record))) {
      throw new CliError('Pending create ID does not match its file name');
    }
    return record;
  }

  #pendingName(id: string): string {
    if (!recordId.test(id)) throw new CliError('Expected a pending create ID from ppr create --pending');
    return 'pending-' + id + '.json';
  }

  #pendingEntry(id: string): { name: string; record: PendingCreate } | undefined {
    const name = this.#pendingName(id);
    const record = this.#readPending(name);
    if (record) return { name, record };
    const legacy = this.#readPending('pending-create.json');
    if (legacy && pendingId(legacy) === id) return { name: 'pending-create.json', record: legacy };
  }

  pendingRecords(): PendingCreate[] {
    return this.names().filter(name => /^pending-(create|[0-9a-f]{64})\.json$/.test(name))
      .flatMap(name => {
        const record = this.#readPending(name);
        return record ? [record] : [];
      });
  }

  begin(record: PendingCreate): void {
    const id = pendingId(record);
    this.change(() => {
      const name = this.#pendingName(id);
      if (this.#readPending(name)) throw new CliError('This create is already pending');
      this.write(name, record);
    }, id);
  }

  claim(id: string): PendingCreate {
    let claimed: PendingCreate | undefined;
    this.change(() => {
      const entry = this.#pendingEntry(id);
      if (!entry) throw new CliError('No pending create with that ID');
      const pid = entry.record.ownerPid ?? entry.record.cleanupPid;
      if (pid === process.pid) {
        claimed = entry.record;
        return;
      }
      if (isActive(pid, entry.record.ownerSince)) throw new CliError('That create is still active');
      claimed = {
        ...entry.record, ownerPid: process.pid, ownerSince: Date.now(),
        ...(entry.record.cleanupPid ? { cleanupPid: process.pid } : {}),
      };
      this.write(entry.name, claimed);
    }, id);
    return claimed!;
  }

  remember(record: PendingCreate): void {
    const id = pendingId(record);
    this.change(() => {
      const entry = this.#pendingEntry(id);
      if (!entry) throw new CliError('The pending create record is missing');
      this.write(entry.name, record);
    }, id);
  }

  finish(record: PendingCreate, binding: SavedBinding): void {
    const id = pendingId(record);
    this.change(() => {
      const entry = this.#pendingEntry(id);
      if (!entry) throw new CliError('The pending create record is missing');
      if (record.cleanupPid) {
        const cleanup: CleanupRecord = {
          schemaVersion: 1, sandboxId: binding.id, ownerPid: record.cleanupPid, ownerSince: record.ownerSince, recordId: id,
        };
        this.write('cleanup-' + binding.id + '.json', cleanup);
      }
      this.write('binding-' + binding.id + '.json', binding);
      this.remove(join(this.dir, entry.name));
    }, id);
  }

  forget(id: string, inactive = false): boolean {
    let forgotten = false;
    this.change(() => {
      const entry = this.#pendingEntry(id);
      if (!entry) return;
      if (inactive && isActive(entry.record.ownerPid ?? entry.record.cleanupPid, entry.record.ownerSince)) {
        throw new CliError('That create is still active');
      }
      if (inactive && entry.record.cleanupPid && entry.record.resourceId) {
        const name = 'cleanup-' + entry.record.resourceId + '.json';
        const cleanup = this.read(name);
        if (object(cleanup) && cleanup.recordId === id) this.remove(join(this.dir, name));
      }
      this.remove(join(this.dir, entry.name));
      forgotten = true;
    }, id);
    return forgotten;
  }

  binding(id: string): SavedBinding {
    const raw = this.read('binding-' + id + '.json');
    if (!object(raw) || raw.schemaVersion !== 1 || raw.id !== id ||
        ['baseUrl', 'origin', 'grantId', 'pem'].some(field => typeof raw[field] !== 'string')) {
      throw new CliError('No usable local runtime binding for ' + id + '. Use the original binding from the process that created it.');
    }
    return raw as unknown as SavedBinding;
  }

  cleanupRecords(): CleanupRecord[] {
    return this.names().filter(name => /^cleanup-[0-9a-f-]+\.json$/.test(name)).flatMap(name => {
      const raw = this.read(name);
      if (raw === undefined) return [];
      if (!object(raw) || raw.schemaVersion !== 1 || !validSandboxId(raw.sandboxId) ||
          name !== 'cleanup-' + raw.sandboxId + '.json' || !validPid(raw.ownerPid) ||
          (raw.recordId !== undefined && (typeof raw.recordId !== 'string' || !recordId.test(raw.recordId))) ||
          (raw.ownerSince !== undefined && !Number.isFinite(raw.ownerSince))) {
        throw new CliError('Unreadable run cleanup record. Use a compatible ppr version to recover it.');
      }
      return [{ ...raw, ownerSince: raw.ownerSince ?? statTime(this.dir, name) } as unknown as CleanupRecord];
    });
  }

  forgetCleanup(record: CleanupRecord): void {
    this.change(() => {
      const name = 'cleanup-' + record.sandboxId + '.json';
      const raw = this.read(name);
      if (!object(raw) || raw.schemaVersion !== 1) return;
      if (validPid(raw.ownerPid) && isActive(raw.ownerPid, record.ownerSince)) throw new CliError('That run is still active');
      this.remove(join(this.dir, name));
    }, record.recordId ?? record.sandboxId);
  }

  confirmDeleted(id: string, baseUrl: string, createId?: string): void {
    const bindingName = 'binding-' + id + '.json';
    const cleanupName = 'cleanup-' + id + '.json';
    const record = createId ? undefined : this.read(cleanupName);
    const activeId = createId ?? (object(record) && typeof record.recordId === 'string' && recordId.test(record.recordId)
      ? record.recordId : this.pendingRecords().filter(item => item.resourceId === id).map(pendingId)[0]);
    this.change(() => {
      const binding = this.read(bindingName);
      if (object(binding) && binding.schemaVersion === 1 && binding.baseUrl === baseUrl) {
        this.remove(join(this.dir, bindingName));
      }
      const cleanup = this.read(cleanupName);
      if (object(cleanup) && cleanup.schemaVersion === 1 && cleanup.sandboxId === id) {
        this.remove(join(this.dir, cleanupName));
      }
      const entry = activeId ? this.#pendingEntry(activeId) : undefined;
      if (entry?.record.baseUrl === baseUrl && entry.record.resourceId === id) this.remove(join(this.dir, entry.name));
    }, activeId ?? id);
  }
}
