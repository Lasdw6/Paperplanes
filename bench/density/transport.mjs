import { PaperplanesHttpClient } from '../../clients/node/index.js';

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
    const code = error.cause?.code ?? error.code;
    throw Object.assign(new Error('Runtime API transport interrupted'), {
      transport: typeof code === 'string' && /^[A-Z0-9_]{1,64}$/.test(code) ? code : 'unknown',
    });
  }
}
