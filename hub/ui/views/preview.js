// 3D G-code preview: orbit/pan/zoom, layer range, feature toggles, exploded objects. three.js is vendored (no CDN: the pages may get COEP).
import { h } from '../util.js';

const FEATURE = { 'Outer wall': '#ff8a3d', 'Inner wall': '#ffd166', 'Sparse infill': '#c86bfa', 'Internal solid infill': '#9b5de5',
  'Top surface': '#ef476f', 'Bottom surface': '#4cc9f0', 'Bridge': '#06d6a0', 'Support': '#8ecae6', 'Support interface': '#219ebc',
  'Floating vertical shell': '#a98467', 'Internal Bridge': '#38b000', 'Custom': '#9aa5b1', 'Brim': '#adb5bd', 'Skirt': '#adb5bd', 'Gap infill': '#f4a261', 'Overhang wall': '#2a9d8f', 'Prime tower': '#6c757d' };
const TRAVEL = 'Travel';
const color = (f) => (f === TRAVEL ? '#6b7683' : FEATURE[f] || '#dddddd');
// Colours of an object picked for skipping on the printer and of one the printer already skipped.
const TINT = { pick: '#ff3b30', skipped: '#59616b' };
// Colour by object: one colour per object, in the order of the file.
const OBJ = ['#4cc9f0', '#ff8a3d', '#06d6a0', '#ef476f', '#ffd166', '#9b5de5', '#8ecae6', '#f4a261'];
const BG = 0x15181c;
const HOME = { az: -0.6, el: 0.62 };

// Plate geometry on [x, y] points (bed mm): convex hull, the hull grown by a toolhead radius, and a clip against the bed.
function convexHull(pts) {
  const p = [...pts].sort((a, b) => a[0] - b[0] || a[1] - b[1]), cross = (o, a, b) => (a[0] - o[0]) * (b[1] - o[1]) - (a[1] - o[1]) * (b[0] - o[0]);
  const half = (list) => { const o = []; for (const q of list) { while (o.length > 1 && cross(o[o.length - 2], o[o.length - 1], q) <= 0) o.pop(); o.push(q); } o.pop(); return o; };
  return p.length < 3 ? p : [...half(p), ...half([...p].reverse())];
}
// Each hull is convex, so the hull of circle samples around its vertices is exactly the grown shape.
export function growHull(hull, r, n = 24) {
  const pts = [];
  for (const [x, y] of hull) for (let i = 0; i < n; i++) pts.push([x + r * Math.cos(2 * Math.PI * i / n), y + r * Math.sin(2 * Math.PI * i / n)]);
  return convexHull(pts);
}
// Sutherland-Hodgman against a convex bed (any winding); the printable area of every supported printer is a rectangle.
export function clipConvex(poly, bed) {
  const area = bed.reduce((a, q, i) => a + (bed[(i + 1) % bed.length][0] - q[0]) * (bed[(i + 1) % bed.length][1] + q[1]), 0);
  const clip = area > 0 ? [...bed].reverse() : bed;  // CCW
  let out = poly;
  for (let i = 0; i < clip.length && out.length; i++) {
    const a = clip[i], b = clip[(i + 1) % clip.length], side = (q) => (b[0] - a[0]) * (q[1] - a[1]) - (b[1] - a[1]) * (q[0] - a[0]), inp = out;
    out = [];
    inp.forEach((q, k) => {
      const prev = inp[(k + inp.length - 1) % inp.length], sq = side(q), sp = side(prev);
      if ((sq >= 0) !== (sp >= 0)) { const t = sp / (sp - sq); out.push([prev[0] + t * (q[0] - prev[0]), prev[1] + t * (q[1] - prev[1])]); }
      if (sq >= 0) out.push(q);
    });
  }
  return out;
}

let three = null;
const loadThree = () => (three ||= import('../vendor/three.module.min.js'));

// Parse in a worker; fall back to the main thread where module workers are missing.
async function parseText(text) {
  try {
    const w = new Worker(new URL('./gcodeworker.js', import.meta.url), { type: 'module' });
    return await new Promise((res, rej) => {
      w.onmessage = (ev) => { w.terminate(); ev.data.ok ? res(ev.data.result) : rej(new Error(ev.data.error)); };
      w.onerror = (ev) => { w.terminate(); rej(new Error(ev.message || 'worker failed')); };
      w.postMessage(text);
    });
  } catch (e) {
    return (await import('./gcodeparse.js')).parse(text);
  }
}

// One cached parse: the New print page redraws and mounts a fresh preview for the same file.
let cache = { text: null, result: null };
let live = null; // only one WebGL context at a time, browsers cap them

// opts.review adds colour by object, the object list and a comment mode (click a toolpath, drag a rectangle on the bed).
export function gcodePreview(opts = {}) {
  live?.();
  const canvas = h('canvas', { class: 'view3d', role: 'img', 'aria-label': '3D G-code preview', tabindex: 0 });
  const viewport = h('div', { class: 'viewport' }, canvas);
  const resetBtn = h('button', { type: 'button', class: 'chip', onclick: () => reset() }, 'Reset view');
  const travelBtn = h('button', { type: 'button', class: 'chip', 'aria-pressed': 'false', onclick: () => { S.travel = !S.travel; sync(); } }, 'Travel moves');
  const modelBtn = h('button', { type: 'button', class: 'chip', 'aria-pressed': 'true', hidden: true, onclick: () => { S.model = !S.model; sync(); } }, 'Model');
  const oneBtn = h('button', { type: 'button', class: 'chip', 'aria-pressed': 'false', onclick: () => { S.one = !S.one; if (S.one) S.from = S.to; sync(); } }, 'One layer');
  const label = h('small', { class: 'muted', 'aria-live': 'polite' }, 'Loading G-code…');
  const from = h('input', { type: 'range', min: 0, max: 0, value: 0, 'aria-label': 'From layer', oninput: () => { S.from = +from.value; if (S.one || S.from > S.to) S.to = S.from; sync(); } });
  const to = h('input', { type: 'range', min: 0, max: 0, value: 0, 'aria-label': 'To layer', oninput: () => { S.to = +to.value; if (S.one || S.to < S.from) S.from = S.to; sync(); } });
  const fill = h('div', { class: 'fill' });
  const range = h('div', { class: 'range2' }, h('div', { class: 'track' }), fill, from, to);
  const explode = h('input', { type: 'range', min: 0, max: 100, value: 0, disabled: true, 'aria-label': 'Explode', oninput: () => { S.explode = +explode.value / 100; sync(); } });
  const explodeNote = h('small', { class: 'muted' }, '');
  const legend = h('div', { class: 'legend' });
  // The old parts of the plate and their keep-out zone (a job with a placement); one chip hides both, the legend keys one each.
  const partsBtn = h('button', { type: 'button', class: 'chip', 'aria-pressed': 'true', hidden: true, 'data-plate-parts': '', onclick: () => { const on = !(S.parts && S.keep); S.parts = S.keep = on; sync(); } }, 'Plate parts');
  const partsKey = h('button', { type: 'button', class: 'key plain-key', 'aria-pressed': 'true', 'data-key': 'parts', onclick: () => { S.parts = !S.parts; sync(); } }, h('i', { class: 'parts' }), 'Parts on the plate');
  const keepKey = h('button', { type: 'button', class: 'key plain-key', 'aria-pressed': 'true', 'data-key': 'keep', onclick: () => { S.keep = !S.keep; sync(); } }, h('i', { class: 'keep' }), 'Keep-out (toolhead)');
  const legend2 = h('div', { class: 'legend', hidden: true }, partsKey, keepKey);
  const tip = h('div', { class: 'tip', hidden: true });
  const pins = h('div', { class: 'pins' });
  viewport.append(tip, pins);
  const byBtns = ['feature', 'object'].map((k) => h('button', { type: 'button', class: 'chip', 'aria-pressed': String(k === 'feature'), 'data-by': k, onclick: () => { S.by = k; sync(); } }, k === 'feature' ? 'Feature' : 'Object'));
  const objectList = h('div', { class: 'objects' });
  const colourRow = opts.review ? h('div', { class: 'row tools', 'data-colour': '' }, h('small', { class: 'muted' }, 'Colour by'), byBtns) : null;
  const node = h('div', { class: 'stack preview3d', style: 'gap:8px' }, viewport,
    h('div', { class: 'row tools' }, resetBtn, travelBtn, modelBtn, partsBtn, oneBtn), label, range,
    h('label', { class: 'explode' }, h('small', null, 'Explode'), explode, explodeNote), legend, legend2, colourRow, opts.review ? objectList : null);

  const S = { by: 'feature', hide: new Set(), comment: false, from: 0, to: 0, one: false, travel: false, model: true, parts: true, keep: true, explode: 0, off: new Set(), pick: false, marked: new Set(), skipped: new Set() };
  let P = null, off = [0, 0], partsGrp = null, keepGrp = null, prisms = [], extra = [];  // placement, its shift, and what it draws
  let T, renderer, scene, camera, world, meshes = [], solids = [], solidData = null, clip = [], R = null, plateC = [0, 0], objC = new Map(), objLabel = new Map(), zmax = 1, dirty = false, gone = false, objIdx = new Map(), M = [], rects = [], band = null;
  const mats = new Map();
  const view = { az: HOME.az, el: HOME.el, r: 300, tx: 0, ty: 0, tz: 0 };
  let home = { ...view }, ro = null, fit = null, fitted = false;

  const dispose = () => {
    gone = true; live = null; ro?.disconnect();
    for (const m of [...meshes, ...solids, ...extra]) m.geometry.dispose();
    renderer?.dispose(); renderer?.forceContextLoss();
  };
  live = dispose;

  function draw() {
    if (!renderer || dirty) return;
    dirty = true;
    requestAnimationFrame(() => { dirty = false; if (!gone) renderer.render(scene, camera); });
  }
  function place() {
    const { az, el, r } = view, ce = Math.cos(el);
    camera.position.set(view.tx + r * ce * Math.sin(az), view.ty + r * Math.sin(el), view.tz + r * ce * Math.cos(az));
    camera.lookAt(view.tx, view.ty, view.tz);
    camera.near = Math.max(0.5, r / 100); camera.far = r * 20;
    camera.updateProjectionMatrix();
    layoutPins();
    draw();
  }
  // Home view: fit the plate and the print, using the narrower of the two field-of-view angles.
  function homeView() {
    const vf = camera.fov * Math.PI / 180, hf = 2 * Math.atan(Math.tan(vf / 2) * camera.aspect);
    Object.assign(view, { az: HOME.az, el: HOME.el, r: (fit.rad * 1.08) / Math.sin(Math.min(vf, hf) / 2), tx: fit.cx, ty: fit.cz * 0.5, tz: fit.cy });
    home = { ...view }; place();
  }
  function reset() { Object.assign(view, home); place(); }
  function resize() {
    const w = viewport.clientWidth, hh = viewport.clientHeight;
    if (!renderer || !w || !hh) return;
    renderer.setPixelRatio(Math.min(devicePixelRatio || 1, 2));
    renderer.setSize(w, hh, false);
    camera.aspect = w / hh;
    if (fit && !fitted) { fitted = true; homeView(); } else camera.updateProjectionMatrix();
    draw();
  }

  // Pointer input: one pointer orbits, shift or right button or two fingers pan, wheel and pinch zoom.
  function controls() {
    const ptr = new Map(); let mode = null, pinch = 0;
    const pan = (dx, dy) => {
      const k = (2 * view.r * Math.tan(camera.fov * Math.PI / 360)) / canvas.clientHeight;
      const { az, el } = view;
      const rx = Math.cos(az), rz = -Math.sin(az), ux = -Math.sin(el) * Math.sin(az), uy = Math.cos(el), uz = -Math.sin(el) * Math.cos(az);
      view.tx += (-dx * rx + dy * ux) * k; view.ty += dy * uy * k; view.tz += (-dx * rz + dy * uz) * k;
    };
    const zoom = (f) => { view.r = Math.min(Math.max(view.r * f, home.r / 20), home.r * 6); };
    canvas.addEventListener('pointerdown', (e) => {
      canvas.setPointerCapture(e.pointerId); ptr.set(e.pointerId, [e.clientX, e.clientY]);
      mode = ptr.size > 1 ? 'two' : (e.button === 2 || e.button === 1 || e.shiftKey) ? 'pan' : S.comment ? 'draw' : 'orbit';
      if (ptr.size === 2) { const [a, b] = [...ptr.values()]; pinch = Math.hypot(a[0] - b[0], a[1] - b[1]); }
    });
    canvas.addEventListener('pointermove', (e) => {
      const p = ptr.get(e.pointerId); if (!p) return;
      const dx = e.clientX - p[0], dy = e.clientY - p[1];
      if (mode === 'two' && ptr.size === 2) {
        const [a, b] = [...ptr.values()], before = [(a[0] + b[0]) / 2, (a[1] + b[1]) / 2];
        ptr.set(e.pointerId, [e.clientX, e.clientY]);
        const [c, d] = [...ptr.values()], d1 = Math.hypot(c[0] - d[0], c[1] - d[1]);
        pan((c[0] + d[0]) / 2 - before[0], (c[1] + d[1]) / 2 - before[1]);
        if (pinch && d1) zoom(pinch / d1);
        pinch = d1;
      } else {
        ptr.set(e.pointerId, [e.clientX, e.clientY]);
        if (mode === 'pan') pan(dx, dy);
        else if (mode === 'orbit') { view.az -= dx * 0.008; view.el = Math.min(1.55, Math.max(-0.1, view.el + dy * 0.008)); }
      }
      place();
    });
    const up = (e) => { ptr.delete(e.pointerId); mode = ptr.size === 1 ? (S.comment ? 'draw' : 'orbit') : null; };
    canvas.addEventListener('pointerup', up); canvas.addEventListener('pointercancel', up);
    canvas.addEventListener('wheel', (e) => { e.preventDefault(); zoom(Math.exp(e.deltaY * (e.ctrlKey ? 0.01 : 0.0012))); place(); }, { passive: false });
    canvas.addEventListener('contextmenu', (e) => e.preventDefault());
    canvas.addEventListener('dblclick', reset);
    canvas.addEventListener('keydown', (e) => {
      const k = { ArrowLeft: [0.1, 0], ArrowRight: [-0.1, 0], ArrowUp: [0, -0.1], ArrowDown: [0, 0.1] }[e.key];
      if (k) { view.az += k[0]; view.el = Math.min(1.55, Math.max(-0.1, view.el + k[1])); }
      else if (e.key === '+' || e.key === '=') zoom(0.85); else if (e.key === '-') zoom(1.18); else if (e.key === '0') reset(); else return;
      e.preventDefault(); place();
    });
  }

  // Each object moves along its direction from the plate centre; 100 % puts it 1.6 times as far out.
  function scale() { return Math.min(1, Math.max(0, S.explode)) * 0.6; }
  function sync() {
    if (!R) return;
    const nL = R.layers.length, a = R.layerIndex[S.from], b = R.layerIndex[S.to];
    from.value = S.from; to.value = S.to;
    fill.style.left = (nL > 1 ? (S.from / (nL - 1)) * 100 : 0) + '%'; fill.style.right = (nL > 1 ? (1 - S.to / (nL - 1)) * 100 : 0) + '%';
    const z = (i) => R.layers[i].toFixed(2);
    label.textContent = S.from === S.to ? `Layer ${S.from + 1} of ${nL} · Z ${z(S.from)} mm`
      : `Layers ${S.from + 1} to ${S.to + 1} of ${nL} · Z ${z(S.from)} to ${z(S.to)} mm`;
    oneBtn.setAttribute('aria-pressed', String(S.one)); travelBtn.setAttribute('aria-pressed', String(S.travel)); modelBtn.setAttribute('aria-pressed', String(S.model));
    // The model follows the layer range: clip above the top layer and below the layer under the first one.
    if (clip.length) { clip[0].set(new T.Vector3(0, -1, 0), R.layers[S.to] + 0.001); clip[1].set(new T.Vector3(0, 1, 0), S.from ? -R.layers[S.from - 1] : 1e6); }
    for (const m of solids) {
      const c = m.userData.c; m.visible = S.model;
      m.position.set(off[0] + (c ? (c[0] - plateC[0]) * scale() : 0), off[1] + (c ? (c[1] - plateC[1]) * scale() : 0), 0);
    }
    if (partsGrp) { partsGrp.visible = S.parts; keepGrp.visible = S.keep; }
    partsBtn.setAttribute('aria-pressed', String(S.parts || S.keep));
    partsKey.setAttribute('aria-pressed', String(S.parts)); keepKey.setAttribute('aria-pressed', String(S.keep));
    explodeNote.textContent = R.objects.length > 1 ? Math.round(S.explode * 100) + ' %' : 'One object on this plate';
    const k = scale();
    for (const m of meshes) {
      const g = m.userData.g, ls = g.layerStart, s = ls[a], e = ls[b + 1];
      m.geometry.setDrawRange(s * 2, (e - s) * 2);
      m.visible = e > s && !S.off.has(g.feature) && !S.hide.has(g.object) && (g.feature !== TRAVEL || S.travel);
      if (g.feature !== TRAVEL) m.material = mat(g.feature, tintOf(g.object));
      const c = objC.get(g.object);
      m.position.set(off[0] + (c ? (c[0] - plateC[0]) * k : 0), off[1] + (c ? (c[1] - plateC[1]) * k : 0), 0);
    }
    for (const b3 of byBtns) b3.setAttribute('aria-pressed', String(S.by === b3.dataset.by));
    for (const c of objectList.querySelectorAll('input')) c.checked = !S.hide.has(+c.dataset.obj);
    for (const sw of objectList.querySelectorAll('i')) sw.style.background = S.by === 'object' ? OBJ[+sw.dataset.i % OBJ.length] : '#9aa5b1';
    showMarkers();
    node.dataset.marked = [...S.marked].sort((p, q) => p - q).join(',');
    for (const b2 of legend.children) b2.setAttribute('aria-pressed', String(!S.off.has(b2.dataset.f)));
    draw();
  }

  // Darker low layers, brighter top: a depth cue that needs no extra vertex data. st is '' or a TINT key.
  function mat(f, st = '') {
    const k = f + st;
    if (!mats.has(k)) {
      const n = parseInt((st ? TINT[st] || OBJ[+st.slice(1)] : color(f)).slice(1), 16); // raw sRGB: the shader writes straight to the canvas
      mats.set(k, new T.ShaderMaterial({
        uniforms: { uC: { value: new T.Vector3(((n >> 16) & 255) / 255, ((n >> 8) & 255) / 255, (n & 255) / 255) }, uZ: { value: zmax }, uA: { value: f === TRAVEL ? 0.45 : 1 } },
        vertexShader: 'varying float vH; uniform float uZ; void main(){ vH = position.z / uZ; gl_Position = projectionMatrix * modelViewMatrix * vec4(position, 1.0); }',
        fragmentShader: 'uniform vec3 uC; uniform float uA; varying float vH; void main(){ gl_FragColor = vec4(uC * (0.62 + 0.38 * vH), uA); }',
        transparent: f === TRAVEL, depthWrite: f !== TRAVEL,
      }));
    }
    return mats.get(k);
  }
  const tintOf = (o) => markOf(o) || (S.by === 'object' && objIdx.has(o) ? 'o' + (objIdx.get(o) % OBJ.length) : '');
  const markOf = (o) => { const l = objLabel.get(o); return l == null ? '' : S.skipped.has(l) ? 'skipped' : S.marked.has(l) ? 'pick' : ''; };

  // The placed STL of each object (bed coordinates, like the G-code), as a translucent shaded mesh.
  function addModel() {
    const mat = new T.MeshLambertMaterial({ color: 0x9fb4c8, transparent: true, opacity: 0.5, side: T.DoubleSide, depthWrite: false, clippingPlanes: clip });
    for (const pos of solidData) {
      const geo = new T.BufferGeometry();
      geo.setAttribute('position', new T.BufferAttribute(pos, 3)); geo.computeVertexNormals();
      geo.computeBoundingBox(); const bx = geo.boundingBox, c = [(bx.min.x + bx.max.x) / 2, (bx.min.y + bx.max.y) / 2];
      let best = null, d2 = Infinity; // follow the nearest G-code object when exploding
      for (const oc of objC.values()) { const d = (oc[0] - c[0]) ** 2 + (oc[1] - c[1]) ** 2; if (d < d2) { d2 = d; best = oc; } }
      const m = new T.Mesh(geo, mat); m.frustumCulled = false; m.renderOrder = 3; m.userData.c = best;
      world.add(m); solids.push(m);
    }
    lights();
    modelBtn.hidden = false;
  }
  let lit = false;
  function lights() {
    if (lit) return;
    lit = true;
    scene.add(new T.AmbientLight(0xffffff, 1.6)); const sun = new T.DirectionalLight(0xffffff, 2.2); sun.position.set(1, 2, 1.5); scene.add(sun);
  }

  // Old parts as grey translucent prisms and the toolhead keep-out as a flat band on the bed, both in bed coordinates like the G-code.
  function addPlacement(plate, left) {
    lights();
    partsGrp = new T.Group(); keepGrp = new T.Group();
    const v2 = (q) => new T.Vector2(q[0], q[1]);
    const pm = new T.MeshLambertMaterial({ color: 0x9aa5b1, transparent: true, opacity: 0.5, side: T.DoubleSide, depthWrite: false });
    const em = new T.LineBasicMaterial({ color: 0xc4ccd5 });
    const km = new T.MeshBasicMaterial({ color: 0xe0873a, transparent: true, opacity: 0.3, side: T.DoubleSide, depthWrite: false });
    const kl = new T.LineBasicMaterial({ color: 0xe0873a });
    let bands = 0;
    for (const l of left) {
      const geo = new T.ExtrudeGeometry(new T.Shape(l.hull.map(v2)), { depth: Math.max(+l.z || 0, 0.5), bevelEnabled: false });
      const m = new T.Mesh(geo, pm); m.renderOrder = 3; m.userData.name = l.name || 'Unknown part';
      const edges = new T.LineSegments(new T.EdgesGeometry(geo), em); edges.renderOrder = 3;
      partsGrp.add(m, edges); prisms.push(m); extra.push(m, edges);
      const ring = P.clearance > 0 ? clipConvex(growHull(l.hull, P.clearance), plate) : [];
      if (ring.length < 3) continue;
      const band = new T.Mesh(new T.ShapeGeometry(new T.Shape(ring.map(v2))), km); band.position.z = 0.03; band.renderOrder = 0;
      const line = new T.LineLoop(new T.BufferGeometry().setFromPoints(ring.map((q) => new T.Vector3(q[0], q[1], 0.04))), kl);
      keepGrp.add(band, line); extra.push(band, line); bands++;
    }
    world.add(partsGrp, keepGrp);
    partsBtn.hidden = false; legend2.hidden = false;
    node.dataset.leftovers = canvas.dataset.leftovers = String(prisms.length); node.dataset.keepout = canvas.dataset.keepout = String(bands);
  }
  const ray = { r: null, v: null };
  function hover(e) {
    if (!prisms.length || !S.parts) return;
    const b = canvas.getBoundingClientRect();
    ray.r ||= new T.Raycaster(); ray.v ||= new T.Vector2();
    ray.v.set(((e.clientX - b.left) / b.width) * 2 - 1, -(((e.clientY - b.top) / b.height) * 2 - 1));
    ray.r.setFromCamera(ray.v, camera);
    const hit = e.buttons ? null : ray.r.intersectObjects(prisms, false)[0];
    tip.hidden = !hit;
    if (hit) { tip.textContent = hit.object.userData.name; tip.style.left = e.clientX - b.left + 'px'; tip.style.top = e.clientY - b.top + 'px'; }
  }

  // Click an object to mark it for skipping: the ray meets the horizontal plane at half the object's height, and the
  // object whose box holds the point (nearest to the camera) is the one. A drag is an orbit, not a click.
  function pickAt(e) {
    const b = canvas.getBoundingClientRect();
    ray.r ||= new T.Raycaster(); ray.v ||= new T.Vector2();
    ray.v.set(((e.clientX - b.left) / b.width) * 2 - 1, -(((e.clientY - b.top) / b.height) * 2 - 1));
    ray.r.setFromCamera(ray.v, camera);
    const { origin: o, direction: d } = ray.r.ray, k = scale();
    let best = null, bt = Infinity;
    for (const ob of R.objects) {
      if (ob.label == null || S.skipped.has(ob.label) || Math.abs(d.y) < 1e-6) continue;
      const t = (ob.box[4] / 2 - o.y) / d.y, c = objC.get(ob.id);
      if (t <= 0 || t >= bt) continue;
      const x = o.x + t * d.x - off[0] - (c[0] - plateC[0]) * k, y = -(o.z + t * d.z) - off[1] - (c[1] - plateC[1]) * k, m = 2;
      if (x >= ob.box[0] - m && x <= ob.box[2] + m && y >= ob.box[1] - m && y <= ob.box[3] + m) { best = ob; bt = t; }
    }
    if (!best) return;
    S.marked.has(best.label) ? S.marked.delete(best.label) : S.marked.add(best.label);
    sync(); node.onPick?.([...S.marked]);
  }

  // ---- Review: where a click or a drag lands. Bed mm are world coordinates (the G-code plus the job's shift).
  function rayAt(e) {
    const b = canvas.getBoundingClientRect();
    ray.r ||= new T.Raycaster(); ray.v ||= new T.Vector2();
    ray.v.set(((e.clientX - b.left) / b.width) * 2 - 1, -(((e.clientY - b.top) / b.height) * 2 - 1));
    ray.r.setFromCamera(ray.v, camera);
    return ray.r.ray;
  }
  function bedAt(e) {
    const { origin: o, direction: d } = rayAt(e);
    if (Math.abs(d.y) < 1e-6) return null;
    const t = -o.y / d.y;
    return t > 0 ? [o.x + t * d.x, -(o.z + t * d.z)] : null;
  }
  const near = (px, py, ax, ay, bx, by) => {  // closest point of the segment a-b to p
    const dx = bx - ax, dy = by - ay, l2 = dx * dx + dy * dy, u = l2 ? Math.min(1, Math.max(0, ((px - ax) * dx + (py - ay) * dy) / l2)) : 0;
    return [ax + u * dx, ay + u * dy];
  };
  // The top-most visible toolpath under the pointer: each visible layer, from the top, is a plane the ray crosses; the first
  // layer with a segment within about 10 px of the crossing wins.
  function toolpathAt(e) {
    const { origin: o, direction: d } = rayAt(e);
    if (Math.abs(d.y) < 1e-6) return null;
    const tol = (10 * 2 * view.r * Math.tan(camera.fov * Math.PI / 360)) / canvas.clientHeight;
    for (let li = S.to; li >= S.from; li--) {
      const t = (R.layers[li] - o.y) / d.y;
      if (t <= 0) continue;
      const wx = o.x + t * d.x, wy = -(o.z + t * d.z), raw = R.layerIndex[li];
      let best = null, bd = tol;
      for (const m of meshes) {
        if (!m.visible) continue;
        const g = m.userData.g, pos = g.positions, sx = m.position.x, sy = m.position.y;
        for (let sg = g.layerStart[raw]; sg < g.layerStart[raw + 1]; sg++) {
          const i = sg * 6, q = near(wx, wy, pos[i] + sx, pos[i + 1] + sy, pos[i + 3] + sx, pos[i + 4] + sy), dd = Math.hypot(q[0] - wx, q[1] - wy);
          if (dd < bd) { bd = dd; best = { layer: li + 1, z: R.layers[li], x: q[0] - (sx - off[0]), y: q[1] - (sy - off[1]), feature: g.feature, objectId: g.object }; }
        }
      }
      if (best) { best.object = objIdx.has(best.objectId) ? 'Object ' + (objIdx.get(best.objectId) + 1) : null; return best; }
    }
    return null;
  }
  const loop = (pts, colour, z = 0.1) => new T.LineLoop(new T.BufferGeometry().setFromPoints(pts.map((p) => new T.Vector3(p[0], p[1], z))), new T.LineBasicMaterial({ color: colour, depthTest: false }));
  const box4 = (r) => [[r[0], r[1]], [r[2], r[1]], [r[2], r[3]], [r[0], r[3]]];
  function drawBand(a, b) {
    if (band) { world.remove(band); band.geometry.dispose(); band = null; }
    if (a && b) { band = loop(box4([Math.min(a[0], b[0]), Math.min(a[1], b[1]), Math.max(a[0], b[0]), Math.max(a[1], b[1])]), 0xffffff); band.renderOrder = 5; world.add(band); }
    draw();
  }
  function commentInput() {
    let cd = null;
    canvas.addEventListener('pointerdown', (e) => {
      if (!S.comment || e.button || e.shiftKey) return;
      if (cd && cd.id !== e.pointerId) { cd = null; drawBand(); return; }  // a second finger: pan or pinch, not a comment
      cd = { id: e.pointerId, x: e.clientX, y: e.clientY, a: bedAt(e), moved: false };
    });
    canvas.addEventListener('pointermove', (e) => {
      if (!cd || cd.id !== e.pointerId || !cd.a) return;
      if (!cd.moved && Math.hypot(e.clientX - cd.x, e.clientY - cd.y) > 8) cd.moved = true;
      if (cd.moved) drawBand(cd.a, bedAt(e));
    });
    canvas.addEventListener('pointerup', (e) => {
      if (!cd || cd.id !== e.pointerId) return;
      const c = cd; cd = null; drawBand();
      if (!S.comment) return;
      if (c.moved) {
        const b2 = bedAt(e);
        if (!c.a || !b2) return;
        const r = [Math.min(c.a[0], b2[0]), Math.min(c.a[1], b2[1]), Math.max(c.a[0], b2[0]), Math.max(c.a[1], b2[1])].map((v) => Math.round(v * 10) / 10);
        node.onComment?.({ kind: 'area', layer: S.to + 1, z: R.layers[S.to], x: (r[0] + r[2]) / 2, y: (r[1] + r[3]) / 2, rect: r });
      } else {
        const hit = toolpathAt(e);
        node.onComment?.(hit ? { kind: 'point', ...hit, rect: null } : { kind: 'miss' });
      }
    });
    canvas.addEventListener('pointercancel', () => { cd = null; drawBand(); });
  }

  // Comment markers: a pin (an HTML button over the canvas) for each comment inside the visible layers, and an outline on the bed for an area.
  function layoutPins() {
    if (!camera || !pins.children.length) return;
    const b = canvas.getBoundingClientRect();
    for (const p of pins.children) {
      const c = M[+p.dataset.i];
      if (!c || p.hidden) continue;
      const v = new T.Vector3(c.x, c.z, -c.y).project(camera);
      p.style.left = ((v.x + 1) / 2) * b.width + 'px'; p.style.top = ((1 - v.y) / 2) * b.height + 'px';
      p.style.visibility = v.z < 1 ? '' : 'hidden';
    }
  }
  function showMarkers() {
    if (!T || !world) return;
    const inRange = (c) => c.layer - 1 >= S.from && c.layer - 1 <= S.to;
    [...pins.children].forEach((p, i) => { p.hidden = !inRange(M[i]); });
    rects.forEach((r) => { r.line.visible = inRange(r.c); });
    node.dataset.rects = String(rects.filter((r) => r.line.visible).length);
    layoutPins(); draw();
  }
  // list: [{ id, n, x, y, z, layer, rect, active }] of the comments of the shown variant.
  node.setMarkers = (list) => {
    M = list;
    pins.replaceChildren(...M.map((c, i) => h('button', { type: 'button', class: 'pin' + (c.active ? ' on' : ''), 'data-comment': c.id, 'data-i': i, 'aria-label': 'Comment ' + c.n, onclick: () => node.onMarker?.(c.id) }, h('span', null, c.n))));
    if (!T || !world) return;
    for (const r of rects) { world.remove(r.line); r.line.geometry.dispose(); r.line.material.dispose(); }
    rects = M.filter((c) => c.rect).map((c) => { const line = loop(box4(c.rect), c.active ? 0xffffff : 0xffd166, 0.08); line.renderOrder = 4; world.add(line); return { c, line }; });
    showMarkers();
  };
  node.setCommentMode = (on) => { S.comment = !!on; canvas.style.cursor = on ? 'crosshair' : ''; if (!on) drawBand(); };
  // Jump to a comment: its layer becomes the top layer and the camera looks at its place.
  node.focusOn = (c) => {
    if (!R) return;
    const i = Math.min(Math.max(c.layer - 1, 0), R.layers.length - 1);
    S.to = i; if (S.one || S.from > i) S.from = i;
    Object.assign(view, { tx: c.x, ty: c.z, tz: -c.y });
    place(); sync();
  };
  node.topLayer = () => (R ? S.to + 1 : 0);

  async function build(res, t0) {
    R = res; zmax = Math.max(R.bbox[5], 1); T = await loadThree();
    if (gone) return;
    try { renderer = new T.WebGLRenderer({ canvas, antialias: true, preserveDrawingBuffer: true }); }
    catch { label.textContent = 'The 3D preview needs WebGL, which this browser does not offer.'; return; }
    renderer.setClearColor(BG, 1); renderer.localClippingEnabled = true; clip.push(new T.Plane(), new T.Plane());
    scene = new T.Scene(); camera = new T.PerspectiveCamera(40, 1, 1, 1000);
    world = new T.Group(); world.rotation.x = -Math.PI / 2; scene.add(world); // G-code Z is up, three.js Y is up

    // The G-code file is unshifted; the job prints at (dx, dy), so the paths and the fit follow the placement.
    const left = (P?.leftovers || []).filter((l) => l.hull?.length >= 3);
    off = [P?.dx || 0, P?.dy || 0];
    const bb = R.bbox, seen = [[bb[0] + off[0], bb[1] + off[1]], [bb[2] + off[0], bb[3] + off[1]], ...left.flatMap((l) => l.hull)];
    const sx = seen.map((p) => p[0]), sy = seen.map((p) => p[1]), m0 = [Math.min(...sx), Math.min(...sy)], m1 = [Math.max(...sx), Math.max(...sy)];
    const own = P?.bed?.length >= 3 ? P.bed : R.plate;
    const plate = own || [[m0[0] - 10, m0[1] - 10], [m1[0] + 10, m0[1] - 10], [m1[0] + 10, m1[1] + 10], [m0[0] - 10, m1[1] + 10]];
    const px = plate.map((p) => p[0]), py = plate.map((p) => p[1]);
    const ex = [...px, ...sx], ey = [...py, ...sy];  // the camera sees the plate, the print and the old parts
    plateC = [(Math.min(...px) + Math.max(...px)) / 2, (Math.min(...py) + Math.max(...py)) / 2];
    const shape = new T.Shape(plate.map((p) => new T.Vector2(p[0], p[1])));
    const pm = new T.Mesh(new T.ShapeGeometry(shape), new T.MeshBasicMaterial({ color: 0x232830, depthWrite: false }));
    pm.position.z = -0.05; world.add(pm);
    const outline = new T.LineLoop(new T.BufferGeometry().setFromPoints(plate.map((p) => new T.Vector3(p[0], p[1], -0.04))), new T.LineBasicMaterial({ color: 0x5d6978 }));
    world.add(outline);
    const grid = [];
    for (let gx = Math.ceil(Math.min(...px) / 50) * 50; gx < Math.max(...px); gx += 50) grid.push(new T.Vector3(gx, Math.min(...py), -0.04), new T.Vector3(gx, Math.max(...py), -0.04));
    for (let gy = Math.ceil(Math.min(...py) / 50) * 50; gy < Math.max(...py); gy += 50) grid.push(new T.Vector3(Math.min(...px), gy, -0.04), new T.Vector3(Math.max(...px), gy, -0.04));
    world.add(new T.LineSegments(new T.BufferGeometry().setFromPoints(grid), new T.LineBasicMaterial({ color: 0x2f3640 })));

    for (const g of R.groups) {
      const geo = new T.BufferGeometry();
      geo.setAttribute('position', new T.BufferAttribute(g.positions, 3));
      const m = new T.LineSegments(geo, mat(g.feature, g.feature === TRAVEL ? '' : markOf(g.object)));
      m.frustumCulled = false; m.userData.g = g; m.renderOrder = g.feature === TRAVEL ? 2 : 1;
      world.add(m); meshes.push(m);
    }
    R.objects.forEach((o, i) => objIdx.set(o.id, i));
    for (const o of R.objects) { objC.set(o.id, [(o.box[0] + o.box[2]) / 2, (o.box[1] + o.box[3]) / 2]); objLabel.set(o.id, o.label); }
    if (P && (left.length || own)) addPlacement(plate, left);
    if (P) node.dataset.shift = canvas.dataset.shift = off.join(',');

    fit = { cx: (Math.min(...ex) + Math.max(...ex)) / 2, cy: -(Math.min(...ey) + Math.max(...ey)) / 2, cz: zmax / 2, rad: Math.hypot(Math.max(...ex) - Math.min(...ex), Math.max(...ey) - Math.min(...ey), zmax) / 2 };
    resize();

    const nL = R.layers.length;
    from.max = to.max = nL - 1;
    S.from = 0; S.to = nL - 1;
    const used = [...new Set(R.groups.map((g) => g.feature))].filter((f) => f !== TRAVEL);
    const order = Object.keys(FEATURE);
    used.sort((p, q) => (order.indexOf(p) + 1 || 99) - (order.indexOf(q) + 1 || 99));
    legend.replaceChildren(...used.map((f) => h('button', { type: 'button', class: 'key', 'data-f': f, 'aria-pressed': 'true',
      onclick: () => { S.off.has(f) ? S.off.delete(f) : S.off.add(f); sync(); } }, h('i', { style: `background:${color(f)}` }), f)));
    explode.disabled = R.objects.length < 2;
    if (opts.review) {
      objectList.replaceChildren(...R.objects.map((o, i) => h('label', { class: 'check-inline' },
        h('input', { type: 'checkbox', checked: true, 'data-obj': o.id, onchange: (ev) => { ev.target.checked ? S.hide.delete(o.id) : S.hide.add(o.id); sync(); } }),
        h('i', { 'data-i': i }), 'Object ' + (i + 1))));
      commentInput();
    }
    if (solidData) addModel();
    controls();
    let down = null;
    canvas.addEventListener('pointerdown', (e) => { down = [e.clientX, e.clientY, e.button, e.shiftKey]; });
    canvas.addEventListener('pointerup', (e) => {
      if (down && S.pick && !down[2] && !down[3] && Math.hypot(e.clientX - down[0], e.clientY - down[1]) < 5) pickAt(e);
      down = null;
    });
    canvas.addEventListener('pointermove', hover); canvas.addEventListener('pointerleave', () => { tip.hidden = true; });
    ro = new ResizeObserver(() => { if (!node.isConnected) dispose(); else resize(); });
    ro.observe(viewport);
    place(); sync();
    node.setMarkers(M);
    renderer.render(scene, camera); renderer.getContext().finish();
    node.dataset.segments = R.segments; node.dataset.objects = R.objects.length; node.dataset.ready = '1';
    node.dataset.buildMs = Math.round(performance.now() - t0 - Number(node.dataset.parseMs));
  }

  // opts.placement: the job's plan, see hub/API.md; the preview draws the toolpaths shifted and the old parts with their keep-out.
  node.load = async (text, opts = {}) => {
    try {
      P = opts.placement || null;
      const t0 = performance.now();
      let res = cache.text === text ? cache.result : null;
      if (!res) { res = await parseText(text); cache = { text, result: res }; }
      node.dataset.parseMs = Math.round(performance.now() - t0);
      if (gone) return;
      if (!res.layers.length) { label.textContent = 'The G-code has no layers to show.'; return; }
      await build(res, t0);
    } catch (e) { label.textContent = 'The 3D preview failed: ' + e.message; }
  };
  node.setModel = (list) => { solidData = list; if (R && !solids.length && renderer) { addModel(); sync(); } };
  // Skipping on the printer: ids are the printer's object ids. setPicking turns click-to-mark on, setMarked pre-marks
  // (it calls onPick too, so a list of marks follows), setSkipped greys objects the printer has dropped; they cannot be marked.
  node.setPicking = (on) => { S.pick = !!on; canvas.style.cursor = on ? 'crosshair' : ''; };
  node.setSkipped = (ids) => { S.skipped = new Set(ids); for (const i of S.skipped) S.marked.delete(i); sync(); };
  node.setMarked = (ids) => { S.marked = new Set(ids.filter((i) => !S.skipped.has(i))); sync(); node.onPick?.([...S.marked]); };
  node.marked = () => [...S.marked].sort((p, q) => p - q);
  node.labels = () => (R ? R.objects.map((o) => o.label).filter((l) => l != null) : []);
  // For the camera check: each object's place on the plate (bed mm, shifted like the print) and the plate outline.
  node.objectBoxes = () => (R ? R.objects.filter((o) => o.label != null)
    .map((o) => ({ id: o.label, box: [o.box[0] + off[0], o.box[1] + off[1], o.box[2] + off[0], o.box[3] + off[1]], z: o.box[4] })) : []);
  node.bed = () => (P?.bed?.length >= 3 ? P.bed : R?.plate || null);
  node.screenOf = (label) => {  // where the object's centre is on the screen, for tests
    const o = R?.objects.find((x) => x.label === label);
    if (!o) return null;
    const c = objC.get(o.id), k = scale(), v = new T.Vector3(c[0] + off[0] + (c[0] - plateC[0]) * k, o.box[4] / 2, -(c[1] + off[1] + (c[1] - plateC[1]) * k)).project(camera);
    const b = canvas.getBoundingClientRect();
    return { x: b.left + ((v.x + 1) / 2) * b.width, y: b.top + ((1 - v.y) / 2) * b.height };
  };
  node.fail = (msg) => { label.textContent = msg; };
  node.dispose = dispose;
  return node;
}
