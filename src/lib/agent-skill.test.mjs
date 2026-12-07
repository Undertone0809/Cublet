import test from 'node:test';
import assert from 'node:assert/strict';
import { parseAgentSkillStatus, selectSkillNotice } from './agent-skill.ts';

function status(overrides = {}) {
  return parseAgentSkillStatus({
    skillName: 'cublet',
    appVersion: '0.6.4',
    bundledAvailable: true,
    eligibility: 'eligible',
    state: 'synced',
    publishedVersion: '0.6.4',
    publishedDigest: 'abcdef0123456789',
    bundleDigest: 'abcdef0123456789',
    stableLinkPath: '/Users/example/.local/share/cublet/skills/cublet',
    syncedAtMs: 1765000000000,
    targets: [
      { id: 'agents', label: 'Standard (~/.agents)', linkPath: '/Users/example/.agents/skills/cublet', status: 'synced' },
    ],
    ...overrides,
  });
}

test('parseAgentSkillStatus validates payloads and filters invalid targets', () => {
  const parsed = status({
    targets: [
      { id: 'agents', label: 'Standard (~/.agents)', linkPath: '/Users/example/.agents/skills/cublet', status: 'synced' },
      { id: 'bad', label: 'Bad', linkPath: '/tmp/x', status: 'unknown' },
      null,
    ],
  });
  assert.equal(parsed.targets.length, 1);
  assert.throws(() => parseAgentSkillStatus(null), /Invalid agent skill status/);
  assert.throws(() => parseAgentSkillStatus({ skillName: 'other' }), /Unexpected skill name/);
  assert.throws(() => parseAgentSkillStatus({
    skillName: 'cublet',
    appVersion: '0.6.4',
    bundledAvailable: true,
    eligibility: 'bogus',
    state: 'synced',
    stableLinkPath: '/tmp/link',
    targets: [],
  }), /Invalid skill eligibility/);
});

test('selectSkillNotice stays silent for normal, dev, disabled, healthy superseded, and null states', () => {
  assert.equal(selectSkillNotice(null, 'zh'), null);
  assert.equal(selectSkillNotice(status(), 'zh'), null);
  assert.equal(selectSkillNotice(status({ eligibility: 'dev_inactive', state: 'unavailable' }), 'zh'), null);
  assert.equal(selectSkillNotice(status({ eligibility: 'disabled', state: 'unavailable' }), 'en'), null);
  assert.equal(selectSkillNotice(status({ eligibility: 'superseded', state: 'unavailable' }), 'zh'), null);
});

test('selectSkillNotice surfaces superseded missing clients, read errors, needs_install, missing_bundle, sync errors with details, conflicts, outdated links, and missing clients accurately', () => {
  assert.deepEqual(selectSkillNotice(status({
    eligibility: 'superseded',
    state: 'unavailable',
    targets: [
      { id: 'agents', label: 'Standard (~/.agents)', linkPath: '/a', status: 'synced' },
      { id: 'codex', label: 'Codex', linkPath: '/c', status: 'missing' },
    ],
  }), 'en'), {
    kind: 'superseded_incomplete',
    message: 'A newer Cublet copy is installed. Open the newer copy to sync the cublet Skill for: Codex.',
  });

  assert.deepEqual(selectSkillNotice(null, 'zh', true), {
    kind: 'read_error',
    message: '暂时无法读取 cublet Skill 同步状态，请稍后切换页面或退出并重新打开 Cublet。',
  });
  assert.deepEqual(selectSkillNotice(null, 'en', true), {
    kind: 'read_error',
    message: 'Couldn’t check cublet Skill sync status. Reopen this view or quit and relaunch Cublet.',
  });

  const needsInstallZh = selectSkillNotice(status({
    eligibility: 'needs_install',
    state: 'unavailable',
    targets: [{ id: 'cursor', label: 'Cursor', linkPath: '/x', status: 'conflict' }],
  }), 'zh');
  assert.deepEqual(needsInstallZh, {
    kind: 'needs_install',
    message: '将 Cublet 移入「应用程序」后退出并重新打开，即可自动同步 cublet Skill。',
  });
  assert.equal(
    selectSkillNotice(status({ eligibility: 'needs_install', state: 'unavailable' }), 'en')?.message,
    'Move Cublet to Applications, then quit and relaunch it to enable automatic cublet Skill sync.',
  );

  assert.deepEqual(selectSkillNotice(status({ bundledAvailable: false, state: 'unavailable' }), 'zh'), {
    kind: 'missing_bundle',
    message: '当前应用缺少内置 cublet Skill，请重新安装 Cublet 后再试。',
  });
  assert.deepEqual(selectSkillNotice(status({ bundledAvailable: false, state: 'unavailable' }), 'en'), {
    kind: 'missing_bundle',
    message: 'The bundled cublet Skill is missing from this app. Reinstall Cublet to restore it.',
  });

  const storeErr = selectSkillNotice(status({
    eligibility: 'store_error',
    storeError: 'Unrecognized receipt preserved at ~/.local/share/cublet/skill-sync.json',
    state: 'unavailable',
    targets: [{ id: 'cursor', label: 'Cursor', linkPath: '/x', status: 'conflict' }],
  }), 'en');
  assert.deepEqual(storeErr, {
    kind: 'error',
    message: 'Couldn’t sync the cublet Skill automatically (Unrecognized receipt preserved at ~/.local/share/cublet/skill-sync.json). Fix this, then quit and relaunch Cublet.',
  });
  assert.equal(
    selectSkillNotice(status({ state: 'needs_sync' }), 'en')?.message,
    'Couldn’t sync the cublet Skill automatically. Check your local Skill folder and permissions, then quit and relaunch Cublet.',
  );
  assert.equal(
    selectSkillNotice(status({
      state: 'partial',
      targets: [{ id: 'claude', label: 'Claude Code', linkPath: '/x', status: 'error', detail: 'Cannot access client Skill path (EACCES)' }],
    }), 'zh')?.message,
    '未能自动同步 cublet Skill（Cannot access client Skill path (EACCES)），请处理后退出并重新打开 Cublet。',
  );

  assert.deepEqual(selectSkillNotice(status({
    state: 'partial',
    targets: [
      { id: 'agents', label: 'Standard (~/.agents)', linkPath: '/a', status: 'synced' },
      { id: 'cursor', label: 'Cursor', linkPath: '/b', status: 'conflict' },
    ],
  }), 'zh'), {
    kind: 'conflict',
    message: '以下目录已有自定义 cublet Skill，已保留未覆盖：Cursor。',
  });
  assert.deepEqual(selectSkillNotice(status({
    state: 'partial',
    targets: [
      { id: 'agents', label: 'Standard (~/.agents)', linkPath: '/a', status: 'synced' },
      { id: 'codex', label: 'Codex', linkPath: '/c', status: 'outdated' },
    ],
  }), 'en'), {
    kind: 'outdated',
    message: 'Older cublet Skill links kept for: Codex — remove them, then quit and relaunch Cublet to update.',
  });
  assert.deepEqual(selectSkillNotice(status({
    state: 'partial',
    targets: [
      { id: 'claude', label: 'Claude Code', linkPath: '/a', status: 'conflict' },
      { id: 'cursor', label: 'Cursor', linkPath: '/b', status: 'missing' },
    ],
  }), 'zh'), {
    kind: 'conflict',
    message: '以下目录已有自定义 cublet Skill，已保留未覆盖：Claude Code；检测到尚未同步的客户端目录，退出并重新打开 Cublet 后即可自动同步：Cursor。',
  });
  assert.deepEqual(selectSkillNotice(status({
    state: 'partial',
    targets: [
      { id: 'agents', label: 'Standard (~/.agents)', linkPath: '/a', status: 'synced' },
      { id: 'cursor', label: 'Cursor', linkPath: '/b', status: 'missing' },
    ],
  }), 'en'), {
    kind: 'incomplete',
    message: 'Quit and relaunch Cublet to sync the cublet Skill for: Cursor.',
  });
});
