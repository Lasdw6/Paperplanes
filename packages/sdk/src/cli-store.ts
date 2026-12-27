import { execFileSync } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import {
  closeSync, fsyncSync, lstatSync, mkdirSync, openSync, readFileSync, renameSync, unlinkSync, writeFileSync,
} from 'node:fs';
import { homedir } from 'node:os';
import { isAbsolute, join } from 'node:path';
import { accountLocator } from './create.js';
import { validGeneration } from './runtime.js';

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
  generation?: number;
  pem: string;
}

export class CliError extends Error {}

const lockWait = new Int32Array(new SharedArrayBuffer(4));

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
    this.#ensure();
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

  protected change(action: () => void): void {
    this.#ensure();
    const lock = join(this.dir, '.write-lock');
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

  saveBinding(binding: SavedBinding): void {
    this.write('binding-' + binding.id + '.json', binding);
  }

  binding(id: string): SavedBinding {
    const raw = this.read('binding-' + id + '.json');
    if (!object(raw) || raw.schemaVersion !== 1 || raw.id !== id ||
        ['baseUrl', 'origin', 'grantId', 'pem'].some(field => typeof raw[field] !== 'string') ||
        ('generation' in raw && !validGeneration(raw.generation))) {
      throw new CliError('No usable local runtime binding for ' + id + '. Use the original binding from the process that created it.');
    }
    return raw as unknown as SavedBinding;
  }

  removeBinding(id: string, baseUrl: string): void {
    const name = 'binding-' + id + '.json';
    const binding = this.read(name);
    if (object(binding) && binding.schemaVersion === 1 && binding.baseUrl === baseUrl) {
      this.remove(join(this.dir, name));
    }
  }
}
