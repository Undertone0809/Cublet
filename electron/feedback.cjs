const { randomUUID } = require('node:crypto');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');

const PRODUCTION = 'https://prism.zeeland.studio/api/v1/feedback';
const MAX_IMAGES = 5;
const MAX_BYTES = 10 * 1024 * 1024;
const categories = ['bug', 'feature', 'usage', 'performance', 'other'];
const invalidToken = Symbol('invalid token');
const validToken = token => typeof token === 'string' && /^[!-~]+$/.test(token);
const validText = (text, max) => typeof text === 'string' && text.trim().length <= max && !/[\0\uD800-\uDFFF]/u.test(text);

function endpoint(app, override) {
  if (app.isPackaged !== false || typeof override !== 'string') return PRODUCTION;
  const match = /^http:\/\/127\.0\.0\.1:([1-9]\d{0,4})(\/api\/v1\/feedback)?$/.exec(override);
  return match && Number(match[1]) <= 65535 ? override : PRODUCTION;
}

// Serialize read/compare/rename across processes sharing userData via an atomic
// lockfile so a second Cublet process cannot clobber a newly saved credential.
function withCredentialLock(lockPath, fn) {
  fs.mkdirSync(path.dirname(lockPath), { recursive: true });
  const deadline = Date.now() + 2000;
  let fd;
  while (fd === undefined) {
    try {
      fd = fs.openSync(lockPath, 'wx', 0o600);
    } catch (error) {
      if (error.code !== 'EEXIST') throw new Error('Could not lock feedback credentials');
      try {
        const stat = fs.statSync(lockPath);
        if (Date.now() - stat.mtimeMs > 10_000) {
          fs.unlinkSync(lockPath);
          continue;
        }
      } catch (statError) {
        if (statError.code === 'ENOENT') continue;
      }
      if (Date.now() >= deadline) throw new Error('Could not lock feedback credentials');
      Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 15);
    }
  }
  try {
    return fn();
  } finally {
    try { fs.closeSync(fd); } catch {}
    try { fs.unlinkSync(lockPath); } catch {}
  }
}

function credentials(app, origin) {
  const file = () => path.join(app.getPath('userData'), 'feedback-credentials.json');
  function read() {
    try {
      const data = JSON.parse(fs.readFileSync(file(), 'utf8'));
      if (data && typeof data === 'object' && !Array.isArray(data) &&
          Object.entries(data).every(([key, token]) => new URL(key).origin === key && validToken(token))) return data;
    } catch (error) {
      if (error.code === 'ENOENT') return {};
    }
    throw new Error('Feedback credentials unavailable');
  }
  function update(expected, next) {
    const target = file();
    return withCredentialLock(target + '.lock', () => {
      const data = read();
      if (data[origin] !== expected) return data[origin];
      if (next) data[origin] = next;
      else delete data[origin];
      const temp = target + '.' + randomUUID() + '.tmp';
      try {
        fs.mkdirSync(path.dirname(temp), { recursive: true });
        fs.writeFileSync(temp, JSON.stringify(data), { mode: 0o600, flag: 'wx' });
        fs.renameSync(temp, target);
      } catch {
        try { fs.unlinkSync(temp); } catch {}
        throw new Error('Could not save feedback credentials');
      }
      return next;
    });
  }
  return { current: () => read()[origin], save: token => update(undefined, token), discard: token => update(token, undefined) };
}

function imageType(bytes) {
  if (bytes.length < 14) throw new Error('unsupported');
  if (bytes.length >= 45 && bytes.subarray(0, 16).equals(Buffer.from('89504e470d0a1a0a0000000d49484452', 'hex')) &&
      bytes.readUInt32BE(16) && bytes.readUInt32BE(20) && bytes.subarray(-8, -4).toString('latin1') === 'IEND') {
    return 'image/png';
  }
  if (bytes[0] === 0xff && bytes[1] === 0xd8 && bytes[2] === 0xff &&
      bytes.readUInt16BE(bytes.length - 2) === 0xffd9) {
    return 'image/jpeg';
  }
  const header = bytes.toString('latin1', 0, 16);
  if ((header.startsWith('GIF87a') || header.startsWith('GIF89a')) &&
      bytes.readUInt16LE(6) && bytes.readUInt16LE(8) && bytes[bytes.length - 1] === 0x3b) {
    return 'image/gif';
  }
  if (header.startsWith('RIFF') && bytes.readUInt32LE(4) + 8 === bytes.length &&
      ['WEBPVP8 ', 'WEBPVP8L', 'WEBPVP8X'].includes(header.slice(8, 16))) {
    return 'image/webp';
  }
  throw new Error('unsupported');
}

function normalizeTicket(raw) {
  const id = typeof raw?.ticket_id === 'string' && raw.ticket_id ? raw.ticket_id
    : typeof raw?.id === 'string' && raw.id ? raw.id : '';
  if (!id) throw new Error('Missing feedback ticket');
  return {
    id,
    ticket_id: id,
    title: typeof raw.title === 'string' ? raw.title : '',
    category: categories.includes(raw.category) ? raw.category : 'other',
    status: typeof raw.status === 'string' ? raw.status : 'submitted',
    created_at: raw.created_at,
    updated_at: raw.updated_at,
  };
}

function displayName(name) {
  return typeof name === 'string' && name.split(/[\\/]/).pop().replace(/[\x00-\x1f\x7f]/g, '').slice(0, 180) || 'Screenshot';
}

async function readImage(file) {
  const handle = await fs.promises.open(file, 'r');
  try {
    const stat = await handle.stat();
    if (!stat.isFile()) throw new Error('unreadable');
    if (stat.size > MAX_BYTES) throw new Error('oversize');
    const bytes = Buffer.alloc(stat.size);
    const { bytesRead } = await handle.read(bytes);
    if (bytesRead !== stat.size) throw new Error('unreadable');
    return bytes;
  } finally {
    await handle.close();
  }
}

function createFeedbackService({
  app, dialog, netFetch, platform = process.platform, arch = process.arch,
  osType = os.type(), osRelease = os.release(), electronVersion = process.versions.electron,
  nodeVersion = process.versions.node, apiBaseUrl = process.env.CUBLET_E2E_FEEDBACK_API_URL,
}) {
  const base = endpoint(app, apiBaseUrl);
  const store = credentials(app, new URL(base).origin);
  const staged = new Map();
  let generation = 0;
  let issuing;

  function getEnvironmentPreview(context = {}) {
    const value = (field, choices, fallback) => choices.includes(field) ? field : fallback;
    const environment = {
      app_version: app.getVersion(), platform: `${platform}-${arch}`, runtime: 'electron',
      os_type: osType, os_platform: platform, os_release: osRelease, os_arch: arch,
      electron_version: electronVersion, node_version: nodeVersion,
      locale: value(context?.locale, ['zh', 'en'], 'en'),
      theme: value(context?.theme, ['system', 'light', 'dark'], 'system'),
      view: value(context?.view, ['explorer', 'applications', 'codex', 'ai', 'settings'], 'explorer'),
      permission_status: value(context?.permissionStatus, ['granted', 'denied'], 'unknown'),
      source: value(context?.source, ['settings', 'sidebar'], 'sidebar'),
    };
    return Object.fromEntries(Object.entries(environment).filter(([, field]) =>
      typeof field === 'string' && /^[\w.+-]{1,512}$/.test(field)));
  }

  async function request(route, { token, json, bytes, requestId } = {}) {
    const headers = {};
    if (token) headers['X-Feedback-AccessToken'] = token;
    if (requestId) headers['X-Request-Id'] = requestId;
    if (json || bytes) headers['Content-Type'] = bytes ? 'application/octet-stream' : 'application/json';
    let response, payload;
    try {
      response = await netFetch(base + route, {
        method: json || bytes ? 'POST' : 'GET', headers,
        body: json ? JSON.stringify(json) : bytes,
        credentials: 'omit', redirect: 'error', cache: 'no-store', signal: AbortSignal.timeout(30_000),
      });
      if (response.status < 200 || response.status >= 300) throw new Error();
      payload = await response.json();
    } catch {
      throw new Error('Feedback request failed');
    }
    if (token && response.status === 200 && payload?.code === 3601) {
      store.discard(token);
      return invalidToken;
    }
    if (payload?.code !== 0) throw new Error('Feedback request rejected');
    return payload.data;
  }

  async function accessToken() {
    const current = store.current();
    if (current) return current;
    issuing ??= request('/access-token', { json: { app: 'cublet' } }).then(data => {
      const token = data?.access_token;
      if (!validToken(token) || data.product_id !== 'cublet' || data.source_app !== 'cublet') {
        throw new Error('Invalid feedback credential');
      }
      return store.save(token);
    }).finally(() => { issuing = undefined; });
    return issuing;
  }

  function stage(fileName, bytes) {
    if (staged.size >= MAX_IMAGES) throw new Error('limit');
    if (bytes.length > MAX_BYTES) throw new Error('oversize');
    const contentType = imageType(bytes);
    const id = randomUUID();
    const item = { id, fileName: displayName(fileName), size: bytes.length, contentType };
    staged.set(id, { ...item, bytes });
    return { ...item, previewDataUrl: `data:${contentType};base64,${bytes.toString('base64')}` };
  }

  function stageImage({ fileName, bytesBase64 }) {
    if (staged.size >= MAX_IMAGES) throw new Error('limit');
    if (typeof bytesBase64 !== 'string') throw new Error('unsupported');
    if (bytesBase64.length > Math.ceil(MAX_BYTES / 3) * 4) throw new Error('oversize');
    if (bytesBase64.length % 4 || /[^A-Za-z0-9+/]/.test(bytesBase64.replace(/={1,2}$/, ''))) throw new Error('unsupported');
    return stage(fileName, Buffer.from(bytesBase64, 'base64'));
  }

  async function pickImages(browserWindow) {
    const items = [], rejected = [];
    const epoch = generation;
    const remaining = MAX_IMAGES - staged.size;
    if (!remaining) return { items, rejected: [{ error: 'limit' }] };
    const selection = await dialog.showOpenDialog(browserWindow, {
      properties: ['openFile', 'multiSelections'],
      filters: [{ name: 'Images', extensions: ['png', 'jpg', 'jpeg', 'webp', 'gif'] }],
    }).catch(() => { throw new Error('unreadable'); });
    if (selection.canceled) return { items, rejected };
    if (selection.filePaths.length > remaining) rejected.push({ error: 'limit' });
    for (const file of selection.filePaths.slice(0, remaining)) {
      if (generation !== epoch || staged.size >= MAX_IMAGES) break;
      try {
        const bytes = await readImage(file);
        if (generation !== epoch) break;
        items.push(stage(file, bytes));
      } catch (error) {
        rejected.push({ fileName: displayName(file), error: ['oversize', 'unsupported', 'limit'].includes(error.message) ? error.message : 'unreadable' });
      }
    }
    return generation === epoch ? { items, rejected } : { items: [], rejected: [] };
  }

  async function submitFeedback({ requestId, category, title = '', description, contact = '', includeDeviceInfo, context, attachmentIds = [] }) {
    if (!categories.includes(category)) throw new Error('Invalid category');
    if (!validText(description, 20000) || !description.trim()) throw new Error('Invalid description');
    description = description.trim();
    if (!validText(title, 300)) throw new Error('Invalid title');
    title = title.trim() || Array.from(description.split(/[\r\n]/, 1)[0].trim()).slice(0, 120).join('');
    if (!validText(contact, 500)) throw new Error('Invalid contact');
    if (!Array.isArray(attachmentIds) || attachmentIds.length > MAX_IMAGES || new Set(attachmentIds).size !== attachmentIds.length ||
        attachmentIds.some(id => !staged.has(id))) throw new Error('Invalid attachments');
    // Snapshot staged attachments before awaiting ticket creation so closing the
    // window during shutdown draining never drops an accepted submission's images.
    const selectedImages = attachmentIds.map(id => ({ id, image: staged.get(id) }));
    if (typeof requestId !== 'string' || !/^[A-Za-z0-9._:-]{1,128}$/.test(requestId)) requestId = randomUUID();
    const json = {
      title,
      content: { description, category },
      ...(contact.trim() && { contact: contact.trim() }),
      ...(includeDeviceInfo !== false && { environment: getEnvironmentPreview(context) }),
    };
    let token = await accessToken();
    let data = await request('/ticket', { token, json, requestId });
    if (data === invalidToken) {
      token = await accessToken();
      data = await request('/ticket', { token, json, requestId });
    }
    if (data === invalidToken) throw new Error('Feedback credential rejected');
    const ticket = normalizeTicket(data?.ticket ?? data);
    let uploadedCount = 0;
    const failedAttachments = [];
    for (let index = 0; index < selectedImages.length; index++) {
      const { id, image } = selectedImages[index];
      if (!image) {
        failedAttachments.push({ id, fileName: 'Screenshot', error: 'unavailable' });
        continue;
      }
      try {
        // The original name is useful locally but can contain personal data.
        const filename = `screenshot-${id}.${image.contentType.slice(6)}`;
        const result = await request(`/ticket/${encodeURIComponent(ticket.id)}/attachment?kind=image&filename=${filename}`, { token, bytes: image.bytes });
        if (result === invalidToken) {
          // A replacement token cannot access this ticket; stop immediately.
          for (let rest = index; rest < selectedImages.length; rest++) {
            const remaining = selectedImages[rest];
            failedAttachments.push({ id: remaining.id, fileName: remaining.image?.fileName || 'Screenshot', error: 'upload_failed' });
          }
          break;
        }
        staged.delete(id);
        uploadedCount++;
      } catch {
        failedAttachments.push({ id, fileName: image.fileName, error: 'upload_failed' });
      }
    }
    return { ticket, uploadedCount, failedAttachments };
  }

  async function listTickets({ limit = 30, offset = 0 } = {}) {
    const token = store.current();
    if (!token) return { items: [], total: 0 };
    limit = Number.isInteger(limit) ? Math.max(0, Math.min(100, limit)) : 30;
    offset = Number.isSafeInteger(offset) ? Math.max(0, Math.min(9_999_999, offset)) : 0;
    const data = await request(`/ticket?limit=${limit}&offset=${offset}`, { token });
    if (data === invalidToken) return { items: [], total: 0 };
    if (!Array.isArray(data?.items)) throw new Error('Invalid feedback list');
    return { items: data.items.map(normalizeTicket), total: data.total ?? data.items.length };
  }

  return {
    getEnvironmentPreview, pickImages, stageImage, submitFeedback, listTickets,
    removeStagedImage: ({ id }) => staged.delete(id),
    clearStagedImages() { generation++; staged.clear(); },
  };
}

module.exports = { createFeedbackService };
