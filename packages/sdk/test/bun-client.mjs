// Runs under Bun from bun.test.mjs.
import { PaperplanesClient } from '../dist/index.js';
import { Transport } from '../dist/transport.js';

const { url, ca, apiKey, id, trusted } = JSON.parse(process.env.PP_BUN_FIXTURE);
const failure = error => ({ code: error.code, transport: error.options?.transport });
const attempt = async (work, baseUrl = url + '/v1') => {
  const client = new PaperplanesClient({ baseUrl, apiKey });
  try { return await work(client); }
  catch (error) { return failure(error); }
  finally { await client.close(); }
};
const read = client => client.getSandbox(id).then(({ sandbox }) => ({ id: sandbox.id }));

if (trusted) {
  const customCa = [{ ca }, { runtimeOrigins: { 'https://runtime.example.com': { ca } } }].map(options => {
    try { new PaperplanesClient({ baseUrl: url + '/v1', apiKey, ...options }); return 'accepted'; }
    catch (error) { return error.name; }
  });
  const transport = new Transport(url, 'control');
  let answered = false;
  const slow = transport.send(new URL(url + '/slow'), {}).then(response => transport.json(response)).then(({ ok }) => { answered = ok; });
  // One closes before the headers arrive, the other while the body is still arriving.
  const client = new PaperplanesClient({ baseUrl: url + '/v1', apiKey });
  let bodyRead = false;
  const slowBody = client.getSandbox('00000000-0000-4000-8000-000000000001').catch(() => {}).then(() => { bodyRead = true; });
  await new Promise(resolve => setTimeout(resolve, 200));
  await client.close();
  const bodyReadBeforeClose = bodyRead;
  await transport.close();
  // A cancelled or aborted body must not leave close() waiting.
  for (const end of ['cancel', 'abort']) {
    const other = new Transport(url, 'control');
    const controller = new AbortController();
    const response = await other.send(new URL(url + '/endless'), { signal: controller.signal });
    if (end === 'cancel') await response.body.cancel(); else controller.abort();
    await other.close();
  }
  const closed = { answered, next: await transport.send(new URL(url + '/slow'), {}).catch(error => error.code) };
  await Promise.all([slow, slowBody]);
  console.log(JSON.stringify({
    read: await attempt(read),
    patch: await attempt(client => client.patchSandbox(id, { expires_at: '2026-12-03T19:00:00Z' }, { etag: '"7"' })
      .then(({ sandbox }) => ({ expires: sandbox.expires_at }))),
    redirect: await attempt(client => client.getSandbox('00000000-0000-4000-8000-000000000000')),
    refused: await attempt(read, 'https://127.0.0.1:1/v1'),
    customCa,
    closed,
    bodyReadBeforeClose,
  }));
} else {
  // Leave unverified connections in Bun's pool. The SDK must not reuse them.
  for (let i = 0; i < 3; i++) await fetch(url + '/warm', { tls: { rejectUnauthorized: false } }).then(response => response.text());
  console.log(JSON.stringify({ untrusted: await attempt(read) }));
}
