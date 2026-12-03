import type { RequestInit, Response } from 'undici';

export declare class PaperplanesHttpClient {
  constructor(baseUrl: string | URL, options?: { connections?: number; maxRequests?: number });
  request(path: string, options?: Omit<RequestInit, 'dispatcher' | 'redirect'>): Promise<Response>;
  close(): Promise<void>;
}
