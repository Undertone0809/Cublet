const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const childProcess = require('node:child_process');
const { randomUUID } = require('node:crypto');
const { createAgentSkillSync } = require('./skill-sync.cjs');
const { identity, markStage } = require('./skill-prune.cjs');
const { readSkillTree } = require('./skill-tree.cjs');

const mkdir = dir => fs.mkdirSync(dir, { recursive: true });
const realpath = fs.realpathSync;

function fixture(t, prefix = os.tmpdir()) {
  const root = realpath(fs.mkdtempSync(path.join(prefix, 'cublet-skill-')));
  t.after(() => fs.rmSync(root, { recursive: true, force: true }));
  const home = path.join(root, 'Home');
  const store = path.join(root, 'Store');
  const bundle = path.join(root, 'Cublet.app');
  const resources = path.join(bundle, 'Contents/Resources');
  const skill = path.join(resources, 'skills/cublet');
  const guide = path.join(skill, 'SKILL.md');
  const releases = path.join(store, 'releases');
  const stable = path.join(store, 'skills/cublet');
  const env = { CUBLET_SKILL_DISCOVERY_HOME: home, CUBLET_SKILL_HOME: store };
  const app = { isPackaged: true, getAppPath: () => path.join(resources, 'app.asar'), getVersion: () => '1.0.0' };
  mkdir(home);
  mkdir(path.join(skill, 'agents'));
  mkdir(path.join(skill, 'references'));
  fs.writeFileSync(guide, 'Cublet v1\n');
  fs.writeFileSync(path.join(skill, 'agents/openai.yaml'), 'Agent metadata\n');
  fs.writeFileSync(path.join(skill, 'references/mcp-tools.md'), 'Tools\n');
  const create = (overrides = {}) => createAgentSkillSync({ app, env, resourcesPath: resources, allowCustomBundlePath: true, ...overrides });
  return { home, root, store, bundle, resources, skill, guide, releases, stable, env, app, create };
}

const contents = file => fs.readFileSync(file, 'utf8');
const targetsById = status => Object.fromEntries(status.targets.map(item => [item.id, item]));
function snapshot(dir) {
  return fs.readdirSync(dir).sort().map(name => {
    const file = path.join(dir, name);
    const stat = fs.lstatSync(file);
    return [name, stat.mtimeMs, stat.ino, stat.isDirectory() ? snapshot(file)
      : stat.isSymbolicLink() ? fs.readlinkSync(file) : contents(file)];
  });
}

test('publishes the exact tree, a single stable pointer, and links for detected client roots only', async t => {
  const f = fixture(t);
  for (const dir of ['.claude', '.codex', '.gemini/antigravity-cli', '.codeium/windsurf', '.windsurf']) mkdir(path.join(f.home, dir));
  const sync = f.create();
  assert.equal(sync.getStatus().state, 'needs_sync');
  const status = await sync.sync();
  assert.equal(status.eligibility, 'eligible');
  assert.equal(status.state, 'synced');
  assert.equal(status.publishedVersion, '1.0.0');
  assert.equal(status.publishedDigest, status.bundleDigest);
  assert.equal(status.stableLinkPath, f.stable);
  assert.match(status.bundleDigest, /^[a-f0-9]{16}$/);
  assert.equal(fs.readlinkSync(f.stable), `../releases/${status.bundleDigest}`);
  assert.deepEqual(status.targets.map(target => target.id), ['agents', 'claude', 'codex', 'antigravity', 'windsurf']);
  for (const target of status.targets) {
    assert.equal(target.status, 'synced');
    assert.equal(fs.readlinkSync(target.linkPath), f.stable);
    for (const file of ['SKILL.md', 'agents/openai.yaml', 'references/mcp-tools.md']) {
      assert.equal(contents(path.join(target.linkPath, file)), contents(path.join(f.skill, file)));
    }
  }
  assert.equal(fs.existsSync(path.join(f.home, '.cursor')), false);
  assert.equal(fs.existsSync(path.join(f.home, '.gemini/skills')), false);
  assert.equal(targetsById(status).windsurf.linkPath, path.join(f.home, '.codeium/windsurf/skills/cublet'));
  assert.equal(fs.existsSync(path.join(f.home, '.windsurf/skills')), false);
  const receipt = JSON.parse(contents(path.join(f.store, 'skill-sync.json')));
  assert.deepEqual(receipt, {
    schemaVersion: 1, skillName: 'cublet', appVersion: '1.0.0',
    bundleDigest: status.bundleDigest, stableLinkPath: f.stable, syncedAtMs: status.syncedAtMs,
    managedLinks: status.targets.map(({ id, linkPath }) => ({ id, linkPath, target: f.stable })),
    knownReleases: [{
      digest: status.bundleDigest,
      id: identity(fs.lstatSync(path.join(f.releases, status.bundleDigest), { bigint: true })),
    }],
  });
  assert.equal(contents(path.join(f.releases, status.bundleDigest, 'SKILL.md')), 'Cublet v1\n');
});

test('upgrade and rollback switch one pointer, retain only the previous release, and survive app removal', async t => {
  const f = fixture(t);
  mkdir(path.join(f.home, '.codex'));
  const sync = f.create();
  const v1 = await sync.sync();
  const inodes = v1.targets.map(({ linkPath }) => fs.lstatSync(linkPath).ino);
  f.app.getVersion = () => '2.0.0';
  fs.writeFileSync(f.guide, 'Cublet v2\n');
  assert.equal(sync.getStatus().state, 'needs_sync');
  const v2 = await sync.sync();
  assert.equal(v2.publishedVersion, '2.0.0');
  assert.notEqual(v1.publishedDigest, v2.publishedDigest);
  assert.deepEqual(fs.readdirSync(f.releases).sort(), [v1.publishedDigest, v2.publishedDigest].sort());
  for (const [i, target] of v2.targets.entries()) {
    assert.equal(contents(path.join(target.linkPath, 'SKILL.md')), 'Cublet v2\n');
    assert.equal(fs.lstatSync(target.linkPath).ino, inodes[i]);
  }
  f.app.getVersion = () => '1.0.0';
  fs.writeFileSync(f.guide, 'Cublet v1\n');
  assert.equal((await sync.sync()).publishedDigest, v1.publishedDigest);
  f.app.getVersion = () => '3.0.0';
  fs.writeFileSync(f.guide, 'Cublet v3\n');
  const v3 = await sync.sync();
  assert.deepEqual(fs.readdirSync(f.releases).sort(), [v1.publishedDigest, v3.publishedDigest].sort());
  fs.renameSync(f.bundle, path.join(f.root, 'Moved.app'));
  fs.rmSync(path.join(f.root, 'Moved.app'), { recursive: true });
  const before = snapshot(f.root);
  assert.equal((await sync.sync()).bundledAvailable, false);
  assert.equal(sync.getStatus().publishedDigest, v3.publishedDigest);
  assert.equal(contents(path.join(f.stable, 'SKILL.md')), 'Cublet v3\n');
  for (const target of v3.targets) assert.equal(contents(path.join(target.linkPath, 'SKILL.md')), 'Cublet v3\n');
  assert.deepEqual(snapshot(f.root), before);
});

test('eligibility is enforced by sync without writing, including dev, disabled, and canonical path guards', async t => {
  const f = fixture(t, __dirname);
  const clean = { ...f.env };
  delete clean.CUBLET_SKILL_HOME;
  const before = snapshot(f.root);
  for (const resourcesPath of [
    '/Volumes/Cublet/Cublet.app/Contents/Resources',
    '/Applications/Cublet Update QA arm64 123.app/Contents/Resources',
    '/private/tmp/Cublet.app/Contents/Resources',
    '/tmp/Cublet.app/Contents/Resources',
    '/private/var/folders/zz/AppTranslocation/X/Cublet.app/Contents/Resources',
    '/var/folders/zz/staging/Cublet.app/Contents/Resources',
    path.join(f.root, 'AppTranslocation/Cublet.app/Contents/Resources'),
    f.resources,
  ]) {
    const sync = f.create({ env: clean, platform: 'darwin', allowCustomBundlePath: false, resourcesPath });
    assert.equal(sync.getStatus().eligibility, 'needs_install', resourcesPath);
    assert.equal((await sync.sync()).eligibility, 'needs_install', resourcesPath);
  }
  const disabled = f.create({ env: { ...f.env, CUBLET_DISABLE_SKILL_SYNC: '1' } });
  assert.equal((await disabled.sync()).eligibility, 'disabled');
  const dev = f.create({ app: { ...f.app, isPackaged: false, getAppPath: () => f.resources } });
  assert.equal((await dev.sync()).eligibility, 'dev_inactive');
  const relative = f.create({ env: { ...f.env, CUBLET_SKILL_HOME: 'relative' } });
  assert.equal((await relative.sync()).eligibility, 'store_error');
  const relativeDiscovery = f.create({ env: { ...f.env, CUBLET_SKILL_DISCOVERY_HOME: 'relative' } });
  assert.equal((await relativeDiscovery.sync()).eligibility, 'store_error');
  assert.deepEqual(snapshot(f.root), before);
});

test('test override requires an explicit absolute publish root, and unpackaged requires separate opt-in', async t => {
  const f = fixture(t);
  const before = snapshot(f.root);
  const app = { ...f.app, isPackaged: false, getAppPath: () => f.resources };
  assert.equal((await f.create({ app, allowUnpackaged: true, allowCustomBundlePath: false }).sync()).eligibility, 'needs_install');
  assert.equal((await f.create({ env: { CUBLET_SKILL_DISCOVERY_HOME: f.home }, allowCustomBundlePath: true }).sync()).eligibility, 'needs_install');
  assert.deepEqual(snapshot(f.root), before);
  assert.equal((await f.create({ app, allowUnpackaged: true, allowCustomBundlePath: false,
    env: { ...f.env, CUBLET_ALLOW_TEST_SKILL_SYNC: '1' } }).sync()).state, 'synced');
});

test('a canonical Home Applications install uses the default durable store', async t => {
  const f = fixture(t, __dirname);
  const apps = path.join(f.home, 'Applications');
  const installed = path.join(apps, 'Cublet.app');
  const alias = path.join(f.root, 'HomeAlias');
  mkdir(apps);
  fs.renameSync(f.bundle, installed);
  fs.symlinkSync(f.home, alias);
  const create = resourcesPath => f.create({
    env: { CUBLET_SKILL_DISCOVERY_HOME: alias },
    platform: 'darwin', allowCustomBundlePath: false, resourcesPath,
  });
  const status = await create(path.join(alias, 'Applications/Cublet.app/Contents/Resources')).sync();
  assert.equal(status.state, 'synced');
  assert.equal(status.stableLinkPath, path.join(f.home, '.local/share/cublet/skills/cublet'));
  const qa = path.join(apps, 'Cublet Update QA arm64 123.app');
  fs.renameSync(installed, qa);
  fs.symlinkSync(qa, installed);
  const before = snapshot(f.root);
  assert.equal((await create(path.join(installed, 'Contents/Resources')).sync()).eligibility, 'needs_install');
  assert.deepEqual(snapshot(f.root), before);
});

test('preserves custom entries and never rewrites even known older client links', async t => {
  const f = fixture(t);
  const link = rel => {
    const full = path.join(f.home, rel, 'skills/cublet');
    mkdir(path.dirname(full));
    return full;
  };
  const directory = link('.claude');
  mkdir(directory);
  fs.writeFileSync(path.join(directory, 'SKILL.md'), 'user guide');
  const file = link('.codex');
  fs.writeFileSync(file, 'user file');
  const foreign = link('.cursor');
  const dangling = link('.trae');
  const external = path.join(f.root, 'Pinned/Cublet.app/Contents/Resources/skills/cublet');
  mkdir(external);
  fs.symlinkSync(external, foreign);
  fs.symlinkSync('/does-not-exist/other/skill', dangling);
  const owned = link('.hermes');
  const approvedBundlePath = path.join(f.home, 'Applications/Cublet.app/Contents/Resources/skills/cublet');
  fs.symlinkSync(approvedBundlePath, owned);
  const obsolete = link('.openclaw');
  fs.symlinkSync(path.join(f.releases, '1111111111111111'), obsolete);
  const recorded = link('.codeium/windsurf');
  const recordedTarget = '/old/custom/publish/cublet';
  fs.symlinkSync(recordedTarget, recorded);
  mkdir(f.store);
  fs.writeFileSync(path.join(f.store, 'skill-sync.json'), JSON.stringify({
    schemaVersion: 1, skillName: 'cublet', managedLinks: [{ linkPath: recorded, target: recordedTarget }],
  }));
  const sync = f.create();
  const states = targetsById(sync.getStatus());
  for (const id of ['claude', 'codex', 'cursor', 'trae']) assert.equal(states[id].status, 'conflict');
  for (const id of ['hermes', 'openclaw', 'windsurf']) assert.equal(states[id].status, 'outdated');
  const result = await sync.sync();
  assert.equal(result.state, 'partial');
  for (const id of ['claude', 'codex', 'cursor', 'trae']) assert.equal(targetsById(result)[id].status, 'conflict');
  for (const id of ['hermes', 'openclaw', 'windsurf']) assert.equal(targetsById(result)[id].status, 'outdated');
  assert.equal(fs.readlinkSync(owned), approvedBundlePath);
  assert.equal(fs.readlinkSync(obsolete), path.join(f.releases, '1111111111111111'));
  assert.equal(fs.readlinkSync(recorded), recordedTarget);
  assert.equal(contents(path.join(directory, 'SKILL.md')), 'user guide');
  assert.equal(contents(file), 'user file');
  assert.equal(fs.readlinkSync(foreign), external);
  assert.equal(fs.readlinkSync(dangling), '/does-not-exist/other/skill');
});

test('rejects escaping client directory symlinks and allows an internal alias', async t => {
  const f = fixture(t);
  const outside = path.join(f.root, 'Outside');
  const internal = path.join(f.home, 'Client');
  mkdir(outside);
  mkdir(internal);
  fs.symlinkSync(outside, path.join(f.home, '.claude'));
  mkdir(path.join(f.home, '.codex'));
  fs.symlinkSync(outside, path.join(f.home, '.codex/skills'));
  fs.symlinkSync(internal, path.join(f.home, '.cursor'));
  const targets = targetsById(await f.create().sync());
  assert.equal(targets.claude.status, 'error');
  assert.equal(targets.codex.status, 'error');
  assert.equal(targets.cursor.status, 'synced');
  assert.equal(fs.readlinkSync(path.join(internal, 'skills/cublet')), f.stable);
  assert.deepEqual(fs.readdirSync(outside), []);
});

test('does not overwrite a foreign link that won the initial creation race', async t => {
  const f = fixture(t);
  const destination = path.join(f.home, '.agents/skills/cublet');
  const symlink = fs.symlinkSync;
  t.mock.method(fs, 'symlinkSync', (target, filename) => {
    if (filename === destination) symlink('/someone/elses-skill', filename);
    return symlink(target, filename);
  });
  const result = await f.create().sync();
  assert.equal(result.state, 'partial');
  assert.equal(result.targets[0].status, 'conflict');
  assert.equal(fs.readlinkSync(destination), '/someone/elses-skill');
});

test('does not overwrite a regular file created concurrently at a missing destination', async t => {
  const f = fixture(t);
  const destination = path.join(f.home, '.agents/skills/cublet');
  mkdir(path.dirname(destination));
  const symlink = fs.symlinkSync;
  t.mock.method(fs, 'symlinkSync', (target, filename) => {
    if (filename === destination) fs.writeFileSync(destination, 'custom content', { flag: 'wx' });
    return symlink(target, filename);
  });
  assert.equal((await f.create().sync()).targets[0].status, 'conflict');
  assert.equal(contents(destination), 'custom content');
});

test('a live publisher is not interrupted and a stale lock can be recovered', async t => {
  const f = fixture(t);
  const lock = path.join(f.store, '.skill-sync-lock');
  mkdir(lock);
  const activeMarker = path.join(lock, `${process.pid}-a-b`);
  fs.writeFileSync(activeMarker, '');
  const sync = f.create({ lockRetryAttempts: 1 });
  const before = snapshot(f.root);
  assert.equal((await sync.sync()).state, 'needs_sync');
  assert.deepEqual(snapshot(f.root), before);
  fs.unlinkSync(activeMarker);
  const stalePid = 999999;
  fs.writeFileSync(path.join(lock, `${stalePid}-a-b`), '');
  const kill = process.kill;
  t.mock.method(process, 'kill', (pid, signal) => {
    if (pid === stalePid) throw Object.assign(new Error('dead process'), { code: 'ESRCH' });
    return kill(pid, signal);
  });
  assert.equal((await sync.sync()).state, 'synced');
  assert.equal(fs.existsSync(lock), false);
});

test('reuses a complete snapshot after a concurrent ENOTEMPTY and never publishes an invalid source', async t => {
  const f = fixture(t);
  const rename = fs.renameSync;
  t.mock.method(fs, 'renameSync', (from, to) => {
    if (path.basename(path.dirname(from)).startsWith('.stage-') && path.basename(from) === 'snapshot') {
      fs.cpSync(from, to, { recursive: true });
      throw Object.assign(new Error('concurrent snapshot exists'), { code: 'ENOTEMPTY' });
    }
    return rename(from, to);
  });
  const sync = f.create();
  assert.equal((await sync.sync()).state, 'synced');
  assert.deepEqual(JSON.parse(contents(path.join(f.store, 'skill-sync.json'))).knownReleases, []);
  assert.ok(fs.readdirSync(f.releases).every(name => !name.startsWith('.stage-')));
  const file = path.join(f.skill, 'references/mcp-tools.md');
  fs.unlinkSync(file);
  fs.symlinkSync(f.guide, file);
  const before = snapshot(f.root);
  const status = await sync.sync();
  assert.equal(status.bundledAvailable, false);
  assert.equal(status.publishedDigest, sync.getStatus().publishedDigest);
  assert.ok(status.publishedDigest);
  assert.deepEqual(snapshot(f.root), before);
});

test('getStatus is read-only on a fresh, published, and tampered installation', async t => {
  const f = fixture(t);
  const sync = f.create();
  const before = snapshot(f.root);
  assert.equal(sync.getStatus().targets[0].status, 'missing');
  assert.equal(sync.getStatus().publishedDigest, null);
  assert.deepEqual(snapshot(f.root), before);
  const published = await sync.sync();
  const healthy = snapshot(f.root);
  assert.deepEqual(sync.getStatus(), published);
  assert.deepEqual(snapshot(f.root), healthy);
  const publishedGuide = path.join(f.releases, published.publishedDigest, 'SKILL.md');
  fs.writeFileSync(publishedGuide, 'changed bytes');
  const damaged = snapshot(f.root);
  const status = sync.getStatus();
  assert.equal(status.publishedDigest, null);
  assert.equal(status.targets[0].status, 'outdated');
  assert.deepEqual(snapshot(f.root), damaged);
});

test('prunes only owned, valid manifests and expired, marked stages', async t => {
  const f = fixture(t);
  const sync = f.create();
  const v1 = await sync.sync();
  const oldRelease = path.join(f.releases, v1.publishedDigest);
  fs.writeFileSync(path.join(oldRelease, 'user-file'), 'do not prune');
  const unownedTemp = path.join(f.root, 'Unowned');
  fs.cpSync(f.skill, unownedTemp, { recursive: true });
  fs.writeFileSync(path.join(unownedTemp, 'SKILL.md'), 'valid but unowned snapshot');
  const unowned = path.join(f.releases, readSkillTree(unownedTemp).sha256.slice(0, 16));
  fs.renameSync(unownedTemp, unowned);
  const old = new Date(Date.now() - 301_000);
  function stage(marked, expired, foreign = false) {
    const name = `.stage-${process.pid}-${randomUUID()}`;
    const dir = path.join(f.releases, name);
    fs.cpSync(f.skill, path.join(dir, 'snapshot'), { recursive: true });
    if (marked) markStage(dir, name);
    if (foreign) fs.writeFileSync(path.join(dir, 'snapshot/foreign.md'), 'keep');
    if (expired) fs.utimesSync(dir, old, old);
    return dir;
  }
  const foreignStage = stage(false, true);
  const contaminated = stage(true, true, true);
  const fresh = stage(true, false);
  const expired = stage(true, true);
  const outside = path.join(f.root, 'Foreign release');
  fs.cpSync(f.skill, outside, { recursive: true });
  const unknownLink = path.join(f.releases, '0123456789abcdef');
  fs.symlinkSync(outside, unknownLink);
  const before = [oldRelease, unowned, foreignStage, contaminated, fresh, outside].map(snapshot);
  fs.writeFileSync(f.guide, 'Cublet v2\n');
  const v2 = await sync.sync();
  fs.writeFileSync(f.guide, 'Cublet v3\n');
  const v3 = await sync.sync();
  assert.equal(fs.existsSync(expired), false);
  assert.equal(fs.readlinkSync(unknownLink), outside);
  assert.deepEqual([oldRelease, unowned, foreignStage, contaminated, fresh, outside].map(snapshot), before);
  const receipt = JSON.parse(contents(path.join(f.store, 'skill-sync.json')));
  assert.deepEqual(receipt.knownReleases.map(({ digest }) => digest), [v3.publishedDigest, v2.publishedDigest]);
});

test('pruning cannot follow a release root replaced after parent validation', async t => {
  const f = fixture(t);
  const sync = f.create();
  const v1 = await sync.sync();
  fs.writeFileSync(f.guide, 'Cublet v2\n');
  await sync.sync();
  const outside = path.join(f.root, 'Foreign releases');
  fs.cpSync(f.releases, outside, { recursive: true });
  const outsideBefore = snapshot(outside);
  const parked = path.join(f.store, 'parked-releases');
  const execFile = childProcess.execFileSync;
  let exercised = false;
  t.mock.method(childProcess, 'execFileSync', (command, args, options) => {
    const plan = JSON.parse(options.input);
    if (plan.groups.at(-1).entries[0].name !== v1.publishedDigest) return execFile(command, args, options);
    exercised = true;
    fs.renameSync(f.releases, parked);
    fs.symlinkSync(outside, f.releases);
    try {
      return execFile(command, args, options);
    } finally {
      fs.unlinkSync(f.releases);
      fs.renameSync(parked, f.releases);
    }
  });
  fs.writeFileSync(f.guide, 'Cublet v3\n');
  assert.equal((await sync.sync()).state, 'synced');
  assert.equal(exercised, true);
  assert.deepEqual(snapshot(outside), outsideBefore);
  assert.equal(contents(path.join(f.releases, v1.publishedDigest, 'SKILL.md')), 'Cublet v1\n');
});

test('a damaged active snapshot is quarantined intact and republished without changing client links', async t => {
  const f = fixture(t);
  const sync = f.create();
  const original = await sync.sync();
  const file = path.join(f.releases, original.publishedDigest, 'SKILL.md');
  const client = original.targets[0].linkPath;
  const clientId = identity(fs.lstatSync(client, { bigint: true }));
  fs.writeFileSync(file, 'user-edited text');
  fs.writeFileSync(path.join(path.dirname(file), 'notes.txt'), 'user notes');
  const damaged = snapshot(path.dirname(file));
  assert.equal(sync.getStatus().state, 'needs_sync');
  const result = await sync.sync();
  assert.equal(result.state, 'synced');
  assert.equal(result.publishedDigest, original.publishedDigest);
  assert.equal(contents(file), 'Cublet v1\n');
  assert.equal(identity(fs.lstatSync(client, { bigint: true })), clientId);
  const quarantined = fs.readdirSync(f.releases).find(name => name.startsWith(`${result.publishedDigest}.damaged-`));
  assert.ok(quarantined);
  assert.deepEqual(snapshot(path.join(f.releases, quarantined)), damaged);
});

test('oversized damaged guide files do not prevent repair', async t => {
  const f = fixture(t);
  const sync = f.create();
  const initial = await sync.sync();
  const publishedGuide = path.join(f.releases, initial.publishedDigest, 'SKILL.md');
  fs.truncateSync(publishedGuide, 2 * 1024 * 1024);
  assert.equal(sync.getStatus().state, 'needs_sync');
  assert.equal((await sync.sync()).state, 'synced');
  const quarantined = fs.readdirSync(f.releases).find(name => name.startsWith(`${initial.publishedDigest}.damaged-`));
  assert.equal(fs.statSync(path.join(f.releases, quarantined, 'SKILL.md')).size, 2 * 1024 * 1024);
  assert.equal(contents(publishedGuide), 'Cublet v1\n');
});

test('startup sync retries once a live publisher releases its lock', async t => {
  const f = fixture(t);
  const lock = path.join(f.store, '.skill-sync-lock');
  const marker = path.join(lock, `${process.pid}-a-b`);
  mkdir(lock);
  fs.writeFileSync(marker, '');
  const sync = f.create({ lockRetryDelayMs: 0, lockRetryAttempts: 2 });
  const pending = sync.sync();
  assert.equal(sync.getStatus().state, 'needs_sync');
  assert.equal(fs.existsSync(marker), true);
  fs.unlinkSync(marker);
  fs.rmdirSync(lock);
  assert.equal((await pending).state, 'synced');
  assert.equal(fs.existsSync(lock), false);
});

test('ignores redirected, special, oversized and growing receipts without path reads', async t => {
  const f = fixture(t);
  const sync = f.create();
  await sync.sync();
  const receipt = path.join(f.store, 'skill-sync.json');
  const external = path.join(f.root, 'External receipt');
  fs.renameSync(receipt, external);
  fs.symlinkSync(external, receipt);
  assert.equal(sync.getStatus().publishedVersion, null);
  fs.unlinkSync(receipt);
  childProcess.execFileSync('mkfifo', [receipt]);
  const open = fs.openSync;
  let examined = 0;
  t.mock.method(fs, 'openSync', (file, flags, ...args) => {
    if (file === receipt) {
      assert.equal(flags, fs.constants.O_RDONLY | fs.constants.O_NOFOLLOW | fs.constants.O_NONBLOCK);
      examined++;
    }
    return open(file, flags, ...args);
  });
  assert.equal(sync.getStatus().publishedVersion, null);
  fs.unlinkSync(receipt);
  fs.writeFileSync(receipt, contents(external).padEnd(64 * 1024 + 1, ' '));
  assert.equal(sync.getStatus().publishedVersion, null);
  const stat = fs.fstatSync;
  t.mock.method(fs, 'fstatSync', (fd, options) => {
    const result = stat(fd, options);
    if (result.size > 64 * 1024 && !options) result.size = 0;
    return result;
  });
  assert.equal(sync.getStatus().publishedVersion, null);
  assert.equal(examined, 3);
});

test('an eligible Applications install with an unusable store reports store_error without writing', async t => {
  const f = fixture(t, __dirname);
  const installed = path.join(f.home, 'Applications/Cublet.app');
  mkdir(path.dirname(installed));
  fs.renameSync(f.bundle, installed);
  fs.symlinkSync(f.root, path.join(f.home, '.local'));
  const sync = f.create({
    allowCustomBundlePath: false, platform: 'darwin',
    resourcesPath: path.join(installed, 'Contents/Resources'),
    env: { CUBLET_SKILL_DISCOVERY_HOME: f.home },
  });
  const before = snapshot(f.root);
  const status = await sync.sync();
  assert.equal(status.bundledAvailable, true);
  assert.equal(status.eligibility, 'store_error');
  assert.equal(status.state, 'unavailable');
  assert.match(status.storeError, /\.local/);
  assert.deepEqual(snapshot(f.root), before);
});

test('creates nested absent parent directories when CUBLET_SKILL_HOME points deeper than one level', async t => {
  const f = fixture(t);
  const nestedStore = path.join(f.home, '.local', 'share', 'cublet');
  const sync = f.create({
    env: { CUBLET_SKILL_DISCOVERY_HOME: f.home, CUBLET_SKILL_HOME: nestedStore },
  });
  const status = await sync.sync();
  assert.equal(status.state, 'synced');
  assert.equal(status.stableLinkPath, path.join(nestedStore, 'skills', 'cublet'));
  assert.equal(contents(path.join(f.home, '.agents/skills/cublet/SKILL.md')), 'Cublet v1\n');
});

test('retains older release snapshots still referenced by preserved client links', async t => {
  const f = fixture(t);
  mkdir(path.join(f.home, '.codex/skills'));
  const sync = f.create();
  const v1 = await sync.sync();
  const codexLink = path.join(f.home, '.codex/skills/cublet');
  fs.unlinkSync(codexLink);
  fs.symlinkSync(path.join(f.releases, v1.publishedDigest), codexLink);

  f.app.getVersion = () => '2.0.0';
  fs.writeFileSync(f.guide, 'Cublet v2\n');
  await sync.sync();

  f.app.getVersion = () => '3.0.0';
  fs.writeFileSync(f.guide, 'Cublet v3\n');
  const v3 = await sync.sync();
  assert.equal(v3.state, 'partial');
  assert.equal(targetsById(v3).codex.status, 'outdated');
  assert.equal(contents(path.join(codexLink, 'SKILL.md')), 'Cublet v1\n');
  assert.equal(contents(path.join(f.home, '.agents/skills/cublet/SKILL.md')), 'Cublet v3\n');
});

test('preserves unrecognized skill-sync.json receipts without overwriting them', async t => {
  const f = fixture(t);
  mkdir(f.store);
  const receiptFile = path.join(f.store, 'skill-sync.json');
  const foreign = JSON.stringify({ tool: 'other-app', keep: true });
  fs.writeFileSync(receiptFile, foreign);
  const sync = f.create();
  const status = await sync.sync();
  assert.equal(status.eligibility, 'store_error');
  assert.equal(status.state, 'unavailable');
  assert.match(status.storeError, /skill-sync\.json/);
  assert.equal(contents(receiptFile), foreign);
});

test('older approved copy reports superseded without overwriting the newer installed release', async t => {
  const f = fixture(t, __dirname);
  const systemApps = path.join(f.root, 'SystemApps');
  const userApps = path.join(f.home, 'Applications');
  const newerBundle = path.join(systemApps, 'Cublet.app');
  const olderBundle = path.join(userApps, 'Cublet.app');
  mkdir(systemApps);
  mkdir(userApps);
  fs.cpSync(f.bundle, newerBundle, { recursive: true });
  fs.cpSync(f.bundle, olderBundle, { recursive: true });
  const plist = version => `<?xml version="1.0" encoding="UTF-8"?>\n<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">\n<plist version="1.0"><dict><key>CFBundleShortVersionString</key><string>${version}</string></dict></plist>\n`;
  fs.writeFileSync(path.join(newerBundle, 'Contents/Info.plist'), plist('2.0.0'));
  fs.writeFileSync(path.join(newerBundle, 'Contents/Resources/skills/cublet/SKILL.md'), 'Cublet v2\n');
  fs.writeFileSync(path.join(olderBundle, 'Contents/Info.plist'), plist('1.0.0'));
  fs.writeFileSync(path.join(olderBundle, 'Contents/Resources/skills/cublet/SKILL.md'), 'Cublet v1\n');

  const newerSync = f.create({
    app: { ...f.app, getVersion: () => '2.0.0' },
    env: { CUBLET_SKILL_DISCOVERY_HOME: f.home },
    platform: 'darwin',
    allowCustomBundlePath: false,
    systemAppsDir: systemApps,
    resourcesPath: path.join(newerBundle, 'Contents/Resources'),
  });
  const v2 = await newerSync.sync();
  assert.equal(v2.state, 'synced');
  assert.equal(v2.publishedVersion, '2.0.0');

  const olderSync = f.create({
    app: { ...f.app, getVersion: () => '1.0.0' },
    env: { CUBLET_SKILL_DISCOVERY_HOME: f.home },
    platform: 'darwin',
    allowCustomBundlePath: false,
    systemAppsDir: systemApps,
    resourcesPath: path.join(olderBundle, 'Contents/Resources'),
  });
  const before = snapshot(f.root);
  const olderStatus = await olderSync.sync();
  assert.equal(olderStatus.eligibility, 'superseded');
  assert.equal(olderStatus.state, 'unavailable');
  assert.equal(olderStatus.publishedVersion, '2.0.0');
  assert.equal(contents(path.join(f.home, '.agents/skills/cublet/SKILL.md')), 'Cublet v2\n');
  assert.deepEqual(snapshot(f.root), before);
});
