import test from 'node:test';
import assert from 'node:assert/strict';
import { parseAgentSkillStatus } from './agent-skill.ts';

test('parseAgentSkillStatus accepts a valid synced status payload', () => {
  const parsed = parseAgentSkillStatus({
    skillName: 'cublet',
    appVersion: '0.6.4',
    bundledAvailable: true,
    eligibility: 'eligible',
    state: 'synced',
    publishedVersion: '0.6.4',
    publishedDigest: 'abcdef0123456789',
    bundleDigest: 'abcdef0123456789',
    stableLinkPath: '/Users/example/.local/share/cublet/skills/cublet',
    canReveal: true,
    syncedAtMs: 1765000000000,
    targets: [
      { id: 'agents', label: 'Standard (~/.agents)', linkPath: '/Users/example/.agents/skills/cublet', status: 'synced' },
      { id: 'claude', label: 'Claude Code', linkPath: '/Users/example/.claude/skills/cublet', status: 'conflict', detail: 'Existing custom directory preserved' },
    ],
  });

  assert.equal(parsed.skillName, 'cublet');
  assert.equal(parsed.state, 'synced');
  assert.equal(parsed.targets.length, 2);
  assert.equal(parsed.targets[1].detail, 'Existing custom directory preserved');
});

test('parseAgentSkillStatus rejects malformed payloads and filters invalid targets', () => {
  assert.throws(() => parseAgentSkillStatus(null), /Invalid agent skill status/);
  assert.throws(() => parseAgentSkillStatus({ skillName: 'other' }), /Unexpected skill name/);
  assert.throws(() => parseAgentSkillStatus({
    skillName: 'cublet',
    appVersion: '0.6.4',
    bundledAvailable: true,
    eligibility: 'bogus',
    state: 'synced',
    stableLinkPath: '/tmp/link',
    canReveal: false,
    targets: [],
  }), /Invalid skill eligibility/);

  const filtered = parseAgentSkillStatus({
    skillName: 'cublet',
    appVersion: '0.6.4',
    bundledAvailable: false,
    eligibility: 'needs_install',
    state: 'unavailable',
    publishedVersion: '',
    publishedDigest: null,
    bundleDigest: null,
    stableLinkPath: '/Users/example/.local/share/cublet/skills/cublet',
    canReveal: false,
    syncedAtMs: -1,
    targets: [
      { id: 'agents', label: 'Standard (~/.agents)', linkPath: '/Users/example/.agents/skills/cublet', status: 'missing' },
      { id: 'bad', label: 'Bad', linkPath: '/tmp/x', status: 'unknown' },
      null,
    ],
  });

  assert.equal(filtered.publishedVersion, null);
  assert.equal(filtered.syncedAtMs, null);
  assert.equal(filtered.targets.length, 1);
  assert.equal(filtered.targets[0].id, 'agents');

  const storeErr = parseAgentSkillStatus({
    skillName: 'cublet',
    appVersion: '0.6.4',
    bundledAvailable: true,
    eligibility: 'store_error',
    storeError: 'Expected a regular directory in the Skill path',
    state: 'unavailable',
    publishedVersion: null,
    publishedDigest: null,
    bundleDigest: 'abcdef0123456789',
    stableLinkPath: '/Users/example/.local/share/cublet/skills/cublet',
    canReveal: false,
    syncedAtMs: null,
    targets: [],
  });
  assert.equal(storeErr.eligibility, 'store_error');
  assert.equal(storeErr.storeError, 'Expected a regular directory in the Skill path');
});
