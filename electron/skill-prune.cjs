const fs = require('node:fs');
const path = require('node:path');
const childProcess = require('node:child_process');
const { SKILL_FILES, readBoundedFile, readSkillTree } = require('./skill-tree.cjs');

const STAGE_MARKER = '.cublet-stage';
const STAGE_NAME = /^\.stage-[1-9]\d*-[a-f0-9-]{36}$/;
const STAGE_AGE_MS = 5 * 60 * 1000;
const manifest = {};
for (const name of SKILL_FILES) {
  const parts = name.split('/');
  const parent = parts.length === 1 ? manifest : (manifest[parts[0]] ??= {});
  parent[parts.at(-1)] = null;
}
const stageManifest = { [STAGE_MARKER]: null, snapshot: manifest };
const identity = stat => `${stat.dev}:${stat.ino}`;
const statOf = file => fs.lstatSync(file, { bigint: true });
const markerBytes = (name, id) => `cublet-stage-v1\n${name}\n${id}\n`;

function checkedDirectory(directory) {
  const fd = fs.openSync(directory, fs.constants.O_RDONLY | fs.constants.O_DIRECTORY | fs.constants.O_NOFOLLOW);
  try {
    const stat = fs.fstatSync(fd, { bigint: true });
    if (!stat.isDirectory() || fs.realpathSync.native(directory) !== directory
        || identity(statOf(directory)) !== identity(stat)) throw new Error('Skill releases directory changed');
    return { path: directory, fd, id: identity(stat) };
  } catch (error) {
    fs.closeSync(fd);
    throw error;
  }
}

function checkedReleaseRoot(root) {
  const stat = statOf(root.path);
  if (!stat.isDirectory() || identity(stat) !== root.id || fs.realpathSync.native(root.path) !== root.path) {
    throw new Error('Skill releases directory changed');
  }
}

// Node has no unlinkat/rmdirat. In a short-lived child, use its private cwd
// as the directory anchor. Check identity *after* chdir, then only mutate
// basenames relative to that pinned directory. Never chdir in Electron main.
function applyPlan() {
  const fs = require('node:fs');
  const { join } = require('node:path');
  const { path, rootId, groups } = JSON.parse(fs.readFileSync(0, 'utf8'));
  const identity = stat => `${stat.dev}:${stat.ino}`;
  const statOf = file => fs.lstatSync(file, { bigint: true });
  const enter = (directory, id, expectedPath) => {
    const before = statOf(directory);
    if (!before.isDirectory() || identity(before) !== id) throw new Error('Skill pruning directory changed');
    process.chdir(directory);
    if (identity(statOf('.')) !== id || fs.realpathSync.native('.') !== expectedPath) throw new Error('Skill pruning directory changed');
  };
  for (const { ancestors, entries } of groups) {
    let expectedPath = path;
    enter(path, rootId, expectedPath);
    for (const { name, id } of ancestors) {
      expectedPath = join(expectedPath, name);
      enter(name, id, expectedPath);
    }
    if (ancestors.length) {
      const names = fs.readdirSync('.');
      const expected = new Set(entries.map(entry => entry.name));
      if (names.length !== expected.size || names.some(name => !expected.has(name))) {
        throw new Error('Skill pruning directory contents changed');
      }
    }
    for (const { name, id, isDir } of entries) {
      const stat = statOf(name);
      if (identity(stat) !== id || !(isDir ? stat.isDirectory() : stat.isFile())) {
        throw new Error('Skill pruning entry changed');
      }
      // POSIX cannot make this leaf comparison conditional on unlink. A
      // concurrent edit cannot redirect it outside the pinned directory.
      if (isDir) fs.rmdirSync(name);
      else fs.unlinkSync(name);
    }
  }
}

function planTree(root, ancestors, expected, groups) {
  const file = path.join(root, ...ancestors.map(entry => entry.name));
  const stat = statOf(file);
  if (!stat.isDirectory() || identity(stat) !== ancestors.at(-1).id) throw new Error('Unowned Skill directory');
  const entries = fs.readdirSync(file).map(child => {
    if (!Object.hasOwn(expected, child)) throw new Error('Unexpected Skill entry');
    const childStat = statOf(path.join(file, child));
    const childId = identity(childStat);
    const isDir = expected[child] !== null;
    if (isDir) planTree(root, [...ancestors, { name: child, id: childId }], expected[child], groups);
    else if (!childStat.isFile()) throw new Error('Unexpected Skill file type');
    return { name: child, id: childId, isDir };
  });
  groups.push({ ancestors, entries });
}

function removeTree(root, name, layout, id, verify) {
  checkedReleaseRoot(root);
  const groups = [];
  planTree(root.path, [{ name, id }], layout, groups);
  verify();
  groups.push({ ancestors: [], entries: [{ name, id, isDir: true }] });
  checkedReleaseRoot(root);
  childProcess.execFileSync(process.execPath, ['-e', `(${applyPlan.toString()})()`], {
    env: { ...process.env, ELECTRON_RUN_AS_NODE: '1', NODE_OPTIONS: '' },
    input: JSON.stringify({ path: root.path, rootId: root.id, groups }),
    stdio: ['pipe', 'ignore', 'pipe'],
    timeout: 3000,
  });
}

function ownedRelease(root, record) {
  try {
    checkedReleaseRoot(root);
    const file = path.join(root.path, record.digest);
    const stat = statOf(file);
    return stat.isDirectory() && identity(stat) === record.id
      && readSkillTree(file).sha256.slice(0, 16) === record.digest;
  } catch { return false; }
}

function pruneRelease(root, record) {
  try {
    removeTree(root, record.digest, manifest, record.id, () => {
      if (!ownedRelease(root, record)) throw new Error('Unowned Skill release');
    });
  } catch { /* Unknown, changed, or inaccessible entries are deliberately retained. */ }
}

function pruneStage(root, name, { immediate = false } = {}) {
  if (!STAGE_NAME.test(name)) return;
  try {
    checkedReleaseRoot(root);
    const directory = path.join(root.path, name);
    const stat = statOf(directory);
    if (!stat.isDirectory() || (!immediate && Date.now() - Number(stat.mtimeMs) <= STAGE_AGE_MS)) return;
    const id = identity(stat);
    removeTree(root, name, stageManifest, id, () => {
      const marker = path.join(directory, STAGE_MARKER);
      const expected = Buffer.from(markerBytes(name, id));
      if (!readBoundedFile(marker, expected.length).equals(expected)) throw new Error('Unowned Skill stage');
    });
  } catch { /* Preserve stages that do not have our marker or exact layout. */ }
}

function markStage(directory, name) {
  const id = identity(statOf(directory));
  fs.writeFileSync(path.join(directory, STAGE_MARKER), markerBytes(name, id), { flag: 'wx', mode: 0o600 });
}

module.exports = { checkedDirectory, checkedReleaseRoot, identity, markStage, ownedRelease, pruneRelease, pruneStage };
