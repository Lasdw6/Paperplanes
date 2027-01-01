import type { DpopKey } from './dpop.js';
import { PaperplanesError } from './errors.js';
import type { CreateSandbox } from './types.js';

export function accountLocator(apiKey: string): string | undefined {
  return /^pp_live_([A-Za-z0-9_-]+)\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+$/.exec(apiKey)?.[1];
}

export const CREATE_REPLAY_WINDOW_MS = 24 * 60 * 60 * 1000;

export interface CreateHandleState {
  accountLocator: string;
  preparedAt: number;
  baseUrl: string;
  idempotencyKey: string;
  request: CreateSandbox;
  key?: DpopKey;
  operationId?: string;
  capacityWaitMs?: number;
  /** The operation definitively released the reservation due to exhausted capacity. */
  capacityReleased?: boolean;
}

/** The exact request and binding needed to resume a logical create. */
export class CreateHandle {
  readonly #state: Omit<CreateHandleState, 'request'>;
  readonly #request: string;

  constructor({
    request, baseUrl, accountLocator, preparedAt, idempotencyKey, key, operationId, capacityReleased, capacityWaitMs,
  }: CreateHandleState) {
    this.#state = { baseUrl, accountLocator, preparedAt, idempotencyKey, key, operationId, capacityReleased, capacityWaitMs };
    this.#request = JSON.stringify(request);
  }

  get baseUrl(): string { return this.#state.baseUrl; }
  get accountLocator(): string { return this.#state.accountLocator; }
  get preparedAt(): number { return this.#state.preparedAt; }
  get replayDeadline(): number { return this.preparedAt + CREATE_REPLAY_WINDOW_MS; }
  get idempotencyKey(): string { return this.#state.idempotencyKey; }
  get request(): CreateSandbox { return JSON.parse(this.#request) as CreateSandbox; }
  get key(): DpopKey | undefined { return this.#state.key; }
  get operationId(): string | undefined { return this.#state.operationId; }

  /** Explicitly read the snapshot for persistence. Store it alongside the original signer. */
  snapshot(): CreateHandleState {
    return { ...this.#state, request: this.request };
  }
}

// Track the evidence used by the CLI without changing the public error shape.
export const createRefusals = new WeakMap<CreateRecoveryError, 'post_refused' | 'no_effect'>();

export class CreateRecoveryError extends PaperplanesError {
  readonly #handle: CreateHandle;

  constructor(handle: CreateHandle, error: PaperplanesError) {
    super(error.code, error.message, error.options);
    this.name = 'CreateRecoveryError';
    this.#handle = handle;
  }

  get resourceId(): string | undefined { return this.options.resourceId; }

  get handle(): CreateHandle {
    return this.#handle;
  }
}
