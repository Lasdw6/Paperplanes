import type { RequestInit, Response } from 'undici';

export interface CapacityDetails {
  scope: 'host' | 'node' | 'server' | 'profile';
  limit: number;
  current: number;
  /** The host resource identified by the node, when available. */
  resource?: string;
}

export interface CapacityErrorEnvelope {
  error: { code: 'capacity_exceeded'; message: string; details: CapacityDetails };
}

export declare class PaperplanesHttpClient {
  constructor(baseUrl: string | URL, options?: {
    connections?: number;
    maxRequests?: number;
    /** Observes the HTTP/2 error code when a pooled connection receives GOAWAY. */
    onGoaway?: (errorCode: number) => void;
  });
  request(path: string, options?: Omit<RequestInit, 'dispatcher' | 'redirect'>): Promise<Response>;
  close(): Promise<void>;
}
