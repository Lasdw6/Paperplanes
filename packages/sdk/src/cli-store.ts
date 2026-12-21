import { execFileSync } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import {
  closeSync, fsyncSync, lstatSync, mkdirSync, openSync, readFileSync, renameSync, unlinkSync, writeFileSync,
} from 'node:fs';
import { homedir } from 'node:os';
import { isAbsolute, join } from 'node:path';
import { accountLocator, type CreateHandleState } from './create.js';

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

function protectWindowsDirectory(dir: string): void {
  const system = join(process.env.SystemRoot ?? 'C:/Windows', 'System32');
  const user = execFileSync(join(system, 'whoami.exe'), ['/user', '/fo', 'csv', '/nh'], { encoding: 'utf8', windowsHide: true });
  const sid = /"((?:S-1)(?:-\d+)+)"/.exec(user)?.[1];
  if (!sid) throw new CliError('Unable to identify the Windows user for private storage');
  execFileSync(join(system, 'icacls.exe'), [dir, '/inheritance:r', '/grant:r', '*' + sid + ':(OI)(CI)F'],
    { stdio: 'pipe', windowsHide: true });
}

class Disk {
  constructor(readonly dir: string) {}

  #ensure(): void {
    mkdirSync(this.dir, { recursive: true, mode: 0o700 });
    checkPrivate(this.dir, true);
    if (process.platform === 'win32') protectWindowsDirectory(this.dir);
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
    const temporary = join(this.dir, '.' + randomUUID() + '.tmp');
    const file = openSync(temporary, 'wx', 0o600);
    try {
      try {
        writeFileSync(file, JSON.stringify(value, null, 2) + '\n');
        fsyncSync(file);
      } finally {
        closeSync(file);
      }
      renameSync(temporary, join(this.dir, name));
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
        typeof raw.idempotencyKey !== 'string' || !object(raw.request)) {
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

  removeBinding(id: string, baseUrl: string): void {
    const name = 'binding-' + id + '.json';
    if (!this.read(name)) return;
    this.change(() => {
      const raw = this.read(name);
      if (object(raw) && raw.schemaVersion === 1 && raw.baseUrl === baseUrl) this.remove(join(this.dir, name));
    });
  }
}
