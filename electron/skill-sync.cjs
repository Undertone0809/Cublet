const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { randomUUID } = require('node:crypto');
const { execFileSync } = require('node:child_process');
const { setTimeout: delay } = require('node:timers/promises');
const { readBoundedFile, readResourceSkillTree, readSkillTree } = require('./skill-tree.cjs');
const { checkedDirectory, checkedReleaseRoot, identity, markStage, ownedRelease, pruneRelease, pruneStage } = require('./skill-prune.cjs');

const TARGETS = [
  ['agents', 'Standard (~/.agents)', '.agents', true],
  ['claude', 'Claude Code', '.claude'],
  ['codex', 'Codex', '.codex'],
  ['cursor', 'Cursor', '.cursor'],
  ['antigravity', 'Antigravity', '.gemini/antigravity-cli'],
  ['trae', 'Trae', '.trae'],
  ['hermes', 'Hermes', '.hermes'],
  ['openclaw', 'OpenClaw', '.openclaw'],
  ['windsurf', 'Windsurf', '.codeium/windsurf'],
];
const DIGEST = /^[a-f0-9]{16}$/;
const RECEIPT_MAX_BYTES = 64 * 1024;
const digest = tree => tree.sha256.slice(0, 16);
const temporary = name => `.${name}-${process.pid}-${randomUUID()}`;
const realpath = fs.realpathSync.native;

function lstat(file, options) {
  try { return fs.lstatSync(file, options); }
  catch (error) { if (error.code !== 'ENOENT') throw error; }
}

function inside(base, file) {
  const rel = path.relative(base, file);
  return !path.isAbsolute(rel) && rel !== '..' && !rel.startsWith(`..${path.sep}`);
}

function isEphemeral(file) {
  return file.split(path.sep).includes('AppTranslocation')
    || ['/Volumes', '/tmp', '/private/tmp', '/var/folders', '/private/var/folders'].some(root => inside(root, file));
}

// Resolve existing ancestors too, so an absent child cannot hide a symlink in
// its parent or make an ephemeral override look permanent.
function canonicalAnchor(file) {
  if (lstat(file)) return { base: realpath(file), parts: [] };
  const parent = path.dirname(file);
  if (parent === file) return { base: file, parts: [] };
  const anchor = canonicalAnchor(parent);
  return { base: anchor.base, parts: [...anchor.parts, path.basename(file)] };
}

function canonicalPath(file) {
  const anchor = canonicalAnchor(file);
  return path.join(anchor.base, ...anchor.parts);
}

// Only clients may redirect directories, and only to canonical locations still
// inside discoveryHome. Mutations use the validated physical parent.
function directoryBelow(base, parts, { create = false, allowLinks = false } = {}) {
  let dir = base;
  for (const part of parts) {
    dir = path.join(dir, part);
    let info = lstat(dir);
    if (!info && create) {
      try { fs.mkdirSync(dir); }
      catch (error) { if (error.code !== 'EEXIST') throw error; }
      info = lstat(dir);
    }
    if (!info) continue;
    if (allowLinks && info.isSymbolicLink()) {
      dir = realpath(dir);
      if (!inside(base, dir)) throw new Error('Client directory resolves outside the discovery home');
      info = fs.lstatSync(dir);
    }
    if (!info.isDirectory()) throw new Error(`Expected a directory, not a link or file: ${dir}`);
  }
  return dir;
}

function inspectReceipt(store) {
  const file = path.join(store, 'skill-sync.json');
  if (!lstat(file)) return { receipt: null, foreign: false };
  try {
    const receipt = JSON.parse(readBoundedFile(file, RECEIPT_MAX_BYTES).toString('utf8'));
    if (receipt?.schemaVersion === 1 && receipt.skillName === 'cublet') return { receipt, foreign: false };
    return { receipt: null, foreign: true };
  } catch { return { receipt: null, foreign: true }; }
}

function publishedAt(stableLinkPath, releases) {
  try {
    if (!lstat(stableLinkPath)?.isSymbolicLink()) return null;
    const link = fs.readlinkSync(stableLinkPath);
    const name = path.basename(link);
    const target = path.join(releases, name);
    if (!DIGEST.test(name) || link !== `../releases/${name}` || realpath(stableLinkPath) !== target) return null;
    const tree = readSkillTree(target);
    return digest(tree) === path.basename(target) ? { digest: digest(tree), path: target } : null;
  } catch { return null; }
}

function linkIdentity(file) {
  const stat = lstat(file);
  return { stat, target: stat?.isSymbolicLink() ? fs.readlinkSync(file) : null };
}

function sameLink(a, b) {
  return a.target !== null && a.target === b.target
    && a.stat.dev === b.stat.dev && a.stat.ino === b.stat.ino;
}

function replaceSymlink(file, target, original) {
  const temp = path.join(path.dirname(file), temporary('cublet-link'));
  fs.symlinkSync(target, temp);
  try {
    // Do not replace a link that changed since inspection. POSIX rename itself
    // cannot compare the entry, so keep the final recheck adjacent to it.
    if (!sameLink(original, linkIdentity(file))) return false;
    fs.renameSync(temp, file);
    return true;
  } finally { fs.rmSync(temp, { force: true }); }
}

function inspectTarget(file, linkPath, { home, stableLinkPath, releases, receipt, published }) {
  const original = linkIdentity(file);
  if (!original.stat) return { status: 'missing' };
  if (original.target === null) {
    return { status: 'conflict', detail: 'Existing file or folder preserved' };
  }
  if (original.target === stableLinkPath) return { status: published ? 'synced' : 'outdated' };
  const destination = path.resolve(path.dirname(file), original.target);
  const releaseCandidate = inside(releases, destination)
    ? path.relative(releases, destination).split(path.sep)[0]
    : null;
  const isRelease = Boolean(releaseCandidate && DIGEST.test(releaseCandidate));
  const recorded = Array.isArray(receipt?.managedLinks)
    && receipt.managedLinks.some(link => link?.linkPath === linkPath && link.target === original.target);
  if (recorded || destination === stableLinkPath || isRelease
      || destination === '/Applications/Cublet.app/Contents/Resources/skills/cublet'
      || destination === path.join(home, 'Applications/Cublet.app/Contents/Resources/skills/cublet')) {
    return {
      status: 'outdated',
      detail: 'Existing link preserved. Remove it and sync again to use the current Skill.',
      ...(recorded && { managedTarget: original.target }),
      ...(isRelease && { pinnedRelease: releaseCandidate }),
    };
  }
  return { status: 'conflict', detail: 'Existing unrelated link preserved' };
}

function inspectTargets(config, reconcile = false) {
  return TARGETS.flatMap(([id, label, rootRel, createIfMissing]) => {
    const parts = rootRel.split('/');
    const linkPath = path.join(config.home, rootRel, 'skills', 'cublet');
    const entry = { id, label, linkPath };
    try {
      const options = { allowLinks: true };
      const root = directoryBelow(config.home, parts, options);
      if (!createIfMissing && !lstat(root)) return [];
      const skillsParts = [...parts, 'skills'];
      let parent = directoryBelow(config.home, skillsParts, options);
      if (inside(config.store, parent)) throw new Error('Client directory overlaps the Skill publish root');
      let file = path.join(parent, 'cublet');
      let result = inspectTarget(file, linkPath, config);
      if (reconcile && result.status === 'missing') {
        parent = directoryBelow(config.home, skillsParts, { ...options, create: true });
        if (inside(config.store, parent)) throw new Error('Client directory overlaps the Skill publish root');
        file = path.join(parent, 'cublet');
        try { fs.symlinkSync(config.stableLinkPath, file); }
        catch (error) { if (error.code !== 'EEXIST') throw error; }
        result = inspectTarget(file, linkPath, config);
        // Don't replace whatever appeared in an EEXIST race.
      }
      // Only missing entries are created. POSIX rename/unlink cannot replace
      // a client symlink conditionally, and normal upgrades need no migration.
      return [{
        ...entry, status: result.status, ...(result.detail && { detail: result.detail }),
        ...(reconcile && {
          managedTarget: result.status === 'synced' ? config.stableLinkPath : result.managedTarget,
          ...(result.pinnedRelease && { pinnedRelease: result.pinnedRelease }),
        }),
      }];
    } catch (error) {
      return [{ ...entry, status: 'error', detail: error.code ? `Cannot access client Skill path (${error.code})` : error.message }];
    }
  });
}

function publish(tree, root) {
  const hash = digest(tree);
  const target = path.join(root.path, hash);
  checkedReleaseRoot(root);
  const verify = directory => {
    if (readSkillTree(directory).sha256 !== tree.sha256) throw new Error('Published Skill snapshot differs from the bundled tree');
  };
  const occupied = lstat(target, { bigint: true });
  if (occupied) {
    try { verify(target); return null; }
    catch { /* Stage a replacement before moving the damaged entry. */ }
  }
  const name = temporary('stage');
  const stage = path.join(root.path, name);
  const snapshot = path.join(stage, 'snapshot');
  fs.mkdirSync(stage, { mode: 0o700 });
  try {
    markStage(stage, name);
    for (const [name, bytes] of tree.files) {
      const file = path.join(snapshot, name);
      fs.mkdirSync(path.dirname(file), { recursive: true });
      fs.writeFileSync(file, bytes, { flag: 'wx' });
    }
    verify(snapshot);
    const id = identity(fs.lstatSync(snapshot, { bigint: true }));
    checkedReleaseRoot(root);
    if (occupied) {
      // mkdir exclusively reserves the quarantine name. A directory can
      // replace our empty reservation, but cannot overwrite a foreign file or
      // a directory with contents. Keep other entry types inside the reservation.
      const quarantine = path.join(root.path, `${hash}.damaged-${process.pid}-${randomUUID()}`);
      const current = lstat(target, { bigint: true });
      if (!current || identity(current) !== identity(occupied)) throw new Error('Damaged Skill snapshot changed during repair');
      fs.mkdirSync(quarantine, { mode: 0o700 });
      const reservation = fs.lstatSync(quarantine, { bigint: true });
      checkedReleaseRoot(root);
      if (!reservation.isDirectory() || identity(fs.lstatSync(quarantine, { bigint: true })) !== identity(reservation)) {
        throw new Error('Skill snapshot quarantine changed during repair');
      }
      fs.renameSync(target, occupied.isDirectory() ? quarantine : path.join(quarantine, 'snapshot'));
    }
    try { fs.renameSync(snapshot, target); }
    catch (error) {
      if (!['EEXIST', 'ENOTEMPTY'].includes(error.code)) throw error;
      verify(target);
      return null; // Do not claim a release created by another process.
    }
    return { digest: hash, id };
  } finally { pruneStage(root, name, { immediate: true }); }
}

function prune(root, active, receipt, created, pinned = new Set()) {
  const known = Array.isArray(receipt?.knownReleases) ? receipt.knownReleases.slice(0, 16) : [];
  const owned = known.filter(record => DIGEST.test(record?.digest) && /^\d+:\d+$/.test(record?.id)
    && ownedRelease(root, record));
  const current = created ?? owned.find(record => record.digest === active);
  const previous = owned.find(record => record.digest !== active);
  const retained = [];
  const seen = new Set();
  const keep = record => {
    if (!record || seen.has(record.digest)) return;
    seen.add(record.digest);
    retained.push(record);
  };
  keep(current);
  keep(previous);
  for (const record of owned) {
    if (pinned.has(record.digest)) keep(record);
  }
  for (const record of owned) {
    if (!seen.has(record.digest)) pruneRelease(root, record);
  }
  checkedReleaseRoot(root);
  for (const name of fs.readdirSync(root.path)) pruneStage(root, name);
  return retained;
}

// Serialize pointer/receipt writes and pruning across packaged instances. A
// killed publisher leaves the old pointer or a complete new release, not a
// partially materialized tree.
function lockStore(store) {
  const directory = path.join(store, '.skill-sync-lock');
  const owner = `${process.pid}-${randomUUID()}`;
  const marker = path.join(directory, owner);
  const removeEmpty = () => {
    try { fs.rmdirSync(directory); }
    catch (error) { if (!['ENOENT', 'ENOTEMPTY', 'EEXIST'].includes(error.code)) throw error; }
  };
  for (let attempt = 0; attempt < 3; attempt++) {
    try {
      fs.mkdirSync(directory);
    } catch (error) {
      if (error.code !== 'EEXIST') throw error;
      if (!lstat(directory)?.isDirectory()) return null;
      let owners;
      try { owners = fs.readdirSync(directory); }
      catch (error) { if (error.code === 'ENOENT') continue; throw error; }
      for (const name of owners) {
        const pid = Number(name.match(/^([1-9]\d*)-[\da-f-]+$/)?.[1]);
        if (!Number.isSafeInteger(pid)) return null;
        try { process.kill(pid, 0); return null; }
        catch (error) { if (error.code !== 'ESRCH') return null; }
        // Delete only the exact stale marker, not a successor's lock.
        fs.rmSync(path.join(directory, name), { force: true });
      }
      removeEmpty();
      continue;
    }
    try { fs.writeFileSync(marker, '', { flag: 'wx', mode: 0o600 }); }
    catch (error) { if (error.code === 'ENOENT') continue; throw error; }
    const release = () => { fs.rmSync(marker, { force: true }); removeEmpty(); };
    // A reaper may have taken an empty directory before our marker was
    // created. In that case, only a sole owner can enter the critical section.
    const owners = fs.readdirSync(directory);
    if (owners.length === 1 && owners[0] === owner) return release;
    release();
  }
  return null;
}

function writeReceipt(store, receipt) {
  const temp = path.join(store, temporary('skill-sync'));
  try {
    fs.writeFileSync(temp, `${JSON.stringify(receipt, null, 2)}\n`, { flag: 'wx', mode: 0o600 });
    fs.renameSync(temp, path.join(store, 'skill-sync.json'));
  } finally { fs.rmSync(temp, { force: true }); }
}

function newerInstallation(apps, current, version, receipt, published) {
  // An in-place rollback still works. If both approved paths are installed,
  // the older one must not repoint the shared discovery entry on launch.
  const parts = value => /^\d+\.\d+\.\d+$/.test(value) ? value.split('.').map(Number) : [];
  const currentVersion = parts(version);
  const previousVersion = parts(receipt?.appVersion);
  const difference = previousVersion.map((part, index) => part - currentVersion[index]).find(value => value !== 0);
  if (!(difference > 0) || !published || published.digest !== receipt.bundleDigest) return false;
  return apps.some(other => {
    if (other === current) return false;
    try {
      if (realpath(other) !== other) return false;
      const installed = execFileSync('/usr/bin/plutil', [
        '-extract', 'CFBundleShortVersionString', 'raw', '-o', '-', path.join(other, 'Contents/Info.plist'),
      ], { encoding: 'utf8', timeout: 1000, stdio: ['ignore', 'pipe', 'ignore'] }).trim();
      return installed === receipt.appVersion
        && digest(readResourceSkillTree(path.join(other, 'Contents/Resources'))) === published.digest;
    } catch { return false; }
  });
}

function createAgentSkillSync({
  app, env = process.env, homeDir = os.homedir(), resourcesPath = process.resourcesPath,
  allowUnpackaged = false, allowCustomBundlePath = false, platform = process.platform,
  lockRetryDelayMs = 200, lockRetryAttempts = 10,
}) {
  function inspect() {
    const appVersion = app.getVersion();
    const override = env.CUBLET_SKILL_HOME;
    const testOverride = Boolean(override) && (allowCustomBundlePath || env.CUBLET_ALLOW_TEST_SKILL_SYNC === '1');
    let eligibility = env.CUBLET_DISABLE_SKILL_SYNC === '1' ? 'disabled'
      : !app.isPackaged && !allowUnpackaged ? 'dev_inactive' : 'eligible';
    let home = homeDir;
    let store = path.join(home, '.local', 'share', 'cublet');
    let publishBase, publishParts, publishAvailable = false, validHome = false, storeError;
    try {
      const discovery = env.CUBLET_SKILL_DISCOVERY_HOME ?? homeDir;
      if (!path.isAbsolute(discovery)) throw new Error('Skill discovery home must be absolute');
      home = realpath(discovery);
      if (!fs.lstatSync(home).isDirectory()) throw new Error('Invalid Skill discovery home');
      validHome = true;
      if (override !== undefined && !path.isAbsolute(override)) throw new Error('Skill home must be absolute');
      if (override) {
        const resolved = path.resolve(override);
        if (!path.basename(resolved)) throw new Error('Skill home must not be the filesystem root');
        const anchor = canonicalAnchor(resolved);
        publishBase = anchor.base;
        publishParts = anchor.parts;
      } else {
        publishBase = home;
        publishParts = ['.local', 'share', 'cublet'];
      }
      store = path.join(publishBase, ...publishParts);
      if (isEphemeral(store) && !testOverride) throw new Error('Ephemeral Skill home');
      directoryBelow(publishBase, [...publishParts, 'skills']);
      directoryBelow(publishBase, [...publishParts, 'releases']);
      publishAvailable = true;
    } catch (error) {
      storeError = error.code ? `Cannot access the Skill store or discovery home (${error.code})` : error.message;
    }
    const releases = path.join(store, 'releases');
    const stableLinkPath = path.join(store, 'skills', 'cublet');
    const receiptInfo = publishAvailable ? inspectReceipt(store) : { receipt: null, foreign: false };
    const receipt = receiptInfo.receipt;
    if (publishAvailable && receiptInfo.foreign && !storeError) {
      storeError = `Unrecognized receipt preserved at ${path.join(store, 'skill-sync.json')}`;
    }
    const published = publishAvailable ? publishedAt(stableLinkPath, releases) : null;
    let tree;
    try {
      const resources = canonicalPath(app.isPackaged
        ? resourcesPath ?? path.dirname(app.getAppPath()) : app.getAppPath());
      if (eligibility === 'eligible' && !testOverride) {
        if (isEphemeral(resources)) eligibility = 'needs_install';
        if (platform === 'darwin' && app.isPackaged) {
          const bundle = path.dirname(path.dirname(resources));
          const apps = ['/Applications/Cublet.app', path.join(home, 'Applications/Cublet.app')];
          if (resources !== path.join(bundle, 'Contents/Resources') || !apps.includes(bundle)
              || newerInstallation(apps, bundle, appVersion, receipt, published)) eligibility = 'needs_install';
        }
      }
      tree = readResourceSkillTree(resources);
    } catch { /* Missing or invalid bundle is not publishable. */ }
    if (eligibility === 'eligible' && storeError) eligibility = 'store_error';
    return { appVersion, eligibility, storeError, home, validHome, store, publishBase, publishParts, releases, stableLinkPath, receipt, published, tree };
  }

  function getStatus() {
    const config = inspect();
    const { appVersion, eligibility, storeError, published, receipt, tree, stableLinkPath } = config;
    const targets = config.validHome ? inspectTargets(config) : [];
    const bundleDigest = tree ? digest(tree) : null;
    const publishedDigest = published?.digest ?? null;
    const currentReceipt = published && receipt?.bundleDigest === publishedDigest && receipt.stableLinkPath === stableLinkPath;
    const publishedVersion = currentReceipt && typeof receipt.appVersion === 'string' ? receipt.appVersion : null;
    const state = eligibility !== 'eligible' || !tree ? 'unavailable'
      : publishedDigest !== bundleDigest || publishedVersion !== appVersion ? 'needs_sync'
      : targets.every(target => target.status === 'synced') ? 'synced' : 'partial';
    return {
      skillName: 'cublet', appVersion, bundledAvailable: Boolean(tree), eligibility, state,
      ...(eligibility === 'store_error' && { storeError }),
      publishedVersion, publishedDigest, bundleDigest, stableLinkPath, canReveal: Boolean(published),
      syncedAtMs: currentReceipt && Number.isFinite(receipt.syncedAtMs) ? receipt.syncedAtMs : null,
      targets,
    };
  }

  function syncLocked(config) {
    const { appVersion, store, releases, stableLinkPath, tree, receipt } = config;
    directoryBelow(store, ['releases'], { create: true });
    directoryBelow(store, ['skills'], { create: true });
    const root = checkedDirectory(releases);
    try {
      const created = publish(tree, root);
      checkedReleaseRoot(root);
      const target = `../releases/${digest(tree)}`;
      const original = linkIdentity(stableLinkPath);
      if (!original.stat) fs.symlinkSync(target, stableLinkPath);
      else if (original.target !== target) {
        if (!/^\.\.\/releases\/[a-f0-9]{16}$/.test(original.target ?? '')
            || !replaceSymlink(stableLinkPath, target, original)) {
          throw new Error('Stable Cublet Skill link is occupied or changed during sync');
        }
      }
      const published = publishedAt(stableLinkPath, releases);
      if (!published) throw new Error('Cannot verify the published Cublet Skill');
      const reconciled = inspectTargets({ ...config, published, receipt }, true);
      const managedLinks = reconciled
        .filter(entry => entry.managedTarget)
        .map(({ id, linkPath, managedTarget }) => ({ id, linkPath, target: managedTarget }));
      const pinned = new Set(reconciled.map(entry => entry.pinnedRelease).filter(Boolean));
      const knownReleases = prune(root, published.digest, receipt, created, pinned);
      writeReceipt(store, {
        schemaVersion: 1, skillName: 'cublet', appVersion, bundleDigest: digest(tree),
        stableLinkPath, syncedAtMs: Date.now(), managedLinks, knownReleases,
      });
    } finally { fs.closeSync(root.fd); }
  }

  async function sync() {
    for (let attempt = 0; attempt < lockRetryAttempts; attempt++) {
      if (attempt > 0) await delay(lockRetryDelayMs);
      const initial = inspect();
      if (initial.eligibility !== 'eligible' || !initial.tree) break;
      const { store, publishBase, publishParts } = initial;
      directoryBelow(publishBase, publishParts, { create: true });
      const unlock = lockStore(store);
      if (!unlock) continue;
      try {
        const config = inspect();
        if (config.eligibility === 'eligible' && config.tree && config.store === store) syncLocked(config);
      } finally { unlock(); }
      break;
    }
    return getStatus();
  }

  function resolveRevealPath() {
    const { published } = inspect();
    if (!published) throw new Error('Published Cublet Skill is unavailable');
    return path.join(published.path, 'SKILL.md');
  }

  return { getStatus, sync, resolveRevealPath };
}

module.exports = { createAgentSkillSync };
