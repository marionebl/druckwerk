// Printer grid and printer detail.
import { api } from '../api.js';
import { h, clear, icon, ring, btn, empty, dur, clock, attempt, pill, modal, field, toast, staleNote } from '../util.js';
import { nozzleName } from './nozzlerow.js';
import { statusPill, isPrinting, hmsBanners, amsBlock, temps, timeLeft, finishAt } from './common.js';
import { stepsView, watchStart } from './progress.js';
import { gcodePreview } from './preview.js';
import { entry } from './history.js';
import { jobRow, clearRow, plateSure, startLines, platePicker, plateForStart, PLATES, confirmCancel, cancelledText } from './jobrow.js';

export async function mount(ctx, root, [serial]) {
  if (!ctx.me.setup_done && !ctx.isAdmin()) {
    root.append(empty('The hub has not been set up yet. Ask a Home Assistant admin to open the setup wizard.'));
    return;
  }
  return serial ? detail(ctx, root, decodeURIComponent(serial)) : grid(ctx, root);
}

// The live stream is MPEG-TS for H.264 printers, which <img> cannot show. A still works for every printer: the next one
// is requested only after the last one loaded or failed, and the loop ends when the image leaves the page.
// A still takes the bridge 10 to 60 s without a live tunnel, so the pause only adds to that: 2 s in the detail view, 10 s on cards.
const stills = new Map();
// The <img> stays hidden until a frame has loaded, so a printer whose snapshot fails or takes a minute shows the
// placeholder, never a broken image. After a first frame, a failed one keeps the last good frame.
const noImage = (text) => h('div', { class: 'off' }, icon('camera', 28), text);
// The last frame per printer (640 px wide JPEG, in localStorage) shows at once after a reload, labelled with its age.
const frameKey = (p) => 'dw1:frame:' + p.serial;
const readFrame = (p) => { try { const f = JSON.parse(localStorage.getItem(frameKey(p))); return f && f.d && f.t ? f : null; } catch { return null; } };
const ago = (t) => { const sec = Math.max(0, Math.round((Date.now() - t) / 1000)); return sec < 60 ? sec + ' s ago' : sec < 3600 ? Math.floor(sec / 60) + ' min ago' : Math.floor(sec / 3600) + ' h ago'; };
function saveFrame(p, img) {
  try {
    const iw = img.naturalWidth || img.videoWidth, ih = img.naturalHeight || img.videoHeight;
    const w = Math.min(640, iw), c = document.createElement('canvas');
    c.width = w; c.height = Math.round(ih * w / iw);
    c.getContext('2d').drawImage(img, 0, 0, c.width, c.height);
    localStorage.setItem(frameKey(p), JSON.stringify({ t: Date.now(), d: c.toDataURL('image/jpeg', 0.7) }));
  } catch { /* full, blocked or tainted: no cached frame */ }
}
function still(p, big) {
  const key = p.serial + (big ? ':big' : '');
  let s = stills.get(key);
  if (!s) {
    const img = h('img', { alt: `Camera of ${p.name}` }), text = h('span', null, 'Loading camera image…');
    const holder = h('div', { class: 'still' }, h('div', { class: 'off' }, icon('camera', 28), text), img);
    s = { holder, img, text, running: false, url: p.camera_url, pause: big ? 2000 : 10000, saved: 0 };
    stills.set(key, s);
    // The cloud camera can take minutes after a bridge restart. The placeholder says so instead of loading forever.
    // One timer per camera for the page's life: it ends with the first frame.
    const since = Date.now();
    const wait = setInterval(() => {
      if (holder.classList.contains('ok')) { clearInterval(wait); return; }
      const sec = Math.round((Date.now() - since) / 1000);
      if (sec >= 15) text.textContent = `No camera image yet. Still trying (${sec < 60 ? sec + ' s' : Math.floor(sec / 60) + ' min'}).`;
    }, 1000);
    const old = readFrame(p);
    if (old) {
      // Overlay label: no layout space. It ticks while the cached frame is the only one.
      const label = h('span', { class: 'ago' }, ago(old.t));
      const tick = setInterval(() => { if (!label.isConnected) clearInterval(tick); else label.textContent = ago(old.t); }, 1000);
      s.label = label; s.tick = tick;
      img.src = old.d; holder.classList.add('ok'); holder.append(label);
    }
  }
  s.url = p.camera_url;
  if (!s.running) {
    s.running = true;
    let timer = null, probe = null;
    const next = (fresh) => {
      clearTimeout(timer);
      if (!s.holder.isConnected) { s.running = false; return; }
      if (document.hidden || s.holder.closest('.live.playing')) { timer = setTimeout(next, 1000); return; }
      if (probe) { probe.onload = probe.onerror = null; probe.src = ''; }  // a fresh request replaces the one in flight
      const pr = probe = new Image();
      const again = () => { probe = null; timer = setTimeout(next, s.pause); };
      pr.onload = () => {
        s.img.src = pr.src; s.holder.classList.add('ok');
        if (s.label) { s.label.remove(); clearInterval(s.tick); s.label = null; }
        if (Date.now() - s.saved > 20000) { s.saved = Date.now(); saveFrame(p, pr); }  // not every frame: encoding costs
        again();
      };
      pr.onerror = () => { if (!s.holder.classList.contains('ok')) s.text.textContent = 'No camera image'; again(); };
      pr.src = s.url + (s.url.includes('?') ? '&' : '?') + 'mode=snapshot' + (fresh ? '&fresh=1' : '') + '&t=' + Date.now();
    };
    s.fresh = () => next(true);
    timer = setTimeout(next, 0);
  }
  return s.holder;
}

// The detail view plays the live stream. H.264 printers send MPEG-TS, which mpegts.js feeds into Media Source
// (ManagedMediaSource on iOS 17.1+); JPEG printers send multipart, which <img> shows. The still stays underneath as
// poster and as fallback. A stream that fails, ends or freezes for STALL_MS starts again with backoff.
// A hidden page drops its stream; the bridge keeps the upstream open for a while, so coming back is quick.
const STALL_MS = 10000;
let mpegtsLib = null;
// Its own console logging is off: a failed stream is an ERROR event here, and a retry follows.
const loadMpegts = () => (mpegtsLib ||= import('../vendor/mpegts.js').then(() => {
  window.mpegts.LoggingControl.applyConfig({ enableAll: false });
  return window.mpegts;
}));

function live(p) {
  const wrap = h('div', { class: 'live' }, still(p, true));
  const url = new URL(p.camera_url, location.href).href;
  let player = null, starting = false, retry = 0, timer = null;
  const playing = () => { wrap.classList.add('playing'); retry = 0; };
  // The live picture also refreshes the cached frame (every 20 s), so the next visit shows a recent one at once.
  const keepFrame = (ev) => {
    const s = stills.get(p.serial + ':big');
    if (s && ev.target.videoWidth && Date.now() - s.saved > 20000) { s.saved = Date.now(); saveFrame(p, ev.target); }
  };
  const drop = () => { if (player) { player.destroy(); player = null; } wrap.classList.remove('playing'); };
  const again = () => {
    drop();
    clearTimeout(timer);
    timer = setTimeout(run, Math.min(30000, 1000 * 2 ** retry++));
  };
  const start = async () => {
    if (player || starting || !wrap.isConnected || document.hidden) return;
    if (p.camera_live === 'mjpeg') {
      const img = h('img', { class: 'video', alt: `Live camera of ${p.name}` });
      img.onload = playing;
      img.onerror = again;
      img.src = url + (url.includes('?') ? '&' : '?') + 't=' + Date.now();
      wrap.append(img);
      player = { destroy: () => { img.removeAttribute('src'); img.remove(); }, frozen: () => false };
      return;
    }
    starting = true;
    const mpegts = await loadMpegts().catch(() => null);
    starting = false;
    if (!mpegts?.isSupported() || player || !wrap.isConnected) return;  // no Media Source: the still loop stays
    const video = h('video', { class: 'video', playsinline: '', autoplay: '', muted: '', 'aria-label': `Live camera of ${p.name}` });
    video.muted = true;
    wrap.append(video);
    const pl = mpegts.createPlayer({ type: 'mpegts', isLive: true, hasAudio: false, url },
      { enableStashBuffer: false, liveBufferLatencyChasing: true, liveBufferLatencyMaxLatency: 2, liveBufferLatencyMinRemain: 0.3 });
    pl.attachMediaElement(video);
    pl.on(mpegts.Events.ERROR, again);
    pl.on(mpegts.Events.LOADING_COMPLETE, again);
    video.addEventListener('playing', playing);
    video.addEventListener('timeupdate', keepFrame);
    let seen = -1, since = Date.now();
    player = {
      destroy: () => { pl.destroy(); video.remove(); },
      frozen: () => {
        if (video.currentTime !== seen) { seen = video.currentTime; since = Date.now(); }
        return Date.now() - since > STALL_MS;
      },
    };
    pl.load();
    Promise.resolve(pl.play()).catch(() => {});
  };
  const watch = () => {
    if (!wrap.isConnected) { clearTimeout(timer); drop(); return; }
    if (document.hidden) drop();
    else if (player?.frozen()) again();
    else if (!player && !timer) start();
    setTimeout(watch, 1000);
  };
  const run = () => { timer = null; start(); };
  timer = setTimeout(run, 0);
  setTimeout(watch, 1000);
  return wrap;
}

function camera(p, big) {
  const box = h('div', { class: 'cam' + (big ? ' big' : '') });
  if (p.online && p.camera_url) box.append(big ? live(p) : still(p, big));
  else box.append(noImage(p.online ? 'No camera image' : p.online === null ? 'Connecting to the printer…' : 'Printer offline'));
  box.append(h('span', { class: 'badge' }, statusPill(p)));
  if (p.online && p.light != null) box.append(lightButton(p));
  if (p.task_name && isPrinting(p)) box.append(h('div', { class: 'name' }, p.task_name));
  return box;
}

// Units whose slots are all empty (and an empty external spool) are left out; "AMS empty" says why nothing shows.
function filament(p, compact) {
  const loaded = { ...p, ams: (p.ams || []).filter((u) => u.trays.some((t) => t.type)), external: p.external?.type ? p.external : null };
  if (loaded.ams.length || loaded.external) return amsBlock(loaded, compact);
  return p.ams?.length ? h('small', { class: 'muted ams-empty' }, 'AMS empty') : null;
}

// The switch answers at once, like the vendor app: the wanted state shows on click and the command goes out behind it.
// The printer reports the new state seconds later, so the wanted state stays until the report agrees or 30 s pass.
// Commands to one printer go out in click order. A refused command puts the reported state back.
const LIGHT_HOLD_MS = 30000;
const lights = new Map();  // serial -> { on, until, busy, sent: Promise }
const lightOn = (p) => {
  const l = lights.get(p.serial);
  if (l && Date.now() < l.until && l.on !== p.light) return l.on;
  if (l && !l.busy) lights.delete(p.serial);
  return p.light;
};
const showLight = (serial, on) => document.querySelectorAll(`.light-btn[data-serial="${CSS.escape(serial)}"]`).forEach((b) => {
  b.setAttribute('aria-checked', String(!!on)); b.dataset.light = on ? 'on' : 'off';
});
function switchLight(p, b) {
  const prev = lights.get(p.serial);
  const on = b.getAttribute('aria-checked') !== 'true';  // what the person sees flips, also on a button drawn earlier
  const l = { on, until: Date.now() + LIGHT_HOLD_MS, busy: true };
  l.sent = (prev?.sent || Promise.resolve()).then(() => api.setLight(p.serial, on)).then(
    () => {
      l.busy = false; l.until = Date.now() + LIGHT_HOLD_MS;
      // the bridge reuses a still for 30 s; ask for one taken after the switch, so the picture shows the light
      for (const k of [p.serial, p.serial + ':big']) stills.get(k)?.fresh?.();
    },
    (err) => {
      l.busy = false;
      toast(err.message, 'error');
      if (lights.get(p.serial) !== l) return;  // a later click already decides what shows
      lights.delete(p.serial);
      showLight(p.serial, p.light);
    });
  lights.set(p.serial, l);
  showLight(p.serial, on);
}
function lightButton(p) {
  return h('button', { class: 'light-btn', type: 'button', role: 'switch', 'aria-label': 'Chamber light', 'aria-checked': String(!!lightOn(p)),
    title: 'Chamber light', disabled: p.role !== 'admin', 'data-light': lightOn(p) ? 'on' : 'off', 'data-serial': p.serial,
    onclick: (e) => { e.preventDefault(); e.stopPropagation(); switchLight(p, e.currentTarget); } },  // the card around it is a link
    icon('bulb', 18));
}

function card(p) {
  const printing = isPrinting(p);
  return h('a', { class: 'card pcard', href: '#/printers/' + encodeURIComponent(p.serial), 'aria-label': p.name },
    camera(p),
    h('div', { class: 'info' },
      h('div', { class: 'row between' }, h('div', null, h('h2', { style: 'margin:0' }, p.name), h('small', null, p.model)),
        p.queue_length ? pill(`${p.queue_length} queued`) : null),
      p.hms?.length > 0 && h('div', { class: 'hms', role: 'alert' }, icon('alert', 18), h('div', { class: 'txt' }, h('span', null, h('code', null, p.hms[0].code), ' ', p.hms[0].text))),
      p.start && stepsView(p.start),
      printing && h('div', { class: 'pbar' },
        h('div', { class: 'top' }, h('b', null, Math.round(p.progress) + '%'), h('small', null, [timeLeft(p), finishAt(p)].filter(Boolean).join(' · '))),
        h('div', { class: 'bar' }, h('i', { style: `width:${p.progress}%` })),
        h('small', null, `Layer ${p.layer}/${p.total_layers}`)),
      p.online && h('div', { class: 'row between' },
        h('small', null, `Nozzle ${Math.round(p.nozzle_temp)}° · Bed ${Math.round(p.bed_temp)}°`, p.nozzle && h('span', { id: 'nozzle-installed', title: nozzleName(p.nozzle) }, ` · ${p.nozzle.diameter} mm`)),
        p.stale && h('small', { class: 'muted' }, `status from ${Math.max(1, Math.round(p.status_age / 60))} min ago`)),
      filament(p, true)));
}

async function grid(ctx, root) {
  const list = h('div', { class: 'grid' });
  root.append(h('div', { class: 'page-head' }, h('div', null, h('h1', null, 'Printers'), h('div', { class: 'sub' }, 'Live status of your printers')),
    btn([icon('plus', 18), 'New print'], () => ctx.go('#/new'), 'primary')), list);
  let last = '';
  const refresh = () => { last = ''; poll(); };
  // Shared printers are for HA admins: the install acts as one identity on the host. A failed read leaves the list out.
  // An answer cut by a reload parses as null: treat anything but a list as no shared printers.
  const shared = () => (ctx.isAdmin() ? api.remotePrinters().then((r) => (Array.isArray(r) ? r : []), () => []) : []);
  let ps = null, rps = [], remote = null;
  const draw = () => {
    const sig = JSON.stringify([ps, rps]);
    if (sig === last) return remote?.tickAgo(list);
    last = sig;
    clear(list, ps.length || rps.length ? [...ps.map(card), ...rps.map((rp) => remote.remoteCard(rp, { refresh }))] : ctx.isAdmin()
      ? h('div', { class: 'empty' }, 'No printers yet. They appear here automatically when a logged-in cloud account has a printer. ', h('a', { href: '#/setup' }, 'Open setup'), '.')
      : empty('No printers yet. An admin can grant you access, or add printers in the setup wizard.'));
  };
  // The local cards never wait for the shared ones: a slow repo read must not hold the page.
  const poll = async () => {
    // Loaded only when there are shared printers: one module less on the page's first request burst.
    Promise.resolve(shared()).then(async (r) => {
      if (r.length) remote ??= await import('./remote.js');
      rps = r;
      if (ps) draw();
    });
    try {
      ps = await api.printers();
      draw();
    } catch (e) { if (!last) clear(list, empty(e.message)); }
  };
  ctx.every(5000, poll);
}

const RECENT = 5;  // prints in the history excerpt

async function detail(ctx, root, serial) {
  const body = h('div');
  const camHost = h('div');
  // The 3D view and the history excerpt live outside the 5 s redraw: the canvas keeps its view, and they load once a minute.
  const model = currentModel(ctx), recent = h('div');
  let p = null, hist = null;
  root.append(h('a', { class: 'btn sm', href: '#/printers', style: 'margin-bottom:12px' }, icon('back', 16), 'Printers'), body);
  // The history is cached for a minute on the hub, so a faster poll gives nothing new.
  ctx.every(60000, async () => {
    try { hist = await api.history(new URLSearchParams({ printer: serial, limit: RECENT + 1 }).toString()); } catch (e) { hist = { error: e.message }; }
    clear(recent, historyCard(ctx, serial, hist));
    if (p) model.sync(p, hist);
  });
  let camUrl = '', camOnline, last = '', confirmation = {};
  const poll = async () => {
    let ps, queue;
    try { [ps, queue] = await Promise.all([api.printers(), api.queue()]); } catch (e) { if (!last) clear(body, empty(e.message)); return; }
    p = ps.find((x) => x.serial === serial);
    if (!p) { clear(body, empty('This printer was not found, or you have no access to it.')); return; }
    model.sync(p, hist);
    const sig = JSON.stringify([p, queue.jobs, queue.plates, ps.map((x) => [x.serial, x.name, x.model, x.nozzle?.diameter])]);
    if (sig === last) return;
    last = sig;
    if (p.camera_url !== camUrl || p.online !== camOnline || !p.online) { camUrl = p.camera_url; camOnline = p.online; clear(camHost, camera(p, true)); }
    const mine = queue.jobs.filter((j) => j.printer === serial || j.target === serial || (j.target === 'any' && j.model === p.model));
    const typing = document.activeElement?.dataset?.focus;  // the redraw replaces the input the person is typing in
    const next = mine.find((j) => j.state === 'queued');
    const job = next?.id;
    const plate = queue.plates?.[serial];
    if (job !== confirmation.job || !p.online || isPrinting(p) || p.start ||
        (confirmation.since != null && (plate?.state !== 'empty' || plate.since !== confirmation.since || next?.placement?.leftovers?.length))) confirmation = { job };
    draw(ctx, body, { camHost, model: model.box, recent, confirmation }, p, mine, () => { last = ''; return poll(); }, ps, queue.jobs, queue.plates);
    if (typing) body.querySelector(`[data-focus="${typing}"]`)?.focus();
    if (p.light != null) showLight(p.serial, lightOn(p));  // the camera's switch is drawn once, with the camera
  };
  ctx.every(5000, poll);
}

// The running print in 3D, from the G-code of its history item (the same file as the History detail's preview).
// The item appears when the cloud lists the print, up to a minute after the start. The preview loads once per print.
function currentModel(ctx) {
  const box = h('div');
  let shown = null, skipUi = null;
  const note = (text) => h('p', { class: 'muted', style: 'margin:0' }, text);
  const card = (...kids) => h('section', { class: 'card stack', style: 'gap:10px' }, h('h2', { style: 'margin:0' }, 'Current print in 3D'), ...kids);
  return {
    box,
    sync(p, hist) {
      skipUi?.update(p);
      const own = p.role === 'admin';  // printer admins see every print of the printer in the history, others only their own
      const run = isPrinting(p) && hist?.items?.find((t) => t.status === 'running');
      const key = !isPrinting(p) ? 'idle' : run ? 'id:' + run.id : hist ? 'wait' : 'loading';
      if (key === shown) return;
      shown = key;
      box.hidden = key === 'idle';  // an empty item would still take a gap in the column
      if (key === 'idle') return clear(box);
      if (!run) return clear(box, card(note(hist?.error ? 'Could not load the history: ' + hist.error
        : hist ? 'The 3D view shows when the history lists this print, up to a minute after the start.' + (own ? '' : ' You see only your own prints.')
          : 'Loading the 3D view…')));
      const msg = note('Loading the 3D view…'), view = card(msg);
      skipUi = null;
      clear(box, view);
      api.historyGcode(run.id).then((text) => {
        if (shown !== key) return;
        const prev = gcodePreview();
        prev.dataset.task = run.id;
        skipUi = ctx.canManage(p.serial) ? skipObjects(p.serial, prev, run.id) : null;
        skipUi?.update(p);
        msg.replaceWith(h('a', { href: '#/history/' + encodeURIComponent(run.id) }, run.job?.name || run.title || 'This print'), prev, skipUi?.node);
        return prev.load(text, { placement: run.job?.placement });
      }).catch(() => { if (shown === key) msg.textContent = 'No file is stored for this print, so there is no 3D view.'; });
    },
  };
}

// Pick objects of the running print in the 3D view and tell the printer to stop printing them. The toggle, the button
// and the line keep their space in every state, so the card does not jump. Objects the printer already skipped are
// grey and cannot be picked; prev.setMarked(ids) pre-marks objects from outside.
function skipObjects(serial, prev, runId) {
  let on = false, p = null, names = new Map(), sentIds = [], hint = '';
  api.historyObjects(runId).then((r) => { names = new Map(r.objects.map((o) => [o.id, o.name])); render(); }).catch(() => {});
  const nameOf = (id) => names.get(id) || 'Object ' + id;
  const note = h('small', { class: 'muted', 'data-skip-hint': '', style: 'display:block;height:1.4em;line-height:1.4em;white-space:nowrap;overflow:hidden;text-overflow:ellipsis' }, '\u00a0');
  const line = h('small', { class: 'muted', 'data-skip-line': '', style: 'display:block;height:1.4em;line-height:1.4em;white-space:nowrap;overflow:hidden;text-overflow:ellipsis' }, '\u00a0');
  const toggle = btn('Skip objects', () => mode(!on), '', { 'data-act': 'skip-mode', 'aria-pressed': 'false', style: 'width:10em;justify-content:center' });
  const go = btn('Skip 0 objects', async () => {
    const ids = prev.marked();
    const sure = await modal(`Skip ${ids.length} object${ids.length === 1 ? '' : 's'}?`, (close) => h('div', { class: 'body' },
      h('p', { style: 'margin:0' }, 'The printer stops printing these objects. This cannot be undone.'),
      h('ul', { style: 'margin:0' }, ids.map((i) => h('li', null, nameOf(i)))),
      h('div', { class: 'row', style: 'gap:8px' }, btn('Skip objects', () => close(true), 'danger', { 'data-act': 'skip-confirm' }), btn('Keep printing', () => close(false)))));
    if (sure && await attempt(() => api.skipObjects(serial, ids), 'Skip sent')) {
      sentIds = [...sentIds, ...ids];  // the printer reports them at its next status
      mode(false);
      prev.setSkipped([...(p?.skipped_objects || []), ...sentIds]);
      render();
    }
  }, 'danger', { 'data-act': 'skip-go', style: 'width:11em;justify-content:center;visibility:hidden' });
  function mode(next) {
    on = next;
    prev.setPicking(on);
    if (!on) prev.setMarked([]);
    hint = '';
    render();
    if (on) suggest();
  }
  // The camera check pre-marks the objects it sees failing; a pick by the person meanwhile wins.
  async function suggest() {
    const objects = prev.objectBoxes().filter((o) => !(p?.skipped_objects || []).includes(o.id) && !sentIds.includes(o.id));
    const bed = prev.bed();
    if (objects.length < 2 || !bed) return;
    hint = 'Checking the camera for failed objects…';
    render();
    let r = null;
    try { r = await api.suggestSkip(serial, objects.map((o) => ({ ...o, name: nameOf(o.id) })), bed); } catch (e) { hint = 'The camera check failed: ' + e.message; }
    if (!on) return;
    if (r) {
      if (!prev.marked().length) prev.setMarked(r.ids);
      hint = r.ids.length ? `The camera check suggests ${r.ids.map(nameOf).join(', ')}: ${r.reason}` : `The camera check sees no failed object: ${r.reason}`;
    }
    render();
  }
  function render() {
    const ids = prev.marked(), skipped = [...new Set([...(p?.skipped_objects || []), ...sentIds])];
    toggle.setAttribute('aria-pressed', String(on)); toggle.textContent = on ? 'Cancel' : 'Skip objects';
    go.textContent = `Skip ${ids.length} object${ids.length === 1 ? '' : 's'}`;
    go.style.visibility = on && ids.length ? 'visible' : 'hidden';
    line.textContent = on ? (ids.length ? 'Selected: ' + ids.map(nameOf).join(', ') : 'Click objects in the 3D view to select them.')
      : skipped.length ? 'Skipped: ' + skipped.map(nameOf).join(', ') : '\u00a0';
    note.textContent = on && hint ? hint : '\u00a0';
    note.title = note.textContent;
  }
  prev.onPick = render;
  return {
    node: h('div', { class: 'stack', style: 'gap:6px' }, h('div', { class: 'row', style: 'gap:8px' }, toggle, go), line, note),
    update(next) {
      p = next;
      toggle.disabled = !(p.status === 'running' || p.status === 'pause');
      if (toggle.disabled && on) on = false, prev.setPicking(false), prev.setMarked([]);
      prev.setSkipped([...(p.skipped_objects || []), ...sentIds]);
      render();
    },
  };
}

function historyCard(ctx, serial, hist) {
  const all = h('a', { href: '#/history?printer=' + encodeURIComponent(serial) }, 'All prints on this printer');
  const items = (hist.items || []).slice(0, RECENT);
  return h('section', { class: 'card printer-history' }, h('div', { class: 'row between' }, h('h2', { style: 'margin:0' }, 'History'), all),
    hist.error ? h('p', { class: 'muted' }, 'Could not load the history: ' + hist.error)
      : items.length ? h('ol', { class: 'tl-list' }, items.map((t) => entry(t, { showUser: ctx.managesAny(), excerpt: true })))
        : h('p', { class: 'muted' }, ctx.isAdmin() ? 'No prints on this printer yet.' : 'You have no prints on this printer yet.'));
}

// Pause and Resume share one slot, so the row keeps its size when the state flips. Stop of a Druckwerk job goes
// through the queue's cancel, which also ends the job.
function printControls(ctx, p, refresh) {
  if (!ctx.canManage(p.serial) || !p.online) return null;
  const paused = p.status === 'pause';
  const j = p.current_job;
  const toggle = btn(paused ? [icon('play', 16), 'Resume'] : [icon('pause', 16), 'Pause'], async (e) => {
    e.currentTarget.disabled = true;
    if (await attempt(() => api.printControl(p.serial, paused ? 'resume' : 'pause'), paused ? 'Resume sent' : 'Pause sent')) refresh();
  }, paused ? 'primary' : '', { 'data-act': paused ? 'resume' : 'pause', style: 'min-width:9em;justify-content:center' });
  const stop = btn('Stop', async () => {
    if (j) {
      if (await confirmCancel(j) && await attempt(() => api.jobAction(j.id, 'cancel'), cancelledText(j))) refresh();
      return;
    }
    const sure = await modal('Stop this print?', (close) => h('div', { class: 'body' },
      h('p', { style: 'margin:0' }, `${p.task_name || 'The print'} stops on the printer. A stopped print cannot be resumed.`),
      h('div', { class: 'row', style: 'gap:8px' }, btn('Stop print', () => close(true), 'danger'), btn('Keep printing', () => close(false)))));
    if (sure && await attempt(() => api.printControl(p.serial, 'stop'), 'Print stopped')) refresh();
  }, 'danger', { 'data-act': 'stop' });
  return h('div', { class: 'row', style: 'gap:8px;margin-top:12px' }, toggle, stop);
}

async function hmsAct(p, m, action, el, refresh) {
  if (action === 'stop' && !await modal('Stop this print?', (close) => h('div', { class: 'body' },
    h('p', { style: 'margin:0' }, `${p.task_name || 'The print'} stops on the printer. A stopped print cannot be resumed.`),
    h('div', { class: 'row', style: 'gap:8px' }, btn('Stop print', () => close(true), 'danger'), btn('Keep printing', () => close(false)))))) return;
  el.disabled = true;
  if (await attempt(() => api.hmsAction(p.serial, m.code, action), { resume: 'Resume sent', ignore: 'Ignore sent', dismiss: 'Dismissed', stop: 'Print stopped' }[action])) refresh();
  else el.disabled = false;
}

function jobCard(ctx, p, refresh) {
  const j = p.current_job;
  if (p.start) return h('section', { class: 'card' }, h('h2', null, 'Starting the print'), stepsView(p.start));
  if (!isPrinting(p)) {
    return h('section', { class: 'card' }, h('h2', null, 'Current job'),
      p.online ? h('p', { class: 'muted' }, p.status === 'finish' ? 'The last print is finished. Clear the plate before starting the next one.' : 'Nothing is printing.') : h('p', { class: 'muted' }, p.online === null ? 'Connecting to the printer…' : 'The printer is offline.'));
  }
  return h('section', { class: 'card' }, h('h2', null, 'Current job'),
    h('div', { class: 'jobbox' },
      ring(p.progress, null, `Layer ${p.layer}/${p.total_layers}`),
      h('div', { class: 'meta' },
        h('div', { class: 't' }, p.task_name || 'Print'),
        h('div', { class: 'big' }, timeLeft(p)),
        h('small', null, p.end_time ? 'Finishes at ' + clock(p.end_time) : '\u00a0'),  // an empty line keeps its height
        j && h('small', null, `Started by ${j.owner_name}`),
        h('small', null, p.stage && p.stage !== 'printing' ? p.stage : '\u00a0'))),
    printControls(ctx, p, refresh));
}

// Drying presets of the vendor filament profiles (first entry, the AMS 2 Pro column), capped by the unit's maximum.
const DRY_PRESETS = { PLA: [45, 12], PETG: [65, 12], ABS: [65, 12], ASA: [65, 12], PA: [65, 12], PC: [65, 12], TPU: [65, 12] };

export function confirmDry(p, unit, d, label) {
  return modal('Start drying?', (close) => h('div', { class: 'body' },
    h('p', { style: 'margin:0' }, `${p.name}, ${label}: ${d.filament || 'any filament'} at ${d.temp}°C for ${d.hours} h.`),
    h('p', { class: 'muted', style: 'margin:0' }, 'The AMS heats up. Printing on this printer waits until the drying ends or you stop it.'),
    h('div', { class: 'row', style: 'gap:8px' }, btn('Start drying', () => close(true), 'primary'), btn('Cancel', () => close(false)))));
}

const dryDraft = {}; // form values survive the 5 s redraw
function dryCard(ctx, p, u, refresh) {
  const label = `${u.name} (unit ${u.ams_id < 128 ? u.ams_id + 1 : 'HT'})`;
  const draft = (dryDraft[p.serial + u.ams_id] ||= { filament: 'PLA', temp: Math.min(45, u.temp_max), hours: 12 });
  const active = u.active;
  const f = h('select', { onchange: (e) => { draft.filament = e.target.value; const pr = DRY_PRESETS[draft.filament]; if (pr) { draft.temp = Math.min(pr[0], u.temp_max); draft.hours = pr[1]; temp.value = draft.temp; hours.value = draft.hours; } } },
    [...Object.keys(DRY_PRESETS), ''].map((t) => h('option', { value: t, selected: t === draft.filament }, t || 'Other')));
  const temp = h('input', { type: 'number', 'data-focus': `${p.serial}:${u.ams_id}:temp`, min: u.temp_min, max: u.temp_max, step: 1, value: draft.temp, oninput: (e) => (draft.temp = +e.target.value) });
  const hours = h('input', { type: 'number', 'data-focus': `${p.serial}:${u.ams_id}:hours`, min: 1, max: 72, step: 1, value: draft.hours, oninput: (e) => (draft.hours = +e.target.value) });
  const body = () => ({ ams_id: u.ams_id, temp: +temp.value, hours: +hours.value, filament: f.value });
  const status = active
    ? `${u.status === 'drying' ? 'Drying' : 'Active'}: ${u.filament || 'filament'} at ${u.temp ?? '–'}°C, ${dur(u.left_min)} left`
    : u.status === 'cooling' ? 'Cooling down' : 'Not drying';
  return h('section', { class: 'card dry' },
    h('div', { class: 'unit-head' }, h('h2', { style: 'margin:0' }, 'Drying: ' + label), pill(active ? 'drying' : u.status, active ? 'ok' : '')),
    h('p', { class: 'dry-state' }, status),
    ctx.canManage(p.serial) && h('div', { class: 'stack', style: 'gap:10px' },
      !active && h('div', { class: 'form two' }, field('Filament', f), field(`Temperature (°C, ${u.temp_min} to ${u.temp_max})`, temp), field('Time (hours, 1 to 72)', hours)),
      h('div', { class: 'row', style: 'gap:8px;flex-wrap:wrap' },
        !active && btn('Start drying', async () => {
          const d = body();
          if (!(await confirmDry(p, u, d, label))) return;
          if (await attempt(() => api.dryNow(p.serial, d), 'Drying started')) refresh();
        }, 'primary', { 'data-act': 'dry-start' }),
        !active && btn('Add to queue', async () => {
          if (await attempt(() => api.queueDry({ target: p.serial, ...body() }), 'Added to the queue')) refresh();
        }),
        active && btn('Stop drying', async () => {
          if (await attempt(() => api.stopDrying(p.serial, u.ams_id), 'Drying stopped')) refresh();
        }, 'danger', { 'data-act': 'dry-stop' }))));
}

const plateChosen = new Map(); // serial -> the plate a person chose for the start; survives the redraw
function startNext(ctx, p, mine, refresh, printers, confirmation) {
  const next = mine.find((j) => j.state === 'queued');
  if (!next) return null; // nothing to start, so the plate check would only be noise
  const { lines, toggle, tag } = startLines(next, { ctx, printers, refresh });
  const when = h('div', { class: 'stack', style: 'gap:4px;margin-bottom:10px' }, lines, toggle, tag);
  if (next.kind === 'dry') {
    const d = next.dry;
    return h('section', { class: 'card' }, h('h2', null, 'Start next job'),
      h('p', { class: 'muted', style: 'margin-top:0' }, `Next in line: ${next.name} (${next.owner_name})`), when,
      btn([icon('check', 18), 'Start drying'], async () => {
        if (!(await confirmDry(p, null, d, `AMS ${d.ams_id < 128 ? d.ams_id + 1 : 'HT'}`))) return;
        if (await attempt(() => api.startNext(p.serial), 'Drying started')) refresh();
      }, 'primary', { disabled: isPrinting(p) }));
  }
  const detected = confirmation.since != null;
  const sure = h('input', { type: 'checkbox', id: 'plate-clear', checked: !!confirmation.clear });
  const filament = detected && h('input', { type: 'checkbox', id: 'filament-ready', checked: !!confirmation.filament });
  const sureText = detected ? ['Plate is clear', 'The camera saw an empty plate.'] :
    plateSure(next, 'I removed the last print and the right filament is loaded.');
  const steps = h('div');  // the steps of the start while the request runs
  const ready = () => !confirmation.pending && sure.checked && (!filament || filament.checked) && pick.ok() && !isPrinting(p);
  const pick = platePicker(next.bed, plateChosen.has(p.serial) ? plateChosen.get(p.serial) : p.plate, plateChosen.has(p.serial) ? !!plateChosen.get(p.serial) : p.plate_manual, () => { plateChosen.set(p.serial, pick.sel.value); go.disabled = !ready(); });
  const go = btn([icon('check', 18), `Start “${next.name || next.source}”`], async () => {
    if (!ready()) return;
    const stop = watchStart(p.serial, steps);
    const done = await attempt(async () => api.startNext(p.serial, await plateForStart(p.serial, pick.sel.value, p.plate_manual)), 'Starting the next job');
    stop();
    if (done) { sure.checked = confirmation.clear = confirmation.filament = false; confirmation.since = null; plateChosen.delete(p.serial); refresh(); }
  }, 'primary', { disabled: !ready() });
  sure.addEventListener('change', () => {
    confirmation.clear = sure.checked;
    go.disabled = !ready();
  });
  if (filament) filament.addEventListener('change', () => {
    confirmation.filament = filament.checked;
    go.disabled = !ready();
  });
  return h('section', { class: 'card' }, h('h2', null, 'Start next print'),
    h('p', { class: 'muted', style: 'margin-top:0' }, `Next in line: ${next.name || next.source} (${next.owner_name})`), when,
    h('div', { class: 'form' },
      field('Plate in the printer', pick.sel), pick.line,
      h('label', { class: 'check', 'data-plate-sure': '' }, sure, h('span', null, h('b', null, sureText[0]), h('br'), h('small', null, sureText[1]))),
      filament && h('label', { class: 'check' }, filament, 'The right filament is loaded.'),
      go, steps,
      isPrinting(p) && h('small', null, 'The printer is busy.')));
}

// The plate in the printer. The camera tells it before every start; a plate chosen here overrides the camera until
// "Camera" is chosen again. The line keeps its height with or without the select.
function plateLine(ctx, p, refresh, confirmation) {
  const sel = ctx.canManage(p.serial) && h('select', { id: 'plate-set', 'aria-label': 'Build plate' },
    h('option', { value: '', selected: !p.plate_manual }, 'Camera'), PLATES.map((x) => h('option', { value: x, selected: p.plate_manual && x === p.plate }, x)));
  if (sel) sel.addEventListener('change', async () => {
    if (await attempt(() => api.setPlate(p.serial, sel.value || null), sel.value ? 'Build plate saved' : 'The camera decides the build plate')) refresh();
  });
  // The camera can tell the plate; the button is always there so the line does not move while it works.
  const detect = ctx.canManage(p.serial) && h('button', { class: 'btn', id: 'plate-detect', disabled: !!confirmation.pending }, icon('camera', 16), 'Detect');
  if (detect) detect.addEventListener('click', async () => {
    detect.disabled = confirmation.pending = true;
    confirmation.clear = confirmation.filament = false;
    confirmation.since = null;
    await refresh();
    const r = await attempt(() => api.detectPlate(p.serial));
    confirmation.pending = false;
    confirmation.since = r?.clear_since;
    confirmation.clear = confirmation.since != null;
    refresh();
    if (!r) return;
    if (r.set) toast('Detected ' + r.plate, 'ok'); else if (p.plate_manual && r.confidence === 'high') toast('The camera sees the ' + r.plate + '; the plate is set by hand.', 'ok');
    else toast('Not sure: ' + r.reason, 'error');
  });
  const text = 'Build plate: ' + (p.plate || 'Not set') + (p.plate_manual ? ' · by hand' : p.plate ? ' · camera' : '');
  return h('div', { class: 'row plate-line' }, h('small', { class: 'muted', id: 'plate-installed' }, icon('layers', 16), text), sel, detect);
}

function draw(ctx, body, { camHost, model, recent, confirmation }, p, mine, refresh, printers, jobs, plates) {
  const waiting = mine.filter((j) => j.state === 'queued');
  const queueCard = h('section', { class: 'card' }, h('div', { class: 'row between' }, h('h2', { style: 'margin:0' }, 'Queue'), h('a', { href: '#/queue' }, 'Open queue')),
    mine.length ? h('div', { class: 'stale-host' }, staleNote(), h('ol', { class: 'tl-list' }, mine.map((j) => {
      const o = { ctx, printers, jobs, plates, refresh, group: waiting, idx: waiting.indexOf(j), tl: true }, wipe = clearRow(j, o);
      return [wipe && h('li', { class: 'tl-item plain' }, wipe), h('li', { class: 'tl-item plain' }, jobRow(j, o))];
    })))
      : h('p', { class: 'muted' }, 'Nothing waiting.'));
  clear(body,
    h('div', { class: 'page-head' }, h('div', null, h('h1', null, p.name), h('div', { class: 'sub' }, `${p.model} · ${p.serial.slice(0, 4)}…${p.serial.slice(-3)}`)), statusPill(p)),
    h('div', { class: 'stack', style: 'margin-bottom:16px' }, hmsBanners(p.hms, ctx.canManage(p.serial) && p.online ? (m, a, el) => hmsAct(p, m, a, el, refresh) : null)),
    h('div', { class: 'cols' },
      h('div', { class: 'stack' }, camHost, jobCard(ctx, p, refresh), model, ctx.canManage(p.serial) && startNext(ctx, p, mine, refresh, printers, confirmation)),
      h('div', { class: 'stack' },
        h('section', { class: 'card' }, h('h2', null, 'Temperatures'), p.online ? temps(p) : h('p', { class: 'muted' }, p.online === null ? 'Connecting to the printer…' : 'No data while offline.'),
          p.nozzle && h('small', { class: 'muted', id: 'nozzle-installed', style: 'display:block;margin-top:8px' }, 'Installed nozzle: ' + nozzleName(p.nozzle)),
          plateLine(ctx, p, refresh, confirmation),
          p.online && p.light != null && h('div', { class: 'row between', style: 'margin-top:12px' }, h('span', null, 'Chamber light'), lightButton(p))),
        (p.ams?.length || p.external) && h('section', { class: 'card' }, h('h2', null, 'Filament'), filament(p)),
        (p.drying || []).map((u) => dryCard(ctx, p, u, refresh)),
        queueCard, recent)));
}
