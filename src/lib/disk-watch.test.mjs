import assert from 'node:assert/strict';
import test from 'node:test';
import { pollDiskWatch, watchingScope } from './disk-watch.ts';

const current = { scanId: 'old', roots: ['/root'], status: 'complete' };
const latest = { ...current, scanId: 'new' };
const status = { ...latest, watching: true, allowProtected: false, autoSyncedGeneration: 4 };
const view = { ...latest, viewPath: '/root/deep', viewDetailComplete: true };

function poll(overrides = {}) {
  const results = [];
  const options = {
    current, allowProtected: false, drilledPath: view.viewPath, lastGeneration: 3,
    isCurrent: () => true,
    readStatus: async () => status,
    readCache: async (...args) => {
      assert.deepEqual(args, ['/root', false, 'old']);
      return latest;
    },
    readView: async (...args) => {
      assert.deepEqual(args, ['new', '/root/deep']);
      return view;
    },
    showStatus: () => {},
    adopt: (scan, layer) => results.push([scan, layer]),
    acknowledge: generation => results.push(generation),
    ...overrides,
  };
  return { run: () => pollDiskWatch(options), results };
}

test('live sync requires the watched roots and protection mode of the source', async () => {
  assert.ok(watchingScope(status, current, false));
  for (const other of [{ watching: false }, { roots: [] }, { roots: ['/different'] }, { allowProtected: true }]) {
    const mismatch = { ...status, ...other };
    assert.equal(watchingScope(mismatch, current, false), false);
    const p = poll({ readStatus: async () => mismatch, readCache: assert.fail });
    await p.run();
    assert.deepEqual(p.results, []);
  }
});

test('missing, stale and incomplete cache responses leave the same generation retryable', async () => {
  const replies = [null, current, { ...latest, status: 'running' }, { ...latest, roots: ['/other'] }, latest];
  const p = poll({ readCache: async () => replies.shift() });
  while (replies.length > 1) {
    await p.run();
    assert.deepEqual(p.results, []);
  }
  await p.run();
  assert.deepEqual(p.results, [[latest, view], 4]);
});

test('matching published scan ID acknowledges without disturbing the open directory', async () => {
  const p = poll({ current: latest, readCache: assert.fail, readView: assert.fail });
  await p.run();
  assert.deepEqual(p.results, [4]);
});

test('a removed drilled path adopts the new root, a transient failure retries the view', async () => {
  let attempt = 0;
  const p = poll({ readView: async () => {
    if (!attempt++) throw new Error('temporary error');
    throw new Error('not-indexed: directory is not recorded');
  } });
  await assert.rejects(p.run, /temporary/);
  assert.deepEqual(p.results, []);
  await p.run();
  assert.deepEqual(p.results, [[latest, null], 4]);
});

for (const stage of ['readStatus', 'readCache', 'readView']) {
  test('foreground navigation during ' + stage + ' invalidates the pending poll', async () => {
    let generation = 0;
    const p = poll({
      isCurrent: () => generation === 0,
      [stage]: async () => {
        generation++;
        return { readStatus: status, readCache: latest, readView: view }[stage];
      },
      ...(stage === 'readStatus' && { showStatus: assert.fail, readCache: assert.fail }),
      ...(stage !== 'readView' && { readView: assert.fail }),
    });
    await p.run();
    assert.deepEqual(p.results, []);
  });
}
