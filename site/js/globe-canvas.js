/* ==========================================================================
   Monarr Hero Orbital Swarm Telemetry Engine (60fps Canvas, Theme & Motion Aware)
   Inspired by Monarr's Zero-IP WebGL2 Cartography Engine (globe.js)
   ========================================================================== */
(() => {
  'use strict';

  const DEG = Math.PI / 180;

  // Compact simplified continental & major island rings [lat, lon] for crisp 3D cartography
  const LAND_RINGS = [
    // North America
    [
      [70, -162], [71, -135], [69, -110], [66, -85], [60, -65], [52, -56],
      [45, -62], [41, -70], [35, -75], [25, -80], [29, -84], [29, -95],
      [21, -97], [21, -87], [15, -84], [9, -79], [8, -83], [14, -92],
      [19, -104], [24, -108], [32, -117], [38, -123], [48, -125], [56, -135],
      [60, -148], [55, -162], [62, -166], [70, -162],
    ],
    // Greenland
    [
      [82, -32], [77, -18], [68, -28], [60, -44], [66, -53], [76, -68], [81, -55], [82, -32],
    ],
    // South America
    [
      [11, -75], [10, -62], [5, -52], [-1, -49], [-6, -35], [-15, -39],
      [-23, -43], [-34, -53], [-41, -63], [-54, -68], [-53, -74], [-42, -74],
      [-30, -71], [-18, -70], [-5, -81], [4, -77], [11, -75],
    ],
    // Europe + Scandinavia
    [
      [36, -9], [43, -9], [44, -2], [48, -5], [51, 2], [54, 8], [57, 9],
      [55, 13], [59, 18], [65, 22], [70, 28], [68, 42], [60, 30], [55, 20],
      [54, 14], [47, 17], [45, 14], [40, 18], [38, 16], [42, 12], [44, 9],
      [43, 5], [40, 0], [36, -6], [36, -9],
    ],
    // Great Britain & Ireland
    [
      [50, -5], [52, -4], [55, -5], [58, -5], [58, -2], [55, -1], [52, 2], [51, 1], [50, -5],
    ],
    // Africa
    [
      [36, -6], [37, 10], [32, 15], [31, 32], [22, 37], [12, 44], [11, 51],
      [2, 45], [-8, 39], [-18, 36], [-26, 33], [-34, 26], [-34, 18], [-22, 14],
      [-12, 13], [-2, 9], [4, 9], [5, -4], [8, -13], [16, -17], [24, -16],
      [32, -9], [36, -6],
    ],
    // Asia (Mainland + India + SE Asia)
    [
      [68, 42], [72, 72], [75, 105], [72, 140], [66, 175], [60, 165], [53, 141],
      [43, 132], [38, 127], [39, 121], [31, 122], [23, 117], [20, 107],
      [12, 109], [8, 105], [13, 101], [2, 103], [7, 99], [16, 97], [22, 91],
      [16, 81], [8, 77], [19, 73], [24, 67], [25, 57], [29, 48], [22, 59],
      [13, 45], [29, 34], [36, 36], [41, 29], [42, 41], [47, 39], [55, 45],
      [62, 45], [68, 42],
    ],
    // Japan
    [
      [32, 130], [35, 136], [38, 141], [44, 145], [43, 141], [38, 139], [34, 131], [32, 130],
    ],
    // Indonesia / Sumatra / Java / Borneo
    [
      [5, 95], [-6, 106], [-8, 115], [-6, 114], [0, 104], [5, 95],
    ],
    [
      [6, 116], [1, 118], [-3, 116], [-3, 111], [2, 110], [6, 116],
    ],
    // Australia
    [
      [-12, 131], [-12, 136], [-15, 136], [-12, 142], [-20, 149], [-28, 154],
      [-37, 150], [-38, 141], [-34, 135], [-32, 128], [-35, 116], [-26, 113],
      [-19, 121], [-14, 127], [-12, 131],
    ],
    // New Zealand
    [
      [-35, 173], [-38, 178], [-46, 168], [-42, 171], [-35, 173],
    ],
  ];

  // Zero-IP regional swarm & indexer topology points
  const NODES = [
    { id: 'home', label: 'Core Node', lat: 40.71, lon: -74.01, kind: 'home' },
    { id: 'ams', label: 'AMS · Cross-Seed', lat: 52.37, lon: 4.9, kind: 'inbound' },
    { id: 'fra', label: 'FRA · Indexer Hub', lat: 50.11, lon: 8.68, kind: 'mcp' },
    { id: 'lon', label: 'LON · Guardian', lat: 51.51, lon: -0.13, kind: 'have' },
    { id: 'sea', label: 'SEA · Usenet', lat: 47.61, lon: -122.33, kind: 'outbound' },
    { id: 'yyz', label: 'YYZ · Racer', lat: 43.65, lon: -79.38, kind: 'inbound' },
    { id: 'tyo', label: 'TYO · Mirror', lat: 35.68, lon: 139.77, kind: 'mcp' },
    { id: 'sin', label: 'SIN · Relay', lat: 1.35, lon: 103.82, kind: 'outbound' },
    { id: 'syd', label: 'SYD · Edge', lat: -33.87, lon: 151.21, kind: 'have' },
    { id: 'sao', label: 'GRU · Mesh', lat: -23.55, lon: -46.63, kind: 'inbound' },
  ];

  const ARCS = [
    { from: 0, to: 1, kind: 'inbound', speed: 0.24, phase: 0.1 },
    { from: 0, to: 2, kind: 'mcp', speed: 0.21, phase: 0.42 },
    { from: 0, to: 4, kind: 'outbound', speed: 0.26, phase: 0.72 },
    { from: 1, to: 3, kind: 'have', speed: 0.31, phase: 0.2 },
    { from: 2, to: 6, kind: 'mcp', speed: 0.18, phase: 0.55 },
    { from: 1, to: 7, kind: 'outbound', speed: 0.19, phase: 0.85 },
    { from: 4, to: 6, kind: 'inbound', speed: 0.22, phase: 0.33 },
    { from: 6, to: 8, kind: 'have', speed: 0.25, phase: 0.61 },
    { from: 0, to: 5, kind: 'inbound', speed: 0.34, phase: 0.05 },
    { from: 0, to: 9, kind: 'outbound', speed: 0.23, phase: 0.48 },
    { from: 3, to: 2, kind: 'mcp', speed: 0.29, phase: 0.9 },
  ];

  const Geo = {
    clamp(v, lo, hi) {
      return v < lo ? lo : v > hi ? hi : v;
    },
    latLonToVec(latDeg, lonDeg) {
      const phi = latDeg * DEG;
      const lam = lonDeg * DEG;
      const cp = Math.cos(phi);
      return [cp * Math.cos(lam), Math.sin(phi), -cp * Math.sin(lam)];
    },
    dot(a, b) {
      return a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    },
    norm(v) {
      const l = Math.hypot(v[0], v[1], v[2]) || 1;
      return [v[0] / l, v[1] / l, v[2] / l];
    },
    rotateYawPitch(v, yaw, pitch) {
      const cy = Math.cos(yaw);
      const sy = Math.sin(yaw);
      const cp = Math.cos(pitch);
      const sp = Math.sin(pitch);

      // Yaw around Y
      const x1 = v[0] * cy + v[2] * sy;
      const y1 = v[1];
      const z1 = -v[0] * sy + v[2] * cy;

      // Pitch around X
      const x2 = x1;
      const y2 = y1 * cp - z1 * sp;
      const z2 = y1 * sp + z1 * cp;
      return [x2, y2, z2];
    },
    slerpArc(u0, u1, t, alt) {
      const d = this.clamp(this.dot(u0, u1), -1, 1);
      let dir;
      if (d > 0.9999) {
        dir = this.norm([
          u0[0] + (u1[0] - u0[0]) * t,
          u0[1] + (u1[1] - u0[1]) * t,
          u0[2] + (u1[2] - u0[2]) * t,
        ]);
      } else {
        const theta = Math.acos(d);
        const s = Math.sin(theta) || 1;
        const w0 = Math.sin((1 - t) * theta) / s;
        const w1 = Math.sin(t * theta) / s;
        dir = [
          u0[0] * w0 + u1[0] * w1,
          u0[1] * w0 + u1[1] * w1,
          u0[2] * w0 + u1[2] * w1,
        ];
      }
      const r = 1.004 + alt * Math.sin(Math.PI * t);
      return [dir[0] * r, dir[1] * r, dir[2] * r];
    },
    arcHeight(u0, u1) {
      const theta = Math.acos(this.clamp(this.dot(u0, u1), -1, 1));
      return this.clamp(0.06 + 0.26 * Math.pow(theta / Math.PI, 0.8), 0.06, 0.32);
    },
  };

  function getPalette() {
    const light = document.documentElement.dataset.theme === 'light';
    if (light) {
      return {
        light: true,
        haloInner: 'rgba(2, 132, 199, 0.14)',
        haloOuter: 'rgba(2, 132, 199, 0)',
        sphereTop: '#e8f1fa',
        sphereMid: '#dce8f5',
        sphereEdge: '#c8d9ec',
        rimStroke: 'rgba(0, 112, 168, 0.45)',
        graticule: 'rgba(71, 85, 105, 0.14)',
        landFill: 'rgba(248, 251, 255, 0.88)',
        landStroke: 'rgba(15, 118, 178, 0.42)',
        orbitStroke: 'rgba(2, 132, 199, 0.22)',
        satDot: '#0369a1',
        satBeam: 'rgba(2, 132, 199, 0.34)',
        home: '#0f172a',
        homeGlow: 'rgba(15, 23, 42, 0.18)',
        inbound: '#0284c7',
        outbound: '#d97706',
        mcp: '#7c3aed',
        have: '#0d9488',
        labelText: 'rgba(15, 23, 42, 0.82)',
      };
    }
    return {
      light: false,
      haloInner: 'rgba(50, 197, 244, 0.18)',
      haloOuter: 'rgba(8, 12, 20, 0)',
      sphereTop: '#16243a',
      sphereMid: '#0e1726',
      sphereEdge: '#080e18',
      rimStroke: 'rgba(56, 189, 248, 0.45)',
      graticule: 'rgba(120, 165, 215, 0.14)',
      landFill: 'rgba(34, 54, 82, 0.78)',
      landStroke: 'rgba(72, 175, 235, 0.42)',
      orbitStroke: 'rgba(125, 211, 252, 0.2)',
      satDot: '#e0f2fe',
      satBeam: 'rgba(125, 211, 252, 0.36)',
      home: '#f8fafc',
      homeGlow: 'rgba(56, 189, 248, 0.35)',
      inbound: '#38bdf8',
      outbound: '#f59e0b',
      mcp: '#a78bfa',
      have: '#2dd4bf',
      labelText: 'rgba(226, 232, 240, 0.82)',
    };
  }

  function initHeroGlobe() {
    const canvas = document.getElementById('hero-globe-canvas');
    if (!(canvas instanceof HTMLCanvasElement)) return;
    const ctx = canvas.getContext('2d');
    if (!ctx) return;

    const landVectors = LAND_RINGS.map((ring) =>
      ring.map((pt) => Geo.latLonToVec(pt[0], pt[1]))
    );
    const nodeVectors = NODES.map((n) => Geo.latLonToVec(n.lat, n.lon));
    const arcHeights = ARCS.map((a) => Geo.arcHeight(nodeVectors[a.from], nodeVectors[a.to]));

    let width = 480;
    let height = 480;
    let dpr = 1;
    let yaw = 0.85; // Center North Atlantic, Americas & Western Europe nicely on first frame
    let pitch = 0.34;
    let velYaw = 0;
    let velPitch = 0;
    let dragging = false;
    let lastX = 0;
    let lastY = 0;
    let rafId = 0;
    let isVisible = true;
    let animTime = 4.2; // Start at an active arc-pulse offset
    let lastTs = 0;

    const motionMq =
      typeof window.matchMedia === 'function'
        ? window.matchMedia('(prefers-reduced-motion: reduce)')
        : null;
    let reducedMotion = motionMq ? motionMq.matches : false;

    function resizeCanvas() {
      const rect = canvas.getBoundingClientRect();
      if (rect.width <= 0 || rect.height <= 0) return;
      dpr = Math.min(window.devicePixelRatio || 1, 2);
      width = rect.width;
      height = rect.height;
      canvas.width = Math.round(width * dpr);
      canvas.height = Math.round(height * dpr);
      drawFrame(animTime);
    }

    function project(v, cx, cy, r) {
      const rot = Geo.rotateYawPitch(v, yaw, pitch);
      return {
        x: cx + rot[0] * r,
        y: cy - rot[1] * r,
        z: rot[2],
      };
    }

    function drawVisibleCurve(points, cx, cy, r) {
      let drawing = false;
      let prev = null;
      ctx.beginPath();
      for (let i = 0; i < points.length; i++) {
        const p = project(points[i], cx, cy, r);
        if (p.z >= 0) {
          if (!drawing && prev && prev.z < 0) {
            const frac = -prev.z / (p.z - prev.z || 1);
            const hx = prev.x + (p.x - prev.x) * frac;
            const hy = prev.y + (p.y - prev.y) * frac;
            ctx.moveTo(hx, hy);
            ctx.lineTo(p.x, p.y);
          } else if (!drawing) {
            ctx.moveTo(p.x, p.y);
          } else {
            ctx.lineTo(p.x, p.y);
          }
          drawing = true;
        } else if (drawing && prev && prev.z >= 0) {
          const frac = prev.z / (prev.z - p.z || 1);
          const hx = prev.x + (p.x - prev.x) * frac;
          const hy = prev.y + (p.y - prev.y) * frac;
          ctx.lineTo(hx, hy);
          drawing = false;
        } else {
          drawing = false;
        }
        prev = p;
      }
      ctx.stroke();
    }

    function drawLandPolygons(pal, cx, cy, r) {
      ctx.save();
      ctx.beginPath();
      ctx.arc(cx, cy, r - 0.5, 0, Math.PI * 2);
      ctx.clip();

      ctx.fillStyle = pal.landFill;
      ctx.strokeStyle = pal.landStroke;
      ctx.lineWidth = 1;

      for (let i = 0; i < landVectors.length; i++) {
        const ring = landVectors[i];
        const rotPts = ring.map((v) => Geo.rotateYawPitch(v, yaw, pitch));
        const clipped = [];

        // Sutherland-Hodgman clip polygon cleanly against visible hemisphere plane z >= 0
        for (let k = 0; k < rotPts.length; k++) {
          const cur = rotPts[k];
          const prev = rotPts[(k - 1 + rotPts.length) % rotPts.length];
          const curIn = cur[2] >= 0;
          const prevIn = prev[2] >= 0;

          if (curIn !== prevIn) {
            const t = prev[2] / (prev[2] - cur[2] || 1);
            const ix = prev[0] + (cur[0] - prev[0]) * t;
            const iy = prev[1] + (cur[1] - prev[1]) * t;
            const len = Math.hypot(ix, iy) || 1;
            clipped.push([ix / len, iy / len, 0]);
          }
          if (curIn) {
            clipped.push(cur);
          }
        }

        if (clipped.length < 3) continue;

        ctx.beginPath();
        for (let k = 0; k < clipped.length; k++) {
          const px = cx + clipped[k][0] * r;
          const py = cy - clipped[k][1] * r;
          if (k === 0) ctx.moveTo(px, py);
          else ctx.lineTo(px, py);
        }
        ctx.closePath();
        ctx.fill();
        ctx.stroke();
      }

      ctx.restore();
    }

    function drawGraticule(pal, cx, cy, r) {
      ctx.save();
      ctx.strokeStyle = pal.graticule;
      ctx.lineWidth = 0.8;

      for (let lat = -60; lat <= 60; lat += 30) {
        const pts = [];
        for (let lon = -180; lon <= 180; lon += 6) {
          pts.push(Geo.latLonToVec(lat, lon));
        }
        drawVisibleCurve(pts, cx, cy, r);
      }

      for (let lon = -180; lon < 180; lon += 30) {
        const pts = [];
        for (let lat = -84; lat <= 84; lat += 6) {
          pts.push(Geo.latLonToVec(lat, lon));
        }
        drawVisibleCurve(pts, cx, cy, r);
      }
      ctx.restore();
    }

    function drawSatellites(pal, cx, cy, r, tSec, frontPass) {
      const inc = 53.2 * DEG;
      const sinI = Math.sin(inc);
      const cosI = Math.cos(inc);
      const orbitR = 1.13;
      const planes = 2;
      const perPlane = 6;
      const spin = tSec * 0.16;

      for (let p = 0; p < planes; p++) {
        const raan = p * (Math.PI * 0.55) + 0.35;
        const cosO = Math.cos(raan);
        const sinO = Math.sin(raan);

        if (!frontPass) {
          // Draw faint back + full orbital track in background pass
          ctx.save();
          ctx.strokeStyle = pal.orbitStroke;
          ctx.lineWidth = 1;
          ctx.setLineDash([4, 5]);
          ctx.beginPath();
          for (let step = 0; step <= 72; step++) {
            const u = (step / 72) * Math.PI * 2;
            const x0 = Math.cos(u);
            const su = Math.sin(u);
            const y0 = su * sinI;
            const z0 = su * cosI;
            const vx = (x0 * cosO - z0 * sinO) * orbitR;
            const vy = y0 * orbitR;
            const vz = (x0 * sinO + z0 * cosO) * orbitR;
            const pt = project([vx, vy, vz], cx, cy, r);
            if (step === 0) ctx.moveTo(pt.x, pt.y);
            else ctx.lineTo(pt.x, pt.y);
          }
          ctx.stroke();
          ctx.restore();
        }

        for (let s = 0; s < perPlane; s++) {
          const u = (s * Math.PI * 2) / perPlane + p * 0.5 + spin;
          const x0 = Math.cos(u);
          const su = Math.sin(u);
          const y0 = su * sinI;
          const z0 = su * cosI;
          const vx = (x0 * cosO - z0 * sinO) * orbitR;
          const vy = y0 * orbitR;
          const vz = (x0 * sinO + z0 * cosO) * orbitR;
          const pt = project([vx, vy, vz], cx, cy, r);
          const isFront = pt.z >= 0;
          if (isFront !== frontPass) continue;

          ctx.save();
          ctx.globalAlpha = isFront ? 0.92 : 0.28;
          ctx.fillStyle = pal.satDot;
          ctx.beginPath();
          ctx.arc(pt.x, pt.y, isFront ? 2.4 : 1.7, 0, Math.PI * 2);
          ctx.fill();

          if (isFront && s % 2 === 0) {
            const surfPt = project(Geo.norm([vx, vy, vz]), cx, cy, r);
            if (surfPt.z > 0.15) {
              ctx.strokeStyle = pal.satBeam;
              ctx.lineWidth = 0.85;
              ctx.beginPath();
              ctx.moveTo(pt.x, pt.y);
              ctx.lineTo(surfPt.x, surfPt.y);
              ctx.stroke();
            }
          }
          ctx.restore();
        }
      }
    }

    function drawArcsAndNodes(pal, cx, cy, r, tSec) {
      const colorFor = (kind) => pal[kind] || pal.inbound;

      // Geodesic swarm arcs + moving telemetry pulses
      for (let i = 0; i < ARCS.length; i++) {
        const arc = ARCS[i];
        const u0 = nodeVectors[arc.from];
        const u1 = nodeVectors[arc.to];
        const alt = arcHeights[i];
        const col = colorFor(arc.kind);

        const samples = 36;
        const pts = [];
        for (let k = 0; k <= samples; k++) {
          const t = k / samples;
          pts.push(Geo.slerpArc(u0, u1, t, alt));
        }

        ctx.save();
        ctx.strokeStyle = col;
        ctx.globalAlpha = pal.light ? 0.52 : 0.48;
        ctx.lineWidth = 1.4;
        drawVisibleCurve(pts, cx, cy, r);

        // Moving packet pulse along visible portion of arc
        const headT = (tSec * arc.speed + arc.phase) % 1;
        const tailLen = 0.16;
        const segSteps = 10;
        const pulsePts = [];
        for (let s = 0; s <= segSteps; s++) {
          const t = Math.max(0, headT - tailLen + (tailLen * s) / segSteps);
          pulsePts.push(Geo.slerpArc(u0, u1, t, alt));
        }
        ctx.globalAlpha = 0.95;
        ctx.lineWidth = 2.4;
        drawVisibleCurve(pulsePts, cx, cy, r);

        const headVec = Geo.slerpArc(u0, u1, headT, alt);
        const headPt = project(headVec, cx, cy, r);
        if (headPt.z >= 0) {
          ctx.fillStyle = col;
          ctx.beginPath();
          ctx.arc(headPt.x, headPt.y, 3.1, 0, Math.PI * 2);
          ctx.fill();
        }
        ctx.restore();
      }

      // Swarm & indexer nodes with screen-space label collision avoidance
      const placedLabels = [];
      ctx.font = '600 10px ui-monospace, SFMono-Regular, Menlo, Consolas, monospace';

      for (let i = 0; i < NODES.length; i++) {
        const node = NODES[i];
        const pt = project(nodeVectors[i], cx, cy, r);
        if (pt.z < -0.05) continue;

        const alpha = Geo.clamp((pt.z + 0.05) / 0.35, 0.15, 1);
        const col = colorFor(node.kind);
        ctx.save();
        ctx.globalAlpha = alpha;

        if (node.kind === 'home') {
          const pulse = reducedMotion ? 10 : 7 + 5 * ((tSec * 0.8) % 1);
          ctx.strokeStyle = pal.inbound;
          ctx.globalAlpha = alpha * (reducedMotion ? 0.5 : 1 - ((tSec * 0.8) % 1));
          ctx.lineWidth = 1.5;
          ctx.beginPath();
          ctx.arc(pt.x, pt.y, pulse, 0, Math.PI * 2);
          ctx.stroke();

          ctx.globalAlpha = alpha;
          ctx.fillStyle = pal.homeGlow;
          ctx.beginPath();
          ctx.arc(pt.x, pt.y, 7, 0, Math.PI * 2);
          ctx.fill();

          ctx.fillStyle = pal.home;
          ctx.beginPath();
          ctx.arc(pt.x, pt.y, 3.6, 0, Math.PI * 2);
          ctx.fill();

          placedLabels.push({ x1: pt.x - 10, y1: pt.y - 10, x2: pt.x + 10, y2: pt.y + 10 });
        } else {
          ctx.fillStyle = col;
          ctx.beginPath();
          ctx.arc(pt.x, pt.y, 3.0, 0, Math.PI * 2);
          ctx.fill();

          if (pt.z > 0.28) {
            const labelW = ctx.measureText(node.label).width;
            const lx1 = pt.x + 8;
            const ly1 = pt.y - 7;
            const lx2 = lx1 + labelW + 4;
            const ly2 = pt.y + 7;
            const collides = placedLabels.some(
              (b) => !(lx2 < b.x1 || lx1 > b.x2 || ly2 < b.y1 || ly1 > b.y2)
            );
            if (!collides) {
              placedLabels.push({ x1: lx1, y1: ly1, x2: lx2, y2: ly2 });
              ctx.fillStyle = pal.labelText;
              ctx.textBaseline = 'middle';
              ctx.fillText(node.label, lx1, pt.y);
            }
          }
        }
        ctx.restore();
      }
    }

    function drawFrame(tSec) {
      const pal = getPalette();
      ctx.save();
      ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
      ctx.clearRect(0, 0, width, height);

      const cx = width * 0.5;
      const cy = height * 0.5;
      const r = Math.max(80, Math.min(width, height) * 0.375);

      // Outer atmospheric halo
      const halo = ctx.createRadialGradient(cx, cy, r * 0.72, cx, cy, r * 1.42);
      halo.addColorStop(0, pal.haloInner);
      halo.addColorStop(1, pal.haloOuter);
      ctx.fillStyle = halo;
      ctx.beginPath();
      ctx.arc(cx, cy, r * 1.42, 0, Math.PI * 2);
      ctx.fill();

      // Back orbital track & behind-globe satellites
      drawSatellites(pal, cx, cy, r, tSec, false);

      // Globe body
      const sphereGrad = ctx.createRadialGradient(
        cx - r * 0.34,
        cy - r * 0.36,
        r * 0.1,
        cx,
        cy,
        r * 1.05
      );
      sphereGrad.addColorStop(0, pal.sphereTop);
      sphereGrad.addColorStop(0.58, pal.sphereMid);
      sphereGrad.addColorStop(1, pal.sphereEdge);
      ctx.fillStyle = sphereGrad;
      ctx.beginPath();
      ctx.arc(cx, cy, r, 0, Math.PI * 2);
      ctx.fill();

      // Graticule + continental coastlines
      drawGraticule(pal, cx, cy, r);
      drawLandPolygons(pal, cx, cy, r);

      // Atmospheric rim stroke
      ctx.strokeStyle = pal.rimStroke;
      ctx.lineWidth = 1.4;
      ctx.beginPath();
      ctx.arc(cx, cy, r, 0, Math.PI * 2);
      ctx.stroke();

      // Geodesic arcs, nodes, and front satellites
      drawArcsAndNodes(pal, cx, cy, r, tSec);
      drawSatellites(pal, cx, cy, r, tSec, true);

      ctx.restore();
    }

    function step(ts) {
      if (!lastTs) lastTs = ts;
      const dt = Math.min(0.05, Math.max(0.001, (ts - lastTs) / 1000));
      lastTs = ts;

      if (!dragging) {
        yaw += velYaw;
        pitch = Geo.clamp(pitch + velPitch, -0.85, 0.85);
        velYaw *= 0.92;
        velPitch *= 0.92;
        if (!reducedMotion) {
          yaw += dt * 0.11;
        }
      }

      if (!reducedMotion) {
        animTime += dt;
      }

      drawFrame(animTime);

      if (!reducedMotion && isVisible && document.visibilityState !== 'hidden') {
        rafId = window.requestAnimationFrame(step);
      } else {
        rafId = 0;
      }
    }

    function startLoop() {
      if (reducedMotion || !isVisible || document.visibilityState === 'hidden') {
        drawFrame(animTime);
        return;
      }
      if (!rafId) {
        lastTs = 0;
        rafId = window.requestAnimationFrame(step);
      }
    }

    function stopLoop() {
      if (rafId) {
        window.cancelAnimationFrame(rafId);
        rafId = 0;
      }
    }

    // Pointer interaction for direct globe inspection
    canvas.addEventListener('pointerdown', (e) => {
      dragging = true;
      lastX = e.clientX;
      lastY = e.clientY;
      velYaw = 0;
      velPitch = 0;
      canvas.setPointerCapture(e.pointerId);
    });

    canvas.addEventListener('pointermove', (e) => {
      if (!dragging) return;
      const dx = e.clientX - lastX;
      const dy = e.clientY - lastY;
      lastX = e.clientX;
      lastY = e.clientY;
      velYaw = dx * 0.0065;
      velPitch = -dy * 0.0055;
      yaw += velYaw;
      pitch = Geo.clamp(pitch + velPitch, -0.85, 0.85);
      if (reducedMotion) {
        drawFrame(animTime);
      }
    });

    function endDrag(e) {
      if (!dragging) return;
      dragging = false;
      if (e && e.pointerId !== undefined && canvas.hasPointerCapture(e.pointerId)) {
        canvas.releasePointerCapture(e.pointerId);
      }
    }

    canvas.addEventListener('pointerup', endDrag);
    canvas.addEventListener('pointercancel', endDrag);

    // Theme reactivity (catches both bubbling documentElement events and direct window dispatches)
    const onThemeChange = () => drawFrame(animTime);
    window.addEventListener('monarr:themechange', onThemeChange);

    // Visibility & Resize lifecycle
    document.addEventListener('visibilitychange', () => {
      if (document.visibilityState === 'hidden') stopLoop();
      else startLoop();
    });

    if (typeof IntersectionObserver === 'function') {
      const obs = new IntersectionObserver(
        (entries) => {
          isVisible = entries.some((entry) => entry.isIntersecting);
          if (isVisible) startLoop();
          else stopLoop();
        },
        { threshold: 0.05 }
      );
      obs.observe(canvas);
    }

    if (motionMq) {
      const onMotionChange = (e) => {
        reducedMotion = e.matches;
        if (reducedMotion) {
          stopLoop();
          drawFrame(animTime);
        } else {
          startLoop();
        }
      };
      if (typeof motionMq.addEventListener === 'function') {
        motionMq.addEventListener('change', onMotionChange);
      } else if (typeof motionMq.addListener === 'function') {
        motionMq.addListener(onMotionChange);
      }
    }

    if (typeof ResizeObserver === 'function') {
      const ro = new ResizeObserver(() => resizeCanvas());
      ro.observe(canvas);
    } else {
      window.addEventListener('resize', resizeCanvas);
    }

    resizeCanvas();
    startLoop();
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', initHeroGlobe, { once: true });
  } else {
    initHeroGlobe();
  }
})();
