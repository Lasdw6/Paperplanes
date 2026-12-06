import { PaperplanesHttpClient } from '../../clients/node/index.js';

const transportCodes = new Set([
  'ECONNABORTED', 'ECONNREFUSED', 'ECONNRESET', 'EHOSTUNREACH', 'ENETUNREACH', 'EPIPE', 'ETIMEDOUT',
  'EAI_AGAIN', 'ENOTFOUND',
  'ERR_HTTP2_ERROR', 'ERR_HTTP2_GOAWAY_SESSION', 'ERR_HTTP2_SESSION_ERROR', 'ERR_HTTP2_STREAM_ERROR',
  'UND_ERR_BODY_TIMEOUT', 'UND_ERR_CONNECT_TIMEOUT', 'UND_ERR_HEADERS_TIMEOUT', 'UND_ERR_SOCKET',
]);

function transportCode(error) {
  const code = error?.code;
  if (transportCodes.has(code)) return code;
  // Undici uses UND_ERR_INFO for several conditions, including graceful GOAWAY.
  if (code === 'UND_ERR_INFO' && /^HTTP\/2: "GOAWAY" frame received with code \d+$/.test(error.message)) return code;
}

export function openTrialTransport(url, maxRequests) {
  const evidence = { connections: {}, goaway: [] };
  const client = new PaperplanesHttpClient(url, {
    maxRequests,
    onGoaway: code => evidence.goaway.push({ code, observed_at: new Date().toISOString() }),
  });
  return { client, evidence };
}

export function recordProxyConnection(evidence, response) {
  const match = /^(\d{1,20}):([1-9]\d{0,9})$/.exec(response.headers.get('x-paperplanes-bench-connection'));
  if (match) {
    const [, connection, ordinal] = match;
    evidence.connections[connection] = Math.max(evidence.connections[connection] ?? 0, Number(ordinal));
  }
}

export async function transportAttempt(send) {
  try {
    return await send();
  } catch (error) {
    const code = transportCode(error?.cause) ?? transportCode(error);
    if (code === undefined) throw error;
    throw Object.assign(new Error('Runtime API transport interrupted'), { transport: code });
  }
}
