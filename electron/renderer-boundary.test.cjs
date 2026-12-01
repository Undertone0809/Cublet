const assert = require('node:assert/strict');
const test = require('node:test');
const { createRendererBoundary } = require('./renderer-boundary.cjs');

const indexUrl = 'file:///Applications/Cublet.app/dist/index.html';

test('IPC requires the current application window and its main document', () => {
  const boundary = createRendererBoundary(indexUrl, false);
  const frame = { url: indexUrl + '#storage' };
  const contents = { mainFrame: frame };
  assert.doesNotThrow(() => boundary.requireSender({ sender: contents, senderFrame: frame }, contents));
  assert.throws(() => boundary.requireSender({ sender: contents, senderFrame: { ...frame } }, contents), /Invalid native request origin/);
  assert.throws(() => boundary.requireSender({ sender: {}, senderFrame: frame }, contents), /Invalid native request origin/);
  assert.throws(() => boundary.requireSender({ sender: contents, senderFrame: null }, contents), /Invalid native request origin/);
  frame.url = 'file:///Applications/Cublet.app/dist/another.html';
  assert.throws(() => boundary.requireSender({ sender: contents, senderFrame: frame }, contents), /Invalid native request origin/);
});

test('the application window denies navigation and only follows trusted development redirects', () => {
  const boundary = createRendererBoundary('http://127.0.0.1:1420/', true);
  const handlers = new Map();
  boundary.guardNavigation({
    setWindowOpenHandler: handler => handlers.set('open', handler),
    on: (name, handler) => handlers.set(name, handler),
  });

  let prevented = 0;
  const preventDefault = () => { prevented++; };
  assert.deepEqual(handlers.get('open')(), { action: 'deny' });
  handlers.get('will-navigate')({ preventDefault });
  handlers.get('will-redirect')({ url: 'http://127.0.0.1:1420/index.html', preventDefault });
  assert.equal(prevented, 1);
  handlers.get('will-redirect')({ url: 'https://example.invalid/', preventDefault });
  assert.equal(prevented, 2);
});
