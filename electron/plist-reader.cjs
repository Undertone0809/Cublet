'use strict';

const { constants: fsConstants } = require('node:fs');
const fs = require('node:fs/promises');
const { spawn } = require('node:child_process');

const MAX_PLIST_BYTES = 16 * 1024 * 1024;
const MAX_OBJECTS = 131_072;
const MAX_DECODE_NODES = 65_536;
const MAX_DEPTH = 64;
const APPLE_EPOCH_MS = Date.UTC(2001, 0, 1);
const PLUTIL_ENV = { ...process.env, LC_ALL: 'en_US.UTF-8' };

function readUIntBE(buf, offset, size) {
  if (offset < 0 || offset + size > buf.length) throw new Error('plist out of bounds');
  if (size === 1) return buf[offset];
  if (size === 2) return buf.readUInt16BE(offset);
  if (size === 4) return buf.readUInt32BE(offset);
  if (size === 8) {
    const hi = buf.readUInt32BE(offset);
    const lo = buf.readUInt32BE(offset + 4);
    if (hi > 0x1fffff) throw new Error('plist integer exceeds safe range');
    return hi * 4294967296 + lo;
  }
  throw new Error(`unsupported plist integer width: ${size}`);
}

function decodeUtf16BE(buf, start, byteLen) {
  const swapped = Buffer.allocUnsafe(byteLen);
  for (let i = 0; i < byteLen; i += 2) {
    swapped[i] = buf[start + i + 1];
    swapped[i + 1] = buf[start + i];
  }
  return swapped.toString('utf16le');
}

function parseBinaryPlist(buf, requestedKeys = null, { stringsOnly = false } = {}) {
  if (buf.length < 40 || buf.subarray(0, 8).toString('ascii') !== 'bplist00') {
    throw new Error('not a bplist00');
  }
  const trailer = buf.length - 32;
  const offsetIntSize = buf[trailer + 6];
  const objectRefSize = buf[trailer + 7];
  if (![1, 2, 4, 8].includes(offsetIntSize) || ![1, 2, 4, 8].includes(objectRefSize)) {
    throw new Error('invalid bplist trailer sizes');
  }
  const numObjects = readUIntBE(buf, trailer + 8, 8);
  const topObject = readUIntBE(buf, trailer + 16, 8);
  const offsetTableOffset = readUIntBE(buf, trailer + 24, 8);
  if (numObjects === 0 || numObjects > MAX_OBJECTS || topObject >= numObjects) {
    throw new Error('invalid bplist object count');
  }
  if (offsetTableOffset < 8 || offsetTableOffset + numObjects * offsetIntSize > trailer) {
    throw new Error('invalid bplist offset table');
  }

  const readOffset = (index) => {
    if (index >= numObjects) throw new Error('bplist object ref out of range');
    const off = readUIntBE(buf, offsetTableOffset + index * offsetIntSize, offsetIntSize);
    if (off < 8 || off >= offsetTableOffset) throw new Error('bplist object offset out of range');
    return off;
  };

  const readIntAt = (pos) => {
    if (pos >= offsetTableOffset) throw new Error('bplist int out of bounds');
    const marker = buf[pos];
    if ((marker & 0xf0) !== 0x10) throw new Error('expected bplist int');
    const size = 1 << (marker & 0x0f);
    if (pos + 1 + size > offsetTableOffset) throw new Error('bplist int truncated');
    let value;
    if (size === 1) value = buf[pos + 1];
    else if (size === 2) value = buf.readUInt16BE(pos + 1);
    else if (size === 4) value = buf.readUInt32BE(pos + 1);
    else if (size === 8) value = Number(buf.readBigInt64BE(pos + 1));
    else if (size === 16) value = Number(buf.readBigInt64BE(pos + 9));
    else throw new Error('unsupported bplist int size');
    return { value, next: pos + 1 + size };
  };

  const readLength = (pos, info) => {
    if (info < 0x0f) return { len: info, dataPos: pos + 1 };
    const { value, next } = readIntAt(pos + 1);
    if (!Number.isSafeInteger(value) || value < 0) throw new Error('invalid bplist length');
    return { len: value, dataPos: next };
  };

  const visiting = new Set();
  let decodedNodes = 0;
  const consumeBudget = () => {
    if (++decodedNodes > MAX_DECODE_NODES) {
      throw new Error('bplist decode budget exceeded');
    }
  };

  const decodeStringOnly = (index) => {
    consumeBudget();
    const pos = readOffset(index);
    const marker = buf[pos];
    const type = marker & 0xf0;
    const info = marker & 0x0f;
    if (type !== 0x50 && type !== 0x60) return undefined;
    const { len, dataPos } = readLength(pos, info);
    if (type === 0x50) {
      if (dataPos + len > offsetTableOffset) throw new Error('bplist ascii truncated');
      return buf.subarray(dataPos, dataPos + len).toString('latin1');
    }
    const byteLen = len * 2;
    if (dataPos + byteLen > offsetTableOffset) throw new Error('bplist utf16 truncated');
    return decodeUtf16BE(buf, dataPos, byteLen);
  };

  const decode = (index, depth) => {
    consumeBudget();
    if (depth > MAX_DEPTH) throw new Error('bplist nesting too deep');
    if (visiting.has(index)) throw new Error('bplist cycle detected');
    const pos = readOffset(index);
    const marker = buf[pos];
    const type = marker & 0xf0;
    const info = marker & 0x0f;

    if (type === 0x00) {
      if (marker === 0x00) return null;
      if (marker === 0x08) return false;
      if (marker === 0x09) return true;
      return null;
    }
    if (type === 0x10) return readIntAt(pos).value;
    if (type === 0x20) {
      const size = 1 << info;
      if (pos + 1 + size > offsetTableOffset) throw new Error('bplist float truncated');
      if (size === 4) return buf.readFloatBE(pos + 1);
      if (size === 8) return buf.readDoubleBE(pos + 1);
      throw new Error('unsupported bplist float size');
    }
    if (type === 0x30) {
      if (info !== 3 || pos + 9 > offsetTableOffset) throw new Error('bplist date truncated');
      return new Date(APPLE_EPOCH_MS + buf.readDoubleBE(pos + 1) * 1000);
    }
    if (type === 0x40) {
      const { len, dataPos } = readLength(pos, info);
      if (dataPos + len > offsetTableOffset) throw new Error('bplist data truncated');
      return Buffer.from(buf.subarray(dataPos, dataPos + len));
    }
    if (type === 0x50) {
      const { len, dataPos } = readLength(pos, info);
      if (dataPos + len > offsetTableOffset) throw new Error('bplist ascii truncated');
      return buf.subarray(dataPos, dataPos + len).toString('latin1');
    }
    if (type === 0x60) {
      const { len, dataPos } = readLength(pos, info);
      const byteLen = len * 2;
      if (dataPos + byteLen > offsetTableOffset) throw new Error('bplist utf16 truncated');
      return decodeUtf16BE(buf, dataPos, byteLen);
    }
    if (type === 0x80) {
      const size = info + 1;
      if (pos + 1 + size > offsetTableOffset) throw new Error('bplist uid truncated');
      return { CF$UID: readUIntBE(buf, pos + 1, size) };
    }
    if (type === 0xa0) {
      const { len, dataPos } = readLength(pos, info);
      if (len > MAX_OBJECTS || dataPos + len * objectRefSize > offsetTableOffset) {
        throw new Error('bplist array truncated');
      }
      visiting.add(index);
      try {
        const out = new Array(len);
        for (let i = 0; i < len; i++) {
          const ref = readUIntBE(buf, dataPos + i * objectRefSize, objectRefSize);
          out[i] = decode(ref, depth + 1);
        }
        return out;
      } finally {
        visiting.delete(index);
      }
    }
    if (type === 0xd0) {
      const { len, dataPos } = readLength(pos, info);
      const valsPos = dataPos + len * objectRefSize;
      if (len > MAX_OBJECTS || valsPos + len * objectRefSize > offsetTableOffset) {
        throw new Error('bplist dict truncated');
      }
      visiting.add(index);
      try {
        const out = Object.create(null);
        const filter = depth === 0 && requestedKeys ? requestedKeys : null;
        const stringValuesOnly = depth === 0 && stringsOnly;
        for (let i = 0; i < len; i++) {
          const keyRef = readUIntBE(buf, dataPos + i * objectRefSize, objectRefSize);
          if (filter || stringValuesOnly) {
            const keyStr = decodeStringOnly(keyRef);
            if (keyStr === undefined) throw new Error('bplist non-string dict key');
            if (filter && !filter.has(keyStr)) continue;
            const valRef = readUIntBE(buf, valsPos + i * objectRefSize, objectRefSize);
            if (stringValuesOnly) {
              const strVal = decodeStringOnly(valRef);
              if (strVal !== undefined) out[keyStr] = strVal;
            } else {
              out[keyStr] = decode(valRef, depth + 1);
            }
            continue;
          }
          const key = decode(keyRef, depth + 1);
          if (typeof key !== 'string') throw new Error('bplist non-string dict key');
          const valRef = readUIntBE(buf, valsPos + i * objectRefSize, objectRefSize);
          out[key] = decode(valRef, depth + 1);
        }
        return out;
      } finally {
        visiting.delete(index);
      }
    }
    throw new Error(`unsupported bplist marker: 0x${marker.toString(16)}`);
  };

  return decode(topObject, 0);
}

function unescapeXml(text) {
  if (!text.includes('&')) return text;
  return text.replace(/&(?:#x([0-9a-fA-F]+)|#(\d+)|(amp|lt|gt|apos|quot));/g, (match, hex, dec, named) => {
    if (hex) return String.fromCodePoint(parseInt(hex, 16));
    if (dec) return String.fromCodePoint(parseInt(dec, 10));
    if (named === 'amp') return '&';
    if (named === 'lt') return '<';
    if (named === 'gt') return '>';
    if (named === 'apos') return "'";
    if (named === 'quot') return '"';
    return match;
  });
}

function isXmlWhitespace(ch) {
  return ch === 0x20 || ch === 0x09 || ch === 0x0a || ch === 0x0d;
}

function parseXmlPlist(text, requestedKeys = null, { stringsOnly = false } = {}) {
  let pos = 0;
  const len = text.length;
  let nodes = 0;

  if (len > 0 && text.charCodeAt(0) === 0xfeff) pos = 1;

  const skipTrivia = (allowProlog = false) => {
    while (pos < len) {
      while (pos < len && isXmlWhitespace(text.charCodeAt(pos))) pos++;
      if (text.startsWith('<!--', pos)) {
        const end = text.indexOf('-->', pos + 4);
        if (end < 0) throw new Error('unterminated xml comment');
        pos = end + 3;
      } else if (text.startsWith('<?', pos)) {
        const end = text.indexOf('?>', pos + 2);
        if (end < 0) throw new Error('unterminated xml processing instruction');
        pos = end + 2;
      } else if (allowProlog && text.startsWith('<!DOCTYPE', pos)) {
        let i = pos + 9;
        let inBracket = false;
        while (i < len) {
          const ch = text[i];
          if (ch === '[') inBracket = true;
          else if (ch === ']') inBracket = false;
          else if (ch === '>' && !inBracket) break;
          i++;
        }
        if (i >= len) throw new Error('unterminated doctype');
        pos = i + 1;
      } else {
        break;
      }
    }
  };

  const readOpenTag = (allowProlog = false) => {
    skipTrivia(allowProlog);
    if (pos >= len || text[pos] !== '<') throw new Error('expected xml tag');
    const close = text.indexOf('>', pos + 1);
    if (close < 0) throw new Error('unterminated xml tag');
    const raw = text.slice(pos + 1, close).trim();
    pos = close + 1;
    const closing = raw.startsWith('/');
    const selfClosing = !closing && raw.endsWith('/');
    const body = closing ? raw.slice(1).trim() : (selfClosing ? raw.slice(0, -1).trim() : raw);
    if (closing) {
      if (!/^[A-Za-z_][A-Za-z0-9._:-]*$/.test(body)) throw new Error(`malformed closing tag </${body}>`);
      return { name: body, closing: true, selfClosing: false };
    }
    const spaceIdx = body.search(/[\s/]/);
    const name = spaceIdx < 0 ? body : body.slice(0, spaceIdx);
    if (!/^[A-Za-z_][A-Za-z0-9._:-]*$/.test(name)) throw new Error(`malformed opening tag <${name}>`);
    return { name, closing: false, selfClosing };
  };

  const readTextUntilClose = (tagName) => {
    const closeToken = `</${tagName}`;
    let out = '';
    while (pos < len) {
      if (text.startsWith('<![CDATA[', pos)) {
        const end = text.indexOf(']]>', pos + 9);
        if (end < 0) throw new Error('unterminated cdata');
        out += text.slice(pos + 9, end);
        pos = end + 3;
        continue;
      }
      if (text.startsWith('<!--', pos)) {
        const end = text.indexOf('-->', pos + 4);
        if (end < 0) throw new Error('unterminated comment');
        pos = end + 3;
        continue;
      }
      const nextLt = text.indexOf('<', pos);
      if (nextLt < 0) throw new Error(`missing closing tag </${tagName}>`);
      if (nextLt > pos) {
        out += unescapeXml(text.slice(pos, nextLt));
        pos = nextLt;
      }
      if (text.startsWith(closeToken, pos)) {
        let after = pos + closeToken.length;
        while (after < len && isXmlWhitespace(text.charCodeAt(after))) after++;
        if (after >= len || text[after] !== '>') {
          throw new Error(`mismatched closing tag for <${tagName}>`);
        }
        pos = after + 1;
        return out;
      }
      throw new Error(`unexpected nested tag inside <${tagName}>`);
    }
    throw new Error(`unterminated <${tagName}>`);
  };

  const skipValue = (tag, depth) => {
    if (depth > MAX_DEPTH) throw new Error('xml plist nesting too deep');
    if (++nodes > MAX_OBJECTS) throw new Error('xml plist too many nodes');
    if (tag.selfClosing) return;
    if (tag.name === 'dict' || tag.name === 'array') {
      while (true) {
        const child = readOpenTag(false);
        if (child.closing) {
          if (child.name !== tag.name) throw new Error(`mismatched </${child.name}>`);
          return;
        }
        skipValue(child, depth + 1);
      }
    }
    readTextUntilClose(tag.name);
  };

  const parseValue = (tag, depth) => {
    if (depth > MAX_DEPTH) throw new Error('xml plist nesting too deep');
    if (++nodes > MAX_OBJECTS) throw new Error('xml plist too many nodes');
    if (tag.name === 'true') {
      if (!tag.selfClosing) {
        if (readTextUntilClose('true').trim() !== '') throw new Error('invalid <true> content');
      }
      return true;
    }
    if (tag.name === 'false') {
      if (!tag.selfClosing) {
        if (readTextUntilClose('false').trim() !== '') throw new Error('invalid <false> content');
      }
      return false;
    }
    if (tag.name === 'string') {
      return tag.selfClosing ? '' : readTextUntilClose('string');
    }
    if (tag.name === 'integer') {
      if (tag.selfClosing) return 0;
      const raw = readTextUntilClose('integer').trim();
      const n = Number(raw);
      if (!raw || !Number.isFinite(n)) throw new Error('invalid xml integer');
      return n;
    }
    if (tag.name === 'real') {
      if (tag.selfClosing) return 0;
      const raw = readTextUntilClose('real').trim();
      const n = Number(raw);
      if (!raw || Number.isNaN(n)) throw new Error('invalid xml real');
      return n;
    }
    if (tag.name === 'data') {
      const raw = tag.selfClosing ? '' : readTextUntilClose('data').replace(/\s+/g, '');
      return Buffer.from(raw, 'base64');
    }
    if (tag.name === 'date') {
      const raw = tag.selfClosing ? '' : readTextUntilClose('date').trim();
      const parsed = new Date(raw);
      if (Number.isNaN(parsed.getTime())) throw new Error('invalid xml date');
      return parsed;
    }
    if (tag.name === 'array') {
      const out = [];
      if (tag.selfClosing) return out;
      while (true) {
        const child = readOpenTag(false);
        if (child.closing) {
          if (child.name !== 'array') throw new Error(`mismatched </${child.name}>`);
          return out;
        }
        out.push(parseValue(child, depth + 1));
      }
    }
    if (tag.name === 'dict') {
      const out = Object.create(null);
      if (tag.selfClosing) return out;
      const filter = depth === 0 && requestedKeys ? requestedKeys : null;
      const stringValuesOnly = depth === 0 && stringsOnly;
      while (true) {
        const keyTag = readOpenTag(false);
        if (keyTag.closing) {
          if (keyTag.name !== 'dict') throw new Error(`mismatched </${keyTag.name}>`);
          return out;
        }
        if (keyTag.name !== 'key') throw new Error(`expected <key>, got <${keyTag.name}>`);
        const key = keyTag.selfClosing ? '' : readTextUntilClose('key');
        const valTag = readOpenTag(false);
        if (valTag.closing) throw new Error(`missing value for key ${key}`);
        if (filter && !filter.has(key)) {
          skipValue(valTag, depth + 1);
        } else if (stringValuesOnly && valTag.name !== 'string') {
          skipValue(valTag, depth + 1);
        } else {
          out[key] = parseValue(valTag, depth + 1);
        }
      }
    }
    throw new Error(`unsupported xml plist tag: <${tag.name}>`);
  };

  const root = readOpenTag(true);
  if (root.closing || root.name !== 'plist') throw new Error('missing <plist> root');
  if (root.selfClosing) {
    skipTrivia(false);
    if (pos !== len) throw new Error('unexpected trailing content after <plist/>');
    return null;
  }
  const top = readOpenTag(false);
  if (top.closing && top.name === 'plist') {
    skipTrivia(false);
    if (pos !== len) throw new Error('unexpected trailing content after </plist>');
    return null;
  }
  const value = parseValue(top, 0);
  const closeRoot = readOpenTag(false);
  if (!closeRoot.closing || closeRoot.name !== 'plist') {
    throw new Error('missing closing </plist>');
  }
  skipTrivia(false);
  if (pos !== len) throw new Error('unexpected trailing content after </plist>');
  return value;
}

function hasUtf8XmlEncoding(buf) {
  // Reject UTF-16 BOM or non-UTF-8 declared encodings so they fall back cleanly to plutil.
  if (buf.length >= 2) {
    if ((buf[0] === 0xfe && buf[1] === 0xff) || (buf[0] === 0xff && buf[1] === 0xfe)) {
      return false;
    }
  }
  const head = buf.subarray(0, Math.min(buf.length, 256)).toString('latin1');
  const encMatch = head.match(/<\?xml[^>]*encoding\s*=\s*["']([^"']+)["']/i);
  if (encMatch && !/^utf-?8$/i.test(encMatch[1].trim())) {
    return false;
  }
  return true;
}

function parsePlistBuffer(buf, requestedKeys = null, { stringsOnly = false } = {}) {
  if (!Buffer.isBuffer(buf) || buf.length === 0) throw new Error('empty plist');
  if (buf.length >= 8 && buf.subarray(0, 8).toString('ascii') === 'bplist00') {
    return parseBinaryPlist(buf, requestedKeys, { stringsOnly });
  }
  if (!hasUtf8XmlEncoding(buf)) {
    throw new Error('unsupported xml plist encoding');
  }
  const text = buf.toString('utf8');
  const trimmed = text.trimStart();
  if (trimmed.startsWith('<?xml') || trimmed.startsWith('<!DOCTYPE') || trimmed.startsWith('<plist') || trimmed.startsWith('<!--')) {
    return parseXmlPlist(text, requestedKeys, { stringsOnly });
  }
  throw new Error('unsupported plist format');
}

async function readBoundedFile(plistPath, maxBytes) {
  const flags = fsConstants.O_RDONLY | (fsConstants.O_NOFOLLOW || 0);
  const handle = await fs.open(plistPath, flags);
  try {
    const stat = await handle.stat();
    if (!stat.isFile()) throw new Error('plist is not a regular file');
    if (stat.size > maxBytes) throw new Error('plist exceeds maximum allowed size');
    const chunks = [];
    let total = 0;
    const chunkSize = Math.min(64 * 1024, maxBytes + 1);
    while (true) {
      const remaining = (maxBytes + 1) - total;
      const buf = Buffer.allocUnsafe(Math.min(chunkSize, remaining));
      const { bytesRead } = await handle.read(buf, 0, buf.length, null);
      if (bytesRead === 0) break;
      total += bytesRead;
      if (total > maxBytes) throw new Error('plist exceeds maximum allowed size');
      chunks.push(bytesRead === buf.length ? buf : buf.subarray(0, bytesRead));
    }
    return chunks.length === 1 ? chunks[0] : Buffer.concat(chunks, total);
  } finally {
    await handle.close();
  }
}

function runPlutilWithInput(args, inputBuf) {
  return new Promise((resolve, reject) => {
    const child = spawn('/usr/bin/plutil', args, {
      env: PLUTIL_ENV,
      stdio: ['pipe', 'pipe', 'pipe'],
    });
    const outChunks = [];
    const errChunks = [];
    let outLen = 0;
    let errLen = 0;
    let settled = false;
    const finish = (err, val) => {
      if (settled) return;
      settled = true;
      clearTimeout(timer);
      if (err) reject(err);
      else resolve(val);
    };
    const timer = setTimeout(() => {
      child.kill('SIGKILL');
      finish(new Error('plutil timed out'));
    }, 3000);
    child.stdout.on('data', (chunk) => {
      outLen += chunk.length;
      if (outLen > MAX_PLIST_BYTES) {
        child.kill('SIGKILL');
        finish(new Error('plutil output exceeded buffer'));
        return;
      }
      outChunks.push(chunk);
    });
    child.stderr.on('data', (chunk) => {
      errLen += chunk.length;
      if (errLen <= 65536) errChunks.push(chunk);
    });
    child.on('error', (err) => finish(err));
    child.on('close', (code) => {
      const stdout = Buffer.concat(outChunks, outLen).toString('utf8');
      const stderr = Buffer.concat(errChunks, Math.min(errLen, 65536)).toString('utf8');
      if (code === 0) finish(null, { stdout, stderr });
      else finish(new Error(stderr.trim() || `plutil exited with code ${code}`));
    });
    child.stdin.on('error', () => {});
    child.stdin.end(inputBuf);
  });
}

async function fallbackPlutilFromBuffer(buf, keys, stringsOnly) {
  if (stringsOnly && Array.isArray(keys) && keys.length > 0) {
    // First validate overall plist well-formedness on the exact bounded bytes.
    await runPlutilWithInput(['-lint', '-s', '--', '-'], buf);
    const out = Object.create(null);
    await Promise.all(keys.map(async (key) => {
      try {
        const { stdout, stderr } = await runPlutilWithInput(
          ['-extract', key, 'raw', '-expect', 'string', '-n', '-o', '-', '--', '-'],
          buf,
        );
        if (!stderr.trim()) out[key] = stdout;
      } catch {
        // Missing key or non-string value is omitted, matching stringsOnly semantics.
      }
    }));
    return out;
  }
  const { stdout, stderr } = await runPlutilWithInput(
    ['-convert', 'json', '-o', '-', '--', '-'],
    buf,
  );
  if (stderr.trim()) throw new Error('无法读取应用信息');
  return JSON.parse(stdout);
}

async function readPlistFile(plistPath, {
  keys = null,
  maxBytes = MAX_PLIST_BYTES,
  fallback = true,
  stringsOnly = false,
} = {}) {
  const limit = Number(maxBytes);
  const buf = await readBoundedFile(plistPath, limit);
  const keySet = keys ? new Set(keys) : null;
  try {
    return parsePlistBuffer(buf, keySet, { stringsOnly });
  } catch (nativeError) {
    if (!fallback) throw nativeError;
    return fallbackPlutilFromBuffer(buf, keys, stringsOnly);
  }
}

async function readPlistStringFast(plistPath, key, { maxBytes = MAX_PLIST_BYTES } = {}) {
  const dict = await readPlistFile(plistPath, { keys: [key], maxBytes, stringsOnly: true });
  if (dict && typeof dict === 'object' && typeof dict[key] === 'string') {
    return dict[key];
  }
  throw new Error('无法读取应用的 Info.plist');
}

module.exports = {
  parseBinaryPlist,
  parseXmlPlist,
  parsePlistBuffer,
  readPlistFile,
  readPlistStringFast,
};
