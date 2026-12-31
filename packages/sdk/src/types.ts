export type DataOperation = 'exec' | 'files:read' | 'files:write' | 'ports' | 'pty';
export type SandboxState = 'running' | 'stopped' | 'expired';
export type Metadata = Record<string, string>;

export interface CreateSandbox {
  /** Selects an installed profile, which supplies the sandbox's vCPU count. */
  profile_id: string;
  /** A case-sensitive name unique within the account and workload. Unassigned sandboxes share a separate namespace. */
  name?: string;
  ifExists?: 'return';
  vcpu?: never;
  vcpu_count?: never;
  resources?: never;
  timeout_seconds?: number;
  metadata?: Metadata;
  placement?: { region?: string; zone?: string; host_labels?: Metadata };
  access?: { operations: readonly DataOperation[]; customer_intent?: string };
}

export interface Sandbox {
  id: string;
  state: SandboxState;
  profile_id: string;
  workload_id: string | null;
  region: string;
  metadata: Metadata;
  created_at: string;
  observed_at: string;
  stale: boolean;
  expires_at: string;
  data_origin: string;
}

export interface SandboxVersion {
  sandbox: Sandbox;
  etag: string;
}

export interface SandboxPatch {
  expires_at?: string;
  metadata?: Metadata;
}

export interface CursorQuery {
  limit?: number;
  cursor?: string;
}

export interface SandboxQuery extends CursorQuery {
  workload?: string;
  state?: SandboxState;
  profile?: string;
  region?: string;
}

export interface Page<T> {
  items: T[];
  next_cursor: string | null;
}

export interface Profile {
  id: string;
  resource_class: string;
  data_operations: DataOperation[];
  binding_tier: 'hosted' | 'customer_signed';
  lease_policy: { default_seconds: number; maximum_seconds: number };
}

export interface ExecRequest {
  argv: string[];
  timeout_ms?: number;
}

export interface ExecResult {
  exit_code: number;
  /** Whether exit code 124 came from the guest timeout. Older guests omit this. */
  timed_out?: boolean;
  stdout: string;
  stderr: string;
  /** Guest-wide OOM kills observed during exec, when reported by the sandbox. */
  guest_oom_kills?: number;
}

export interface SleepResult {
  /** `asleep`, unless another request woke the sandbox right away. New states can be added. */
  state: string;
  /** Goes up by one each time the sandbox starts from disk. */
  boot: number;
}

export interface WakeResult {
  state: string;
  boot: number;
  /**
   * Whether this call started the sandbox from disk. If so, programs that were running before
   * are gone. False if it was already awake. Compare `boot` if an earlier reply was lost.
   */
  started_from_disk: boolean;
}

export interface RequestOptions {
  signal?: AbortSignal;
}
