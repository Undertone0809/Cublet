import { resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import skillTree from '../electron/skill-tree.cjs';

const root = fileURLToPath(new URL('..', import.meta.url));

export function verifySkillPackage(resources, source = root) {
  const expected = skillTree.readResourceSkillTree(source);
  const actual = skillTree.readResourceSkillTree(resources);
  for (const [name, bytes] of expected.files) {
    if (!bytes.equals(actual.files.get(name))) throw new Error(`Packaged Skill bytes differ from source: ${name}`);
  }
  return actual.sha256;
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  if (process.argv.length !== 3) throw new Error('usage: skill-package.mjs RESOURCES_DIR');
  console.log(`Verified packaged Skill tree (SHA-256 ${verifySkillPackage(process.argv[2])}).`);
}
