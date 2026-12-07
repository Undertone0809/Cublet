const fs = require('node:fs');
const path = require('node:path');
const { createHash } = require('node:crypto');

// The official distribution only contains these paths. Update this manifest
// deliberately if the guide adds a resource.
const SKILL_FILES = ['SKILL.md', 'agents/openai.yaml', 'references/mcp-tools.md'];
const SKILL_DIRS = new Set(SKILL_FILES.map(name => path.dirname(name)).filter(name => name !== '.'));
const SKILL_FILE_MAX_BYTES = 1024 * 1024;

function readBoundedFile(file, maxBytes) {
  const fd = fs.openSync(file, fs.constants.O_RDONLY | fs.constants.O_NOFOLLOW | fs.constants.O_NONBLOCK);
  try {
    const stat = fs.fstatSync(fd);
    if (!stat.isFile() || stat.size > maxBytes) throw new Error(`Invalid Skill file type or size: ${file}`);
    const buffer = Buffer.allocUnsafe(Math.min(16 * 1024, maxBytes + 1));
    const chunks = [];
    let size = 0;
    for (;;) {
      const n = fs.readSync(fd, buffer, 0, Math.min(buffer.length, maxBytes + 1 - size));
      if (!n) return Buffer.concat(chunks, size);
      size += n;
      if (size > maxBytes) throw new Error(`Skill file exceeded size limit: ${file}`);
      chunks.push(Buffer.from(buffer.subarray(0, n)));
    }
  } finally { fs.closeSync(fd); }
}

function readSkillTree(root) {
  const files = new Map();
  function walk(relative) {
    const directory = path.join(root, relative);
    if (!fs.lstatSync(directory).isDirectory()) throw new Error(`Not a regular Skill directory: ${directory}`);
    for (const name of fs.readdirSync(directory)) {
      const entry = relative ? `${relative}/${name}` : name;
      const file = path.join(root, entry);
      if (SKILL_DIRS.has(entry)) {
        walk(entry);
      } else {
        if (!SKILL_FILES.includes(entry) || !fs.lstatSync(file).isFile()) {
          throw new Error(`Unexpected Skill entry: ${file}`);
        }
        files.set(entry, readBoundedFile(file, SKILL_FILE_MAX_BYTES));
      }
    }
  }
  walk('');
  const hash = createHash('sha256');
  for (const name of SKILL_FILES) {
    if (!files.has(name)) throw new Error(`Missing Skill file: ${name}`);
    const fileHash = createHash('sha256').update(files.get(name)).digest('hex');
    hash.update(`${name}\0${fileHash}\0`);
  }
  return { sha256: hash.digest('hex'), files };
}

// Anchor callers in a canonical resources/repo directory, without accepting
// a symlink at the 'skills' ancestor of the manifest tree.
function readResourceSkillTree(directory) {
  const skills = path.join(fs.realpathSync(directory), 'skills');
  if (!fs.lstatSync(skills).isDirectory()) throw new Error(`Not a regular Skill directory: ${skills}`);
  return readSkillTree(path.join(skills, 'cublet'));
}

module.exports = { SKILL_FILES, readBoundedFile, readSkillTree, readResourceSkillTree };
