export const CONTROL_ERROR_CODES = [
  'invalid_request', 'invalid_cursor', 'invalid_api_key', 'scope_required', 'policy_denied',
  'not_found', 'idempotency_conflict', 'invalid_state', 'sandbox_gone', 'revision_mismatch',
  'rate_limited', 'internal_error', 'service_unavailable', 'deadline_exceeded',
  'invalid_dpop_proof', 'use_dpop_nonce', 'create_no_effect', 'capacity_exhausted',
  'no_eligible_host', 'host_unreachable', 'account_quota_exceeded',
] as const;

export const DATA_ERROR_CODES = [
  'invalid_request', 'invalid_token', 'invalid_dpop_proof', 'use_dpop_nonce',
  'insufficient_scope', 'grant_revoked', 'not_found', 'lease_expired', 'result_unavailable',
  'guest_busy', 'guest_queue_full', 'guest_queue_timeout', 'sandbox_moved',
  'sandbox_in_use', 'sleep_unavailable', 'conflict', 'backup_unavailable',
] as const;

export type ControlErrorCode = typeof CONTROL_ERROR_CODES[number];
export type DataErrorCode = typeof DATA_ERROR_CODES[number];
export type ErrorCode = ControlErrorCode | DataErrorCode | 'unexpected_response' | 'transport_error'
  | 'create_replay_expired' | 'create_account_mismatch' | 'outcome_unknown';
export type Redactions = readonly (string | undefined)[];
export type Plane = 'control' | 'data';

const messages: Record<ControlErrorCode | DataErrorCode | 'unexpected_response', string> = {
  invalid_request: 'Paperplanes rejected the request',
  invalid_cursor: 'Paperplanes rejected the pagination cursor',
  invalid_api_key: 'Paperplanes rejected the account API key',
  scope_required: 'The account API key lacks a required scope',
  policy_denied: 'Paperplanes policy denied the operation',
  not_found: 'The Paperplanes resource is unavailable to this caller',
  idempotency_conflict: 'The idempotency key belongs to a different create request',
  invalid_state: 'The sandbox state does not allow this operation',
  sandbox_gone: 'The sandbox no longer accepts this operation',
  revision_mismatch: 'The sandbox revision changed. Read the current ETag',
  rate_limited: 'Paperplanes rate limited the request',
  internal_error: 'Paperplanes encountered an internal error',
  service_unavailable: 'The Paperplanes service is unavailable',
  deadline_exceeded: 'The Paperplanes operation exceeded its deadline',
  invalid_dpop_proof: 'Paperplanes rejected the DPoP proof',
  use_dpop_nonce: 'Paperplanes requires a fresh DPoP proof with a nonce',
  create_no_effect: 'The create attempt had no effect',
  capacity_exhausted: 'The runtime fleet has insufficient capacity',
  no_eligible_host: 'No runtime host matches the requested placement',
  host_unreachable: 'Paperplanes could not reach the runtime host',
  account_quota_exceeded: 'The Paperplanes account quota is exhausted',
  invalid_token: 'The runtime rejected the access token',
  insufficient_scope: 'The runtime credential lacks the required scope',
  grant_revoked: 'The runtime revoked the continuation grant',
  lease_expired: 'The sandbox lease has expired',
  result_unavailable: 'The runtime could not return a guest result',
  guest_busy: 'The sandbox guest operation limit reached',
  guest_queue_full: 'The guest operation queue is full',
  guest_queue_timeout: 'The guest operation worker wait expired',
  sandbox_moved: 'The sandbox has moved to another placement',
  sandbox_in_use: 'The sandbox is in use and stayed awake. Try again when its work is done',
  sleep_unavailable: 'Sleep is off for this sandbox or not possible on its server',
  conflict: 'The state of the sandbox does not allow this operation',
  backup_unavailable: 'The backup storage of the sandbox did not answer. Try again later',
  unexpected_response: 'Paperplanes returned an unexpected error response',
};

const quotas = ['active_slots', 'cpu_millis', 'memory_bytes', 'retained_disk_bytes'] as const;
type Quota = typeof quotas[number];

export type ErrorDetails = { scope: 'fleet' } | { scope: 'account'; quota: Quota };
export type TransportDiagnostic = 'aborted' | 'timeout' | 'connection' | 'tls' | 'unknown';

export interface ErrorDetail {
  code: ControlErrorCode | DataErrorCode | 'unexpected_response';
  message: string;
  request_id?: string;
  details?: ErrorDetails;
}

export class PaperplanesError extends Error {
  reconnectError?: PaperplanesError;

  constructor(
    readonly code: ErrorCode,
    message: string,
    readonly options: {
      plane: Plane;
      status?: number;
      requestId?: string;
      details?: ErrorDetails;
      operationId?: string;
      retryAfterMs?: number;
      transport?: TransportDiagnostic;
      runtimeOrigin?: string;
      resourceId?: string;
    },
  ) {
    super(message);
    this.name = 'PaperplanesError';
  }
}

export class OutcomeUnknownError extends PaperplanesError {
  constructor(
    readonly operation: 'exec' | 'uploadFile',
    failure: PaperplanesError,
    reconnectError?: PaperplanesError,
  ) {
    const reconnect = reconnectError ? ` The reconnect attempt failed. ${reconnectError.message}` : '';
    super(failure.code === 'transport_error' ? failure.code : 'outcome_unknown', `The outcome of ${operation} is unknown. Check the sandbox before trying again.${reconnect}`, {
      ...failure.options, runtimeOrigin: reconnectError?.options.runtimeOrigin ?? failure.options.runtimeOrigin,
    });
    this.name = 'OutcomeUnknownError';
    this.reconnectError = reconnectError;
  }
}

/** @internal A control reply named a placement the client cannot accept. */
export class RefusedMoveError extends PaperplanesError {}

/** @internal The transport established that no HTTP request bytes were sent. */
export class RequestNotSentError extends PaperplanesError {}

function record(value: unknown): Record<string, unknown> {
  return typeof value === 'object' && value !== null ? value as Record<string, unknown> : {};
}

function validDiagnosticId(value: unknown, prefix: 'op' | 'req'): value is string {
  return typeof value === 'string' && /^(op|req)_[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/.exec(value)?.[1] === prefix;
}

export function safeErrorId(value: unknown, prefix: 'op' | 'req', redactions: Redactions): value is string {
  return validDiagnosticId(value, prefix) && !/pp_(?:live|test)_|eyJ[A-Za-z0-9_-]+\./i.test(value) &&
    !redactions.some(secret => secret && value.toLowerCase().includes(secret.toLowerCase()));
}

export function decodeError(plane: Plane, value: unknown, redactions: Redactions = []): ErrorDetail {
  const detail = record(value);
  const codes: readonly string[] = plane === 'control' ? CONTROL_ERROR_CODES : DATA_ERROR_CODES;
  const code = typeof detail.code === 'string' && codes.includes(detail.code)
    ? detail.code as ErrorDetail['code'] : 'unexpected_response';
  const { scope, quota } = record(detail.details);
  const result: ErrorDetail = { code, message: messages[code] };
  if (plane === 'control' && code !== 'unexpected_response' && safeErrorId(detail.request_id, 'req', redactions)) {
    result.request_id = detail.request_id;
  }
  if (code === 'account_quota_exceeded' && scope === 'account' && quotas.includes(quota as Quota)) {
    result.details = { scope, quota: quota as Quota };
  }
  if ((code === 'capacity_exhausted' || code === 'no_eligible_host' || code === 'host_unreachable') && scope === 'fleet') {
    result.details = { scope };
  }
  return result;
}

export function diagnostic(reason: unknown): TransportDiagnostic {
  const error = record(reason);
  const cause = record(error.cause);
  const code = cause.code ?? error.code;
  if (error.name === 'TimeoutError' || code === 'ETIMEDOUT' || code === 'UND_ERR_CONNECT_TIMEOUT') return 'timeout';
  if (error.name === 'AbortError' || code === 'ABORT_ERR' || code === 'UND_ERR_ABORTED') return 'aborted';
  if (typeof code !== 'string') return 'unknown';
  if (['DEPTH_ZERO_SELF_SIGNED_CERT', 'SELF_SIGNED_CERT_IN_CHAIN', 'UNABLE_TO_VERIFY_LEAF_SIGNATURE',
    'UNABLE_TO_GET_ISSUER_CERT_LOCALLY', 'ERR_TLS_CERT_ALTNAME_INVALID', 'CERT_HAS_EXPIRED'].includes(code)) return 'tls';
  if (['ECONNREFUSED', 'ECONNRESET', 'ENOTFOUND', 'EAI_AGAIN', 'UND_ERR_SOCKET',
    'EHOSTUNREACH', 'ENETUNREACH', 'EPIPE', 'ConnectionRefused', 'ConnectionClosed', 'FailedToOpenSocket'].includes(code)) return 'connection';
  return 'unknown';
}
