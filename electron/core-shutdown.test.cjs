const assert = require('node:assert/strict');
const { EventEmitter, once } = require('node:events');
const { spawn } = require('node:child_process');
const { test } = require('node:test');
const { createCoreShutdown, drainCore } = require('./core-shutdown.cjs');
const { createMutationTracker } = require('./update-shutdown.cjs');

const tick = () => new Promise(resolve => setImmediate(resolve));

function fixture() {
  const calls = [];
  const child = new EventEmitter();
  child.stdin = { end: () => calls.push('EOF') };
  child.kill = signal => { calls.push(signal); child.killed = true; };
  const options = {
    getCore: () => child,
    waitForMutations: () => {},
    checkpoint: () => calls.push('checkpoint'),
    rejectPending: () => calls.push('reject'),
    quit: () => calls.push('quit'),
  };
  const event = { preventDefault: () => calls.push('prevent') };
  return { calls, child, event, options };
}

test('before-quit holds repeated requests through uninstall, checkpoint, EOF and child exit', async () => {
  const { calls, child, event, options } = fixture();
  const tracker = createMutationTracker();
  const uninstall = Promise.withResolvers();
  const cleanup = Promise.withResolvers();
  tracker.track(uninstall.promise);
  tracker.track(cleanup.promise);
  const checkpoint = Promise.withResolvers();
  const shutdown = createCoreShutdown({
    ...options,
    waitForMutations: () => tracker.settle(),
    checkpoint: () => { calls.push('checkpoint'); return checkpoint.promise; },
  });
  shutdown.beforeQuit(event);
  shutdown.beforeQuit(event);
  await tick();
  assert.equal(shutdown.quitting, true);
  assert.deepEqual(calls, ['prevent', 'prevent']);
  uninstall.resolve();
  await tick();
  assert.deepEqual(calls, ['prevent', 'prevent']);
  cleanup.resolve();
  await tick();
  assert.deepEqual(calls, ['prevent', 'prevent', 'checkpoint']);
  checkpoint.resolve();
  await tick();
  assert.equal(shutdown.draining, true);
  assert.deepEqual(calls, ['prevent', 'prevent', 'checkpoint', 'EOF', 'reject']);
  shutdown.beforeQuit(event);
  child.emit('exit', 0);
  await tick();
  shutdown.beforeQuit(event);
  assert.deepEqual(calls.slice(5), ['prevent', 'quit']);
});

test('core gets a real EOF and can finish delayed writes before exit', async () => {
  const child = spawn(process.execPath, ['-e', `
    process.stdin.resume();
    process.stdin.on('end', () => setTimeout(() => process.stdout.write('saved'), 30));
  `], { stdio: ['pipe', 'pipe', 'inherit'] });
  let output = '';
  child.stdout.on('data', bytes => { output += bytes; });
  const closed = once(child, 'close');
  await drainCore(child);
  assert.equal(child.exitCode, 0);
  await closed;
  assert.equal(output, 'saved');
  assert.equal(child.killed, false);
});

test('hung core receives SIGTERM then SIGKILL even when the first signal set killed', async () => {
  const { child, calls } = fixture();
  const result = drainCore(child, { timeoutMs: 10, killGraceMs: 10 });
  assert.deepEqual(calls, ['EOF']);
  await result;
  assert.deepEqual(calls, ['EOF', 'SIGTERM', 'SIGKILL']);
  assert.equal(child.listenerCount('exit'), 0);
  assert.equal(child.listenerCount('close'), 0);
});

test('an exit on SIGTERM cancels escalation', async () => {
  const { child, calls } = fixture();
  child.kill = signal => { calls.push(signal); child.emit('exit', null, signal); };
  await drainCore(child, { timeoutMs: 10, killGraceMs: 10 });
  await new Promise(resolve => setTimeout(resolve, 20));
  assert.deepEqual(calls, ['EOF', 'SIGTERM']);
});

test('prepared update quits in one pass, and a failed update allows a replacement core', async () => {
  const { calls, child, event, options } = fixture();
  const shutdown = createCoreShutdown(options);
  const failed = shutdown.close();
  shutdown.resumeAfterUpdateError();
  assert.equal(shutdown.draining, true);
  child.emit('exit', 0);
  await failed;
  assert.equal(shutdown.draining, false);
  const prepared = shutdown.close();
  child.emit('exit', 0);
  await prepared;
  shutdown.beforeQuit(event);
  assert.deepEqual(calls, ['EOF', 'reject', 'EOF', 'reject']);
});

test('failed installation cannot reopen a drain adopted by a new install attempt', async () => {
  const { calls, child, event, options } = fixture();
  const shutdown = createCoreShutdown(options);
  const first = shutdown.close();
  shutdown.resumeAfterUpdateError();
  const next = shutdown.close();
  child.emit('exit', 0);
  await Promise.all([first, next]);
  shutdown.beforeQuit(event);
  assert.deepEqual(calls, ['EOF', 'reject']);
});
