// Every network call of the UI lives here. Paths are relative (ingress adds a path prefix).
// A proxy in front of the app (HA ingress) can refuse request bodies of about 1 MB, so files go up in parts.
const PART = 512 * 1024;

export class ApiError extends Error {
  constructor(status, message) { super(message); this.status = status; }
}

// A part that fails while Home Assistant restarts (or a proxy hiccups) goes again: its offset makes the repeat harmless.
const RETRY = [0, 502, 503, 504];
let parts = 0;
export const uploading = () => parts > 0;  // the page reloads after a restart, but not under a running upload
async function part(method, path, body) {
  parts++;
  try {
    for (let n = 1; ; n++) {
      try { return await call(method, path, body, true); } catch (e) {
        if (n >= 3 || !RETRY.includes(e.status)) throw e;
        await new Promise((ok) => setTimeout(ok, 1000 * n));
      }
    }
  } finally { parts--; }
}

// Requests pending for 3 s or more drive the thin loading bar in app.js ('druckwerk:slow', detail = count).
let slowCount = 0;
async function call(method, path, body, raw) {
  let late = false;
  const timer = setTimeout(() => { late = true; dispatchEvent(new CustomEvent('druckwerk:slow', { detail: ++slowCount })); }, 3000);
  try { return await send(method, path, body, raw); } finally {
    clearTimeout(timer);
    if (late) dispatchEvent(new CustomEvent('druckwerk:slow', { detail: --slowCount }));
  }
}
async function send(method, path, body, raw) {
  if (path.startsWith('/')) throw new Error('absolute path not allowed: ' + path);
  const init = { method, headers: {} };
  if (method === 'GET') init.signal = AbortSignal.timeout(20000);  // a pending poll must end; a POST may send a file for minutes
  if (body !== undefined) {
    if (raw) init.body = body;
    else { init.body = JSON.stringify(body); init.headers['Content-Type'] = 'application/json'; }
  }
  let r;
  try { r = await fetch(path, init); } catch (e) { throw restarting(new ApiError(0, 'Network error: ' + e.message), UNREACHABLE); }
  let cut = false;
  const data = await r.json().catch(() => { cut = true; return null; });
  if (r.ok && method !== 'GET') forget(path);
  if (!r.ok) {
    // Home Assistant answers 502 to 504 while it restarts: the hub marks its own answer retry, the gateway sends a page.
    const gateway = [502, 503, 504].includes(r.status) && (data === null || data.retry === true);
    const err = new ApiError(r.status, (data && data.error) || 'HTTP ' + r.status);
    throw gateway ? restarting(err) : err;
  }
  // A body cut by a reload or a dropped connection must not become an empty list, and must not replace the cached one.
  if (cut && r.ok && method === 'GET') throw new ApiError(r.status, 'Incomplete answer from the app. This page tries again.');
  return data ?? {};
}

export const RESTARTING = 'Home Assistant is restarting. This page tries again in a few seconds.';
// Status 0 is no answer at all (offline, a network change): that is not a restart.
const UNREACHABLE = 'Cannot reach Home Assistant. This page tries again in a few seconds.';
function restarting(err, text = RESTARTING) {
  err.retry = true;
  err.message = text;
  dispatchEvent(new CustomEvent('druckwerk:restarting', { detail: text }));
  return err;
}
// Stale-while-revalidate for the lists people open first. The first read of a list in a page load is answered from the
// cache (per HA user, localStorage) while the network answers behind it; when the answer differs the shell redraws the view
// ('druckwerk:fresh'). Every storage call may throw (private window, blocked data): then there is no cache and nothing changes.
const SWR = /^api\/(printers|spools|queue|history|load-requests|nozzle-requests|grants|peers|remotes|remote-printers|ha\/(users|entities))(\?.*)?$/;
const RELATED = { history: ['queue', 'history', 'printers'], queue: ['queue', 'history', 'printers'], jobs: ['queue', 'history', 'remote-printers'], spools: ['spools', 'load-requests'], 'load-requests': ['load-requests', 'spools', 'queue'], 'nozzle-requests': ['nozzle-requests', 'queue'],
  printers: ['printers', 'queue', 'nozzle-requests'], setup: ['printers'], grants: ['grants', 'printers'], peers: ['peers', 'grants', 'printers'], remotes: ['remotes', 'remote-printers'], 'remote-printers': ['remote-printers'], ha: ['grants'] };
let user = '';
const seen = new Set(), pending = new Set(), served = new Set(), hot = new Map();  // network answered / fetching / read stale this route / fresh answer waiting
const key = (p) => `dw1:${user}:${p}`;
const peek = (k) => { try { const v = localStorage.getItem(k); return v == null ? undefined : JSON.parse(v); } catch { return undefined; } };
function dropKeys(match) {
  try {
    for (let i = localStorage.length - 1; i >= 0; i--) {
      const k = localStorage.key(i);
      if (k && match(k)) localStorage.removeItem(k);
    }
  } catch { /* nothing cached */ }
}
// A full storage drops the other cached lists (every one comes back with its next read), then tries once more.
const keep = (k, v) => {
  const text = JSON.stringify(v);
  try { localStorage.setItem(k, text); } catch {
    dropKeys((x) => x.startsWith('dw1:') && x !== k);
    try { localStorage.setItem(k, text); } catch { /* blocked or one list too big: no cache */ }
  }
};
// Another person on this browser profile must not see the first one's lists: their keys go.
export const setUser = (id) => {
  user = String(id || '');
  dropKeys((k) => k.startsWith('dw1:') && !k.startsWith(`dw1:${user}:`));
};
export const newRoute = () => served.clear();
// True while a list on this route was read from the cache and its network answer is still on the way.
export const stale = () => [...served].some((p) => pending.has(p));
// A change makes the cached lists of that resource wrong: drop them (the next read goes to the network).
function forget(path) {
  const bases = RELATED[path.split('/')[1]] || [];
  hot.clear();
  dropKeys((k) => bases.some((b) => k.startsWith(key('api/' + b))));
}
async function get(p) {
  if (!SWR.test(p) || !user) return call('GET', p);
  const k = key(p), fresh = hot.get(p);
  if (fresh && Date.now() - fresh.at < 5000) { hot.delete(p); return fresh.v; }
  const old = peek(k);
  if (old !== undefined && !seen.has(p)) {
    served.add(p);
    if (!pending.has(p)) {
      pending.add(p);
      call('GET', p).then((v) => {
        pending.delete(p); seen.add(p); keep(k, v);
        hot.set(p, { v, at: Date.now() });  // the next read (a redraw caused by another list) takes it without a second request
        if (served.has(p) && JSON.stringify(v) !== JSON.stringify(old)) dispatchEvent(new CustomEvent('druckwerk:fresh'));
        else if (!stale()) dispatchEvent(new CustomEvent('druckwerk:settled'));
      }, () => { pending.delete(p); /* offline or failing: the cached list stays */ });
    }
    return old;
  }
  const v = await call('GET', p);
  seen.add(p); keep(k, v);
  return v;
}
const post = (p, b) => call('POST', p, b ?? {});
const put = (p, b) => call('PUT', p, b);
const del = (p) => call('DELETE', p);
const q = encodeURIComponent;

export const api = {
  me: () => get('api/me'),
  // setup
  setup: () => get('api/setup'),
  loginStart: (email, password) => post('api/setup/login/start', { email, password }),
  loginCode: (email, code) => post('api/setup/login/code', { email, code }),
  removeAccount: (id) => del('api/setup/accounts/' + q(id)),
  savePrinter: (serial, body) => put('api/setup/printers/' + q(serial), body),
  removePrinter: (serial) => del('api/setup/printers/' + q(serial)),
  integration: () => get('api/integration'),
  // printers
  printers: () => get('api/printers'),
  // The person confirmed in the UI: the plate is clear (prints) or the drying may start (drying jobs).
  startNext: (serial, plate) => post(`api/printers/${q(serial)}/start-next`, { plate_clear: true, confirmed: true, plate }),
  startJob: (serial, job_id, plate) => post(`api/printers/${q(serial)}/start`, { job_id, plate_clear: true, confirmed: true, plate }),
  setPlate: (serial, plate) => post(`api/printers/${q(serial)}/plate`, { plate }),
  // A camera frame and a vision model tell the plate; it takes up to two minutes. {plate, confidence, reason, set, image}
  detectPlate: (serial) => post(`api/printers/${q(serial)}/plate/detect`, {}),
  // Admin: the plate is empty now; the hub forgets the parts it kept track of.
  clearPlate: (serial) => post(`api/printers/${q(serial)}/plate/clear`, {}),
  setLight: (serial, on) => post(`api/printers/${q(serial)}/light`, { on }),
  // act: pause | resume | stop. Resume after an error also clears the error on the printer.
  printControl: (serial, act) => post(`api/printers/${q(serial)}/${act}`, {}),
  // action: resume | ignore | dismiss | stop, on one HMS error (hms[].code); the fitting ones are in hms[].actions.
  hmsAction: (serial, code, action) => post(`api/printers/${q(serial)}/hms`, { code, action }),
  // The printer's own ids of the objects to stop printing (the identify_id of the 3MF's objects).
  skipObjects: (serial, objects) => post(`api/printers/${q(serial)}/skip`, { objects }),
  historyObjects: (id) => get(`api/history/${q(id)}/objects`),
  // The objects a camera frame shows failing: {ids, reason}. Takes up to two minutes.
  suggestSkip: (serial, objects, bed) => post(`api/printers/${q(serial)}/skip/suggest`, { objects, bed }),
  dryNow: (serial, body) => post(`api/printers/${q(serial)}/drying`, { ...body, confirmed: true }),
  stopDrying: (serial, ams_id) => post(`api/printers/${q(serial)}/drying/stop`, { ams_id }),
  queueDry: (body) => post('api/queue', { ...body, kind: 'dry' }),
  history: (query) => get('api/history' + (query ? '?' + query : '')),
  historySettings: (id) => get(`api/history/${q(id)}/settings`),
  historyFileUrl: (id) => `api/history/${q(id)}/file`,
  historyGcode: async (id) => {
    const r = await fetch(`api/history/${q(id)}/gcode`);
    if (!r.ok) throw new ApiError(r.status, 'No G-code preview');
    return r.text();
  },
  historyQueue: (id) => post(`api/history/${q(id)}/queue`, {}),
  // queue
  queue: () => get('api/queue'),
  jobAction: (id, action, body) => post(`api/queue/${q(id)}/${action}`, body),
  // One job, also after it left the queue (a review job stays readable with its comments and decision).
  queueSourceUrl: (id) => `api/queue/${q(id)}/source`,
  queueOne: (id) => call('GET', `api/queue/${q(id)}`),
  addComment: (id, body) => post(`api/queue/${q(id)}/comments`, body),
  deleteComment: (id, cid) => del(`api/queue/${q(id)}/comments/${q(cid)}`),
  queueGcode: async (id, variant) => {
    const r = await fetch(`api/queue/${q(id)}/gcode` + (variant ? `?variant=${q(variant)}` : ''));
    if (!r.ok) throw new ApiError(r.status, 'No G-code preview');
    return r.text();
  },
  // slicing happens in the browser: one uploaded job per slice, the G-code goes up after it
  upload: async (file) => {
    let job = await part('POST', `api/jobs?name=${q(file.name)}&total=${file.size}`, file.slice(0, PART));
    for (let at = PART; at < file.size; at += PART) job = await part('POST', `api/jobs/${q(job.id)}/model?offset=${at}&total=${file.size}`, file.slice(at, at + PART));
    return job;
  },
  job: (id) => get(`api/jobs/${q(id)}`),
  jobModel: async (id) => {
    const r = await fetch(`api/jobs/${q(id)}/model`);
    if (!r.ok) throw new ApiError(r.status, 'The model is no longer stored');
    return r.blob();
  },
  plateUrl: (id) => `api/jobs/${q(id)}/plate.png`,
  gcode: async (id) => {
    const r = await fetch(`api/jobs/${q(id)}/plate.gcode`);
    if (!r.ok) throw new ApiError(r.status, 'No G-code preview');
    return r.text();
  },
  // slicing in the browser: the filament preset for a tray, and the G-code the browser made (the app packs and stores it)
  // fil: {tray} of an AMS tray, or {type, brand, name, colour, spool} of a library spool
  engineFilament: (serial, fil) => get('api/engine/filament?' + new URLSearchParams({ serial, ...fil })),
  uploadGcode: async (id, params, gcode) => {
    const bytes = typeof gcode === 'string' ? new TextEncoder().encode(gcode) : new Uint8Array(gcode.buffer ?? gcode);
    let r;
    for (let at = 0; at < bytes.length; at += PART) r = await part('POST', `api/jobs/${q(id)}/gcode?${params}&offset=${at}&total=${bytes.length}`, bytes.slice(at, at + PART));
    return r;
  },
  queueJob: (id, body) => post(`api/jobs/${q(id)}/queue`, body),
  // filament
  spools: () => get('api/spools'),
  addSpool: (s) => post('api/spools', s),
  saveSpool: (id, s) => put('api/spools/' + q(id), s),
  spoolPrints: (id) => get(`api/spools/${q(id)}/prints`),
  deleteSpool: (id) => del('api/spools/' + q(id)),
  loadRequests: () => get('api/load-requests'),
  askLoad: (id, printer, note, job_id) => post(`api/spools/${q(id)}/load-request`, { printer, note, job_id }),
  cancelLoad: (id) => del('api/load-requests/' + q(id)),
  nozzleRequests: () => get('api/nozzle-requests'),
  askNozzle: (serial, body) => post(`api/printers/${q(serial)}/nozzle-request`, body),
  cancelNozzle: (id) => del('api/nozzle-requests/' + q(id)),
  // access
  grants: () => get('api/grants'),
  addGrant: (g) => post('api/grants', g),
  deleteGrant: (id) => del('api/grants/' + q(id)),
  peers: () => get('api/peers'),
  addPeer: (name) => post('api/peers', { name }),
  deletePeer: (id) => del('api/peers/' + q(id)),
  remotes: () => get('api/remotes'),
  addRemote: (code, token) => post('api/remotes', { code, token }),
  deleteRemote: (repo) => del('api/remotes/' + q(repo)),
  // shared printers of other installs (HA admins): the host's state.json as last read, with what is still waiting for the host
  remotePrinters: () => get('api/remote-printers'),
  remoteCancel: (serial, job) => post(`api/remote-printers/${q(serial)}/jobs/${q(job)}/cancel`),
  remoteMove: (serial, job, position) => post(`api/remote-printers/${q(serial)}/jobs/${q(job)}/move`, { position }),
  createSwitch: (user_id, printer) => post('api/ha/switches', { user_id, printer }),
  haUsers: () => get('api/ha/users'),
  haEntities: (domains) => get('api/ha/entities?domains=' + q(domains.join(','))),
};
