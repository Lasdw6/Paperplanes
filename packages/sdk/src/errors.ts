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
] as const;

export type ControlErrorCode = typeof CONTROL_ERROR_CODES[number];
export type DataErrorCode = typeof DATA_ERROR_CODES[number];
export type ErrorCode = ControlErrorCode | DataErrorCode | 'unexpected_response' | 'transport_error';

export type ErrorDetails =
  | { scope: 'fleet'; profile_id?: string; region?: string }
  | { scope: 'account'; quota: 'active_slots' | 'cpu_millis' | 'memory_bytes' | 'retained_disk_bytes' };

export interface ErrorDetail {
  code: ControlErrorCode;
  message: string;
  request_id: string;
  details?: ErrorDetails;
}

export class PaperplanesError extends Error {
  constructor(
    readonly code: ErrorCode,
    message: string,
    readonly options: {
      plane: 'control' | 'data';
      status?: number;
      requestId?: string;
      details?: ErrorDetails;
      operationId?: string;
      retryAfterMs?: number;
      cause?: unknown;
    },
  ) {
    super(message, { cause: options.cause });
    this.name = 'PaperplanesError';
  }
}
