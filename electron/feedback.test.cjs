const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { test } = require('node:test');
const { createFeedbackService } = require('./feedback.cjs');

const production = 'https://prism.zeeland.studio/api/v1/feedback';
const origin = new URL(production).origin;
const local = 'http://127.0.0.1:4321';
const maxBytes = 10 * 1024 * 1024;
const draft = { requestId: 'retry_1:abc.def-2', category: 'bug', description: ' Details ' };
const ticket = {
  ticket_id: 'f8a240e2-90d0-49ee-909b-4daf5937e6ec', title: 'Details', category: 'bug',
  status: 'submitted', created_at: '2026-12-16T09:00:00Z', updated_at: '2026-12-16T09:00:00Z',
};
const ok = data => ({ status: 200, json: async () => ({ code: 0, data }) });
const issue = access_token => ok({ access_token, source_app: 'cublet', product_id: 'cublet' });
const revoked = { status: 200, json: async () => ({ code: 3601, data: null }) };
const auth = 'X-Feedback-AccessToken';
const idKey = 'X-Request-Id';
const uuid = /^[0-9a-f]{8}-(?:[0-9a-f]{4}-){3}[0-9a-f]{12}$/;

function fixture(t, overrides = {}) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'cublet-feedback-'));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const file = path.join(dir, 'feedback-credentials.json');
  const app = { isPackaged: true, getPath: () => dir, getVersion: () => '0.7.2' };
  const calls = [], replies = [];
  const options = {
    app, apiBaseUrl: local, platform: 'darwin', arch: 'arm64', osType: 'Darwin',
    osRelease: '25.6.0', electronVersion: '44.11.5', nodeVersion: '24.0.0',
    async netFetch(url, options) {
      calls.push({ url, ...options });
      if (!replies.length) throw new Error('unexpected request');
      return replies.shift();
    },
    ...overrides,
  };
  const create = opts => createFeedbackService({ ...options, ...opts });
  const save = data => fs.writeFileSync(file, JSON.stringify(data), { mode: 0o600 });
  const read = () => JSON.parse(fs.readFileSync(file, 'utf8'));
  return { dir, file, app, calls, replies, create, service: create(), save, read };
}

test('packaged and unknown modes always use production, dev accepts only explicit IPv4 loopback bases', async t => {
  const { create, app, calls, replies } = fixture(t);
  const valid = [local, 'http://127.0.0.1:1', 'http://127.0.0.1:65535/api/v1/feedback'];
  const invalid = ['', null, 42, 'http://localhost:123', 'https://127.0.0.1:123',
    'http://127.0.0.1', 'http://127.0.0.1:0', 'http://127.0.0.1:65536', 'http://127.0.0.1:012',
    'http://user@127.0.0.1:123', local + '/', local + '/api/v1/feedback/', local + '?x=1',
    local + '#test', local + '/other', local + '@example.org', local + '\n'];
  for (const isPackaged of [true, undefined, false]) {
    for (const apiBaseUrl of [...valid, ...invalid]) {
      const service = create({ app: { ...app, isPackaged }, apiBaseUrl });
      replies.push({ status: 403 });
      await assert.rejects(service.submitFeedback(draft), /request failed/);
      const expected = isPackaged === false && valid.includes(apiBaseUrl) ? apiBaseUrl : production;
      assert.equal(calls.at(-1).url, expected + '/access-token');
    }
  }
});

test('anonymous Cublet issuance, atomic private persistence, restart and origin isolation', async t => {
  const { app, file, dir, calls, replies, service, create, read } = fixture(t);
  const rename = fs.renameSync;
  const writes = [];
  t.mock.method(fs, 'renameSync', (temp, dest) => {
    writes.push({ temp, dest, mode: fs.statSync(temp).mode & 0o777 });
    rename(temp, dest);
  });
  replies.push(issue('first'), ok(ticket), ok(ticket), issue('second'), ok(ticket));
  await service.submitFeedback(draft);
  await create().submitFeedback(draft);
  await create({ app: { ...app, isPackaged: false } }).submitFeedback(draft);
  assert.equal(calls.length, 5);
  assert.deepEqual(calls[0].headers, { 'Content-Type': 'application/json' });
  assert.equal(calls[0].body, '{"app":"cublet"}');
  assert.equal(calls[2].headers[auth], 'first');
  assert.equal(calls[3].url, local + '/access-token');
  assert.equal(calls[4].headers[auth], 'second');
  assert.deepEqual(read(), { [origin]: 'first', [local]: 'second' });
  assert.equal(writes.length, 2);
  for (const { temp, dest, mode } of writes) {
    assert.equal(path.dirname(temp), dir);
    assert.match(temp, /\.tmp$/);
    assert.equal(dest, file);
    assert.equal(mode, 0o600);
  }
  assert.equal(fs.statSync(file).mode & 0o777, 0o600);
  assert.deepEqual(fs.readdirSync(dir), [path.basename(file)]);
});

test('failed rename leaves previous credentials intact and removes temporary file', async t => {
  const { service, replies, dir, file, save, read } = fixture(t);
  save({ [local]: 'kept' });
  t.mock.method(fs, 'renameSync', () => { throw new Error(dir); });
  replies.push(issue('new'));
  await assert.rejects(service.submitFeedback(draft), { message: 'Could not save feedback credentials' });
  assert.deepEqual(read(), { [local]: 'kept' });
  assert.deepEqual(fs.readdirSync(dir), [path.basename(file)]);
});

test('corrupt credentials fail closed without network or replacement', async t => {
  const { file, calls, service } = fixture(t);
  const badValues = [0, null, [], {}, '', 'one\ntwo'].map(v => JSON.stringify({ [origin]: v }));
  for (const raw of ['{', 'null', '[]', '"text"', '{"token":"invalid"}', ...badValues]) {
    fs.writeFileSync(file, raw);
    await assert.rejects(service.listTickets(), /credentials unavailable/);
    await assert.rejects(service.submitFeedback(draft), /credentials unavailable/);
    assert.equal(fs.readFileSync(file, 'utf8'), raw);
  }
  assert.equal(calls.length, 0);
});

test('invalid issuance and mismatched app or product never persist and allow a subsequent attempt', async t => {
  const { service, file, replies } = fixture(t);
  for (const response of [issue(''), issue(123), issue('bad token'), issue('bad\r\nheader'),
    ok({ access_token: 'a', product_id: 'cublet', source_app: 'can' }),
    ok({ access_token: 'b', product_id: 'can', source_app: 'cublet' })]) {
    replies.push(response);
    await assert.rejects(service.submitFeedback(draft), /Invalid feedback credential/);
    assert.ok(!fs.existsSync(file));
  }
  replies.push(issue('valid'), ok(ticket));
  await service.submitFeedback(draft);
});

test('concurrent submits share issuance and a late issue uses the winner of a credential race', async t => {
  const { calls, replies, save, read, service } = fixture(t);
  const late = Promise.withResolvers();
  replies.push(late.promise, ok(ticket), ok(ticket));
  const one = service.submitFeedback(draft);
  const two = service.submitFeedback({ ...draft, requestId: 'another' });
  assert.equal(calls.length, 1);
  save({ [origin]: 'winner' });
  late.resolve(issue('loser'));
  await Promise.all([one, two]);
  assert.deepEqual(calls.slice(1).map(c => c.headers[auth]), ['winner', 'winner']);
  assert.equal(read()[origin], 'winner');
});

test('a delayed 3601 cannot discard a newer credential or force extra issuance', async t => {
  const { calls, replies, save, read, service } = fixture(t);
  save({ [origin]: 'stale' });
  const late = Promise.withResolvers();
  replies.push(late.promise, revoked, issue('fresh'), ok(ticket));
  const oldList = service.listTickets();
  await service.submitFeedback(draft);
  late.resolve(revoked);
  assert.deepEqual(await oldList, { items: [], total: 0 });
  assert.equal(read()[origin], 'fresh');
  assert.equal(calls.length, 4);
});

const png = Buffer.from('iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+jRZkAAAAASUVORK5CYII=', 'base64');
const gif = Buffer.from('R0lGODlhAQABAIAAAAAAAP///ywAAAAAAQABAAACAUwAOw==', 'base64');
const jpeg = Buffer.from('ffd8ffe000104a46494600010100000100010000ffd9', 'hex');
const webp = Buffer.from('UklGRiIAAABXRUJQVlA4IBYAAAAwAQCdASoBAAEADsD+JaQAA3AAAAAA', 'base64');
function stage(service, bytes = png, fileName = 'picture.png') {
  return service.stageImage({ fileName, bytesBase64: bytes.toString('base64') });
}

test('staging identifies PNG, JPEG, GIF variants and WebP chunks by bytes, ignoring names', t => {
  const { service } = fixture(t);
  const variants = [ ['png', png], ['jpeg', jpeg], ['gif', gif], ['gif', Buffer.concat([Buffer.from('GIF87a'), gif.subarray(6)])] ];
  for (const chunk of ['VP8 ', 'VP8L', 'VP8X']) {
    const bytes = Buffer.from(webp);
    bytes.write(chunk, 12);
    variants.push(['webp', bytes]);
  }
  for (const [type, bytes] of variants) {
    const item = stage(service, bytes, '/Users/demo\\private\0.jpg');
    assert.match(item.id, uuid);
    assert.equal(item.fileName, 'private.jpg');
    assert.equal(item.size, bytes.length);
    assert.equal(item.contentType, 'image/' + type);
    assert.equal(item.previewDataUrl, 'data:image/' + type + ';base64,' + bytes.toString('base64'));
    assert.ok(service.removeStagedImage(item));
    assert.ok(!service.removeStagedImage(item));
  }
});

test('bad encodings, signatures, dimensions, endings and RIFF boundaries are rejected', t => {
  const { service } = fixture(t);
  for (const bytesBase64 of [null, 123, '', 'abc', 'a===', 'ab?=', png.toString('base64') + '\n']) {
    assert.throws(() => service.stageImage({ bytesBase64 }), /unsupported/);
  }
  for (const bytes of [Buffer.alloc(13), Buffer.alloc(60), png.subarray(0, -1), Buffer.from(png).fill(0, 16, 20),
    jpeg.subarray(0, -1), jpeg.subarray(1), gif.subarray(0, -1), Buffer.from(gif).fill(0, 8, 10),
    webp.subarray(0, -1), Buffer.from(webp).fill(0, 12, 16)]) {
    assert.throws(() => stage(service, bytes), /unsupported/);
  }
});

test('10 MiB is inclusive, with oversize checks before and after base64 decoding', t => {
  const { service } = fixture(t);
  const bytes = Buffer.alloc(maxBytes + 3);
  jpeg.copy(bytes);
  bytes.fill(0xff, maxBytes - 2);
  bytes[maxBytes - 1] = 0xd9;
  assert.equal(stage(service, bytes.subarray(0, maxBytes)).size, maxBytes);
  assert.throws(() => stage(service, bytes.subarray(0, maxBytes + 1)), /oversize/);
  assert.throws(() => stage(service, bytes), /oversize/);
});

test('picker sanitizes local errors and file names, enforces remaining slots, supports cancel and clear', async t => {
  const dialog = { showOpenDialog: t.mock.fn(async () => ({ canceled: true })) };
  const { service, dir } = fixture(t, { dialog });
  const empty = { items: [], rejected: [] };
  assert.deepEqual(await service.pickImages(), empty);
  const good = path.join(dir, 'sample.png'), bad = path.join(dir, 'bad.png'), large = path.join(dir, 'large.jpg');
  fs.writeFileSync(good, png);
  fs.writeFileSync(bad, 'junk');
  fs.writeFileSync(large, '');
  fs.truncateSync(large, maxBytes + 1);
  dialog.showOpenDialog.mock.mockImplementation(async () => ({ filePaths: [bad, large, good + 'missing', good, good, good] }));
  const result = await service.pickImages();
  assert.deepEqual(result.rejected, [{ error: 'limit' }, { fileName: 'bad.png', error: 'unsupported' },
    { fileName: 'large.jpg', error: 'oversize' }, { fileName: 'sample.pngmissing', error: 'unreadable' }]);
  assert.deepEqual(result.items.map(i => i.fileName), ['sample.png', 'sample.png']);
  for (let i = 0; i < 3; i++) stage(service);
  assert.throws(() => stage(service), /limit/);
  assert.deepEqual(await service.pickImages(), { items: [], rejected: [{ error: 'limit' }] });
  assert.equal(dialog.showOpenDialog.mock.callCount(), 2);
  service.clearStagedImages();
  assert.ok(!service.removeStagedImage(result.items[0]));
  dialog.showOpenDialog.mock.mockImplementation(async () => { throw new Error(dir); });
  await assert.rejects(service.pickImages(), { message: 'unreadable' });
});

test('clear during picker selection or a pending file read cannot populate the next dialog', async t => {
  const selection = Promise.withResolvers();
  const { service, dir } = fixture(t, { dialog: { showOpenDialog: () => selection.promise } });
  const file = path.join(dir, 'sample.png');
  fs.writeFileSync(file, png);
  const first = service.pickImages();
  service.clearStagedImages();
  selection.resolve({ filePaths: [file] });
  assert.deepEqual(await first, { items: [], rejected: [] });
  const opened = Promise.withResolvers(), resume = Promise.withResolvers();
  const open = fs.promises.open;
  t.mock.method(fs.promises, 'open', async (...args) => {
    opened.resolve();
    await resume.promise;
    return open(...args);
  });
  const second = service.pickImages();
  await opened.promise;
  service.clearStagedImages();
  resume.resolve();
  assert.deepEqual(await second, { items: [], rejected: [] });
  for (let i = 0; i < 5; i++) stage(service);
});

test('ticket creation sends only documented fields, with the same diagnostic values shown in preview', async t => {
  const { service, calls, replies } = fixture(t);
  const context = { locale: 'zh', theme: 'dark', view: 'applications', permissionStatus: 'denied',
    source: 'settings', user: 'demo', path: '/Users/demo', scan: { files: ['private'] } };
  const environment = {
    app_version: '0.7.2', platform: 'darwin-arm64', runtime: 'electron', os_type: 'Darwin',
    os_platform: 'darwin', os_release: '25.6.0', os_arch: 'arm64', electron_version: '44.11.5',
    node_version: '24.0.0', locale: 'zh', theme: 'dark', view: 'applications',
    permission_status: 'denied', source: 'settings',
  };
  assert.deepEqual(service.getEnvironmentPreview(context), environment);
  replies.push(issue('token'), ok({ ...ticket, internal_note: 'private', contact: 'hidden' }));
  const result = await service.submitFeedback({ ...draft, context, includeDeviceInfo: true,
    contact: ' hello@example.org ', title: ' Details ', source_app: 'other', environment: { user: 'demo' } });
  assert.deepEqual(result, { ticket: { ...ticket, id: ticket.ticket_id }, uploadedCount: 0, failedAttachments: [] });
  for (const call of calls) {
    assert.equal(call.method, 'POST');
    assert.equal(call.credentials, 'omit');
    assert.equal(call.redirect, 'error');
    assert.equal(call.cache, 'no-store');
    assert.ok(call.signal instanceof AbortSignal);
  }
  assert.equal(calls[1].url, production + '/ticket');
  assert.deepEqual(calls[1].headers, { [auth]: 'token', [idKey]: draft.requestId, 'Content-Type': 'application/json' });
  assert.deepEqual(JSON.parse(calls[1].body), {
    title: 'Details', content: { description: 'Details', category: 'bug' }, contact: 'hello@example.org', environment,
  });
});

test('untrusted diagnostic values fall back to known choices and invalid runtime values are omitted', t => {
  const { service } = fixture(t, { osRelease: '/Users/demo', nodeVersion: 'a'.repeat(513) });
  const preview = service.getEnvironmentPreview({ locale: 'demo', theme: ['dark'], view: '/Users/demo',
    source: 'https://example.org/?user=demo', permissionStatus: 'demo', scanId: 'demo' });
  assert.deepEqual(preview, { ...service.getEnvironmentPreview(), locale: 'en', theme: 'system',
    view: 'explorer', source: 'sidebar', permission_status: 'unknown' });
  assert.ok(!('os_release' in preview || 'node_version' in preview));
  assert.doesNotMatch(JSON.stringify(preview), /demo|scanId/);
});

test('opt-out omits environment and empty contact, auto-title uses first line and whole Unicode characters', async t => {
  const { service, calls, replies } = fixture(t);
  const first = 'a'.repeat(119) + '🚀';
  const description = first + 'tail\r\nmore details';
  replies.push(issue('token'), ok(ticket), ok(ticket));
  await service.submitFeedback({ ...draft, title: ' ', description, includeDeviceInfo: false, contact: ' ' });
  assert.deepEqual(JSON.parse(calls[1].body), { title: first, content: { category: 'bug', description } });
  await service.submitFeedback({ ...draft, requestId: 'next', description: '  标题\n第二行' });
  assert.equal(JSON.parse(calls[2].body).title, '标题');
});

test('invalid fields or stale, duplicate and excessive attachments never issue a credential', async t => {
  const { service, calls } = fixture(t);
  const { id } = stage(service);
  for (const change of [
    { category: 'security' }, { description: ' ' }, { description: null }, { description: 'a'.repeat(20001) },
    { description: 'missing\ud800' }, { title: '\udc00' }, { title: 'x'.repeat(301) }, { title: 42 },
    { contact: 'x\0y' }, { contact: 'x'.repeat(501) }, { contact: {} }, { attachmentIds: [id, id] },
    { attachmentIds: 'invalid' }, { attachmentIds: ['missing'] }, { attachmentIds: Array(6).fill(id) },
  ]) await assert.rejects(service.submitFeedback({ ...draft, ...change }), /Invalid/);
  service.clearStagedImages();
  await assert.rejects(service.submitFeedback({ ...draft, attachmentIds: [id] }), /Invalid attachments/);
  assert.equal(calls.length, 0);
});

test('all categories, exact field limits and request ID alphabet, with UUID fallback for invalid IDs', async t => {
  const { service, save, calls, replies } = fixture(t);
  save({ [origin]: 'token' });
  const ids = ['.:_-' + 'a'.repeat(124), '-', 'a'.repeat(129), 'bad id', ''];
  for (const [i, category] of ['bug', 'usage', 'feature', 'performance', 'other'].entries()) {
    replies.push(ok(ticket));
    await service.submitFeedback({ category, requestId: ids[i], title: 'a'.repeat(300),
      description: '界'.repeat(20000), contact: 'b'.repeat(500) });
    assert.equal(JSON.parse(calls[i].body).content.category, category);
    if (i < 2) assert.equal(calls[i].headers[idKey], ids[i]);
    else assert.match(calls[i].headers[idKey], uuid);
  }
});

test('3601 reissues once and replays the same request ID and body', async t => {
  const { service, calls, replies, save, read } = fixture(t);
  save({ [origin]: 'old', [local]: 'other' });
  replies.push(revoked, issue('fresh'), ok(ticket));
  await service.submitFeedback(draft);
  assert.deepEqual(calls.map(c => c.headers[auth]), ['old', undefined, 'fresh']);
  assert.deepEqual(calls.map(c => c.headers[idKey]), [draft.requestId, undefined, draft.requestId]);
  assert.equal(calls[0].body, calls[2].body);
  assert.deepEqual(read(), { [origin]: 'fresh', [local]: 'other' });
});

test('a repeated 3601 stops after one retry and discards the rejected token', async t => {
  const { service, calls, replies, save, read } = fixture(t);
  save({ [origin]: 'old' });
  replies.push(revoked, issue('fresh'), revoked);
  await assert.rejects(service.submitFeedback({ ...draft, requestId: undefined }), /credential rejected/);
  assert.equal(calls.length, 3);
  assert.match(calls[0].headers[idKey], uuid);
  assert.equal(calls[2].headers[idKey], calls[0].headers[idKey]);
  assert.deepEqual(read(), {});
});

test('HTTP and protocol errors are sanitized and manual retries reuse the request without rotating tokens', async t => {
  const { service, calls, replies, save, read } = fixture(t);
  save({ [origin]: 'existing' });
  for (const response of [{ ...revoked, status: 409 }, { status: 429 }, { status: 503 },
    { status: 200, json: async () => { throw new Error('private'); } },
    { status: 200, json: async () => ({ code: 42, msg: 'private' }) }, ok({})]) {
    replies.push(response);
    await assert.rejects(service.submitFeedback(draft), /^(Error: )?(Feedback request (failed|rejected)|Missing feedback ticket)$/);
  }
  replies.push(ok(ticket));
  await service.submitFeedback(draft);
  assert.equal(calls.length, 7);
  assert.ok(calls.every(c => c.body === calls[0].body && c.headers[idKey] === draft.requestId));
  assert.equal(read()[origin], 'existing');
});

test('attachment uploads use raw bytes and private UUID filenames, continue after a failure and release successes', async t => {
  const { service, calls, replies } = fixture(t);
  const bytes = [png, jpeg, gif, webp];
  const items = bytes.map((b, i) => stage(service, b, '/Users/demo/personal-' + i + '.png'));
  replies.push(issue('token'), ok(ticket), ok({}), { status: 503 }, ok({}), ok({}));
  const result = await service.submitFeedback({ ...draft, attachmentIds: items.map(item => item.id) });
  assert.equal(result.uploadedCount, 3);
  assert.deepEqual(result.failedAttachments, [{ id: items[1].id, fileName: 'personal-1.png', error: 'upload_failed' }]);
  assert.equal(calls.length, 6);
  for (const [i, item] of items.entries()) {
    const call = calls[i + 2];
    assert.equal(call.method, 'POST');
    assert.equal(call.url, production + '/ticket/' + ticket.ticket_id +
      '/attachment?kind=image&filename=screenshot-' + item.id + '.' + ['png', 'jpeg', 'gif', 'webp'][i]);
    assert.deepEqual(call.headers, { [auth]: 'token', 'Content-Type': 'application/octet-stream' });
    assert.deepEqual(call.body, bytes[i]);
    assert.equal(service.removeStagedImage(item), i === 1);
  }
  assert.doesNotMatch(calls[1].body, /personal|demo|Users/);
});

test('a revoked upload reports partial success and stops remaining uploads without creating another ticket', async t => {
  const { service, save, replies, calls, read } = fixture(t);
  save({ [origin]: 'token' });
  const first = stage(service, png, 'first.png');
  const second = stage(service, jpeg, 'second.jpg');
  const third = stage(service, gif, 'third.gif');
  replies.push(ok(ticket), revoked);
  const result = await service.submitFeedback({ ...draft, attachmentIds: [first.id, second.id, third.id] });
  assert.equal(result.ticket.id, ticket.ticket_id);
  assert.equal(result.uploadedCount, 0);
  assert.deepEqual(result.failedAttachments, [
    { id: first.id, fileName: 'first.png', error: 'upload_failed' },
    { id: second.id, fileName: 'second.jpg', error: 'upload_failed' },
    { id: third.id, fileName: 'third.gif', error: 'upload_failed' },
  ]);
  // Only POST /ticket and the first rejected attachment upload were sent.
  assert.equal(calls.length, 2);
  assert.deepEqual(read(), {});
});

test('clearing staged images after submission starts still uploads accepted screenshots during shutdown drain', async t => {
  const { service, replies, calls } = fixture(t);
  replies.push(issue('token'), ok(ticket), ok({}));
  const staged = stage(service, png, 'closing.png');
  const pending = service.submitFeedback({ ...draft, attachmentIds: [staged.id] });
  service.clearStagedImages();
  const result = await pending;
  assert.equal(result.uploadedCount, 1);
  assert.deepEqual(result.failedAttachments, []);
  assert.equal(calls.length, 3);
});

test('credential lock recovers stale locks and never leaves lockfiles behind', async t => {
  const { service, dir, replies, read } = fixture(t);
  const lockPath = path.join(dir, 'feedback-credentials.json.lock');
  fs.writeFileSync(lockPath, 'stale', { mode: 0o600 });
  const staleTime = new Date(Date.now() - 20_000);
  fs.utimesSync(lockPath, staleTime, staleTime);
  replies.push(issue('recovered-token'), ok(ticket));
  await service.submitFeedback(draft);
  assert.equal(read()[origin], 'recovered-token');
  assert.equal(fs.existsSync(lockPath), false);
});

test('empty or revoked history never issues a token and returns empty results', async t => {
  const { service, calls, replies, save, read } = fixture(t);
  const empty = { items: [], total: 0 };
  assert.deepEqual(await service.listTickets(), empty);
  save({ [origin]: 'old' });
  replies.push(revoked);
  assert.deepEqual(await service.listTickets(), empty);
  assert.deepEqual(await service.listTickets(), empty);
  assert.equal(calls.length, 1);
  assert.deepEqual(read(), {});
});

test('history clamps pagination, normalizes four statuses and strips unexpected fields', async t => {
  const { service, calls, replies, save } = fixture(t);
  save({ [origin]: 'token' });
  const statuses = ['submitted', 'in_progress', 'resolved', 'closed'];
  const items = statuses.map(status => ({ ...ticket, status, contact: 'private', internal_note: 'private' }));
  for (const [params, query] of [
    [undefined, 'limit=30&offset=0'], [{ limit: -5, offset: -1 }, 'limit=0&offset=0'],
    [{ limit: 0, offset: 5 }, 'limit=0&offset=5'], [{ limit: 101, offset: 10000000 }, 'limit=100&offset=9999999'],
    [{ limit: 2.5, offset: Infinity }, 'limit=30&offset=0'], [{ limit: 20, offset: 40 }, 'limit=20&offset=40'],
  ]) {
    replies.push(ok({ items, total: 75 }));
    const result = await service.listTickets(params);
    const call = calls.at(-1);
    assert.equal(call.method, 'GET');
    assert.equal(call.url, production + '/ticket?' + query);
    assert.deepEqual(call.headers, { [auth]: 'token' });
    assert.equal(result.total, 75);
    assert.deepEqual(result.items.map(item => item.status), statuses);
    assert.doesNotMatch(JSON.stringify(result), /private/);
  }
  replies.push(ok({ items: null }), ok({ items: [{}] }));
  await assert.rejects(service.listTickets(), /Invalid feedback list/);
  await assert.rejects(service.listTickets(), /Missing feedback ticket/);
});
