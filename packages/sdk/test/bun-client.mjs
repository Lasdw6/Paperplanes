// Runs under Bun from bun.test.mjs.
import { PaperplanesClient } from '../dist/index.js';

const { url, ca, apiKey, id } = JSON.parse(process.env.PP_BUN_FIXTURE);
const attempt = async (options, work) => {
  const client = new PaperplanesClient({ baseUrl: url + '/v1', apiKey, ...options });
  try { return await work(client); }
  catch (error) { return { code: error.code, transport: error.options?.transport }; }
  finally { await client.close(); }
};
// Leave unverified connections in Bun's pool. The SDK must not reuse them.
for (let i = 0; i < 3; i++) await fetch(url + '/warm', { tls: { rejectUnauthorized: false } }).then(response => response.text());
const read = client => client.getSandbox(id).then(({ sandbox }) => ({ id: sandbox.id }));
console.log(JSON.stringify({
  read: await attempt({ ca }, read),
  patch: await attempt({ ca }, client => client.patchSandbox(id, { expires_at: '2026-12-03T19:00:00Z' }, { etag: '"7"' })
    .then(({ sandbox }) => ({ expires: sandbox.expires_at }))),
  untrusted: await attempt({}, read),
  redirect: await attempt({ ca }, client => client.getSandbox('00000000-0000-4000-8000-000000000000')),
}));
