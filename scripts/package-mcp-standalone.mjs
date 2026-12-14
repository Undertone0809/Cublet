import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import {
  chmodSync,
  copyFileSync,
  cpSync,
  existsSync,
  mkdtempSync,
  mkdirSync,
  readFileSync,
  rmSync,
  statSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const root = fileURLToPath(new URL('..', import.meta.url));
const arch = process.env.CUBLET_ARCH || process.arch;
if (process.platform !== 'darwin' || !['arm64', 'x64'].includes(arch)) {
  throw new Error('Use macOS with CUBLET_ARCH=arm64 or x64');
}

const { version } = require('../package.json');
const distDir = join(root, 'electron-dist', arch);
const appBundle = join(distDir, arch === 'arm64' ? 'mac-arm64' : 'mac', 'Cublet.app');
const resources = join(appBundle, 'Contents', 'Resources');
const cleanerBinary = join(resources, 'bin', 'cublet-cleaner');
const skillDir = join(resources, 'skills', 'cublet');
const noticesFile = join(resources, 'THIRD_PARTY_NOTICES.txt');
const licenseFile = join(root, 'LICENSE');

for (const requiredPath of [cleanerBinary, skillDir, licenseFile]) {
  if (!existsSync(requiredPath)) {
    throw new Error(`Missing packaged standalone MCP input: ${requiredPath}`);
  }
}

const run = (cmd, args, opts = {}) =>
  execFileSync(cmd, args, { cwd: root, stdio: 'inherit', ...opts });

if (process.env.REQUIRE_SIGNED === '1' || process.env.CUBLET_OFFICIAL_RELEASE === '1') {
  run('codesign', ['--verify', '--strict', '--verbose=2', cleanerBinary]);
}

const staging = mkdtempSync(join(tmpdir(), `cublet-mcp-stage-${arch}-`));
const archiveName = `cublet-cleaner-${version}-${arch}.tar.gz`;
const archivePath = join(distDir, archiveName);

try {
  const pkgRoot = join(staging, `cublet-cleaner-${version}-${arch}`);
  const binDir = join(pkgRoot, 'bin');
  const shareSkillDir = join(pkgRoot, 'share', 'cublet', 'skills', 'cublet');
  mkdirSync(binDir, { recursive: true });
  mkdirSync(join(pkgRoot, 'share', 'cublet', 'skills'), { recursive: true });

  const stagedBin = join(binDir, 'cublet-cleaner');
  copyFileSync(cleanerBinary, stagedBin);
  chmodSync(stagedBin, 0o755);
  cpSync(skillDir, shareSkillDir, { recursive: true });
  copyFileSync(licenseFile, join(pkgRoot, 'LICENSE'));
  if (existsSync(noticesFile)) {
    copyFileSync(noticesFile, join(pkgRoot, 'THIRD_PARTY_NOTICES.txt'));
  }

  if (arch === process.arch) {
    const reportedVersion = execFileSync(stagedBin, ['--mcp-version'], { encoding: 'utf8' }).trim();
    if (reportedVersion !== version) {
      throw new Error(`Standalone binary reported version ${reportedVersion}, expected ${version}`);
    }
    const reportedSkillPath = execFileSync(stagedBin, ['--skill-path'], { encoding: 'utf8' }).trim();
    if (!reportedSkillPath.endsWith('/share/cublet/skills/cublet')) {
      throw new Error(`Unexpected standalone --skill-path: ${reportedSkillPath}`);
    }
  }

  if (process.env.CUBLET_NOTARIZE === '1') {
    const profile = process.env.CUBLET_NOTARY_PROFILE;
    if (!profile) throw new Error('Set CUBLET_NOTARY_PROFILE when CUBLET_NOTARIZE=1');
    const notaryZip = join(staging, `cublet-cleaner-${version}-${arch}.zip`);
    run('ditto', ['-c', '-k', '--keepParent', stagedBin, notaryZip]);
    const result = JSON.parse(
      execFileSync(
        'xcrun',
        ['notarytool', 'submit', notaryZip, '--keychain-profile', profile, '--wait', '--output-format', 'json'],
        { encoding: 'utf8', stdio: ['ignore', 'pipe', 'inherit'] },
      ),
    );
    writeFileSync(
      join(distDir, `mcp-notarization-${arch}.json`),
      JSON.stringify({ id: result.id, status: result.status }, null, 2) + '\n',
    );
    if (result.status !== 'Accepted') {
      throw new Error(`Standalone MCP notarization ${result.status}; submission ${result.id}`);
    }
  }

  run('tar', ['-czf', archivePath, '-C', staging, `cublet-cleaner-${version}-${arch}`]);
  const bytes = readFileSync(archivePath);
  const sha256 = createHash('sha256').update(bytes).digest('hex');
  const size = statSync(archivePath).size;
  writeFileSync(
    join(distDir, `cublet-cleaner-${version}-${arch}.json`),
    JSON.stringify({ file: archiveName, version, arch, size, sha256 }, null, 2) + '\n',
  );
  console.log(`Packaged standalone MCP kernel: ${archiveName} (${size} bytes, sha256=${sha256})`);
} finally {
  rmSync(staging, { recursive: true, force: true });
}
