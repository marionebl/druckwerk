// Plate review: a job with variants (Good/Better/Best). Compare them, look at the toolpaths, leave point and area comments, decide.
import { api } from '../api.js';
import { h, clear, icon, btn, pill, attempt, dateTime, durSec } from '../util.js';
import { gcodePreview } from './preview.js';

const variantOf = (rv, id) => rv.variants.find((v) => v.id === id);
const compare = (v) => [v.layer_height != null && `${(+v.layer_height).toFixed(2)} mm`, v.seconds ? durSec(v.seconds) : null, v.grams != null && `${(+v.grams).toFixed(1)} g`].filter(Boolean).join(' · ');
const round = (v, n) => Math.round(v * 10 ** n) / 10 ** n;

// The decision of a decided job: what was approved, or what must change.
export function decisionLine(rv) {
  const d = rv.decision;
  if (!d) return null;
  const v = d.variant && variantOf(rv, d.variant);
  return h('div', { class: 'decision-note', 'data-review-decision': d.state }, h('b', null, d.state === 'approved' ? `Approved ${v?.label || d.variant || ''}`.trim() : 'Changes requested'),
    h('small', { class: 'muted' }, [d.by, d.at && dateTime(d.at)].filter(Boolean).join(' · ')), d.note && h('p', { style: 'margin:0' }, d.note));
}

// Comments of a job, newest last. Read only when onJump is missing.
export function commentList(rv, o = {}) {
  const items = rv.comments.map((c, i) => h('li', { 'data-comment': c.id, class: o.active === c.id ? 'on' : '' },
    h('span', { class: 'num' }, i + 1),
    o.onJump ? h('button', { type: 'button', class: 'jump', 'data-act': 'comment-jump', onclick: () => o.onJump(c) }, h('b', null, c.label), h('span', null, c.text), h('small', { class: 'muted' }, `${c.author} · ${dateTime(c.at)}`))
      : h('div', { class: 'jump' }, h('b', null, c.label), h('span', null, c.text), h('small', { class: 'muted' }, `${c.author} · ${dateTime(c.at)}`)),
    o.canDelete?.(c) && h('button', { type: 'button', class: 'icon-btn', 'data-act': 'comment-delete', 'aria-label': 'Delete comment', onclick: () => o.onDelete(c) }, icon('trash'))));
  return h('ul', { class: 'comments', 'data-comments': '' }, items.length ? items : h('li', { class: 'none muted' }, 'No comments.'));
}

// The history page of a decided review job: the decision and the comments, read only (the variant files are gone).
export function reviewSummary(job) {
  const rv = job?.review;
  if (!rv) return null;
  return h('section', { class: 'card stack', style: 'gap:10px', 'data-review-summary': '' }, h('h2', { style: 'margin:0' }, 'Review'), decisionLine(rv), commentList(rv));
}

// The Review card of a job page. It keeps its preview between redraws of the page: call update(job) with each new job.
export function reviewCard(ctx, first, o) {
  let J = first, cur = (first.review.variant || first.review.default), token = 0, prev = null, mode = false, draft = null, active = null, noting = false, hold = false;
  const jobId = first.id, texts = new Map();
  const view = h('div', { class: 'review-view' });
  const chips = h('div', { class: 'chips review-variants', role: 'group', 'aria-label': 'Variants' });
  const modeBtn = h('button', { type: 'button', class: 'chip', 'data-act': 'comment-mode', 'aria-pressed': 'false', onclick: () => setMode(!mode) }, icon('edit', 16), 'Comment');
  const hint = h('small', { class: 'muted hint', 'aria-live': 'polite' }, '');
  const tools = h('div', { class: 'row review-tools' }, modeBtn, hint);
  const composerHost = h('div', { class: 'composer-host' });
  const listHost = h('div');
  const decisionHost = h('div', { class: 'stack', style: 'gap:10px' });
  const node = h('section', { class: 'card stack', style: 'gap:12px', 'data-review': '' }, h('h2', { style: 'margin:0' }, 'Review'), chips, view, tools, composerHost, listHost, decisionHost);

  const rv = () => J.review;
  const open = () => J.state === 'pending_approval';
  const canComment = () => open() && (o.admin || o.own);
  const label = () => variantOf(rv(), cur)?.label || cur;

  function markers() {
    prev?.setMarkers(rv().comments.map((c, i) => ({ ...c, n: i + 1, active: c.id === active })).filter((c) => c.variant === cur));
  }
  function setMode(on) {
    mode = on && canComment();
    modeBtn.setAttribute('aria-pressed', String(mode));
    prev?.setCommentMode(mode);
    hint.textContent = mode ? 'Click a toolpath, or drag a rectangle on the bed.' : '';
  }

  // Load a variant: the G-code of each variant is fetched once; the old picture stays until the new one is ready.
  async function show(id) {
    const my = ++token;
    cur = id; drawChips();
    view.style.minHeight = Math.max(view.offsetHeight, parseFloat(view.style.minHeight) || 0) + 'px';
    try {
      if (!texts.has(id)) texts.set(id, await api.queueGcode(jobId, id));
    } catch (e) {
      if (my === token) view.replaceChildren(h('p', { class: 'muted', style: 'margin:0' }, 'The 3D preview could not be loaded: ' + e.message));
      return false;
    }
    if (my !== token) return false;
    prev = gcodePreview({ review: true });
    prev.onComment = onComment; prev.onMarker = (cid) => jump(rv().comments.find((c) => c.id === cid));
    view.replaceChildren(prev);
    markers(); prev.setCommentMode(mode);
    await prev.load(texts.get(id), { placement: J.placement });
    return my === token;
  }
  function select(id) { if (id !== cur) return show(id); return Promise.resolve(true); }

  function drawChips() {
    clear(chips, rv().variants.map((v) => h('button', { type: 'button', class: 'chip variant-chip', 'data-variant': v.id, 'aria-pressed': String(v.id === cur), onclick: () => select(v.id) },
      h('b', null, v.label), h('small', { class: 'muted', 'data-compare': '' }, compare(v)))));
    drawDecision();
  }

  // ---- composer
  function onComment(e) {
    if (!canComment()) return;
    if (e.kind === 'miss') { hint.textContent = 'No toolpath there. Click a visible line, or drag a rectangle.'; return; }
    hint.textContent = '';
    const text = draft?.text || '';
    draft = { ...e, variant: cur, text };
    drawComposer(true);
  }
  const anchorLabel = (d) => [variantOf(rv(), d.variant)?.label || d.variant, `layer ${d.layer}`, d.kind === 'area' ? 'area' : d.object, d.kind === 'area' ? null : d.feature].filter(Boolean).join(', ');
  function drawComposer(focus) {
    if (!draft) return clear(composerHost);
    const area = h('textarea', { rows: 3, maxlength: 2000, 'aria-label': 'Comment', placeholder: 'Your comment', oninput: () => { draft.text = area.value; }, value: draft.text });
    const save = btn('Save', async () => {
      const text = area.value.trim();
      if (!text) return area.focus();
      const d = draft, body = { variant: d.variant, layer: d.layer, z: round(d.z, 3), x: round(d.x, 1), y: round(d.y, 1), rect: d.rect, object: d.object || null, feature: d.feature || null, label: anchorLabel(d), text };
      const c = await attempt(() => api.addComment(jobId, body));
      if (!c) return;
      rv().comments.push(c); draft = null; active = c.id;
      drawComposer(); drawList(); markers(); o.refresh?.();
    }, 'primary', { 'data-act': 'comment-save' });
    clear(composerHost, h('form', { class: 'composer stack', 'data-composer': '', style: 'gap:8px', onsubmit: (ev) => ev.preventDefault() },
      h('small', { 'data-composer-label': '' }, anchorLabel(draft)), area,
      h('div', { class: 'row', style: 'gap:8px' }, save, btn('Cancel', () => { draft = null; drawComposer(); }, '', { 'data-act': 'comment-cancel' }))));
    if (focus && !matchMedia('(pointer: coarse)').matches) area.focus();
  }

  // ---- list and jump
  async function jump(c) {
    if (!c) return;
    active = c.id; drawList();
    const ok = await select(c.variant);
    if (ok === false && c.variant !== cur) return;
    prev?.focusOn(c); markers();
  }
  function drawList() {
    clear(listHost, commentList(rv(), { active, onJump: jump,
      canDelete: (c) => open() && (o.admin || c.user_id === ctx.me.user_id),
      onDelete: async (c) => { if (await attempt(() => api.deleteComment(jobId, c.id))) { rv().comments = rv().comments.filter((x) => x.id !== c.id); if (active === c.id) active = null; drawList(); markers(); o.refresh?.(); } } }));
  }

  // ---- decision: admins only, while the job waits
  function drawDecision() {
    const done = decisionLine(rv());
    if (done) return clear(decisionHost, done);
    if (!open() || !o.admin) return clear(decisionHost);
    const note = h('textarea', { rows: 3, maxlength: 2000, 'data-note': '', 'aria-label': 'What should change', placeholder: 'What should change?' });
    const act = (action, body, ok) => async () => { if (await attempt(() => api.jobAction(jobId, action, body()), ok)) { noting = false; await o.refresh?.(true); } };
    clear(decisionHost, h('div', { class: 'row decision', style: 'gap:8px' },
      btn(`Approve ${label()}`, act('approve', () => ({ variant: cur }), `Approved ${label()}`), 'primary', { 'data-act': 'approve' }),
      btn('Request changes', () => { noting = !noting; drawDecision(); }, '', { 'data-act': 'request-changes', 'aria-expanded': String(noting) })),
    noting && h('div', { class: 'stack', style: 'gap:8px' }, note,
      h('div', { class: 'row', style: 'gap:8px' },
        btn('Send', act('reject', () => (note.value.trim() ? { note: note.value.trim() } : undefined), 'Changes requested'), 'danger', { 'data-act': 'changes-send' }),
        btn('Cancel', () => { noting = false; drawDecision(); }))));
    if (noting) note.focus();
  }

  // Hold C for comment mode on a desktop; a text field keeps its letters.
  let seen = false;
  const key = (down) => (e) => {
    if (node.isConnected) seen = true;
    else if (seen) { removeEventListener('keydown', onDown); removeEventListener('keyup', onUp); return; }  // the page is gone
    if (!node.isConnected || e.key.toLowerCase() !== 'c' || e.ctrlKey || e.metaKey || e.altKey || e.repeat || !canComment() || e.target.closest?.('input, textarea, select, [contenteditable]')) return;
    if (down) { hold = !mode; if (hold) setMode(true); } else if (hold) { hold = false; setMode(false); }
  };
  const onDown = key(true), onUp = key(false);
  addEventListener('keydown', onDown); addEventListener('keyup', onUp);

  function update(j) {
    J = j;
    if (!rv().variants.some((v) => v.id === cur)) cur = rv().default;
    if (!canComment() && mode) setMode(false);
    modeBtn.hidden = !canComment(); tools.hidden = !canComment();
    drawChips(); drawList(); markers();
    if (!canComment()) clear(composerHost);
  }
  update(first);
  show(cur);
  return { node, update };
}
