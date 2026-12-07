const assert = require('node:assert/strict');
const { EventEmitter } = require('node:events');
const fs = require('node:fs');
const path = require('node:path');
const { test } = require('node:test');
const { pathToFileURL } = require('node:url');
const vm = require('node:vm');

test('Skill IPC validates the sender, resolves Finder in main, and drains both sync paths on update', async () => {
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
  const manual = Promise.withResolvers();
  const syncs = [startup.promise, manual.promise];
  const revealed = [];
  let prepareInstall;
  const mock = new Map([
    ['electron', {
      app, BrowserWindow,
      ipcMain: { handle: (name, handler) => handlers.set(name, handler) },
      shell: { showItemInFolder: target => revealed.push(target) },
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
      return { getStatus: () => status, sync: () => syncs.shift(), resolveRevealPath: () => '/verified/SKILL.md' };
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
  assert.equal(syncs.length, 1, 'startup accepted one sync');
  const invoke = handlers.get('core:invoke');
  assert.throws(() => invoke({ ...origin, senderFrame: { ...frame } }, { method: 'get_agent_skill_status' }), /Invalid native request origin/);
  assert.equal(invoke(origin, { method: 'get_agent_skill_status' }), status);
  invoke(origin, { method: 'reveal_agent_skill', params: { path: '/untrusted' } });
  assert.deepEqual(revealed, ['/verified/SKILL.md']);
  const accepted = invoke(origin, { method: 'sync_agent_skill' });
  let drained = false;
  const update = prepareInstall({ isCurrent: () => true }).then(() => { drained = true; });
  assert.throws(() => invoke(origin, { method: 'sync_agent_skill' }), /preparing to install an update/);
  assert.equal(invoke(origin, { method: 'get_agent_skill_status' }), status);
  startup.resolve(status);
  await tick();
  assert.equal(syncs.length, 0, 'the accepted renderer sync still runs');
  assert.equal(drained, false);
  manual.resolve(status);
  assert.equal(await accepted, status);
  await update;
  assert.equal(drained, true);
});
