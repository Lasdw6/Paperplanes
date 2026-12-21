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
}

export interface CleanupRecord {
  schemaVersion: 1;
  sandboxId: string;
  ownerPid: number;
}

function validPid(value: unknown): value is number {
  return typeof value === 'number' && Number.isSafeInteger(value) && value > 0 && value <= 2_147_483_647;
}

export class CliError extends Error {}

function missing(error: unknown): boolean {
  return (error as NodeJS.ErrnoException).code === 'ENOENT';
}

function checkPrivate(path: string, directory: boolean): void {
  const info = lstatSync(path);
  if ((directory ? !info.isDirectory() : !info.isFile()) || (process.platform !== 'win32' &&
      ((info.mode & 0o077) !== 0 || info.uid !== process.getuid?.()))) {
    throw new CliError('Expected a private ' + (directory ? 'directory at ' : 'file at ') + path);
  }
  if (!directory && process.platform === 'win32') windowsAcl(path);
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
    if ($write) {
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
    Check-Acl $env:PPR_ACL_DIRECTORY $true $true
    Check-Acl $env:PPR_ACL_FILE $true $false
} else {
    Check-Acl $env:PPR_ACL_FILE $false $false
}
`;

function windowsAcl(file: string, dir?: string): void {
  const shell = join(process.env.SystemRoot ?? 'C:/Windows', 'System32', 'WindowsPowerShell', 'v1.0', 'powershell.exe');
  try {
    execFileSync(shell, ['-NoProfile', '-NonInteractive', '-Command', aclScript], {
      env: { ...process.env, PPR_ACL_FILE: file, PPR_ACL_DIRECTORY: dir ?? '' },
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
    if (process.platform === 'win32') {
      try {
        checkPrivate(target, false);
      } catch (error) {
        if (!missing(error)) throw error;
      }
    }
    const temporary = join(this.dir, '.' + randomUUID() + '.tmp');
    const file = openSync(temporary, 'wx', 0o600);
    try {
      try {
        if (process.platform === 'win32') windowsAcl(temporary, this.dir);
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

  protected change(action: () => void): void {
    this.#ensure();
    const lock = join(this.dir, '.write-lock');
    let fd: number;
    try {
      fd = openSync(lock, 'wx', 0o600);
    } catch (error) {
      if ((error as NodeJS.ErrnoException).code === 'EEXIST') {
        throw new CliError('Configuration is busy. Retry after the other ppr process exits. If it crashed during a write, remove ' + lock);
      }
      throw error;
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

  config(): Config {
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
      const value = this.config();
      action(value);
      this.write('config.json', value);
    });
  }
}

export class State extends Disk {
  constructor(baseUrl: string, key: string) {
    const account = accountLocator(key) ?? key;
    const scope = createHash('sha256').update(JSON.stringify([baseUrl, account])).digest('hex');
    super(join(userDirectory('state'), scope));
  }

  pending(): PendingCreate | undefined {
    const raw = this.read('pending-create.json');
    if (raw === undefined) return;
    if (!object(raw) || raw.schemaVersion !== 1 || typeof raw.pem !== 'string' ||
        typeof raw.idempotencyKey !== 'string' || !object(raw.request) ||
        (raw.resourceId !== undefined && !validSandboxId(raw.resourceId)) ||
        (raw.cleanupPid !== undefined && !validPid(raw.cleanupPid))) {
      throw new CliError('Unreadable pending create. Use a compatible ppr version to recover it.');
    }
    return raw as unknown as PendingCreate;
  }

  begin(record: PendingCreate): void {
    this.change(() => {
      if (this.pending()) throw new CliError('A create is already pending. Run ppr create --resume.');
      this.write('pending-create.json', record);
    });
  }

  remember(record: PendingCreate): void {
    this.change(() => {
      if (this.pending()?.idempotencyKey === record.idempotencyKey) this.write('pending-create.json', record);
    });
  }

  finish(record: PendingCreate, binding: SavedBinding): void {
    this.change(() => {
      if (this.pending()?.idempotencyKey !== record.idempotencyKey) return;
      if (record.cleanupPid) {
        const cleanup: CleanupRecord = { schemaVersion: 1, sandboxId: binding.id, ownerPid: record.cleanupPid };
        this.write('cleanup-' + binding.id + '.json', cleanup);
      }
      this.write('binding-' + binding.id + '.json', binding);
      this.remove(join(this.dir, 'pending-create.json'));
    });
  }

  forget(idempotencyKey: string): void {
    this.change(() => {
      if (this.pending()?.idempotencyKey === idempotencyKey) this.remove(join(this.dir, 'pending-create.json'));
    });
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
    let names: string[];
    try {
      checkPrivate(this.dir, true);
      names = readdirSync(this.dir);
    } catch (error) {
      if (missing(error)) return [];
      throw error;
    }
    return names.filter(name => /^cleanup-[0-9a-f-]+\.json$/.test(name)).flatMap(name => {
      const raw = this.read(name);
      if (raw === undefined) return [];
      if (!object(raw) || raw.schemaVersion !== 1 || !validSandboxId(raw.sandboxId) ||
          name !== 'cleanup-' + raw.sandboxId + '.json' || !validPid(raw.ownerPid)) {
        throw new CliError('Unreadable run cleanup record. Use a compatible ppr version to recover it.');
      }
      return [raw as unknown as CleanupRecord];
    });
  }

  confirmDeleted(id: string, baseUrl: string): void {
    const bindingName = 'binding-' + id + '.json';
    const cleanupName = 'cleanup-' + id + '.json';
    if (this.pending()?.resourceId !== id && !this.read(cleanupName) && !this.read(bindingName)) return;
    this.change(() => {
      const binding = this.read(bindingName);
      if (object(binding) && binding.schemaVersion === 1 && binding.baseUrl === baseUrl) {
        this.remove(join(this.dir, bindingName));
      }
      const cleanup = this.read(cleanupName);
      if (object(cleanup) && cleanup.schemaVersion === 1 && cleanup.sandboxId === id) {
        this.remove(join(this.dir, cleanupName));
      }
      const pending = this.pending();
      if (pending?.baseUrl === baseUrl && pending.resourceId === id) {
        this.remove(join(this.dir, 'pending-create.json'));
      }
    });
  }
}
