import assert from 'node:assert/strict';
import test from 'node:test';
import { releasePredecessor } from './runtime-releases.mjs';

const build = (version, digit, node_protocol = 'v2-reattach-7') => ({
  version, node_protocol, commit: digit.repeat(40), binary_sha256: digit.repeat(64), state_schema: 3,
  compatibility: { guest_protocol: '1', kernel_sha256: 'a'.repeat(64), firecracker_version: 'v1.0.0' },
});
const candidate = build('v0.1.0-alpha.16', '1');
const draft = build('v0.1.0-alpha.15', '2');
const published = build('v0.1.0-alpha.14', '3');
const older = build('v0.1.0-alpha.11', '4', 'v2-reattach-6');
const pin = `${draft.version}@${draft.commit}:${draft.binary_sha256}`;
const release = (version, draft, published_at = null) => ({ version, draft, published_at });
const at = '2026-12-12T12:00:00Z';
const catalog = {
  releases: [release(candidate.version, true), release(draft.version, true),
    release(published.version, false, at), release(older.version, false, at)],
  candidate, predecessors: [published],
};

test('the default uses a compatible published prerelease, ignoring unpublished release records', () => {
  const unpublished = release('v0.1.0-alpha.13', false);
  assert.equal(releasePredecessor({ ...catalog, releases: [...catalog.releases, unpublished] })?.predecessor, published);
  assert.equal(releasePredecessor({ ...catalog, staged_baseline: draft }, pin), undefined);
});

test('a staged baseline requires proof that the complete published catalog was checked and found incompatible', () => {
  const staged = { ...catalog, releases: catalog.releases.filter(({ version }) => version !== published.version),
    predecessors: [older], staged_baseline: draft };
  assert.deepEqual(releasePredecessor(staged, pin), { candidate, predecessor: draft, stagedBaseline: true });
  assert.deepEqual(releasePredecessor({ ...staged, staged_baseline: undefined }), { candidate });
  for (const bad of [undefined, pin.replace(draft.commit, 'c'.repeat(40)), pin.replace(/:[0-9a-f]+$/, ':' + 'c'.repeat(64))]) {
    assert.equal(releasePredecessor(staged, bad), undefined);
  }
  assert.equal(releasePredecessor({ ...staged, predecessors: [] }, pin), undefined);
  assert.equal(releasePredecessor({ ...staged, releases: catalog.releases }, pin), undefined);
  assert.equal(releasePredecessor({ ...staged, releases: staged.releases.map((row) => row.version === older.version ?
    { ...row, published_at: undefined } : row) }, pin), undefined);
  assert.equal(releasePredecessor({ ...staged, releases: staged.releases.map((row) => row.version === draft.version ?
    { ...row, published_at: at } : row) }, pin), undefined);
  assert.equal(releasePredecessor({ ...staged, releases: staged.releases.map((row) => row.version === draft.version ?
    { ...row, draft: false } : row) }, pin), undefined);
});
