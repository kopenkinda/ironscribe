// The tabletop behind the page: an open book with a harbour town standing on it.
// createWorld(canvas) returns { ready, stage, go, branch, theme, roll, unroll }. app.js owns scrolling and text.
import * as T from "./vendor/three.min.js";

const { PI, sin, cos, abs, min, max, hypot, exp, floor } = Math;
const clamp = (v, a = 0, b = 1) => min(b, max(a, v));
const mix = (a, b, t) => a + (b - a) * t;
const ease = (t) => t * t * (3 - 2 * t);

let seed = 7;
const rnd = (a = 1, b = 0) => {
  seed = (seed * 16807) % 2147483647;
  return b + ((a - b) * seed) / 2147483647;
};

// Each material has a night colour and a dawn colour.
const PALETTE = {
  stone: ["#92939a", "#ead9c5"],
  stoneDark: ["#5d616b", "#bda58a"],
  wood: ["#ae6b39", "#c68041"],
  beam: ["#5a3123", "#996033"],
  plaster: ["#d9b98d", "#fff4df"],
  roofRed: ["#b64634", "#ec9553"],
  roofBlue: ["#436580", "#639aaa"],
  leaf: ["#357565", "#639983"],
  leafLight: ["#77a063", "#aac577"],
  iron: ["#535466", "#937044"],
  brass: ["#e8ac4e", "#db942a"],
  core: ["#daae75", "#f2cf99"],
  cloth: ["#b23a2e", "#e0604f"],
  leather: ["#4a2620", "#f4eee8"],
  pages: ["#c9b086", "#fbf3dd"],
  wax: ["#e6d3ac", "#fff8ea"],
  dark: ["#07080b", "#33233a"],
  bone: ["#e9dcc0", "#ffffff"],
};

const HEROES = [
  ["#e13929", "fighter"],
  ["#26965c", "rogue"],
  ["#f6b21b", "cleric"],
  ["#3764d1", "wizard"],
];

/* ---------- terrain ---------- */

const pageY = (x) => 0.9 * (1 - exp(-abs(x) * 1.1)) - 0.045 * abs(x);
const bump = (x, z, cx, cz, r) => exp(-((x - cx) ** 2 + (z - cz) ** 2) / (r * r));
const mask = (x, z) => 1 - hypot((abs(x) - 5.35) / 4.35, z / 6.12);
const landY = (x, z) => {
  const hills =
    bump(x, z, 5.9, -1.9, 2.3) * 1.7 * ease(clamp((0.05 - z) / 1.6)) +
    bump(x, z, -7.4, -4.2, 2) * 0.9 +
    bump(x, z, 7.6, 3.4, 1.6) * 0.5;
  return pageY(x) + 0.24 + ease(clamp(mask(x, z) * 4)) * hills;
};

const TOWER = [5.9, landY(5.9, -1.9) - 0.1, -1.9];
const ATTIC_Y = TOWER[1] + 4.02;
const ROUTE = [[-5.6, 4.3], [-4.6, 4.3], [-3.8, 3.8], [-3.68, 1.4], [-3.3, 0.2], [-3.0, -0.8], [-1.9, -0.6], [2, -0.6], [3.6, 0.3], [6.8, 0.35]];
const routeDistance = (x, z) => {
  let best = 9;
  for (let i = 1; i < ROUTE.length; i++) {
    const [ax, az] = ROUTE[i - 1];
    const [bx, bz] = ROUTE[i];
    const t = clamp(((x - ax) * (bx - ax) + (z - az) * (bz - az)) / ((bx - ax) ** 2 + (bz - az) ** 2));
    best = min(best, hypot(x - mix(ax, bx, t), z - mix(az, bz, t)));
  }
  return best;
};

/* ---------- modelling kit: primitives merged into one mesh per material ---------- */

// Push the outer vertices of a subdivided cube onto a rounded edge.
// The inner vertices keep the broad faces planar, even on very thin pieces.
const block = new T.BoxGeometry(1, 1, 1, 3, 3, 3);
const cached = {};
function turned(profile, segments = 24) {
  // Reuse a cylinder's indexed rings, tracing the profile from bottom to top.
  const g = new T.CylinderGeometry(1, 1, 1, segments, profile.length - 1, true);
  const { position, normal } = g.attributes;
  profile.forEach(([r, y], i) => {
    const [a, b] = profile[max(0, i - 1)];
    const [c, d] = profile[min(profile.length - 1, i + 1)];
    const length = hypot(d - b, a - c);
    for (let j = 0; j <= segments; j++) {
      const n = (profile.length - 1 - i) * (segments + 1) + j;
      const angle = 2 * PI * j / segments;
      position.setXYZ(n, r * sin(angle), y, r * cos(angle));
      normal.setXYZ(n, sin(angle) * (d - b) / length, (a - c) / length, cos(angle) * (d - b) / length);
    }
  });
  return g;
}
const ball = (rings, segments) => turned(Array.from({ length: rings + 1 }, (_, i) => [sin(i * PI / rings), -cos(i * PI / rings)]), segments);
const bead = ball(10, 16);
const euler = new T.Euler();
const quat = new T.Quaternion();
const UP = new T.Vector3(0, 1, 0);

class Kit {
  constructor() {
    this.buckets = {};
    this.stack = [new T.Matrix4()];
  }
  at(x, y, z, ry, build, s = 1) {
    const m = new T.Matrix4().compose(new T.Vector3(x, y, z), quat.setFromAxisAngle(UP, ry), new T.Vector3(s, s, s));
    this.stack.push(this.stack.at(-1).clone().multiply(m));
    build();
    this.stack.pop();
    return this;
  }
  add(mat, geo, pos, scale = [1, 1, 1], rot = [0, 0, 0]) {
    const size = new T.Vector3(...scale);
    const m = new T.Matrix4()
      .compose(new T.Vector3(...pos), quat.setFromEuler(euler.set(...rot)), size)
      .premultiply(this.stack.at(-1));
    const { p, n, uv, indices } = (this.buckets[mat] ??= { p: [], n: [], uv: [], indices: [] });
    const { position, normal } = geo.attributes;
    const first = p.length / 3;
    const flip = m.determinant() < 0;
    const normals = m.clone().invert().transpose();
    const radius = min(0.065, min(...scale) * 0.27);
    const round = (q, axis, length) => Math.sign(q) * 0.5 + (axis - Math.sign(q)) * radius / length;
    const v = new T.Vector3();
    const dir = new T.Vector3();
    for (let i = 0; i < position.count; i++) {
      v.fromBufferAttribute(position, i);
      dir.fromBufferAttribute(normal, i);
      if (geo === block) {
        dir.set(abs(v.x) > 0.4 ? v.x : 0, abs(v.y) > 0.4 ? v.y : 0, abs(v.z) > 0.4 ? v.z : 0).normalize();
        v.set(round(v.x, dir.x, scale[0]), round(v.y, dir.y, scale[1]) + 0.5, round(v.z, dir.z, scale[2]));
        dir.multiply(size);
      }
      v.applyMatrix4(m);
      dir.transformDirection(normals);
      p.push(v.x, v.y, v.z);
      n.push(dir.x, dir.y, dir.z);
      uv.push(v.x * 0.6 + v.z * 0.35, v.y * 0.62 + v.z * 0.45);
    }
    for (let i = 0; i < (geo.index?.count ?? position.count); i++) {
      const j = flip && i % 3 ? i + (i % 3 === 1 ? 1 : -1) : i;
      indices.push(first + (geo.index ? geo.index.getX(j) : j));
    }
    return this;
  }
  box(mat, w, h, d, x = 0, y = 0, z = 0, rx = 0, ry = 0, rz = 0) {
    return this.add(mat, block, [x, y, z], [w, h, d], [rx, ry, rz]);
  }
  tube(mat, r, h, x = 0, y = 0, z = 0, { top = 1, seg = 20, rot } = {}) {
    const geo = cached[`${top}/${seg}`] ??= new T.CylinderGeometry(top, 1, 1, seg).translate(0, 0.5, 0);
    return this.add(mat, geo, [x, y, z], [r, h, r], rot);
  }
  bead(mat, r, x, y, z, sy = 1) {
    return this.add(mat, bead, [x, y, z], [r, r * sy, r]);
  }
  build(materials) {
    const group = new T.Group();
    for (const [name, { p, n, uv, indices }] of Object.entries(this.buckets)) {
      const g = new T.BufferGeometry();
      g.setAttribute("position", new T.Float32BufferAttribute(p, 3));
      g.setAttribute("normal", new T.Float32BufferAttribute(n, 3));
      g.setAttribute("uv", new T.Float32BufferAttribute(uv, 2));
      g.setIndex(indices);
      const mesh = new T.Mesh(g, materials[name]);
      mesh.castShadow = name !== "window";
      mesh.receiveShadow = name !== "window";
      group.add(mesh);
    }
    return group;
  }
}

const extrude = (shape, depth) => {
  return new T.ExtrudeGeometry(shape, { depth, bevelEnabled: false, curveSegments: 12 }).translate(0, 0, -depth / 2);
};
const outline = (points) => {
  const s = new T.Shape();
  points.forEach(([x, y], i) => (i ? s.lineTo(x, y) : s.moveTo(x, y)));
  return s;
};
const pointedArch = (w, h) => {
  const p = new T.Path();
  p.moveTo(-w / 2, 0);
  p.lineTo(-w / 2, h * 0.5);
  p.quadraticCurveTo(-w / 2, h * 0.85, 0, h);
  p.quadraticCurveTo(w / 2, h * 0.85, w / 2, h * 0.5);
  p.lineTo(w / 2, 0);
  p.closePath();
  return p;
};

/* ---------- buildings ---------- */

// Folded board, with a strip of exposed card below each overlapping course.
function roof(k, mat, w, d, rise, y) {
  const slope = Math.atan2(rise, d / 2);
  const len = hypot(rise, d / 2);
  const rows = Math.round(len / 0.32);
  for (const side of [1, -1]) {
    const angle = side * slope;
    k.box("core", w, 0.075, len, 0, y + rise / 2, side * d / 4, angle);
    for (let i = 0; i < rows; i++) {
      const t = (i + 0.5) / rows;
      k.box(mat, w + 0.035, 0.084, len / rows + 0.065, 0,
        y + rise * (1 - t) + 0.086 * cos(angle), side * d / 2 * t + 0.086 * sin(angle), angle + side * 0.085);
    }
  }
  k.box("beam", w + 0.1, 0.14, 0.16, 0, y + rise + 0.03, 0);
}

function gable(k, mat, d, rise, x, y) {
  k.add(mat, extrude(outline([[-d / 2, 0], [d / 2, 0], [0, rise]]), 0.08), [x, y, 0], [1, 1, 1], [0, PI / 2, 0]);
}

function windowAt(k, x, y, z, w, h, ry = 0) {
  k.at(x, y, z, ry, () => {
    k.box("beam", w + 0.1, h + 0.1, 0.05, 0, -0.05, 0);
    k.box("window", w, h, 0.08, 0, 0, 0);
    k.box("beam", 0.03, h, 0.1, 0, 0, 0);
    k.box("beam", w, 0.03, 0.1, 0, h / 2, 0);
  });
}

function house(k, { w = 1.2, d = 1, h = 1.1, rise = 0.8, roofMat = "roofRed", chimney = true, door = true }) {
  const low = h * 0.45;
  const W = w * 1.08;
  const D = d * 1.08;
  k.box("stone", w, low + 0.8, d, 0, -0.8, 0);
  k.box("plaster", W, h - low, D, 0, low, 0);
  k.box("beam", W + 0.05, 0.08, D + 0.05, 0, low - 0.02, 0);
  k.box("beam", W + 0.05, 0.08, D + 0.05, 0, h - 0.06, 0);
  for (const sx of [-1, 1]) {
    for (const sz of [-1, 1]) k.box("beam", 0.09, h - low, 0.09, (sx * W) / 2, low, (sz * D) / 2);
    k.box("beam", 0.06, (h - low) * 1.25, 0.05, sx * W * 0.38, low, D / 2 + 0.01, 0, 0, sx * 0.5);
    gable(k, "plaster", D, rise, (sx * W) / 2 - sx * 0.05, h);
    windowAt(k, (sx * W) / 2, low + 0.16, 0, 0.24, 0.26, (sx * PI) / 2);
  }
  const n = max(1, Math.round(w / 0.8));
  for (let i = 0; i < n; i++) windowAt(k, ((i + 0.5) / n - 0.5) * w * 0.8, low + 0.14, D / 2 + 0.01, 0.24, 0.28);
  if (door) {
    k.box("beam", 0.36, low + 0.02, 0.06, w * 0.2, 0, d / 2 + 0.01);
    k.box("wood", 0.28, low - 0.04, 0.08, w * 0.2, 0, d / 2 + 0.02);
  }
  roof(k, roofMat, W + 0.24, D + 0.3, rise, h);
  if (chimney) {
    k.box("stoneDark", 0.24, rise + 0.35, 0.24, -w * 0.28, h, -d * 0.18);
    k.box("stone", 0.32, 0.08, 0.32, -w * 0.28, h + rise + 0.32, -d * 0.18);
  }
}

function crenels(k, r, y, n) {
  k.tube("core", r * 1.12, 0.1, 0, y - 0.09, 0, { seg: 36 });
  k.tube("stoneDark", r * 1.18, 0.16, 0, y, 0, { seg: 36 });
  for (let i = 0; i < n; i++) {
    const a = ((i + 0.5) / n) * PI * 2;
    k.box("stone", 0.2, 0.26, 0.16, sin(a) * r * 1.06, y + 0.16, cos(a) * r * 1.06, 0, a, 0);
  }
}

// Die-cut orchard standees. The two inks share a single kraft-board silhouette.
const crown = new T.Shape();
crown.moveTo(0, 0.32);
crown.bezierCurveTo(-0.56, 0.27, -0.48, 0.85, -0.29, 0.91);
crown.bezierCurveTo(-0.28, 1.5, 0.28, 1.5, 0.29, 0.91);
crown.bezierCurveTo(0.48, 0.85, 0.56, 0.27, 0, 0.32);
const canopy = extrude(crown, 0.1);
const foliage = extrude(crown, 0.115);
function tree(k, x, z, s) {
  k.at(x, landY(x, z) - 0.05, z, rnd(0.8, -0.8), () => {
    k.tube("wood", 0.19, 0.17, 0, -0.07);
    k.box("beam", 0.12, 0.4, 0.09);
    k.add("core", canopy, [0, 0, 0]);
    k.add(rnd() > 0.35 ? "leaf" : "leafLight", foliage, [0, 0.045, 0], [0.9, 0.94, 1]);
    k.box("core", 0.038, 0.61, 0.02, 0, 0.33, 0.06);
    for (const side of [-1, 1]) k.box("core", 0.035, 0.23, 0.02, 0, 0.53 + side * 0.09, 0.06, 0, 0, side * 0.8);
  }, s);
}

function torch(k, x, y, z) {
  k.box("beam", 0.05, 0.4, 0.05, x, y, z);
  k.tube("iron", 0.08, 0.1, x, y + 0.36, z, { top: 1.3 });
}

// Where the river leaves the pages: half its width, and the rocks [x, z, size] that break the edge.
const LIP = 0.87;
const LIP_ROCKS = [[-0.86, 7.4, 0.15], [-0.66, 7.53, 0.09], [-0.93, 7.14, 0.09], [-0.2, 7.52, 0.1], [0.06, 7.44, 0.06], [0.44, 7.55, 0.075], [0.84, 7.42, 0.16], [0.95, 7.12, 0.08]];

function town(k) {
  for (const [x, z, r] of LIP_ROCKS) k.bead("stoneDark", r, x, 0.51, z, 0.8);

  // The Broken Oar
  k.at(-5.7, landY(-5.7, 2.2) - 0.02, 2.2, 0.12, () => {
    k.box("stoneDark", 3, 0.5, 2.4, 0, -0.42, 0.1);
    house(k, { w: 2.3, d: 1.7, h: 1.6, rise: 1.25, door: false });
    k.at(-1.25, 0, 0.35, PI / 2, () => house(k, { w: 1.5, d: 1.1, h: 1.15, rise: 0.8, chimney: false, door: false }));
    k.box("beam", 0.56, 0.78, 0.08, 0.35, 0.02, 0.88);
    k.box("window", 0.4, 0.66, 0.1, 0.35, 0.02, 0.89);
    k.box("wood", 1.1, 0.07, 0.6, 0.35, 0.9, 1.12, 0.35, 0, 0);
    for (const sx of [-1, 1]) k.box("beam", 0.07, 0.9, 0.07, 0.35 + sx * 0.48, 0.05, 1.34);
    // sign with the broken oar
    k.box("iron", 0.06, 0.06, 0.8, 1.2, 1.5, 1.2);
    k.box("core", 0.07, 0.62, 0.72, 1.2, 0.82, 1.32);
    k.box("roofBlue", 0.084, 0.55, 0.65, 1.2, 0.855, 1.32);
    k.box("bone", 0.1, 0.44, 0.06, 1.2, 0.9, 1.2, 0.7, 0, 0);
    k.box("bone", 0.1, 0.24, 0.16, 1.2, 1.16, 1.5, 0.7, 0, 0);
    for (const [x, z] of [[-0.6, 1.12], [-0.98, 1.2]]) {
      k.add("wood", turned([[0, 0], [0.15, 0], [0.176, 0.18], [0.15, 0.36], [0, 0.36]]), [x, 0.05, z]);
      for (const y of [0.11, 0.31]) k.tube("iron", 0.168, 0.04, x, y, z);
    }
  });

  // Dock and boats on the river
  for (let i = 0; i < 7; i++) k.box("wood", 0.266, 0.1, 0.54, -2.16 + i * 0.27, 0.91, 3.4);
  for (const x of [-2, -1.3, -0.6]) for (const z of [3.2, 3.6]) k.tube("beam", 0.055, 1.05, x, 0.1, z);
  for (const [x, z, ry] of [[-0.3, 4.4, 1.3], [0.35, 2.3, 1.8]]) {
    k.at(x, 0.46, z, ry, () => {
      const hull = new T.Shape();
      hull.moveTo(-0.58, -0.16);
      hull.bezierCurveTo(-0.18, -0.3, 0.4, -0.24, 0.66, 0);
      hull.bezierCurveTo(0.4, 0.24, -0.18, 0.3, -0.58, 0.16);
      k.add("wood", extrude(hull, 0.19), [0, 0.11, 0], [1, 1, 1], [-PI / 2, 0, 0]);
      k.add("beam", extrude(hull, 0.02), [0, 0.21, 0], [0.88, 0.77, 1], [-PI / 2, 0, 0]);
      for (const x of [-0.28, 0.1]) k.box("cloth", 0.115, 0.04, 0.36, x, 0.22);
    });
  }

  // City wall with the west arch
  const wallZ = -2.1;
  for (let x = -8.7; x < -1.6; x += 0.62) {
    if (abs(x + 3.05) < 0.8 || abs(x + 6.75) < 0.55) continue;
    const y = landY(x, wallZ);
    k.box("stone", 0.64, 2.1, 0.46, x, y - 0.6, wallZ);
    k.box("stoneDark", 0.3, 0.24, 0.5, x, y + 1.5, wallZ);
  }
  k.at(-3.05, landY(-3.05, wallZ) - 0.1, wallZ, 0, () => {
    const s = outline([[-0.85, 0], [0.85, 0], [0.85, 2.5], [-0.85, 2.5]]);
    s.holes.push(pointedArch(1, 1.75));
    k.add("stone", extrude(s, 0.62), [0, 0, 0]);
    for (const sx of [-1, 1]) {
      k.at(sx * 1.08, 0, 0, 0, () => {
        k.tube("stoneDark", 0.6, 0.6, 0, -0.4, 0, { seg: 36 });
        k.tube("stone", 0.52, 2.95, 0, 0, 0, { top: 0.92, seg: 36 });
        crenels(k, 0.52, 2.9, 8);
        windowAt(k, 0, 1.9, 0.5, 0.12, 0.36);
      });
      k.add("cloth", extrude(outline([[-0.2, 1], [0.2, 1], [0.2, 0.15], [0, 0], [-0.2, 0.15]]), 0.04), [sx * 1.08, 0.71, 0.55]);
      k.box("brass", 0.51, 0.05, 0.1, sx * 1.08, 1.68, 0.53);
      k.box("core", 0.155, 0.155, 0.016, sx * 1.08, 1.16, 0.574, 0, 0, PI / 4);
      torch(k, sx * 0.66, 0.85, 0.42);
    }
    for (let i = -2; i <= 2; i++) k.box("stoneDark", 0.24, 0.26, 0.66, i * 0.36, 2.5, 0);
    k.tube("brass", 0.21, 0.06, 0, 2.1, 0.3, { rot: [PI / 2, 0, 0] });
    k.box("cloth", 0.17, 0.17, 0.02, 0, 1.98, 0.36, 0, 0, PI / 4);
  });

  // The dark passage under the wall
  k.at(-6.75, landY(-6.75, wallZ) - 0.12, wallZ + 0.1, 0, () => {
    const s = outline([[-1, 0], [1, 0], [0.86, 1.7], [0.3, 2.1], [-0.5, 2], [-0.95, 1.5]]);
    s.holes.push(pointedArch(1.05, 1.4));
    k.add("stoneDark", extrude(s, 0.9), [0, 0, 0]);
    k.box("dark", 1.2, 1.5, 0.1, 0, 0, -0.42);
    for (let i = 0; i < 9; i++) k.bead("stoneDark", rnd(0.32, 0.16), (i % 2 ? 1 : -1) * rnd(1.25, 0.8), rnd(0.25), rnd(0.8, 0.3));
    for (const x of [-0.72, 0.72]) torch(k, x, 0.75, 0.52);
    k.box("wood", 0.36, 0.34, 0.36, 1.45, 0.08, 0.72, 0, 0.5, 0);
    k.box("wood", 0.3, 0.28, 0.3, 1.9, 0.08, 0.85, 0, 0.2, 0);
  });

  // Bridge over the gutter of the book
  const deck = [];
  for (let i = 0; i <= 12; i++) {
    const x = mix(-2.2, 2.2, i / 12);
    deck.push([x, 0.92 + cos((x / 2.2) * (PI / 2)) * 0.52]);
  }
  const side = outline([[-2.2, 0], ...deck, [2.2, 0]]);
  const hole = new T.Path();
  hole.moveTo(-0.95, 0.02);
  hole.quadraticCurveTo(-0.85, 1.1, 0, 1.14);
  hole.quadraticCurveTo(0.85, 1.1, 0.95, 0.02);
  hole.closePath();
  side.holes.push(hole);
  k.add("stone", extrude(side, 1.05), [0, 0, -0.6]);
  for (let i = 0; i < 12; i++) {
    const [x, y] = deck[i];
    const [x2, y2] = deck[i + 1];
    for (const z of [-0.6 - 0.5, -0.6 + 0.5]) {
      k.box("stoneDark", 0.38, 0.22, 0.12, (x + x2) / 2, (y + y2) / 2 - 0.02, z, 0, 0, Math.atan2(y2 - y, x2 - x));
    }
  }
  for (const x of [-2.4, 1.9]) for (const z of [-1.14, -0.06]) {
    k.box("stone", 0.24, 0.75, 0.24, x, 0.85, z);
    k.tube("iron", 0.1, 0.12, x, 1.6, z, { top: 1.4 });
  }

  // The Crooked Key: a leaning tower with an attic
  k.at(...TOWER, 0, () => {
    k.tube("stoneDark", 1.35, 1.88, 0, -1.58, 0, { top: 0.88, seg: 48 });
    k.box("stone", 1.7, 1.25, 1.7, 0, 0.2, 0, 0, 0.05, 0.02);
    k.box("beam", 1.96, 0.1, 1.96, 0.02, 1.42, 0, 0, 0.05, 0);
    k.box("plaster", 1.84, 1.05, 1.84, 0.04, 1.5, 0, 0, -0.06, -0.035);
    k.box("beam", 2.1, 0.1, 2.1, 0.08, 2.5, 0, 0, -0.06, 0);
    k.box("plaster", 1.98, 1.0, 1.98, 0.1, 2.58, 0, 0, 0.03, 0.03);
    for (const y of [1.55, 2.62]) for (const s of [-1, 1]) {
      k.box("beam", 0.08, 1.1, 0.05, s * 0.66 + 0.07, y - 0.05, 0.96, 0, 0, s * 0.45);
      k.box("beam", 0.05, 1.1, 0.08, 1.02, y - 0.05, s * 0.6, s * 0.45, 0, 0);
    }
    windowAt(k, 0.05, 0.75, 0.86, 0.26, 0.4);
    windowAt(k, 0.05, 1.85, 0.95, 0.3, 0.4);
    windowAt(k, 0.1, 2.92, 1.01, 0.34, 0.4);
    windowAt(k, 0.98, 1.85, 0, 0.3, 0.4, PI / 2);
    windowAt(k, -0.88, 1.85, 0, 0.3, 0.4, -PI / 2);
    windowAt(k, 1.1, 2.92, 0, 0.3, 0.4, PI / 2);
    k.box("beam", 0.5, 0.75, 0.06, -0.45, 0.12, 0.87);
    // attic floor and its low walls
    k.box("beam", 2.95, 0.12, 2.95, 0.1, 3.58, 0);
    k.box("wood", 2.8, 0.32, 2.8, 0.1, 3.7, 0);
    for (const s of [-1, 1]) {
      k.box("plaster", 2.95, 0.34, 0.1, 0.1, 3.86, s * 1.42);
      k.box("plaster", 0.1, 0.34, 2.95, 0.1 + s * 1.42, 3.86, 0);
      for (const q of [-1, 1]) k.box("beam", 0.15, 0.5, 0.15, 0.1 + s * 1.42, 3.72, q * 1.42);
    }
    // giant key over the door
    k.box("iron", 0.06, 0.06, 0.6, 0.5, 1.5, 1.2);
    k.box("iron", 0.09, 0.62, 0.05, 0.5, 0.86, 1.42, 0, 0, 0.2);
    k.box("iron", 0.26, 0.08, 0.05, 0.6, 0.9, 1.42, 0, 0, 0.2);
  });

  // Houses along the waterfront
  const plots = [
    [-8.5, 1.5, 0.5], [-8.0, 3.7, 0.35], [-2.35, 2.25, -0.35, 0.72],
    [-5.2, -4.0, 0.1], [-7.6, -4.3, -0.2], [-3.1, -4.3, 0.3], [3.3, 3.6, 0.4], [5.0, 2.6, 0.1],
    [6.8, 2.6, -0.3], [8.4, 0.7, -0.5], [3.0, -2.7, 0.4], [4.0, -4.6, -0.1], [8.2, -3.8, 0.35], [6.4, 4.6, 0.2],
  ];
  plots.forEach(([x, z, ry, scale = 0.92], i) => {
    k.at(x, landY(x, z), z, ry, () =>
      house(k, { w: rnd(1.35, 0.95), d: rnd(1.05, 0.8), h: rnd(1.35, 0.9), rise: rnd(0.95, 0.65), roofMat: i % 2 ? "roofBlue" : "roofRed" }), scale);
  });

  const grove = [];
  for (let i = 0; i < 900 && grove.length < 34; i++) {
    const x = rnd(9.8, 1.2) * (i % 2 ? 1 : -1);
    const z = rnd(5.8, -5.8);
    if (mask(x, z) < 0.07 || routeDistance(x, z) < 0.85) continue;
    if (hypot(x - TOWER[0], z - TOWER[2]) < 2 || (abs(z - wallZ) < 0.75 && x < -1.6)) continue;
    if ((abs(x) < 4 && z > -0.5 && z < 3.4) || (x < -2.2 && z > -1.9 && z < 0.9)) continue;
    if (x > -7.6 && x < -3.6 && z > 3.2) continue; // keep the square in front of the tavern open
    if (hypot(x + 6.75, z + 0.4) < 1.7 || hypot(x + 5.4, z - 3) < 2.5) continue;
    if (hypot(x - DIE[0], z - DIE[1]) < 1.5 || (z > 4.6 && x > DIE[0] && x < 0)) continue;
    if (plots.some(([px, pz]) => hypot(x - px, z - pz) < 1.15)) continue;
    if (x < 0 && x > -3 && abs(z - 3.4) < 0.7) continue;
    if (abs(landY(x, z - 0.25) - landY(x, z + 0.25)) > 0.24) continue;
    if (grove.some(([px, pz]) => hypot(x - px, z - pz) < 0.71)) continue;
    tree(k, x, z, rnd(1.22, 0.75));
    grove.push([x, z]);
  }
  for (let i = 0; i < 20; i++) {
    const x = (i % 2 ? 1 : -1) * rnd(1.75, 1.15);
    const z = rnd(5.4, -5.4);
    if (mask(x, z) > 0.03 && abs(z + 0.6) > 0.8 && !(x < 0 && abs(z - 3.4) < 0.5)) k.bead("stoneDark", rnd(0.24, 0.1), x, landY(x, z) + 0.02, z, 0.7);
  }
}

// Turned pawns. Keep every accessory inside the radius of the base.
const foot = turned([[0, 0], [0.148, 0], [0.17, 0.008], [0.177, 0.025], [0.176, 0.05], [0.165, 0.063], [0.14, 0.066], [0, 0.066]]);
const coat = turned([[0, 0.06], [0.132, 0.06], [0.148, 0.075], [0.146, 0.105], [0.109, 0.17],
  [0.088, 0.23], [0.09, 0.258], [0.123, 0.29], [0.13, 0.318], [0.12, 0.341], [0.084, 0.36], [0, 0.36]]);
const hat = turned([[0, 0], [0.15, 0], [0.17, 0.012], [0.164, 0.031], [0.12, 0.036],
  [0.101, 0.045], [0.077, 0.12], [0.029, 0.19], [0, 0.2]]);
const hood = turned([[0, 0], [0.129, 0], [0.148, 0.025], [0.138, 0.12], [0.115, 0.19], [0.07, 0.23], [0, 0.244]]);

function figure(k, colour, kind) {
  k.add("wood", foot, [0, 0, 0]);
  k.add(colour, coat, [0, 0, 0]);
  k.tube("brass", 0.097, 0.033, 0, 0.218);
  const cloak = kind === "rogue" || kind === "warden";
  if (cloak) k.add(colour, hood, [0, 0.336, -0.021]);
  k.bead("core", 0.108, 0, 0.423, cloak ? 0.052 : 0);
  for (const x of [-0.041, 0.041]) k.bead("dark", 0.014, x, 0.421, cloak ? 0.151 : 0.1, 1.45);
  if (kind === "fighter" || kind === "guard") {
    k.bead("iron", 0.12, 0, 0.46, 0, 0.87);
    k.tube("brass", 0.125, 0.027, 0, 0.447);
    k.add(colour, bead, [0, 0.55, -0.025], [0.035, 0.083, 0.128]);
    k.tube("brass", 0.107, 0.028, 0, 0.197, 0.11, { rot: [PI / 2, 0, 0] });
    k.tube(colour, 0.084, 0.009, 0, 0.197, 0.138, { rot: [PI / 2, 0, 0] });
    k.bead("brass", 0.032, 0, 0.197, 0.144);
  } else if (cloak) {
    k.bead(colour, 0.113, 0, 0.379, 0.056, 0.76);
    k.tube("beam", 0.017, 0.35, 0.141, 0.1, 0);
    k.bead(kind === "warden" ? "cloth" : "brass", 0.035, 0.141, 0.45, 0);
  } else if (kind === "cleric") {
    k.bead(colour, 0.114, 0, 0.491, 0, 1.22);
    k.tube("bone", 0.121, 0.043, 0, 0.452);
    k.box("bone", 0.028, 0.108, 0.022, 0, 0.48, 0.1);
    k.box("bone", 0.084, 0.025, 0.023, 0, 0.525, 0.1);
    k.tube("beam", 0.018, 0.326, -0.134, 0.079, 0);
    k.bead("brass", 0.042, -0.134, 0.414, 0);
  } else if (kind === "wizard") {
    k.add(colour, hat, [0, 0.442, 0]);
    k.tube("brass", 0.101, 0.026, 0, 0.493, 0, { top: 0.92 });
    k.bead("bone", 0.058, 0, 0.348, 0.1, 1.23);
  }
}

/* ---------- textures drawn at runtime ---------- */

const canvasTexture = (w, h, draw) => {
  const c = document.createElement("canvas");
  c.width = w;
  c.height = h;
  draw(c.getContext("2d"), w, h);
  const t = new T.CanvasTexture(c);
  t.colorSpace = T.SRGBColorSpace;
  t.anisotropy = 8;
  return t;
};

const glowTexture = () =>
  canvasTexture(128, 128, (g) => {
    const r = g.createRadialGradient(64, 64, 0, 64, 64, 64);
    r.addColorStop(0, "rgba(255,255,255,1)");
    r.addColorStop(0.18, "rgba(255,255,255,.45)");
    r.addColorStop(0.5, "rgba(255,255,255,.1)");
    r.addColorStop(1, "rgba(255,255,255,0)");
    g.fillStyle = r;
    g.fillRect(0, 0, 128, 128);
  });

// Parchment with coastline rings, script and a compass, so the town reads as a map come alive.
const pageTexture = (story) =>
  canvasTexture(2048, 1396, (g, w, h) => {
    g.fillStyle = "#efdcb2";
    g.fillRect(0, 0, w, h);
    for (let i = 0; i < 260; i++) {
      g.fillStyle = `rgba(${rnd() > 0.5 ? "150,108,58" : "255,246,214"},${rnd(0.05)})`;
      g.beginPath();
      g.ellipse(rnd(w), rnd(h), rnd(170, 20), rnd(110, 20), rnd(3), 0, 7);
      g.fill();
    }
    const X = (x) => ((x + 11) / 22) * w;
    const Z = (z) => ((z + 7.5) / 15) * h;
    const ink = document.createElement("canvas");
    ink.width = w / 2;
    ink.height = h / 2;
    const ig = ink.getContext("2d");
    const px = ig.createImageData(ink.width, ink.height);
    for (let n = 0; n < ink.width * ink.height; n++) {
      const x = ((n % ink.width) / ink.width) * 22 - 11;
      if (abs(x) < 1) continue;
      const m = mask(x, (floor(n / ink.width) / ink.height) * 15 - 7.5);
      if (m > 0 || m < -0.2) continue;
      const line = max(1.6 - abs(m + 0.06) / 0.005, 1.6 - abs(m + 0.105) / 0.003, 1.6 - abs(m + 0.15) / 0.0022);
      if (line > 0) px.data.set([84, 52, 28, 165 * min(1, line)], n * 4);
    }
    ig.putImageData(px, 0, 0);
    g.drawImage(ink, 0, 0, w, h);
    g.strokeStyle = "rgba(94,48,26,.75)";
    for (const sx of [0, 1]) {
      const l = sx ? X(0.75) : X(-10.6);
      const r = sx ? X(10.6) : X(-0.75);
      g.lineWidth = 7;
      g.strokeRect(l, Z(-7.1), r - l, Z(7.1) - Z(-7.1));
      g.lineWidth = 2;
      g.strokeRect(l + 13, Z(-7.1) + 13, r - l - 26, Z(7.1) - Z(-7.1) - 26);
    }
    g.fillStyle = "rgba(62,38,24,.88)";
    g.font = "500 29px Alegreya, Georgia, serif";
    const words = story.split(/\s+/);
    let next = 0;
    const script = (x0, z0, len, rows) => {
      for (let r = 0; r < rows; r++) {
        let line = "";
        while (g.measureText(`${line} ${words[next % words.length]}`).width < len * (w / 22)) line += ` ${words[next++ % words.length]}`;
        g.fillText(line.trim(), X(x0), Z(z0) + r * 30);
      }
    };
    script(-9.95, -6.45, 3.4, 4);
    script(-10.1, 5.6, 3.2, 4);
    script(1.3, -6.5, 3, 3);
    script(7.0, 5.6, 3.1, 4);
    g.fillStyle = "#a5322b";
    g.fillRect(X(-10.25), Z(-6.45) - 24, 20, 112);
    g.save();
    g.translate(X(9.4), Z(-5.9));
    g.fillStyle = "rgba(120,40,28,.9)";
    for (let i = 0; i < 8; i++) {
      g.rotate(PI / 4);
      g.beginPath();
      g.moveTo(0, i % 2 ? -44 : -76);
      g.lineTo(9, -10);
      g.lineTo(-9, -10);
      g.fill();
    }
    g.lineWidth = 2;
    g.beginPath();
    g.arc(0, 0, 52, 0, 7);
    g.stroke();
    g.restore();
  });

const woodTexture = () => {
  const t = canvasTexture(1024, 1024, (g) => {
    for (let i = 0; i < 4; i++) {
      const x = i * 256;
      const l = rnd(27, 21);
      g.fillStyle = `hsl(${rnd(26, 20)} 34% ${l}%)`;
      g.fillRect(x, 0, 256, 1024);
      for (let n = 0; n < 130; n++) {
        const gx = x + rnd(256);
        const a = rnd(16, 4);
        g.strokeStyle = `hsla(${rnd(28, 16)},40%,${rnd() > 0.35 ? 10 : 42}%,${rnd(0.34, 0.06)})`;
        g.lineWidth = rnd(2.6, 0.5);
        g.beginPath();
        for (let y = 0; y <= 1024; y += 64) g.lineTo(clamp(gx + sin((y / 1024) * PI * 2) * a, x + 3, x + 253), y);
        g.stroke();
      }
      for (let n = 0; n < 3; n++) {
        const kx = x + rnd(200, 56);
        const ky = rnd(960, 60);
        for (let q = 6; q > 0; q--) {
          g.fillStyle = `rgba(14,7,4,${0.1 + (6 - q) * 0.045})`;
          g.beginPath();
          g.ellipse(kx, ky, q * 3.4, q * 6.5, 0, 0, 7);
          g.fill();
        }
      }
      g.fillStyle = "rgba(0,0,0,.72)";
      g.fillRect(x, 0, 5, 1024);
      g.fillStyle = "rgba(255,214,160,.1)";
      g.fillRect(x + 6, 0, 3, 1024);
      const cut = 180 + ((i * 397) % 760);
      g.fillStyle = "rgba(0,0,0,.6)";
      g.fillRect(x, cut, 256, 5);
      for (const cy of [cut - 26, cut + 30]) for (const cx of [x + 40, x + 216]) {
        g.fillStyle = "#0d0c0d";
        g.beginPath();
        g.arc(cx, cy, 7, 0, 7);
        g.fill();
        g.fillStyle = "rgba(255,255,255,.2)";
        g.fillRect(cx - 3, cy - 4, 4, 3);
      }
    }
  });
  t.wrapS = t.wrapT = 1000;
  t.repeat.set(9, 6);
  return t;
};

/* ---------- d20 ---------- */

const D20 = [20, 2, 14, 8, 17, 5, 11, 16, 3, 9, 13, 6, 18, 1, 12, 7, 15, 4, 10, 19];

function d20Texture(dawn) {
  return canvasTexture(1000, 800, (g) => {
    g.fillStyle = dawn ? "#fbf6ec" : "#3a404b";
    g.fillRect(0, 0, 1000, 800);
    g.textAlign = "center";
    g.textBaseline = "middle";
    D20.forEach((n, i) => {
      const x = (i % 5) * 200;
      const y = floor(i / 5) * 200;
      g.strokeStyle = dawn ? "#c8963a" : "#8d7440";
      g.lineWidth = 9;
      g.beginPath();
      g.moveTo(x + 100, y + 8);
      g.lineTo(x + 192, y + 168);
      g.lineTo(x + 8, y + 168);
      g.closePath();
      g.stroke();
      g.fillStyle = dawn ? "#b57f22" : "#f0cd82";
      g.font = "900 74px Alegreya, Georgia, serif";
      g.fillText(String(n), x + 100, y + 118);
      if (n === 6 || n === 9) g.fillRect(x + 84, y + 150, 32, 5);
    });
  });
}

function d20Geometry() {
  const g = new T.IcosahedronGeometry(1, 0);
  const { position, normal } = g.attributes;
  const uv = [];
  for (let i = 0; i < 20; i++) {
    const x = (i % 5) / 5;
    const y = 1 - floor(i / 5) / 4;
    uv.push(x + 0.1, y - 8 / 800, x + 8 / 1000, y - 168 / 800, x + 192 / 1000, y - 168 / 800);
  }
  // Inset each numbered triangle. A narrow bevel joins it to the shared
  // edge, with normals rolling from the face normal to the corner normal.
  const p = [], indices = [];
  for (let i = 0; i < position.count; i += 3) {
    const corners = [i, i + 1, i + 2].map((j) => new T.Vector3().fromBufferAttribute(position, j));
    const centre = corners[0].clone().add(corners[1]).add(corners[2]).divideScalar(3);
    indices.push(i, i + 1, i + 2);
    for (let j = 0; j < 3; j++) {
      p.push(...corners[j].lerp(centre, 0.05).toArray());
      const a = i + j, b = i + (j + 1) % 3;
      indices.push(a, a + 60, b + 60, a, b + 60, b);
    }
  }
  g.setIndex(indices);
  g.setAttribute("position", new T.Float32BufferAttribute([...p, ...position.array.map((x) => x * 0.991)], 3));
  g.setAttribute("normal", new T.Float32BufferAttribute([...normal.array, ...position.array], 3));
  g.setAttribute("uv", new T.Float32BufferAttribute([...uv, ...uv], 2));
  return g;
}

// Rotation that puts face `n` up, reading upright for a viewer on the +z side.
function d20Up(g, n) {
  const p = g.attributes.position;
  const i = D20.indexOf(n) * 3;
  const [a, b, c] = [0, 1, 2].map((j) => new T.Vector3().fromBufferAttribute(p, i + j));
  const centre = a.clone().add(b).add(c).divideScalar(3);
  const up = centre.clone().normalize();
  const top = a.clone().sub(centre).normalize();
  const m = new T.Matrix4().makeBasis(new T.Vector3().crossVectors(top.clone().negate(), up).negate().normalize(), up, top.clone().negate());
  return new T.Quaternion().setFromRotationMatrix(m).invert();
}

/* ---------- camera stops: target, azimuth, elevation, visible width, screen shift ---------- */

const SHOTS = {
  hero: { t: [0, 0.2, 0], az: 0.16, el: 0.5, w: 41, dx: 0.13 },
  tavern: { t: [-5.7, 1.3, 3.1], az: 0.16, el: 0.36, w: 13 },
  stakes: { t: [-4.9, 0.9, 4.1], az: 0.12, el: 0.6, w: 10.5 },
  fork: { t: [-3.9, 1.0, -1.3], az: 0.36, el: 0.74, w: 14 },
  bridge: { t: [-0.3, 1.2, -0.6], az: 0.3, el: 0.34, w: 10 },
  passage: { t: [-6.2, 0.9, -1.0], az: 0.62, el: 0.86, w: 10.5 },
  attic: { t: [TOWER[0] + 0.1, ATTIC_Y + 0.1, TOWER[2]], az: 0.3, el: 0.86, w: 8.4 },
  epilogue: { t: [0, 0.4, 0], az: -0.45, el: 0.4, w: 32 },
};

// Where Torin, Lyra, Bran and Elara stand at each stop.
const PARTY = {
  tavern: [[-5.75, 4.3], [-5.2, 4.65], [-6.3, 4.5], [-5.8, 4.85]],
  stakes: [[-5.75, 4.3], [-5.15, 4.15], [-6.3, 4.5], [-5.8, 4.85]],
  fork: [[-3.55, 0.3], [-3.2, -0.15], [-4.2, 0], [-4.45, 0.6]],
  bridge: [[-1.15, -0.72], [-0.65, -0.45], [-1.62, -0.45], [-2.15, -0.62]],
  passage: [[-5.95, -0.15], [-5.45, -0.45], [-6.25, -0.75], [-6.7, -0.15]],
  attic: [[6.05, -0.95], [6.8, -1.15], [5.4, -0.95], [4.84, -1.7]],
};
PARTY.hero = PARTY.tavern;
PARTY.epilogue = PARTY.attic;

// Waypoints between stops. They follow the road, clear of walls, barrels and people.
const OVER_BRIDGE = [[-2.4, -0.6], [-1.5, -0.45], [-0.3, -0.38], [0.7, -0.38], [1.4, -0.45], [2.4, -0.6], [3.6, 0.3]];
const PATHS = {
  "stakes>fork": [[-4.65, 4.3], [-3.95, 3.95], [-3.68, 3.4], [-3.68, 1.3]],
  "fork>bridge": [[-2.75, -0.6], [-2.2, -0.6]],
  "fork>passage": [[-4.7, -0.35]],
  "bridge>attic": OVER_BRIDGE.slice(2),
  "passage>attic": [[-4.7, -0.35], [-3.3, -0.4], ...OVER_BRIDGE],
};
const GAP = 0.62; // distance between heroes walking in file
const LEAP = 5; // the jump into the attic, counted as this much walking

const deckY = (x) => 0.92 + cos((clamp(x, -2.2, 2.2) / 2.2) * (PI / 2)) * 0.52;
const surfaceY = (x, z) => max(landY(x, z) + 0.02, abs(x) < 2.2 && abs(z + 0.6) < 0.5 ? deckY(x) : -9);
const restY = (x, z, stop) => (stop === "attic" || stop === "epilogue" ? ATTIC_Y : surfaceY(x, z));

// Position of hero n when the party is a fraction f of the way between two stops.
function heroAt(n, from, to, f) {
  const a = PARTY[from][n];
  const b = PARTY[to][n];
  if (f <= 0 || a === b) return { x: a[0], y: restY(...a, from), z: a[1], stop: from };
  const leap = to === "attic";
  const way = PATHS[`${from}>${to}`] ?? [b];
  const far = (p, q) => hypot(p[0] - q[0], p[1] - q[1]);
  const goal = (h) => (leap ? [mix(5.9, PARTY[to][h][0], 0.85), 0.35] : PARTY[to][h]);
  const road = way.slice(1).reduce((sum, q, i) => sum + far(q, way[i]), 0);
  const reach = (h) => far(PARTY[from][h], way[0]);
  // Whoever stands closest to the road leaves first, and all keep one pace.
  const order = [0, 1, 2, 3].sort((i, j) => reach(i) - reach(j));
  const start = (h) => order.indexOf(h) * GAP - reach(h);
  const length = (h) => reach(h) + road + far(way.at(-1), goal(h)) + (leap ? LEAP : 0);
  const first = min(...order.map(start));
  const span = max(...order.map((h) => start(h) - first + length(h)));
  const points = [a, ...way, goal(n)];
  const lengths = points.slice(1).map((q, i) => far(q, points[i]));
  const total = length(n);
  const walk = total - (leap ? LEAP : 0);
  const gone = ease(clamp(f * 1.3)) * span - (start(n) - first);
  if (gone <= 0) return { x: a[0], y: restY(...a, from), z: a[1], stop: from };
  if (gone >= total) return { x: b[0], y: restY(...b, to), z: b[1], stop: to };
  if (gone > walk) {
    // Up first, then across, so nobody goes through the attic floor.
    const u = (gone - walk) / LEAP;
    const [x0, z0] = points.at(-1);
    const across = ease(clamp((u - 0.4) / 0.6));
    const top = ATTIC_Y + 1.1;
    const y = u < 0.5 ? mix(surfaceY(x0, z0), top, ease(u / 0.5)) : mix(top, ATTIC_Y, ease((u - 0.5) / 0.5));
    return { x: mix(x0, b[0], across), y, z: mix(z0, b[1], across), heading: PI };
  }
  let i = 0;
  let left = gone;
  while (left > lengths[i] && i < lengths.length - 1) left -= lengths[i++];
  const [p, q] = [points[i], points[i + 1]];
  const x = mix(p[0], q[0], left / lengths[i]);
  const z = mix(p[1], q[1], left / lengths[i]);
  const hops = max(1, Math.round(walk / 0.8));
  return { x, y: surfaceY(x, z) + abs(sin((gone / walk) * PI * hops)) * 0.26, z, heading: Math.atan2(q[0] - p[0], q[1] - p[1]) };
}
const restHeading = (n, stop) =>
  stop === "bridge" ? PI / 2 : ["attic", "epilogue", "passage", "fork"].includes(stop) ? PI + 0.2 : 0.2 - n * 0.2;

const DIE = [-3.45, 5.1];
function dieAt(t) {
  const bounce = t < 0.45 ? mix(7, 0, (t / 0.45) ** 2) : t < 0.72 ? sin(((t - 0.45) / 0.27) * PI) * 1.05 : t < 0.88 ? sin(((t - 0.72) / 0.16) * PI) * 0.28 : 0;
  const slide = 1 - (1 - t) ** 2;
  return [mix(-0.6, DIE[0], slide), max(landY(...DIE), pageY(DIE[0])) + 0.74 + bounce, mix(6.7, DIE[1], slide)];
}

// Everyone who is not in the party.
function cast(k) {
  k.at(TOWER[0] + 0.1, ATTIC_Y, TOWER[2], 0, () => {
    k.box("stoneDark", 0.9, 0.3, 0.42, 0, 0, -0.98);
    k.box("cloth", 0.34, 0.32, 0.44, 0, 0.01, -0.98);
    for (const s of [-1, 1]) {
      k.tube("wax", 0.05, 0.2, s * 0.32, 0.3, -0.98, { seg: 16 });
      k.at(0.85 + s * 0.17, 0, -0.35 + (s + 1) * 0.12, -0.5, () => figure(k, "bone", "none"), 0.72);
    }
    k.at(0, 0, -0.5, 0, () => figure(k, "cloth", "warden"), 1.25);
    k.at(-0.8, 0, -0.55, 0.4, () => figure(k, "stoneDark", "rogue"));
  });
  const stand = (x, z, ry, colour, kind) => k.at(x, surfaceY(x, z), z, ry, () => figure(k, colour, kind), 1.08);
  stand(0.2, -0.83, -PI / 2, "stoneDark", "guard");
  stand(-6.95, -1.4, 0.1, "stoneDark", "guard");
  stand(-6.5, -1.3, -0.2, "wood", "rogue");
}

/* ---------- world ---------- */

export function createWorld(canvas, { calm = false, story = "Ironscribe" } = {}) {
  const renderer = new T.WebGLRenderer({ canvas, antialias: true, alpha: true, powerPreference: "high-performance" });
  renderer.debug.checkShaderErrors = false; // the check makes the page wait for the GPU
  renderer.toneMapping = T.ACESFilmicToneMapping;
  renderer.shadowMap.enabled = true;
  renderer.shadowMap.type = T.PCFShadowMap;
  renderer.shadowMap.autoUpdate = false; // redrawn only when something that casts a shadow moves

  const scene = new T.Scene();
  scene.fog = new T.Fog("#0b1017", 34, 78);
  const camera = new T.PerspectiveCamera(32, 1, 0.5, 160);

  const grain = canvasTexture(256, 256, (g) => {
    g.fillStyle = "#fff9f1";
    g.fillRect(0, 0, 256, 256);
    for (let i = 0; i < 260; i++) {
      const y = rnd(256);
      g.strokeStyle = `rgba(114,65,29,${rnd(0.064)})`;
      g.lineWidth = rnd(2.2, 0.4);
      g.beginPath();
      for (let x = 0; x <= 256; x += 8) g.lineTo(x, y + sin(x * PI / 128 + y * 0.04) * 4);
      g.stroke();
    }
  });
  grain.wrapS = grain.wrapT = 1000;
  const materials = {};
  for (const name of Object.keys(PALETTE)) {
    materials[name] = name === "iron" || name === "brass"
      ? new T.MeshStandardMaterial({ roughness: 0.4, metalness: 0.36 })
      : new T.MeshLambertMaterial({ map: name === "wax" ? null : grain });
  }
  materials.window = new T.MeshBasicMaterial();
  HEROES.forEach(([color], i) => (materials[`hero${i}`] = new T.MeshStandardMaterial({ color, map: grain, roughness: 0.39 })));

  const static_ = new Kit();
  town(static_);
  scene.add(static_.build(materials));

  /* book */
  const book = new Kit();
  const stack = [];
  for (let i = 0; i <= 24; i++) stack.push([0.02 + (i / 24) * 10.98, pageY((i / 24) * 11) - 0.02]);
  for (const s of [-1, 1]) {
    book.add("pages", extrude(outline([[0, -1.3], ...stack, [11.15, -1.3]]), 15), [0, 0, 0], [s, 1, 1]);
    book.box("leather", 11.9, 0.22, 16.2, s * 5.98, -1.54, 0);
    for (const z of [-1, 1]) {
      book.box("brass", 1.7, 0.34, 1.7, s * 11.2, -1.6, z * 7.45);
      book.box("brass", 0.9, 0.4, 0.9, s * 11.6, -1.62, z * 7.85, 0, PI / 4, 0);
      book.bead("bone", 0.16, s * 11.2, -1.22, z * 7.9);
    }
    book.box("brass", 0.34, 0.36, 2.4, s * 11.86, -1.6, 0);
  }
  book.box("leather", 1.2, 0.3, 16.2, 0, -1.6, 0);
  // ribbon
  book.box("cloth", 0.4, 0.03, 1.7, 1.9, pageY(1.9) + 0.01, 6.78);
  book.box("cloth", 0.4, 2.15, 0.03, 1.9, pageY(1.9) - 2.13, 7.6, -0.03);
  scene.add(book.build(materials));

  const pageMat = new T.MeshLambertMaterial({ map: pageTexture(story) });
  const pageGeo = new T.PlaneGeometry(22, 15, 90, 1).rotateX(-PI / 2);
  const pp = pageGeo.attributes.position;
  for (let i = 0; i < pp.count; i++) pp.setY(i, pageY(pp.getX(i)));
  pageGeo.computeVertexNormals();
  const page = new T.Mesh(pageGeo, pageMat);
  page.receiveShadow = true;
  scene.add(page);

  const edges = [];
  for (let n = 1; n < 9; n++) for (const s of [-1, 1]) for (let i = 0; i < 24; i++) for (const q of [i, i + 1]) {
    const [x, y] = stack[q];
    edges.push(s * x, mix(y, -1.3, n / 9), 7.51);
  }
  const edgeGeo = new T.BufferGeometry().setAttribute("position", new T.Float32BufferAttribute(edges, 3));
  const edgeMat = new T.LineBasicMaterial({ transparent: true, opacity: 0.35 });
  scene.add(new T.LineSegments(edgeGeo, edgeMat));

  // Concentric rings follow the same surface as the walking paths. The last
  // rings turn down around the cut edge, exposing the two plies of the board.
  const landGeo = new T.BufferGeometry();
  const positions = [], uv = [], indices = [], night = [], dawn = [];
  const rings = Array.from({ length: 35 }, (_, i) => [i / 34 * 0.993, 0]);
  rings.push([0.998, 0.01], [1, 0.036], [1, 0.042], [1, 0.12], [0.998, 0.135], [1, 0.15], [1, 0.28]);
  const count = 144;
  const grass = new T.Color();
  const paper = new T.Color();
  const path = new T.Color("#f5d39a");
  for (const side of [-1, 1]) {
    for (const [radius, drop] of rings) {
      const start = positions.length / 3;
      for (let i = 0; i < count; i++) {
        const angle = i * 2 * PI / count;
        const x = side * 5.35 + radius * 4.35 * cos(angle);
        const z = radius * 6.12 * sin(angle);
        positions.push(x, landY(x, z) - drop, z);
        uv.push((x + 10) / 20, (6.25 - z) / 12.5);
        const road = ease(clamp((0.68 - routeDistance(x, z)) * 2));
        grass.set("#739b78").lerp(path, road);
        paper.set("#c6d7a6").lerp(path, road);
        if (drop >= 0.042) {
          grass.set(drop === 0.135 ? "#94653c" : "#dfb57d");
          paper.copy(grass);
        }
        night.push(grass.r, grass.g, grass.b);
        dawn.push(paper.r, paper.g, paper.b);
        if (radius > 0) {
          const a = start + i;
          const b = start + (i + 1) % count;
          indices.push(a - count, b, a, a - count, b - count, b);
        }
      }
    }
  }
  landGeo.setAttribute("position", new T.Float32BufferAttribute(positions, 3));
  landGeo.setAttribute("uv", new T.Float32BufferAttribute(uv, 2));
  landGeo.setAttribute("color", new T.Float32BufferAttribute(night, 3));
  landGeo.setIndex(indices);
  landGeo.computeVertexNormals();
  const board = canvasTexture(1600, 1000, (g) => {
    g.fillStyle = "#e3ede5";
    g.fillRect(0, 0, 1600, 1000);
    g.translate(800, 500);
    g.scale(80, 80);
    for (let i = 0; i < 800; i++) {
      const x = rnd(10, -10), z = rnd(6, -6);
      g.fillStyle = i % 3 ? "#bcd1bd" : "#fffce7";
      g.beginPath();
      g.ellipse(x, z, 0.046, 0.017, rnd(PI), 0, PI * 2);
      g.fill();
    }
    g.lineJoin = g.lineCap = "round";
    g.beginPath();
    for (const [x, z] of ROUTE) g.lineTo(x, z);
    for (const [width, stroke] of [[0.89, "#9b785b"], [0.84, "#fff7de"], [0.034, "#b2845c"]]) {
      if (width < 0.1) g.setLineDash([0.12, 0.11]);
      g.strokeStyle = stroke;
      g.lineWidth = width;
      g.stroke();
    }
  });
  const land = new T.Mesh(landGeo, new T.MeshLambertMaterial({ vertexColors: true, map: board }));
  land.receiveShadow = true;
  land.castShadow = true;
  scene.add(land);

  /* river in the gutter, pouring off the front of the book. It ends flush with the pages. */
  const seaGeo = new T.PlaneGeometry(2.7, 15, 9, 44).rotateX(-PI / 2);
  const sp = seaGeo.attributes.position;
  for (let i = 0; i < sp.count; i++) if (abs(sp.getZ(i)) > 7.4) sp.setX(i, clamp(sp.getX(i), -LIP, LIP));
  const seaBase = sp.array.slice();
  seaGeo.setAttribute("color", new T.Float32BufferAttribute(new Float32Array(sp.count * 4).fill(1), 4));
  const ripples = canvasTexture(256, 1024, (g) => {
    g.fillStyle = "#bedbe4";
    g.fillRect(0, 0, 256, 1024);
    g.strokeStyle = "#ffffff";
    g.lineWidth = 2;
    for (let i = 0; i < 72; i++) {
      const x = rnd(230), y = rnd(1024);
      g.beginPath();
      g.moveTo(x, y);
      g.quadraticCurveTo(x + 7, y + 6, x + 14, y);
      g.quadraticCurveTo(x + 21, y + 6, x + 28, y);
      g.stroke();
    }
  });
  const seaMat = new T.MeshLambertMaterial({ map: ripples, vertexColors: true, transparent: true, opacity: 0.94 }); // matt, or candle light stops dead at the edge
  const sea = new T.Mesh(seaGeo, seaMat);
  sea.position.y = 0.52;
  sea.receiveShadow = true;
  scene.add(sea);
  const fallTex = canvasTexture(64, 256, (g) => {
    g.clearRect(0, 0, 64, 256);
    for (let i = 0; i < 46; i++) {
      g.fillStyle = `rgba(255,255,255,${rnd(0.75, 0.15)})`;
      g.fillRect(rnd(64), rnd(256), rnd(3, 1), rnd(90, 24));
    }
  });
  fallTex.wrapS = fallTex.wrapT = 1000;
  const fallMat = new T.MeshBasicMaterial({ map: fallTex, vertexColors: true, transparent: true, opacity: 0.5, side: T.DoubleSide, depthWrite: false });
  // The river's own material runs on over the edge, so no line shows between them. The water bends
  // first and then drops, turning clearer on the way, while the white streaks fade in.
  for (const [mat, off, top, end] of [[seaMat, 0, 1, 0.82], [fallMat, 0.03, 0, 1]]) {
    const g = new T.PlaneGeometry(LIP * 2, 1, 8, 20);
    const { position: p, uv, normal } = g.attributes;
    const tint = [];
    for (let i = 0; i < p.count; i++) {
      const x = p.getX(i);
      const u = 0.5 - p.getY(i);
      const bend = min(1, u / 0.24) * (PI / 2);
      const drop = max(0, u - 0.24);
      p.setXYZ(i, x * (1 + drop * 0.12), cos(bend) * (0.34 + off) - 0.34 - drop * 2.3, sin(bend) * (0.34 + off) + drop * 0.2);
      normal.setXYZ(i, 0, cos(bend), sin(bend));
      if (mat === seaMat) uv.setXY(i, x / 2.7 + 0.5, 0);
      tint.push(1, 1, 1, mix(top, end, ease(clamp(u / 0.3))));
    }
    g.setAttribute("color", new T.Float32BufferAttribute(tint, 4));
    const m = new T.Mesh(g, mat);
    m.position.set(0, 0.52, 7.5);
    m.receiveShadow = mat === seaMat;
    scene.add(m);
  }

  /* drops jumping off the rocks at the edge and off the foot of the waterfall */
  const drops = Array.from({ length: 90 }, (_, i) => {
    const rock = LIP_ROCKS[(i >> 1) % LIP_ROCKS.length];
    const at = i % 2 ? [rnd(0.85, -0.85), -1.5, 8.02] : [rock[0], 0.56, rock[1] + 0.04];
    return { at, side: rnd(0.3, -0.3), out: rnd(0.34, 0.05), up: rnd(1.5, 0.8), speed: rnd(1.9, 1.1), phase: rnd() };
  });
  const dropGeo = new T.BufferGeometry().setAttribute("position", new T.BufferAttribute(new Float32Array(drops.length * 3), 3));
  const dropMat = new T.PointsMaterial({ map: glowTexture(), color: "#f2faff", size: 0.3, transparent: true, depthWrite: false });
  const splash = (secs) => {
    drops.forEach(({ at: [x, y, z], side, out, up, speed, phase }, i) => {
      const t = (secs * speed + phase) % 1;
      dropGeo.attributes.position.setXYZ(i, x + side * t, y + up * (t - t * t), z + out * t);
    });
    dropGeo.attributes.position.needsUpdate = true;
  };
  splash(0);
  const spray = new T.Points(dropGeo, dropMat);
  spray.frustumCulled = false;
  scene.add(spray);

  /* attic roof lifts away for the last fight */
  const roofKit = new Kit();
  // Hollow cap: the party remains on the grid when the roof closes again.
  for (const s of [-1, 1]) {
    roofKit.box("plaster", 3.08, 0.93, 0.1, 0, -0.09, s * 1.49);
    roofKit.box("plaster", 0.1, 0.93, 3, s * 1.49, -0.09, 0);
    gable(roofKit, "plaster", 3.08, 1.64, s * 1.5, 0.84);
    windowAt(roofKit, 0, 0.18, s * 1.54, 0.44, 0.44);
  }
  roof(roofKit, "roofBlue", 3.54, 3.54, 1.64, 0.84);
  roofKit.tube("brass", 0.05, 0.87, 0, 2.48, 0);
  roofKit.add("cloth", extrude(outline([[0, 0], [0.72, 0.18], [0, 0.36]]), 0.05), [0, 2.94, 0]);
  roofKit.bead("brass", 0.092, 0, 3.35, 0);
  const atticRoof = roofKit.build(materials);
  atticRoof.position.set(TOWER[0] + 0.1, ATTIC_Y + 0.05, TOWER[2]);
  scene.add(atticRoof);

  const attic = new Kit();
  cast(attic);
  scene.add(attic.build(materials));

  const chalk = [];
  const cx = TOWER[0] + 0.1;
  for (let i = 0; i <= 7; i++) {
    const o = -1.33 + i * 0.38;
    chalk.push(cx + o, 0, TOWER[2] - 1.33, cx + o, 0, TOWER[2] + 1.33, cx - 1.33, 0, TOWER[2] + o, cx + 1.33, 0, TOWER[2] + o);
  }
  const gridMat = new T.LineBasicMaterial({ transparent: true, opacity: 0, color: "#ffe2a4" });
  const grid = new T.LineSegments(new T.BufferGeometry().setAttribute("position", new T.Float32BufferAttribute(chalk, 3)), gridMat);
  grid.position.y = ATTIC_Y + 0.015;
  scene.add(grid);

  /* heroes */
  const party = HEROES.map(([, kind], i) => {
    const k = new Kit();
    figure(k, `hero${i}`, kind);
    const g = k.build(materials);
    g.scale.setScalar(1.12);
    scene.add(g);
    return g;
  });

  /* dice */
  const dieGeo = d20Geometry();
  const dieMat = new T.MeshStandardMaterial({ roughness: 0.38, metalness: 0.25 });
  const die = new T.Mesh(dieGeo, dieMat);
  const tableDie = new T.Mesh(dieGeo, dieMat);
  die.castShadow = tableDie.castShadow = true;
  die.scale.setScalar(0.92);
  die.visible = false;
  tableDie.scale.setScalar(1.7);
  const lean = new T.Quaternion().setFromAxisAngle(new T.Vector3(1, 0, 0), 0.16);
  const landed = lean.clone().multiply(d20Up(dieGeo, 14));
  tableDie.quaternion.copy(new T.Quaternion().setFromAxisAngle(UP, -0.5).multiply(d20Up(dieGeo, 20)));
  scene.add(die);

  /* table, candles, ink: drops away at dawn */
  const tableKit = new Kit();
  const candles = [[-14.6, -5.2, 5.2, 0.95], [-16.6, -2.6, 3.2, 1.05], [-13.6, -8, 3.6, 0.85], [15.2, -7.2, 4.4, 1], [17.2, -5, 2.6, 1.1]];
  for (const [x, z, h, r] of candles) {
    tableKit.tube("wax", r * 1.55, 0.18, x, -1.74, z, { top: 0.8, seg: 40 });
    tableKit.tube("wax", r, h, x, -1.7, z, { top: 0.9, seg: 40 });
    for (let i = 0; i < 9; i++) {
      const a = (i + rnd(0.6)) * 0.7;
      const len = rnd(h * 0.62, 0.5);
      tableKit.tube("wax", 0.2, len, x + sin(a) * r * 0.86, h - 1.72 - len, z + cos(a) * r * 0.86, { top: 0.55, seg: 16 });
      tableKit.bead("wax", 0.2, x + sin(a) * r * 0.88, h - 1.72 - len, z + cos(a) * r * 0.88, 1.2);
    }
    tableKit.tube("dark", 0.06, 0.4, x, h - 1.72, z, { seg: 4 });
  }
  tableKit.at(16.2, -1.72, 1.2, 0.3, () => {
    tableKit.add("iron", turned([[0, 0], [0.88, 0], [1.04, 0.1], [1.09, 0.27], [0.96, 1.02],
      [0.84, 1.2], [0.63, 1.34], [0.63, 1.6], [0.75, 1.65], [0.75, 1.78], [0.57, 1.8], [0.54, 1.66]], 40), [0, 0, 0]);
    tableKit.tube("dark", 0.56, 0.05, 0, 1.62, 0);
    tableKit.tube("brass", 0.67, 0.09, 0, 1.44, 0);
    const quill = new T.Shape();
    quill.moveTo(0, 0);
    quill.bezierCurveTo(-0.9, 1.1, -0.94, 4, 0.18, 5.9);
    quill.bezierCurveTo(1.1, 3, 0.78, 0.8, 0, 0);
    tableKit.add("bone", extrude(quill, 0.085), [0.98, 2.84, 0], [1, 1, 1], [0, 0, -0.42]);
    tableKit.box("core", 0.082, 7.34, 0.12, 0.3, 1.32, 0, 0, 0, -0.42);
  });
  // Own copies of the materials, because the table fades in while the town is already lit.
  const props = {};
  for (const name of Object.keys(tableKit.buckets)) props[name] = materials[name].clone();
  const table = tableKit.build(props);
  const boards = new T.Mesh(new T.PlaneGeometry(190, 130).rotateX(-PI / 2), new T.MeshLambertMaterial({ map: woodTexture(), transparent: true }));
  boards.position.y = -1.73;
  boards.receiveShadow = true;
  table.add(boards);
  tableDie.position.set(15.4, -0.42, 6.4);
  table.add(tableDie);
  scene.add(table);

  /* lights */
  const hemi = new T.HemisphereLight("#6d8bb5", "#2a2018", 1);
  const sun = new T.DirectionalLight("#9fc0ea", 1);
  sun.castShadow = true;
  sun.shadow.mapSize.set(2048, 2048);
  Object.assign(sun.shadow.camera, { left: -17, right: 17, top: 14, bottom: -14, near: 1, far: 70 });
  sun.shadow.bias = -0.0006;
  sun.shadow.normalBias = 0.03;
  scene.add(hemi, sun);

  const glowTex = glowTexture();
  const flames = [];
  const flame = (parent, x, y, z, size, colour, light = 0, dist = 6) => {
    const mat = new T.SpriteMaterial({ map: glowTex, color: colour, blending: T.AdditiveBlending, depthWrite: false, transparent: true, fog: false });
    const sprite = new T.Sprite(mat);
    sprite.position.set(x, y, z);
    sprite.scale.setScalar(size);
    parent.add(sprite);
    const f = { mat, size, sprite, phase: rnd(9), light: null, power: light, onTable: parent === table };
    if (light) {
      f.light = new T.PointLight(colour, light, dist, 1.6);
      f.light.position.set(x, y + 0.2, z + 0.25);
      scene.add(f.light); // never inside a group that gets hidden: a changed light count recompiles every shader
    }
    flames.push(f);
  };
  const core = new T.MeshBasicMaterial({ color: "#fff0c0", transparent: true });
  const tongue = bead.clone();
  const tp = tongue.attributes.position;
  for (let i = 0; i < tp.count; i++) {
    const y = tp.getY(i);
    const pinch = y > 0 ? (1 - y) ** 0.8 : 1;
    tp.setXYZ(i, tp.getX(i) * 0.2 * pinch, y > 0 ? y * 0.85 : y * 0.24, tp.getZ(i) * 0.2 * pinch);
  }
  for (const [x, z, h] of candles) {
    const c = new T.Mesh(tongue, core);
    c.position.set(x, h - 1.22, z);
    table.add(c);
    flame(table, x, h - 0.95, z, 8, "#ffa552", h > 4 ? 300 : 0, 44);
  }
  flame(scene, -5.1, landY(-5.7, 2.2) + 0.95, 3.75, 2.6, "#ffa347", 16, 7);
  flame(scene, -4.3, landY(-5.7, 2.2) + 1.2, 3.6, 1.1, "#ffc070");
  const archY = landY(-3.05, -2.1);
  flame(scene, -3.71, archY + 1.25, -1.6, 1.5, "#ff8c35", 9, 6);
  flame(scene, -2.39, archY + 1.25, -1.6, 1.5, "#ff8c35");
  const passY = landY(-6.75, -2.1);
  flame(scene, -7.47, passY + 1.1, -1.4, 1.5, "#ff7a2c", 10, 6);
  flame(scene, -6.03, passY + 1.1, -1.4, 1.5, "#ff7a2c");
  flame(scene, -2.4, 1.82, -0.06, 1.4, "#ff8c35", 10, 6);
  flame(scene, 1.9, 1.82, -0.06, 1.4, "#ff8c35");
  flame(scene, cx, ATTIC_Y + 0.75, TOWER[2] - 0.9, 2.4, "#ff6a3a", 9, 5);
  flame(scene, 2.4, 1.6, 3.2, 1.4, "#ffb45a");

  /* rain by night, drifting gold by day */
  const RAIN = 620;
  const rainPos = new Float32Array(RAIN * 6);
  for (let i = 0; i < RAIN; i++) {
    const x = rnd(10.6, -10.6);
    const z = rnd(7.2, -7.2);
    const y = rnd(10);
    rainPos.set([x, y, z, x + 0.05, y + 0.42, z], i * 6);
  }
  const rainGeo = new T.BufferGeometry().setAttribute("position", new T.BufferAttribute(rainPos, 3));
  const rainMat = new T.LineBasicMaterial({ color: "#a8c6e2", transparent: true, opacity: 0.3, depthWrite: false });
  const rain = new T.LineSegments(rainGeo, rainMat);
  rain.frustumCulled = false;
  scene.add(rain);

  const MOTES = 190;
  const motePos = new Float32Array(MOTES * 3);
  for (let i = 0; i < MOTES; i++) motePos.set([rnd(16, -16), rnd(11, -2), rnd(11, -11)], i * 3);
  const moteGeo = new T.BufferGeometry().setAttribute("position", new T.BufferAttribute(motePos, 3));
  const moteMat = new T.PointsMaterial({ map: glowTex, size: 0.34, transparent: true, depthWrite: false, blending: T.AdditiveBlending });
  const motes = new T.Points(moteGeo, moteMat);
  motes.frustumCulled = false;
  scene.add(motes);

  /* clouds */
  const cloudMat = new T.MeshLambertMaterial({ color: "#f4f7ff", emissive: "#eab6c8", emissiveIntensity: 0.24 });
  const puffs = [];
  const cumulus = (x, y, z, s, n) => {
    for (let q = 0; q < n; q++) {
      const u = rnd(1, -1);
      const v = rnd(1, -1);
      const tall = (1 - u * u) * (1 - v * v * 0.6);
      puffs.push([x + u * 5.5 * s, y + tall * rnd(3, 0.4) * s, z + v * 3 * s, (0.7 + tall * rnd(1.4, 0.7)) * s]);
    }
  };
  const floorClouds = 90;
  for (let i = 0; i < floorClouds; i++) {
    const r = 6 + 9.2 * Math.sqrt(i);
    cumulus(sin(i * 2.4) * r, -19 - rnd(3), cos(i * 2.4) * r - 12, 1.9 + r / 70, 9);
  }
  for (const [x, y, z, s] of [[6, -6, -22, 1.4], [24, -5, -15, 1.3], [38, -4, -28, 1.8], [-42, -3, -30, 1.9], [-8, -2, -44, 2], [22, -1, -50, 2.2]]) {
    cumulus(x, y, z, s, 15);
  }
  // The few clouds beside the book are seen up close, so only they get a finer shape.
  const clouds = new T.Group();
  const cm = new T.Matrix4();
  for (const [shape, list] of [[bead, puffs.slice(0, floorClouds * 9)], [ball(14, 28), puffs.slice(floorClouds * 9)]]) {
    const mesh = new T.InstancedMesh(shape, cloudMat, list.length);
    list.forEach(([x, y, z, s], i) => mesh.setMatrixAt(i, cm.makeScale(s * 1.12, s * 0.88, s).setPosition(x, y, z)));
    mesh.frustumCulled = false;
    clouds.add(mesh);
  }
  scene.add(clouds);

  /* wings */
  const featherGeo = (() => {
    const p = [], indices = [];
    const rib = [[0, 0.05], [0.1, 0.14], [0.5, 0.19], [0.82, 0.18], [0.94, 0.12], [1, 0]];
    for (const [z, width] of rib) {
      const i = p.length / 3;
      p.push(-width, 0, z, 0, 0.05 * sin(z * PI) + 0.03, z, width, 0, z);
      if (i) for (const a of [i, i + 1]) indices.push(a - 3, a, a + 1, a - 3, a + 1, a - 2);
    }
    const g = new T.BufferGeometry().setAttribute("position", new T.Float32BufferAttribute(p, 3));
    g.setIndex(indices);
    g.computeVertexNormals();
    return g;
  })();
  const featherMat = new T.MeshLambertMaterial({ color: "#ffffff", emissive: "#ffe6c8", emissiveIntensity: 0.34, side: T.DoubleSide });
  // count, length, width, layer, colour: from flight feathers down to the small coverts on top
  const ROWS = [[17, 8.4, 5.4, 0, "#c3d4f6"], [15, 5.9, 4.9, 1, "#e8eefc"], [14, 3.9, 4.2, 2, "#fff0cd"], [13, 2.3, 3.6, 3, "#ffd27d"]];
  const featherCount = ROWS.reduce((n, r) => n + r[0], 0);
  const wings = [-1, 1].map((s) => {
    const m = new T.InstancedMesh(featherGeo, featherMat, featherCount);
    m.position.set(s * 11, -1.4, -3.5);
    m.frustumCulled = false;
    let n = 0;
    for (const [count, , , , colour] of ROWS) for (let i = 0; i < count; i++) m.setColorAt(n++, new T.Color(colour));
    scene.add(m);
    return m;
  });
  const dir = new T.Vector3();
  const face = new T.Vector3();
  const across = new T.Vector3();
  function poseWings(open, flap) {
    wings.forEach((mesh, side) => {
      const s = side ? 1 : -1;
      let n = 0;
      for (const [count, length, width, layer] of ROWS) {
        for (let i = 0; i < count; i++) {
          const u = i / (count - 1);
          const reach = (0.2 + u ** 1.35 * (8.2 - layer * 0.5)) * mix(0.3, 1, open);
          const arch = (sin(u * 1.75) * 10.5 + u * 1.6) * mix(0.25, 1, open);
          // Feathers hang down at the shoulder and fan outward at the tip.
          const fan = mix(0.1, 0.16 + u ** 1.4 * 1.95, open) + flap * u * 0.1;
          dir.set(s * sin(fan), -cos(fan), 0.1).normalize();
          face.set(s * 0.12, 0.3, 1).addScaledVector(dir, -face.dot(dir)).normalize();
          across.crossVectors(face, dir).normalize();
          const len = length * (0.62 + 0.55 * sin(0.3 + u * 2.2)) * mix(0.35, 1, open);
          cm.makeBasis(across.multiplyScalar(width), face.multiplyScalar(2), dir.multiplyScalar(len));
          cm.setPosition(s * reach, arch + u * u * flap, layer * 0.28 - u * 1.4);
          mesh.setMatrixAt(n++, cm);
        }
      }
      mesh.instanceMatrix.needsUpdate = true;
    });
  }

  /* bat wings by night: an arm, four fingers and a skin stretched between them, drawn flat and then cupped */
  const SHOULDER = [0, 0], ELBOW = [1.5, 4.6], WRIST = [4.3, 8.8];
  const between = ([a, b], [c, d], t) => [mix(a, c, t), mix(b, d, t)];
  const arm = (t) => (t < 0.5 ? between(WRIST, ELBOW, t * 2) : between(ELBOW, SHOULDER, t * 2 - 1));
  const finger = (x, y, bend) => (t) => {
    const [px, py] = between(WRIST, [x, y], t);
    const out = sin(t * PI) * bend;
    return [px + (WRIST[1] - y) * out, py + (x - WRIST[0]) * out];
  };
  const fingers = [finger(12.6, 11.6, 0.12), finger(12.2, 6.4, 0.12), finger(8.9, 4.2, 0.1), finger(5, 3.5, 0.06)];
  const skin = (a, b, scallop) => {
    const g = new T.PlaneGeometry(1, 1, 12, 14);
    const { position: p } = g.attributes;
    for (let i = 0; i < p.count; i++) {
      const u = p.getX(i) + 0.5;
      const v = 0.5 - p.getY(i);
      const [x, y] = between(between(a(v), b(v), u), WRIST, sin(u * PI) * scallop * v);
      p.setXYZ(i, x, y, -sin(u * PI) * v * 0.5);
    }
    return g;
  };
  materials.skin = new T.MeshLambertMaterial({ color: "#8c3145", emissive: "#5a1420", emissiveIntensity: 0.35, side: T.DoubleSide });
  materials.knuckle = new T.MeshLambertMaterial({ color: "#5b3b4c" });
  const batWings = [-1, 1].map((s) => {
    const k = new Kit();
    const limb = (path, from, to, steps) => {
      for (let i = 0; i < steps; i++) {
        const [a, b] = [path(i / steps), path((i + 1) / steps)];
        const [r0, r1] = [mix(from, to, i / steps), mix(from, to, (i + 1) / steps)];
        k.tube("knuckle", r0, hypot(b[0] - a[0], b[1] - a[1]), a[0], a[1], 0, { top: r1 / r0, seg: 10, rot: [0, 0, Math.atan2(a[0] - b[0], b[1] - a[1])] });
        k.bead("knuckle", r1, ...b, 0);
      }
    };
    limb(arm, 0.3, 0.42, 2);
    k.bead("knuckle", 0.4, ...WRIST, 0);
    k.tube("bone", 0.2, 1.5, WRIST[0] - 0.1, WRIST[1] + 0.2, 0, { top: 0.05, seg: 12, rot: [0.3, 0, 0.35] });
    for (const f of fingers) {
      limb(f, 0.24, 0.07, 7);
      k.bead("bone", 0.13, ...f(1), 0, 1.4);
    }
    fingers.forEach((f, i) => k.add("skin", skin(f, fingers[i + 1] ?? arm, i < 3 ? 0.24 : 0.3), [0, 0, 0]));
    k.add("skin", skin(arm, (t) => between(WRIST, SHOULDER, t), 0), [0, 0, 0]);
    const wing = k.build(materials);
    for (const mesh of wing.children) {
      const p = mesh.geometry.attributes.position;
      for (let i = 0; i < p.count; i++) p.setZ(i, p.getZ(i) + (p.getX(i) / 12) ** 2 * 1.6);
      mesh.geometry.computeVertexNormals();
      mesh.castShadow = false; // the shadows are not redrawn for every beat
    }
    wing.position.set(s * 11, -1, -3.6);
    scene.add(wing);
    return wing;
  });
  function poseBatWings(open, flap) {
    batWings.forEach((wing, side) => {
      const s = side ? 1 : -1;
      wing.scale.set(s * open, open, open);
      wing.rotation.set(0, 0, s * (0.16 + flap * 0.05 + (1 - open) * 0.5));
    });
  }

  /* light shafts */
  const rayTex = canvasTexture(64, 256, (g) => {
    const v = g.createLinearGradient(0, 0, 0, 256);
    v.addColorStop(0, "rgba(255,255,255,.9)");
    v.addColorStop(1, "rgba(255,255,255,0)");
    g.fillStyle = v;
    g.fillRect(0, 0, 64, 256);
    g.globalCompositeOperation = "destination-in";
    const e = g.createLinearGradient(0, 0, 64, 0);
    e.addColorStop(0, "rgba(0,0,0,0)");
    e.addColorStop(0.5, "rgba(0,0,0,1)");
    e.addColorStop(1, "rgba(0,0,0,0)");
    g.fillStyle = e;
    g.fillRect(0, 0, 64, 256);
  });
  const rayMat = new T.MeshBasicMaterial({ map: rayTex, color: "#ffe6b0", transparent: true, blending: T.AdditiveBlending, depthWrite: false, side: T.DoubleSide, fog: false });
  const rays = new T.Group();
  for (let i = 0; i < 6; i++) {
    const m = new T.Mesh(new T.PlaneGeometry(rnd(3.4, 1.4), 30), rayMat);
    m.position.set(-9 + i * 3.6, 9, -7 + rnd(4));
    m.rotation.set(0.1, 0.2, 0.52);
    rays.add(m);
  }
  scene.add(rays);

  /* ---------- state ---------- */

  let branch = "bridge";
  const stops = () => ["hero", "tavern", "stakes", "fork", branch, "attic", "epilogue"];
  let goal = 0;
  let at = 0;
  let turnGoal = 0;
  let turn = 0;
  let dawnGoal = 0;
  let dawnAt = 0;
  let painted = -1;
  let rolling = -1;
  // enter: 0 the book stands on the phone at x, y (pixels), 1 it fills the scene.
  // lit: how much of the world around the book has come out of the dark.
  const stage = { x: 0, y: 0, width: 300, enter: 1, lit: 1 };
  let enter = 1;
  let lit = 1;
  let staged = false;
  let quiet = false; // the page covers the world, so a few frames a second are enough
  let shadowsStale = true;
  let intro = calm ? 1 : 0;
  const pointer = { x: 0, y: 0, sx: 0, sy: 0 };

  const colours = Object.entries(PALETTE).map(([n, [a, b]]) => [materials[n], new T.Color(a), new T.Color(b)]);
  const pairs = {
    page: ["#f1e2c0", "#ffffff"], sea: ["#2f6672", "#a5dcf0"], fog: ["#0b1017", "#cfdcf0"], sky: ["#7f9cc8", "#d5e6ff"],
    ground: ["#4a3828", "#ffe3c8"], sun: ["#9fbfe8", "#ffdca6"], win: ["#ffb757", "#fff1c2"], edge: ["#6b4d2a", "#d9b873"], mote: ["#ff9d4a", "#ffd98a"],
  };
  for (const key of Object.keys(pairs)) pairs[key] = pairs[key].map((c) => new T.Color(c));
  const dieMaps = {};
  const dieMap = (d) => (dieMaps[d] ??= d20Texture(d));

  function paint(t) {
    for (const [m, a, b] of colours) m.color.lerpColors(a, b, t);
    pageMat.color.lerpColors(...pairs.page, t).multiplyScalar(1 + t * 0.35);
    seaMat.color.lerpColors(...pairs.sea, t);
    dropMat.opacity = mix(0.75, 1, t);
    scene.fog.color.lerpColors(...pairs.fog, t);
    hemi.color.lerpColors(...pairs.sky, t);
    hemi.groundColor.lerpColors(...pairs.ground, t);
    hemi.intensity = mix(1.35, 1.6, t);
    sun.color.lerpColors(...pairs.sun, t);
    sun.intensity = mix(2.1, 3.3, t);
    sun.position.set(mix(15, -16, t), mix(18, 17, t), mix(7, 11, t));
    materials.window.color.lerpColors(...pairs.win, t);
    edgeMat.color.lerpColors(...pairs.edge, t);
    moteMat.color.lerpColors(...pairs.mote, t);
    rainMat.opacity = 0.34 * (1 - t);
    rain.visible = t < 0.98 && !calm;
    table.position.y = mix(0, -46, t * t);
    renderer.toneMappingExposure = mix(1.15, 0.92, t);
    dieMat.map = dieMap(t > 0.5);
    const c = landGeo.attributes.color;
    for (let i = 0; i < c.array.length; i++) c.array[i] = night[i] + (dawn[i] - night[i]) * t;
    c.needsUpdate = true;
    shadowsStale = true;
    painted = t;
  }

  const MAX_PIXELS = 3.2e6; // pixels are most of the cost of a frame
  let detail = 1; // lowered when the device cannot keep up
  let W = 0;
  let H = 0;
  let sized = 0;
  function resize() {
    const w = canvas.clientWidth;
    const h = canvas.clientHeight;
    if (w === W && h === H && detail === sized) return;
    sized = detail;
    W = w;
    H = h;
    renderer.setPixelRatio(min(window.devicePixelRatio || 1, 1.75, Math.sqrt(MAX_PIXELS / (w * h))) * detail);
    renderer.setSize(w, h, false);
    camera.aspect = w / h;
  }

  const shot = {};
  function frame(now, dt) {
    resize();
    const secs = now / 1000;
    // Only long enough to round off the notches of a mouse wheel. Any longer feels like lag.
    const k = calm ? 1 : 1 - exp(-dt * 14);
    at += (goal - at) * k;
    turn += (turnGoal - turn) * k;
    dawnAt = calm ? dawnGoal : dawnAt + clamp(dawnGoal - dawnAt, -dt / 1.5, dt / 1.5);
    if (abs(dawnAt - painted) > 1e-4) paint(ease(dawnAt));
    intro = min(1, intro + dt / 2.6);

    const names = stops();
    const i = clamp(floor(at), 0, names.length - 1);
    const f = at - i;
    const from = names[i];
    const to = names[min(i + 1, names.length - 1)];
    const A = SHOTS[from];
    const B = SHOTS[to];
    const portrait = clamp((1.5 - camera.aspect) / 0.9);
    const L = (key, d = 0) => mix(A[key] ?? d, B[key] ?? d, f);
    [0, 1, 2].forEach((n) => (shot[n] = mix(A.t[n], B.t[n], f)));
    const open = 1 - (1 - intro) ** 3;
    const drift = 1 - exp(-dt * 2.1);
    pointer.sx += (pointer.x - pointer.sx) * drift;
    pointer.sy += (pointer.y - pointer.sy) * drift;
    const az = L("az") + turn * 0.13 + pointer.sx * 0.07 + (calm ? 0 : sin(secs * 0.22) * 0.025) + (1 - open) * 0.7;
    const dawnHero = ease(dawnAt) * (1 - min(1, at)); // look along the book so the wings stand against the sky
    const el = L("el") - dawnHero * 0.2 + pointer.sy * 0.035 + (1 - open) * 0.25;
    enter += (stage.enter - enter) * k;
    // Ease in, but never lag on the way back, or the clouds and candles would cover the phone.
    lit = min(stage.lit, lit + (stage.lit - lit) * k);
    const onPhone = ((22 * W) / (1.7 * stage.width)) * mix(4, 1, open);
    const inWorld = (L("w") + (1 - min(1, at)) * 5) * mix(1, L("w") > 20 ? 0.8 : 0.62, portrait);
    const wide = onPhone ** (1 - enter) * inWorld ** enter;
    // Rise over the rooftops while travelling between two stops.
    const hop = i > 0 && i < 5 ? sin(f * PI) : 0;
    const dist = (wide / (2 * Math.tan((camera.fov * PI) / 360) * camera.aspect)) * (1 - turn * 0.03) + hop * 2.6;
    const lift = el + hop * 0.22;
    // The book floats: gently at dawn and on the phone. Moving the camera keeps the shadows still.
    const bob = calm ? 0 : sin(secs * 1.1 + 0.6) * 0.14 * max(1 - enter, dawnAt);
    shot[1] -= bob;
    camera.position.set(shot[0] + sin(az) * cos(lift) * dist, shot[1] + sin(lift) * dist, shot[2] + cos(az) * cos(lift) * dist);
    camera.lookAt(shot[0], shot[1], shot[2]);
    scene.fog.near = dist + mix(14, 26, dawnAt);
    scene.fog.far = dist + mix(48, 95, dawnAt);
    const dx = mix(0.5 - stage.x / W, L("dx") * (1 - portrait), enter);
    const dy = mix(0.5 - stage.y / H, 0.07 * portrait, enter);
    camera.setViewOffset(W, H, W * dx, H * dy, W, H);

    /* party hops between stops */
    party.forEach((g, n) => {
      const h = heroAt(n, from, to, f);
      if (g.position.x !== h.x || g.position.y !== h.y || g.position.z !== h.z) shadowsStale = true;
      g.position.set(h.x, h.y, h.z);
      g.rotation.y = h.heading ?? restHeading(n, h.stop);
    });

    /* the attic opens */
    const lid = ease(clamp(at - 4.05, 0, 0.35) / 0.35) * (1 - ease(clamp(at - 5.3, 0, 0.6) / 0.6));
    if (atticRoof.position.y !== ATTIC_Y + 0.05 + lid * 7) shadowsStale = true;
    atticRoof.position.y = ATTIC_Y + 0.05 + lid * 7;
    atticRoof.rotation.y = lid * 1.4;
    atticRoof.visible = lid < 0.97;
    gridMat.opacity = lid * 0.55;

    /* the roll */
    if (rolling >= 0 && (rolling < 1 || !die.visible)) {
      shadowsStale = true;
      rolling = min(1, rolling + dt / 1.5);
      const t = rolling;
      die.position.set(...dieAt(t));
      const spin = (1 - t) ** 1.6;
      die.quaternion.setFromEuler(euler.set(spin * 9, spin * 7, spin * 11)).multiply(landed);
      die.visible = true;
    }

    /* ambience */
    if (!calm) {
      if (rain.visible) {
        for (let n = 0; n < RAIN; n++) {
          const o = n * 6;
          let y = rainPos[o + 1] - dt * 15;
          if (y < 0.3) y = 9 + (n % 10) * 0.12;
          rainPos[o + 1] = y;
          rainPos[o + 4] = y + 0.42;
        }
        rainGeo.attributes.position.needsUpdate = true;
      }
      for (let n = 0; n < MOTES; n++) {
        const o = n * 3;
        motePos[o] += sin(secs * 0.4 + n) * dt * 0.25;
        motePos[o + 1] += dt * (0.22 + (n % 5) * 0.06);
        if (motePos[o + 1] > 11) motePos[o + 1] = -2;
      }
      moteGeo.attributes.position.needsUpdate = true;
      for (let n = 0; n < sp.count; n++) {
        const x = seaBase[n * 3];
        const z = seaBase[n * 3 + 2];
        const calmEnd = min(1, 7.5 - abs(z)) ** 2; // meets the waterfall without a gap
        sp.array[n * 3 + 1] = (sin(z * 2.1 - secs * 2.2 + x) * 0.04 + sin(x * 4 + secs * 1.4) * 0.025) * calmEnd;
      }
      sp.needsUpdate = true;
      seaGeo.computeVertexNormals();
      fallTex.offset.y = secs * 0.9;
      splash(secs);
      clouds.position.x = sin(secs * 0.05) * 3;
    }
    const t = ease(dawnAt);
    moteMat.opacity = mix(0.28, 0.85, t);
    // One pair folds away before the other grows.
    const bat = 1 - ease(clamp(dawnAt * 2.5));
    const feathered = ease(clamp(dawnAt * 2.5 - 1));
    batWings.forEach((w) => (w.visible = bat > 0));
    wings.forEach((w) => ((w.visible = feathered > 0), w.scale.setScalar(feathered || 1)));
    if (bat > 0) poseBatWings(bat, calm ? 0 : sin(secs * 1.3));
    if (feathered > 0) poseWings(ease(clamp(dawnAt * 1.5 - 0.5)), calm ? 0 : sin(secs * 1.1) * 0.9);
    table.visible = lit > 0.01 && t < 0.98;
    boards.material.opacity = core.opacity = lit;
    for (const name of Object.keys(props)) props[name].color.copy(materials[name].color).multiplyScalar(lit);
    clouds.visible = rays.visible = lit > 0.01 && t > 0.02;
    clouds.position.y = mix(-34, 0, ease(t) * ease(lit)) - bob;
    rayMat.opacity = 0.2 * t * lit;
    for (const fl of flames) {
      const flick = calm ? 1 : 0.86 + 0.1 * sin(secs * 9 + fl.phase) + 0.08 * sin(secs * 23 + fl.phase * 3);
      const on = fl.onTable ? lit * (1 - t) : 1;
      fl.mat.opacity = flick * mix(0.85, 0.3, t) * on;
      if (fl.light) fl.light.intensity = fl.power * flick * mix(1, 0.12, t) * on;
    }
    renderer.shadowMap.needsUpdate = shadowsStale;
    shadowsStale = false;
    renderer.render(scene, camera);
  }

  // Draw something with every material once, at a tiny size, before showing anything. Otherwise its
  // shader is prepared the first time it comes into view, in the middle of a scroll.
  async function warmUp() {
    const parts = [];
    scene.traverse((o) => o.material && parts.push(o));
    const groups = scene.children.filter((o) => !o.isLight);
    const before = [...new Set([...groups, ...parts])].map((o) => [o, o.visible, o.frustumCulled]);
    // Unlike setTimeout, a message lets the page respond without a 4 ms wait each time.
    const { port1, port2 } = new MessageChannel();
    const pause = () => new Promise((done) => ((port1.onmessage = done), port2.postMessage(0)));

    try {
      [false, true].forEach((d) => renderer.initTexture(dieMap(d)));
      dieMat.map = dieMap(false);
      before.forEach(([o]) => ((o.visible = true), (o.frustumCulled = false)));
      await renderer.compileAsync(scene, camera);
      renderer.setSize(32, 32, false);
      renderer.shadowMap.needsUpdate = true;
      renderer.render(scene, camera);
      await pause();
      parts.forEach((o) => (o.visible = false));
      for (const part of new Map(parts.map((o) => [o.material, o])).values()) {
        part.visible = true;
        renderer.render(scene, camera);
        part.visible = false;
        await pause();
      }
      before.forEach(([o, visible, culled]) => ((o.visible = visible), (o.frustumCulled = culled)));

      // Time the town at full size. On the phone it is small and cheap, so a slow laptop would
      // otherwise only be found out when the town fills the screen, in the middle of the scroll.
      const gl = renderer.getContext();
      let cost = Infinity;
      for (let i = 0; i < 4 && typeof gl.fenceSync === "function" && !gl.isContextLost(); i++) {
        const start = performance.now();
        at = enter = lit = 1;
        frame(start, 0);
        const drawn = gl.fenceSync(gl.SYNC_GPU_COMMANDS_COMPLETE, 0);
        gl.flush();
        if (drawn) {
          const deadline = start + 250;
          let status;
          do {
            status = gl.clientWaitSync(drawn, 0, 0);
            if (status === gl.WAIT_FAILED || gl.isContextLost() || performance.now() > deadline) break;
            await pause();
          } while (status === gl.TIMEOUT_EXPIRED);
          gl.deleteSync(drawn);
        }
        cost = min(cost, performance.now() - start);
      }
      detail = Number.isFinite(cost) ? clamp(Math.sqrt(11 / cost), 0.5, 1) : 1;
      at = goal;
      enter = stage.enter;
      lit = stage.lit;
      shadowsStale = true;
      if (!stopped) rafId = requestAnimationFrame(loop);
    } finally {
      port1.close();
    }
  }

  let last = 0;
  const gaps = [];
  let rafId = 0;
  let stopped = false;
  function loop(now) {
    if (stopped) return;
    rafId = requestAnimationFrame(loop);
    if (document.hidden || (quiet && now - last < 60)) return;
    const gap = now - last;
    last = now;
    frame(now, min(0.05, gap / 1000));
    // Most of the last frames came late: draw fewer pixels, as many as should fit in 60 frames a second.
    if (quiet || gap > 250) return;
    if (gaps.push(gap) < 16) return;
    const typical = gaps.sort((a, b) => a - b)[8];
    if (typical > 20) detail = max(0.5, detail * max(0.7, Math.sqrt(15 / typical)));
    gaps.length = 0;
  }
  function onPointerMove(e) {
    if (calm) return;
    pointer.x = (e.clientX / window.innerWidth) * 2 - 1;
    pointer.y = (e.clientY / window.innerHeight) * 2 - 1;
  }
  window.addEventListener("pointermove", onPointerMove, { passive: true });
  function onContextLost(ev) {
    ev.preventDefault();
    document.documentElement.classList.add("no-world");
  }
  function onContextRestored() {
    document.documentElement.classList.remove("no-world");
    shadowsStale = true;
  }
  canvas.addEventListener("webglcontextlost", onContextLost);
  canvas.addEventListener("webglcontextrestored", onContextRestored);
  return {
    ready: warmUp(),
    stage: (next) => {
      Object.assign(stage, next);
      if (!staged) {
        enter = stage.enter;
        lit = stage.lit;
        staged = true;
      }
    },
    quiet: (q) => { quiet = q; },
    go: (p, t) => { goal = p; turnGoal = t; },
    branch: (b) => { branch = b; },
    theme: (dawnTheme, instant) => {
      dawnGoal = dawnTheme ? 1 : 0;
      if (instant) dawnAt = dawnGoal;
    },
    roll: () => { rolling = calm ? 1 : 0; },
    unroll: () => { rolling = -1; die.visible = false; shadowsStale = true; },
    setCalm: (c) => {
      calm = c;
      rain.visible = !c && dawnAt < 0.98;
      motes.visible = !c;
    },
    stop: () => {
      stopped = true;
      cancelAnimationFrame(rafId);
      window.removeEventListener("pointermove", onPointerMove);
      canvas.removeEventListener("webglcontextlost", onContextLost);
      canvas.removeEventListener("webglcontextrestored", onContextRestored);
      renderer.dispose();
    },
  };
}
