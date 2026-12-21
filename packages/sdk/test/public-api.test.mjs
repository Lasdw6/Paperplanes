import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { readFile } from 'node:fs/promises';
import test from 'node:test';

test('public Node SDK declarations match the reviewed API', async () => {
  const expected = JSON.parse(await readFile(new URL('./fixtures/public-api.json', import.meta.url), 'utf8'));
  const actual = {};
  for (const file of Object.keys(expected)) {
    const declaration = await readFile(new URL('../dist/' + file, import.meta.url), 'utf8');
    actual[file] = createHash('sha256').update(declaration.replaceAll('\r\n', '\n')).digest('hex');
  }
  assert.deepEqual(actual, expected, 'Review declaration changes and update the fixture for intentional public API changes');
});
