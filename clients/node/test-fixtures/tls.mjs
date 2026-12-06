import { execFileSync } from 'node:child_process';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { getCACertificates, setDefaultCACertificates } from 'node:tls';

export function trustedTls(t) {
  const directory = mkdtempSync(join(tmpdir(), 'paperplanes-http-test-'));
  t.after(() => rmSync(directory, { recursive: true, force: true }));
  const key = join(directory, 'key.pem');
  const cert = join(directory, 'cert.pem');
  execFileSync('openssl', [
    'req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '1',
    '-subj', '/CN=localhost', '-addext', 'subjectAltName=IP:127.0.0.1',
    '-keyout', key, '-out', cert,
  ], { stdio: 'ignore' });
  const defaultCas = getCACertificates('default');
  const certificate = readFileSync(cert);
  setDefaultCACertificates([...defaultCas, certificate.toString()]);
  t.after(() => setDefaultCACertificates(defaultCas));
  return { key: readFileSync(key), cert: certificate };
}
