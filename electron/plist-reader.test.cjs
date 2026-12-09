'use strict';

const assert = require('node:assert/strict');
const { execFileSync } = require('node:child_process');
const fs = require('node:fs/promises');
const os = require('node:os');
const path = require('node:path');
const { test } = require('node:test');
const { parsePlistBuffer, readPlistFile, readPlistStringFast } = require('./plist-reader.cjs');

test('parses XML plists including entities, CDATA, nested structures, and key filtering', () => {
  const xml = `<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<!-- leading comment -->
<dict>
  <key>CFBundleIdentifier</key>
  <string>com.example.app&amp;test</string>
  <key>CFBundleDisplayName</key>
  <string><![CDATA[R&D <App>]]></string>
  <key>Nested</key>
  <dict>
    <key>CFBundleIdentifier</key>
    <string>should.not.override</string>
    <key>Items</key>
    <array><string>a</string><integer>42</integer><true/><false/></array>
  </dict>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>Empty</key>
  <string/>
</dict>
</plist>`;
  const filtered = parsePlistBuffer(Buffer.from(xml, 'utf8'), new Set(['CFBundleIdentifier', 'CFBundleDisplayName', 'CFBundlePackageType', 'Empty']));
  assert.equal(filtered.CFBundleIdentifier, 'com.example.app&test');
  assert.equal(filtered.CFBundleDisplayName, 'R&D <App>');
  assert.equal(filtered.CFBundlePackageType, 'APPL');
  assert.equal(filtered.Empty, '');
  assert.equal(filtered.Nested, undefined);
});

test('parses binary bplist00 with ASCII, UTF-16BE, extended lengths, and matches plutil', async (t) => {
  const dir = await fs.mkdtemp(path.join(os.tmpdir(), 'cublet-plist-test-'));
  t.after(() => fs.rm(dir, { recursive: true, force: true }));
  const xmlPath = path.join(dir, 'Info.xml.plist');
  const binPath = path.join(dir, 'Info.bin.plist');
  const longExec = 'Executable_' + 'x'.repeat(40);
  const xml = `<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key>
  <string>com.example.unicode.app</string>
  <key>CFBundleDisplayName</key>
  <string>中文应用 Résumé 🚀</string>
  <key>CFBundleExecutable</key>
  <string>${longExec}</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleShortVersionString</key>
  <string>2.4.1</string>
  <key>ExtraArray</key>
  <array><string>one</string><integer>123456</integer></array>
</dict>
</plist>`;
  await fs.writeFile(xmlPath, xml, 'utf8');
  execFileSync('/usr/bin/plutil', ['-convert', 'binary1', '-o', binPath, xmlPath]);
  const parsed = await readPlistFile(binPath, { fallback: false });
  assert.equal(parsed.CFBundleIdentifier, 'com.example.unicode.app');
  assert.equal(parsed.CFBundleDisplayName, '中文应用 Résumé 🚀');
  assert.equal(parsed.CFBundleExecutable, longExec);
  assert.equal(parsed.CFBundlePackageType, 'APPL');
  assert.equal(parsed.CFBundleShortVersionString, '2.4.1');
  assert.deepEqual(parsed.ExtraArray, ['one', 123456]);
  assert.equal(await readPlistStringFast(binPath, 'CFBundleIdentifier'), 'com.example.unicode.app');
});

test('rejects malformed or truncated bplist00 and XML buffers safely', () => {
  assert.throws(() => parsePlistBuffer(Buffer.from('bplist00short')));
  assert.throws(() => parsePlistBuffer(Buffer.alloc(0)));
  assert.throws(() => parsePlistBuffer(Buffer.from('<plist><dict><key>a</key>')));
  const badTrailer = Buffer.concat([Buffer.from('bplist00'), Buffer.alloc(40, 0xff)]);
  assert.throws(() => parsePlistBuffer(badTrailer));
});


test('preserves strict plist types so <data> and <date> never masquerade as strings', async (t) => {
  const dir = await fs.mkdtemp(path.join(os.tmpdir(), 'cublet-plist-types-'));
  t.after(() => fs.rm(dir, { recursive: true, force: true }));
  const xml = `<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<dict>
  <key>CFBundlePackageType</key>
  <data>QVBQTA==</data>
  <key>BuiltAt</key>
  <date>2026-01-01T00:00:00Z</date>
  <key>CFBundleIdentifier</key>
  <string>com.example.typed</string>
</dict>
</plist>`;
  const xmlPath = path.join(dir, 'typed.xml.plist');
  const binPath = path.join(dir, 'typed.bin.plist');
  await fs.writeFile(xmlPath, xml, 'utf8');
  execFileSync('/usr/bin/plutil', ['-convert', 'binary1', '-o', binPath, xmlPath]);

  for (const file of [xmlPath, binPath]) {
    const full = await readPlistFile(file, { fallback: false });
    assert.ok(Buffer.isBuffer(full.CFBundlePackageType));
    assert.ok(full.BuiltAt instanceof Date);
    assert.equal(full.CFBundleIdentifier, 'com.example.typed');

    const strOnly = await readPlistFile(file, {
      keys: ['CFBundlePackageType', 'BuiltAt', 'CFBundleIdentifier'],
      stringsOnly: true,
      fallback: false,
    });
    assert.equal(strOnly.CFBundlePackageType, undefined);
    assert.equal(strOnly.BuiltAt, undefined);
    assert.equal(strOnly.CFBundleIdentifier, 'com.example.typed');
    await assert.rejects(() => readPlistStringFast(file, 'CFBundlePackageType'));
  }
});

test('rejects XML plists with mismatched closing tags, missing </plist>, or trailing garbage', () => {
  assert.throws(() => parsePlistBuffer(Buffer.from(
    '<plist><dict><key>CFBundleIdentifier</key><string>com.example.app</string></dict>',
    'utf8',
  )));
  assert.throws(() => parsePlistBuffer(Buffer.from(
    '<plist><dict><key>CFBundleIdentifier</key><string>com.example.app</stringWrong></dict></plist>',
    'utf8',
  )));
  assert.throws(() => parsePlistBuffer(Buffer.from(
    '<plist><dict><key>CFBundleIdentifier</key><string>com.example.app</string></dict></plist>trailing',
    'utf8',
  )));
});

test('bounds binary plist DAG expansion work and skips non-strings in stringsOnly mode', () => {
  // Build a tiny bplist00 DAG bomb: 20 levels where each array holds 4 refs to the next level (4^20 > 1T expansions).
  const levels = 20;
  const objects = [];
  // Object 0: leaf string "x"
  objects.push(Buffer.from([0x51, 0x78]));
  for (let i = 1; i <= levels; i++) {
    // Array of 4 refs to object i-1 (objectRefSize = 1)
    objects.push(Buffer.from([0xa4, i - 1, i - 1, i - 1, i - 1]));
  }
  // Top dict: { "CFBundleIdentifier": <bomb array>, "CFBundlePackageType": "APPL" }
  const keyBombIdx = objects.length;
  objects.push(Buffer.concat([Buffer.from([0x5f, 0x10, 18]), Buffer.from('CFBundleIdentifier', 'ascii')]));
  const keyTypeIdx = objects.length;
  objects.push(Buffer.concat([Buffer.from([0x5f, 0x10, 19]), Buffer.from('CFBundlePackageType', 'ascii')]));
  const valTypeIdx = objects.length;
  objects.push(Buffer.concat([Buffer.from([0x54]), Buffer.from('APPL', 'ascii')]));
  const topDictIdx = objects.length;
  objects.push(Buffer.from([0xd2, keyBombIdx, keyTypeIdx, levels, valTypeIdx]));

  const parts = [Buffer.from('bplist00', 'ascii')];
  const offsets = [];
  let cursor = 8;
  for (const obj of objects) {
    offsets.push(cursor);
    parts.push(obj);
    cursor += obj.length;
  }
  const offsetTableOffset = cursor;
  const offsetTable = Buffer.alloc(offsets.length * 2);
  offsets.forEach((off, idx) => offsetTable.writeUInt16BE(off, idx * 2));
  parts.push(offsetTable);
  const trailer = Buffer.alloc(32);
  trailer[6] = 2; // offsetIntSize
  trailer[7] = 1; // objectRefSize
  trailer.writeBigUInt64BE(BigInt(objects.length), 8);
  trailer.writeBigUInt64BE(BigInt(topDictIdx), 16);
  trailer.writeBigUInt64BE(BigInt(offsetTableOffset), 24);
  parts.push(trailer);
  const bomb = Buffer.concat(parts);

  // Full decode must fail fast on the decode node budget rather than hanging.
  assert.throws(() => parsePlistBuffer(bomb), /budget exceeded/);
  // stringsOnly skips non-string values in O(1) without expanding the DAG bomb.
  const safe = parsePlistBuffer(bomb, new Set(['CFBundleIdentifier', 'CFBundlePackageType']), { stringsOnly: true });
  assert.equal(safe.CFBundleIdentifier, undefined);
  assert.equal(safe.CFBundlePackageType, 'APPL');
});

test('enforces maxBytes during bounded file reads and preserves typed fallback for UTF-16 XML with <date>', async (t) => {
  const dir = await fs.mkdtemp(path.join(os.tmpdir(), 'cublet-plist-utf16-'));
  t.after(() => fs.rm(dir, { recursive: true, force: true }));
  const utf16Xml = `<?xml version="1.0" encoding="UTF-16"?>
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key><string>com.example.utf16</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleExecutable</key><string>AppBin</string>
  <key>BuildDate</key><date>2026-01-01T00:00:00Z</date>
</dict>
</plist>`;
  const utf16Path = path.join(dir, 'utf16.plist');
  const bom = Buffer.from([0xff, 0xfe]);
  await fs.writeFile(utf16Path, Buffer.concat([bom, Buffer.from(utf16Xml, 'utf16le')]));

  // Typed fallback succeeds even though plutil -convert json rejects <date>.
  const extracted = await readPlistFile(utf16Path, {
    keys: ['CFBundleIdentifier', 'CFBundlePackageType', 'CFBundleExecutable'],
    stringsOnly: true,
  });
  assert.equal(extracted.CFBundleIdentifier, 'com.example.utf16');
  assert.equal(extracted.CFBundlePackageType, 'APPL');
  assert.equal(extracted.CFBundleExecutable, 'AppBin');

  // Bounded read rejects files larger than maxBytes.
  await assert.rejects(() => readPlistFile(utf16Path, { maxBytes: 32 }), /exceeds maximum/);
});
