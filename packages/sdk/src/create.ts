import type { DpopKey } from './dpop.js';
import { PaperplanesError } from './errors.js';
import type { CreateSandbox } from './types.js';

export interface CreateHandleState {
  baseUrl: string;
  idempotencyKey: string;
  request: CreateSandbox;
  key?: DpopKey;
  operationId?: string;
}

/** The exact request and binding needed to resume a logical create. */
export class CreateHandle {
  readonly #state: Omit<CreateHandleState, 'request'>;
  readonly #request: string;

  constructor({ request, baseUrl, idempotencyKey, key, operationId }: CreateHandleState) {
    this.#state = { baseUrl, idempotencyKey, key, operationId };
    this.#request = JSON.stringify(request);
  }

  get baseUrl(): string { return this.#state.baseUrl; }
  get idempotencyKey(): string { return this.#state.idempotencyKey; }
  get request(): CreateSandbox { return JSON.parse(this.#request) as CreateSandbox; }
  get key(): DpopKey | undefined { return this.#state.key; }
  get operationId(): string | undefined { return this.#state.operationId; }

  /** Explicitly read the snapshot for persistence. Store it alongside the original signer. */
  snapshot(): CreateHandleState {
    return { ...this.#state, request: this.request };
  }
}

export class CreateRecoveryError extends PaperplanesError {
  readonly #handle: CreateHandle;

  constructor(handle: CreateHandle, error: PaperplanesError) {
    super(error.code, error.message, error.options);
    this.name = 'CreateRecoveryError';
    this.#handle = handle;
  }

  get handle(): CreateHandle {
    return this.#handle;
  }
}
