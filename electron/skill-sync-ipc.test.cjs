const assert = require('node:assert/strict');
const { EventEmitter } = require('node:events');
const fs = require('node:fs');
const path = require('node:path');
const { test } = require('node:test');
const { pathToFileURL } = require('node:url');
const vm = require('node:vm');

test('Skill IPC exposes read-only status after startup sync, rejects removed manual actions, and drains on update', async () => {
  const handlers = new Map();
  const app = new EventEmitter();
  app.isPackaged = false;
  app.getVersion = () => '1.0.0';
  app.whenReady = () => Promise.resolve();
  const frame = { url: pathToFileURL(path.resolve(__dirname, '../dist/index.html')).href };
  const contents = Object.assign(new EventEmitter(), { mainFrame: frame, setWindowOpenHandler() {} });
  class BrowserWindow extends EventEmitter {
    webContents = contents;
    loadFile() {}
  }
  const origin = { sender: contents, senderFrame: frame };
  const status = { state: 'synced' };
  const startup = Promise.withResolvers();
  let syncCalls = 0;
  let statusCalls = 0;
  let prepareInstall;
  const mock = new Map([
    ['electron', {
      app, BrowserWindow,
      ipcMain: { handle: (name, handler) => handlers.set(name, handler) },
      shell: { showItemInFolder() { throw new Error('unexpected Finder call'); } },
    }],
    ['node:child_process', {
      spawn: () => Object.assign(new EventEmitter(), {
        stdout: Object.assign(new EventEmitter(), { setEncoding() {} }),
        stderr: Object.assign(new EventEmitter(), { setEncoding() {} }),
      }),
    }],
    ['node:fs', { existsSync: () => true }],
    ['./app-identity.cjs', { configureAppIdentity() {} }],
    ['./updates.cjs', { createUpdateController: options => { prepareInstall = options.prepareInstall; } }],
    ['./skill-sync.cjs', { createAgentSkillSync: options => {
      assert.equal(options.app, app);
      return {
        getStatus: () => { statusCalls += 1; return status; },
        sync: () => { syncCalls += 1; return startup.promise; },
      };
    } }],
  ]);
  for (const [filename, name] of [
    ['file-actions', 'createEntryActions'], ['permissions', 'createDiskPermissions'],
    ['community-links', 'createCommunityLinks'], ['app-icons', 'createAppIconStore'],
    ['application-service', 'createApplicationService'], ['uninstall-inventory', 'createUninstallInventory'],
  ]) mock.set(`./${filename}.cjs`, { [name]: () => ({}) });
  vm.runInNewContext(fs.readFileSync(path.join(__dirname, 'main.cjs'), 'utf8'), {
    __dirname,
    process: { env: {}, platform: process.platform },
    require: name => mock.has(name) ? mock.get(name) : require(name),
  });
  const tick = () => new Promise(resolve => setImmediate(resolve));
  await tick();
  assert.equal(syncCalls, 1, 'startup accepted one silent background sync');
  const invoke = handlers.get('core:invoke');
  assert.throws(() => invoke({ ...origin, senderFrame: { ...frame } }, { method: 'get_agent_skill_status' }), /Invalid native request origin/);
  assert.throws(() => invoke(origin, { method: 'sync_agent_skill' }), /Unsupported or malformed Rust core request/);
  assert.throws(() => invoke(origin, { method: 'reveal_agent_skill' }), /Unsupported or malformed Rust core request/);

  // Status read waits for startup sync to settle before inspecting disk state.
  let statusResolved = false;
  const pendingStatus = invoke(origin, { method: 'get_agent_skill_status' }).then(result => {
    statusResolved = true;
    return result;
  });
  await tick();
  assert.equal(statusResolved, false);
  assert.equal(statusCalls, 0);

  let drained = false;
  const update = prepareInstall({ isCurrent: () => true }).then(() => { drained = true; });
  await tick();
  assert.equal(drained, false);

  startup.resolve(status);
  assert.equal(await pendingStatus, status);
  assert.equal(statusCalls, 1);
  await update;
  assert.equal(drained, true);
});
