import { strict as assert } from 'node:assert';
import { spawnSync } from 'node:child_process';
import { cpSync, mkdirSync, mkdtempSync, readFileSync, renameSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { verifySkillPackage } from './skill-package.mjs';

const canonical = fileURLToPath(new URL('../skills', import.meta.url));

function fixture(t) {
  const root = mkdtempSync(join(tmpdir(), 'cublet-package-skill-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const source = join(root, 'source');
  const resources = join(root, 'Cublet.app/Contents/Resources');
  const skill = join(resources, 'skills/cublet');
  for (const dir of [source, resources]) {
    mkdirSync(dir, { recursive: true });
    cpSync(canonical, join(dir, 'skills'), { recursive: true });
  }
  return { root, source, resources, skill };
}

test('package check returns a deterministic digest for the exact canonical files', t => {
  const { source, resources, skill } = fixture(t);
  const original = verifySkillPackage(resources);
  assert.match(original, /^[a-f0-9]{64}$/);
  assert.equal(verifySkillPackage(resources, source), original);
  for (const dir of [skill, join(source, 'skills/cublet')]) {
    writeFileSync(join(dir, 'references/mcp-tools.md'), 'Changed bytes\n');
  }
  assert.notEqual(verifySkillPackage(resources, source), original);
  assert.throws(() => verifySkillPackage(resources), /bytes differ.*references\/mcp-tools\.md/);
});

test('package check rejects missing and unexpected entries, including empty directories', t => {
  const { source, resources, skill } = fixture(t);
  mkdirSync(join(skill, 'extra'));
  assert.throws(() => verifySkillPackage(resources, source), /Unexpected Skill entry.*extra/);
  rmSync(join(skill, 'extra'), { recursive: true });
  rmSync(join(skill, 'SKILL.md'));
  assert.throws(() => verifySkillPackage(resources, source), /Missing Skill file: SKILL\.md/);
});

test('package check rejects symlinks in the source, packaged tree, and skills ancestor', t => {
  const { root, source, resources, skill } = fixture(t);
  const packaged = join(skill, 'agents/openai.yaml');
  rmSync(packaged);
  symlinkSync(join(source, 'skills/cublet/agents/openai.yaml'), packaged);
  assert.throws(() => verifySkillPackage(resources, source), /Unexpected Skill entry.*openai\.yaml/);
  rmSync(packaged);
  cpSync(join(source, 'skills/cublet/agents/openai.yaml'), packaged);
  const sourceReference = join(source, 'skills/cublet/references');
  rmSync(sourceReference, { recursive: true });
  symlinkSync(join(skill, 'references'), sourceReference);
  assert.throws(() => verifySkillPackage(resources, source), /Not a regular Skill directory.*references/);
  const ancestor = join(resources, 'skills');
  const moved = join(root, 'moved-resource-tree');
  renameSync(ancestor, moved);
  symlinkSync(moved, ancestor);
  assert.throws(() => verifySkillPackage(resources), /Not a regular Skill directory.*skills/);
});

function runSidecarVerification(t, { host, expected, rosetta = false, signed = true, badGuide = false, pathExit = 0 }) {
  const { root, resources, skill } = fixture(t);
  const trace = join(root, 'trace.txt');
  writeFileSync(trace, '');
  mkdirSync(join(resources, 'bin'));
  for (const name of ['codex-core', 'cublet-cleaner']) {
    writeFileSync(join(resources, 'bin', name), `#!/bin/bash
printf '%s:%s\\n' "${name}" "$1" >> "$VERIFY_TRACE"
case "$1" in
  --mcp-version) echo 1.2.3 ;;
  --skill) printf '%s\\n' '[cublet:skill] version 1.2.3' "${badGuide ? 'bad footer' : '[cublet:skill] end of guide'}" ;;
  --skill-path) printf '%s\\n' "$VERIFY_SKILL"; exit ${pathExit} ;;
  *) exit 2 ;;
esac
`, { mode: 0o700 });
  }
  const result = spawnSync('/bin/bash', ['-c', `
set -euo pipefail
source "$1"
uname() { printf '%s\\n' "$VERIFY_HOST"; }
arch() {
  [[ "$1" == -x86_64 ]] || return 9
  shift
  if [[ "$1" == /usr/bin/true ]]; then
    echo rosetta-probe >> "$VERIFY_TRACE"
    [[ "$VERIFY_ROSETTA" == 1 ]]
  else
    echo rosetta-run >> "$VERIFY_TRACE"
    "$@"
  fi
}
verify_sidecars "$2" 1.2.3 "$3" "$VERIFY_SKILL"
`, 'verify-test', fileURLToPath(new URL('./verify-macos-release.sh', import.meta.url)),
  join(root, 'Cublet.app'), expected], {
    encoding: 'utf8',
    env: {
      ...process.env, VERIFY_TRACE: trace, VERIFY_SKILL: skill, VERIFY_HOST: host,
      VERIFY_ROSETTA: rosetta ? '1' : '0', REQUIRE_SIGNED: signed ? '1' : '0',
    },
  });
  return { ...result, trace: readFileSync(trace, 'utf8').split('\n').filter(Boolean) };
}

const expectedCalls = ['codex-core', 'cublet-cleaner'].flatMap(binary =>
  ['--mcp-version', '--skill', '--skill-path'].map(flag => `${binary}:${flag}`));

test('signed embedded Skill verification runs every sidecar check natively or via Rosetta', t => {
  const native = runSidecarVerification(t, { host: 'arm64', expected: 'arm64' });
  assert.equal(native.status, 0, native.stderr);
  assert.deepEqual(native.trace, expectedCalls);
  const translated = runSidecarVerification(t, { host: 'arm64', expected: 'x86_64', rosetta: true });
  assert.equal(translated.status, 0, translated.stderr);
  assert.deepEqual(translated.trace, ['rosetta-probe', ...expectedCalls.flatMap(call => ['rosetta-run', call])]);
  const bad = runSidecarVerification(t, { host: 'arm64', expected: 'x86_64', rosetta: true, badGuide: true });
  assert.equal(bad.status, 1);
  assert.match(bad.stderr, /Invalid embedded Skill guide markers/);
  const badPath = runSidecarVerification(t, { host: 'arm64', expected: 'arm64', pathExit: 37 });
  assert.equal(badPath.status, 1);
  assert.match(badPath.stderr, /Packaged Skill path does not match Cublet/);
});

test('signed verification fails on an incompatible host without Rosetta', t => {
  const noRosetta = runSidecarVerification(t, { host: 'arm64', expected: 'x86_64' });
  assert.equal(noRosetta.status, 1);
  assert.match(noRosetta.stderr, /Cannot verify embedded Skill for x86_64 on arm64/);
  assert.deepEqual(noRosetta.trace, ['rosetta-probe']);
  const noArm = runSidecarVerification(t, { host: 'x86_64', expected: 'arm64' });
  assert.equal(noArm.status, 1);
  assert.match(noArm.stderr, /Cannot verify embedded Skill for arm64 on x86_64/);
  assert.deepEqual(noArm.trace, []);
  const unsigned = runSidecarVerification(t, { host: 'x86_64', expected: 'arm64', signed: false });
  assert.equal(unsigned.status, 0);
  assert.match(unsigned.stderr, /Cannot verify embedded Skill/);
});
