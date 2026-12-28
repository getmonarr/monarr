// Monarr Swarm Globe — Zero-IP WebGL2 Cartography + Equal Earth 2D + History Time-Lapse Engine
(() => {
  'use strict';

  const $id = (id) => document.getElementById(id);
  const $txt = (id, t) => { const e = $id(id); if (e) e.textContent = t; };
  const $tog = (id, c, v) => { const e = $id(id); if (e) e.classList.toggle(c, Boolean(v)); };
  const $el = (tag, cls, txt) => {
    const n = document.createElement(tag);
    if (cls) n.className = cls;
    if (txt != null) n.textContent = txt;
    return n;
  };
  const $on = (e, ev, fn, o) => e?.addEventListener(ev, fn, o);
  const getDpr = () => Math.min(window.devicePixelRatio || 1, 2);
  const SANS = 'ui-sans-serif,system-ui,-apple-system,sans-serif';
  const DEG = Math.PI / 180;
  const RAD = 180 / Math.PI;
  const MAX_ARCS = 250;
  const GOLDEN_ANGLE = 137.50776405003785 * DEG;
  const REPLAY_MAX_FRAMES = 120; // 60s @ 500ms

  const gstep = (o, a = 0, b = 0, c = 0, d = 0, e = 0, f = 0, g = 0, h = 0, k = 0) => geometry.geo_step(o, a, b, c, d, e, f, g, h, k);

  // Static gazetteer tables, geodesy helpers, orbital shell and backoff policy live in lazy monarr-globe WASM.

  // ---- Pure Geodesy & Quaternion Math ----
  const GM = {
    clamp(v, lo, hi) {
      return v < lo ? lo : v > hi ? hi : v;
    },
    _wrapLon(lonDeg) {
      return ((((lonDeg + 180) % 360) + 360) % 360) - 180;
    },
    _latLonToVec(latDeg, lonDeg) {
      const phi = latDeg * DEG;
      const lam = lonDeg * DEG;
      const cp = Math.cos(phi);
      return [cp * Math.cos(lam), Math.sin(phi), -cp * Math.sin(lam)];
    },
    _vecToLatLon(x, y, z) {
      const r = Math.hypot(x, y, z) || 1;
      const lat = Math.asin(this.clamp(y / r, -1, 1)) * RAD;
      const lon = Math.atan2(-z, x) * RAD;
      return { lat, lon };
    },
    dot(a, b) {
      return a[0] * b[0] + a[1] * b[1] + a[2] * b[2];
    },
    cross(a, b) {
      return [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
      ];
    },
    norm(v) {
      const len = Math.hypot(v[0], v[1], v[2]) || 1;
      return [v[0] / len, v[1] / len, v[2] / len];
    },
    _quatNorm(q) {
      const l = Math.hypot(q[0], q[1], q[2], q[3]) || 1;
      return [q[0] / l, q[1] / l, q[2] / l, q[3] / l];
    },
    _quatMul(a, b) {
      return [
        a[3] * b[0] + a[0] * b[3] + a[1] * b[2] - a[2] * b[1],
        a[3] * b[1] - a[0] * b[2] + a[1] * b[3] + a[2] * b[0],
        a[3] * b[2] + a[0] * b[1] - a[1] * b[0] + a[2] * b[3],
        a[3] * b[3] - a[0] * b[0] - a[1] * b[1] - a[2] * b[2],
      ];
    },
    _quatAxisAngle(ax, ay, az, rad) {
      const half = rad * 0.5;
      const s = Math.sin(half);
      const l = Math.hypot(ax, ay, az) || 1;
      return [(ax / l) * s, (ay / l) * s, (az / l) * s, Math.cos(half)];
    },
    _quatConjugate(q) {
      return [-q[0], -q[1], -q[2], q[3]];
    },
    quatRotateVec(q, v) {
      const [qx, qy, qz, qw] = q;
      const [vx, vy, vz] = v;
      const ix = qw * vx + qy * vz - qz * vy;
      const iy = qw * vy + qz * vx - qx * vz;
      const iz = qw * vz + qx * vy - qy * vx;
      const iw = -qx * vx - qy * vy - qz * vz;
      return [
        ix * qw + iw * -qx + iy * -qz - iz * -qy,
        iy * qw + iw * -qy + iz * -qx - ix * -qz,
        iz * qw + iw * -qz + ix * -qy - iy * -qx,
      ];
    },
    _quatForTarget(latDeg, lonDeg) {
      // North-up camera orientation: brings (latDeg, lonDeg) to +Z with North (+Y) upright.
      const qYaw = this._quatAxisAngle(0, 1, 0, -(lonDeg + 90) * DEG);
      const qPitch = this._quatAxisAngle(1, 0, 0, latDeg * DEG);
      return this._quatNorm(this._quatMul(qPitch, qYaw));
    },
    _quatToMat4(q) {
      const [x, y, z, w] = q;
      const xx = x * x, yy = y * y, zz = z * z;
      const xy = x * y, xz = x * z, yz = y * z;
      const wx = w * x, wy = w * y, wz = w * z;
      return new Float32Array([
        1 - 2 * (yy + zz), 2 * (xy + wz), 2 * (xz - wy), 0,
        2 * (xy - wz), 1 - 2 * (xx + zz), 2 * (yz + wx), 0,
        2 * (xz + wy), 2 * (yz - wx), 1 - 2 * (xx + yy), 0,
        0, 0, 0, 1,
      ]);
    },
    _perspective(fovyRad, aspect, near, far) {
      const f = 1 / Math.tan(fovyRad * 0.5);
      const nf = 1 / (near - far);
      return new Float32Array([
        f / aspect, 0, 0, 0,
        0, f, 0, 0,
        0, 0, (far + near) * nf, -1,
        0, 0, 2 * far * near * nf, 0,
      ]);
    },
    _mulMat4(a, b) {
      const out = new Float32Array(16);
      for (let c = 0; c < 4; c++) {
        for (let r = 0; r < 4; r++) {
          out[c * 4 + r] =
            a[0 * 4 + r] * b[c * 4 + 0] +
            a[1 * 4 + r] * b[c * 4 + 1] +
            a[2 * 4 + r] * b[c * 4 + 2] +
            a[3 * 4 + r] * b[c * 4 + 3];
        }
      }
      return out;
    },
    _arcHeight(u0, u1) {
      return gstep(2, u0[0], u0[1], u0[2], u1[0], u1[1], u1[2])[0];
    },
    _slerpArcPoint(u0, u1, t, altScale, binormalOffset) {
      const pt = gstep(3, u0[0], u0[1], u0[2], u1[0], u1[1], u1[2], t, altScale, binormalOffset);
      return [pt[0], pt[1], pt[2]];
    },
    _subsolarDir(epochMs) {
      const dir = gstep(1, epochMs || Date.now());
      return [dir[0], dir[1], dir[2]];
    },
    _equalEarth(latDeg, lonDeg) {
      const xy = gstep(0, latDeg, lonDeg);
      return [xy[0], xy[1]];
    },
    _hashStr(s) {
      let h = 2166136261;
      for (let i = 0; i < s.length; i++) {
        h ^= s.charCodeAt(i);
        h = Math.imul(h, 16777619);
      }
      return h >>> 0;
    },
    _logScore(rateBps) {
      return gstep(6, rateBps || 0)[0];
    },
  };

  function fmtBytes(bytes) {
    if (typeof bytes !== 'number' || !Number.isFinite(bytes) || bytes <= 0) return '0 B';
    const units = ['B', 'KiB', 'MiB', 'GiB', 'TiB'];
    let i = 0;
    let v = bytes;
    while (v >= 1024 && i < units.length - 1) {
      v /= 1024;
      i++;
    }
    return (i >= 2 ? v.toFixed(1) : Math.round(v)) + ' ' + units[i];
  }

  function fmtRate(bps) {
    if (!bps || bps <= 0) return '0 B/s';
    return fmtBytes(bps) + '/s';
  }

  function backendNiceName(kind) {
    if (kind === 'qbittorrent' || kind === 'qbit') return 'qBittorrent';
    if (kind === 'transmission') return 'Transmission';
    return kind || 'Client';
  }

  const _pal = [0, 1].map((light) => ({
    light: Boolean(light),
    bg: light ? [0.89, 0.92, 0.96] : [0.025, 0.037, 0.062],
    oceanDay: light ? [0.74, 0.83, 0.92] : [0.043, 0.094, 0.165],
    oceanNight: light ? [0.62, 0.72, 0.84] : [0.022, 0.048, 0.088],
    landDay: light ? [0.94, 0.96, 0.99] : [0.165, 0.248, 0.365],
    landNight: light ? [0.82, 0.87, 0.93] : [0.105, 0.160, 0.242],
    coastCol: light ? [0.32, 0.44, 0.58] : [0.38, 0.62, 0.86],
    borderCol: light ? [0.56, 0.65, 0.76] : [0.30, 0.45, 0.63],
    _graticule: light ? [0.46, 0.56, 0.70, 0.22] : [0.22, 0.34, 0.48, 0.22],
    rim: light ? [0.08, 0.52, 0.82] : [0.22, 0.74, 0.97],
    subseaCol: light ? [0.05, 0.44, 0.58, 0.34] : [0.10, 0.56, 0.68, 0.36],
    overlandCol: light ? [0.38, 0.46, 0.56, 0.26] : [0.42, 0.54, 0.70, 0.26],
    _subseaHex2d: light ? 'rgba(14, 116, 144, 0.36)' : 'rgba(34, 180, 210, 0.34)',
    _overlandHex2d: light ? 'rgba(100, 116, 139, 0.28)' : 'rgba(125, 155, 195, 0.26)',
    _satBeamRgb: light ? [0.02, 0.58, 0.85] : [0.45, 0.88, 1.0],
    _satBeamHex2d: light ? '#0284c7' : '#7dd3fc',
    _satDotRgb: light ? [0.06, 0.24, 0.44] : [0.82, 0.94, 1.0],
    _satActiveRgb: light ? [0.01, 0.48, 0.78] : [0.95, 0.99, 1.0],
    inbound: light ? '#0284c7' : '#38bdf8',
    outbound: light ? '#d97706' : '#f59e0b',
    both: light ? '#7c3aed' : '#a78bfa',
    choked: '#64748b',
    ban: '#ef4444',
    have: light ? '#0d9488' : '#2dd4bf',
    home: light ? '#0f172a' : '#ffffff',
    inboundRgb: light ? [0.01, 0.52, 0.78] : [0.22, 0.74, 0.97],
    _outboundRgb: light ? [0.85, 0.47, 0.02] : [0.96, 0.62, 0.04],
    _bothRgb: light ? [0.49, 0.23, 0.93] : [0.65, 0.55, 0.98],
    _chokedRgb: [0.42, 0.50, 0.61],
    _homeRgb: light ? [0.06, 0.09, 0.16] : [1.0, 1.0, 1.0],
    haveRgb: light ? [0.05, 0.58, 0.53] : [0.18, 0.83, 0.75],
    banRgb: [0.94, 0.27, 0.27],
  }));
  const themePalette = () => _pal[document.documentElement.dataset.theme === 'light' ? 1 : 0];

  // Load the Rust map, route and camera module only on the globe tab.
  let geometry;
  async function loadGeometry() {
    if (geometry) return;
    const module = await import('/assets/monarr-globe.js?v=__GLOBE_JS_V__');
    await module.default({ module_or_path: '/assets/monarr-globe.wasm?v=__GLOBE_WASM_V__' });
    geometry = module;
  }

  async function mapAsset(response) {
    const limit = 512 * 1024;
    if (!response?.ok || Number(response.headers.get('Content-Length')) > limit) return null;
    const buf = await response.arrayBuffer();
    return buf.byteLength <= limit ? new Uint8Array(buf) : null;
  }

  function tuples(data, width) {
    const out = [];
    for (let i = 0; i < data.length; i += width) out.push(data.subarray(i, i + width));
    return out;
  }

  // Rust emits [group, count, ...[lat, lon, normalizedX, normalizedY]].
  function unpackLines(data, visit) {
    if (!data) return;
    let i = 0;
    while (i < data.length) {
      const kind = data[i++];
      const count = data[i++];
      visit(kind, tuples(data.subarray(i, i + 4 * count), 4));
      i += 4 * count;
    }
  }

  // ---- Starlink LEO Orbital Constellation Helper (backed by monarr-globe WASM) ----
  let _geoContinentsCache = [];
  let _geoCountriesCache = [];
  let _homePresetsCache = [];
  let _offlineCitiesCache = [];
  const _searchOffline = (q) => {
    const fold = (name) => name.normalize('NFD').replace(/[\u0300-\u036f]/g, '').toLowerCase();
    const lq = fold(q), hits = [];
    for (const [label, lat, lon] of _offlineCitiesCache) {
      if (fold(label).includes(lq) && hits.push({ label, detail: 'Major City', lat, lon }) >= 6) break;
    }
    if (hits.length < 6) {
      for (const [n, iso, lat, lon] of _geoCountriesCache) {
        if ((fold(n).includes(lq) || iso.toLowerCase() === lq) && hits.push({ label: `${n}, ${iso}`, detail: 'Country', lat, lon }) >= 8) break;
      }
    }
    return hits;
  };
  const StarlinkShell = {
    _isStarlinkNetwork(label) {
      return /\b(starlink|spacex|as14593)\b/i.test(label || '');
    },
    _computeSatellites(nowSec) {
      if (!geometry) return [];
      const flat = gstep(4, nowSec || 0);
      const sats = [];
      for (let i = 0, s = 0; i + 7 < flat.length; i += 8, s++) {
        const plane = (s / 6) | 0;
        const slot = s % 6;
        sats.push({
          id: `SL-${plane + 1}.${slot + 1}`,
          unitVec: [flat[i], flat[i + 1], flat[i + 2]],
          vec: [flat[i + 3], flat[i + 4], flat[i + 5]],
          lat: flat[i + 6],
          lon: flat[i + 7],
          synth: false,
        });
      }
      sats._now = nowSec || 0;
      return sats;
    },
    _pickOverheadSatellite(sats, targetUnitVec) {
      const p = gstep(5, (sats && sats._now) || 0, targetUnitVec[0], targetUnitVec[1], targetUnitVec[2]);
      const idx = p[0] | 0;
      const synth = idx < 0;
      return {
        id: synth ? 'SL-ZENITH' : (sats[idx]?.id || 'SL-ZENITH'),
        unitVec: [p[1], p[2], p[3]],
        vec: [p[4], p[5], p[6]],
        lat: p[7],
        lon: p[8],
        synth,
      };
    },
  };

  // Reuse GPU-ready JS views for identical peers. The Rust graph owns the
  // shortest-path tree and all geographic, distance and topology decisions.
  class FiberRouter {
    constructor(fiber) {
      this.graph = fiber.graph;
      this.ready = true;
      this._homeKey = '';
      this._routeCache = new Map();
    }

    _setHome(lat, lon) {
      const key = lat.toFixed(2) + ',' + lon.toFixed(2);
      if (key === this._homeKey) return;
      this._routeCache.clear();
      this._homeKey = this.graph.set_home(lat, lon) ? key : '';
      this._homeLat = lat;
      this._homeLon = lon;
    }

    _routeTo(peerLat, peerLon, cacheKey) {
      if (!this._homeKey) return null;
      const key = cacheKey || peerLat.toFixed(2) + ',' + peerLon.toFixed(2);
      const cached = this._routeCache.get(key);
      if (cached) return cached;
      const path = this.graph.route(peerLat, peerLon);
      if (!path) return null;
      try {
        const cables = path.cables();
        const landings = path.landings();
        const route = {
          ptsLatLon: tuples(path.coordinates(), 2),
          pts3D: tuples(path.take_vertices(), 3),
          cumLen: path.take_lengths(),
          totalLen: path.total_length,
          totalKm: path.subsea_km + path.overland_km,
          subseaKm: path.subsea_km,
          overlandKm: path.overland_km,
          cables: cables ? cables.split('\0') : [],
          landings: landings ? landings.split('\0') : [],
          _junctionVecs: tuples(path.take_junctions(), 3),
        };
        if (this._routeCache.size >= 2048) this._routeCache.clear();
        this._routeCache.set(key, route);
        return route;
      } finally {
        path.free();
      }
    }

    _buildHybridPath(route, homeVec, peerVec, homeSat, peerSat) {
      const fPts = route.pts3D, ll = route.ptsLatLon, beamSegs3D = [], fullPts3D = [], fullPtsLatLon = [];
      const surf = (v) => [v[0] * 1.006, v[1] * 1.006, v[2] * 1.006];
      const startGround = fPts.length >= 2 ? fPts[1] : fPts[0];
      const endGround = fPts.length >= 2 ? fPts[fPts.length - 2] : fPts[fPts.length - 1];
      const homeSurface = surf(homeVec), peerSurface = surf(peerVec);
      let fibStart = 0, fibEnd = fPts.length - 1;
      if (homeSat) {
        fullPts3D.push(homeSurface, homeSat.vec);
        beamSegs3D.push([homeSurface, homeSat.vec], [homeSat.vec, startGround]);
        fibStart = fPts.length >= 2 ? 1 : 0;
        fullPtsLatLon.push([this._homeLat, this._homeLon], [homeSat.lat, homeSat.lon]);
      }
      const llStart = homeSat && ll.length >= 2 ? 1 : 0;
      const llEnd = peerSat && ll.length >= 2 ? ll.length - 2 : ll.length - 1;
      for (let i = llStart; i <= llEnd; i++) fullPtsLatLon.push(ll[i]);
      if (peerSat && fPts.length >= 2) fibEnd = fPts.length - 2;
      const fiberPts3D = [];
      for (let i = fibStart; i <= fibEnd; i++) {
        fullPts3D.push(fPts[i]);
        fiberPts3D.push(fPts[i]);
      }
      if (peerSat) {
        fullPts3D.push(peerSat.vec, peerSurface);
        beamSegs3D.push([endGround, peerSat.vec], [peerSat.vec, peerSurface]);
        fullPtsLatLon.push([peerSat.lat, peerSat.lon], ll[ll.length - 1]);
      }
      const cumLen = new Float32Array(fullPts3D.length);
      let totalLen = 0;
      for (let i = 1; i < fullPts3D.length; i++) {
        const a = fullPts3D[i - 1], b = fullPts3D[i];
        totalLen += Math.hypot(b[0] - a[0], b[1] - a[1], b[2] - a[2]);
        cumLen[i] = totalLen;
      }
      return { fiberPts3D, beamSegs3D, fullPts3D, cumLen, totalLen, fullPtsLatLon };
    }

    _samplePolyline3D(pts, cum, totalLen, frac, lateralOff = 0, clampToSurface = true) {
      if (!pts || pts.length === 0) return [0, 0, 0];
      if (pts.length === 1 || totalLen <= 1e-6) return pts[0];
      const target = GM.clamp(frac, 0, 1) * totalLen;
      let lo = 0;
      let hi = cum.length - 1;
      while (lo + 1 < hi) {
        const mid = (lo + hi) >> 1;
        if (cum[mid] <= target) lo = mid;
        else hi = mid;
      }
      const l0 = cum[lo];
      const l1 = cum[hi];
      const segT = l1 > l0 ? (target - l0) / (l1 - l0) : 0;
      const a = pts[lo];
      const b = pts[hi];
      let px = a[0] + (b[0] - a[0]) * segT;
      let py = a[1] + (b[1] - a[1]) * segT;
      let pz = a[2] + (b[2] - a[2]) * segT;
      const pos = GM.norm([px, py, pz]);
      if (clampToSurface) {
        const r = 1.0065;
        px = pos[0] * r;
        py = pos[1] * r;
        pz = pos[2] * r;
      }
      if (lateralOff !== 0) {
        const tan = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
        const latVec = GM.cross(pos, tan);
        const ll = Math.hypot(latVec[0], latVec[1], latVec[2]);
        if (ll > 1e-6) {
          px += (latVec[0] / ll) * lateralOff;
          py += (latVec[1] / ll) * lateralOff;
          pz += (latVec[2] / ll) * lateralOff;
        }
      }
      return [px, py, pz];
    }

    _samplePointAtFraction(route, frac, lateralOff = 0) {
      return this._samplePolyline3D(route.pts3D, route.cumLen, route.totalLen, frac, lateralOff, true);
    }
  }

  // Build 4096x2048 equirectangular RGB mask texture from MWLD landmass rings & MWBD borders:
  // R = filled land, G = crisp coastline stroke, B = international + state borders.
  function buildEarthMaskCanvas(rings, borders) {
    const W = 4096;
    const H = 2048;
    const cvs = $el('canvas');
    cvs.width = W;
    cvs.height = H;
    const ctx = cvs.getContext('2d');
    if (!ctx || !rings?.length) return cvs;
    const toX = (lon) => ((lon + 180) / 360) * W, toY = (lat) => ((90 - lat) / 180) * H;
    ctx.fillStyle = '#000';
    ctx.fillRect(0, 0, W, H);
    ctx.save();
    ctx.globalCompositeOperation = 'lighter';
    ctx.fillStyle = '#f00';
    for (const ring of rings) {
      ctx.beginPath();
      ring.forEach((p, i) => ctx[i ? 'lineTo' : 'moveTo'](toX(p[1]), toY(p[0])));
      ctx.closePath();
      ctx.fill();
    }
    const strokeLines = (lines, color, lw) => {
      if (!lines?.length) return;
      ctx.strokeStyle = color; ctx.lineWidth = lw; ctx.lineJoin = ctx.lineCap = 'round';
      ctx.beginPath();
      for (const line of lines) {
        let px = 0;
        for (let i = 0; i < line.length; i++) {
          const x = toX(line[i][1]), y = toY(line[i][0]);
          ctx[!i || Math.abs(x - px) > W * 0.5 ? 'moveTo' : 'lineTo'](x, y);
          px = x;
        }
      }
      ctx.stroke();
    };
    strokeLines(rings, '#0f0', 2.6);
    if (borders) {
      strokeLines(borders._stateLines, 'rgba(0,0,255,.42)', 1.25);
      strokeLines(borders._intlLines, '#00f', 2);
    }
    ctx.restore();
    return cvs;
  }

  // ---- WebGL2 3D Cartographic Renderer ----
  class GlobeRendererWebGL2 {
    constructor(canvas, landRings, borders, fiber) {
      this.canvas = canvas;
      this.rings = landRings;
      this.borders = borders;
      this.fiber = fiber || null;
      this.gl = canvas.getContext('webgl2', { antialias: true, alpha: false, powerPreference: 'high-performance' });
      this.lost = false;
      this._disposed = false;
      this._fiberVertCount = 0;
      if (!this.gl) throw new Error('WebGL2 unavailable');
      this._init();
      if (this.fiber) this._setFiberData(this.fiber);
    }

    _compile(type, src) {
      const gl = this.gl;
      const sh = gl.createShader(type);
      gl.shaderSource(sh, src);
      gl.compileShader(sh);
      if (!gl.getShaderParameter(sh, gl.COMPILE_STATUS)) {
        const msg = gl.getShaderInfoLog(sh);
        gl.deleteShader(sh);
        throw new Error(msg);
      }
      return sh;
    }

    _prog(vs, fs) {
      const gl = this.gl, v = '#version 300 es\n';
      const vsh = this._compile(gl.VERTEX_SHADER, v + vs);
      const fsh = this._compile(gl.FRAGMENT_SHADER, v + 'precision highp float;' + fs);
      const p = gl.createProgram();
      gl.attachShader(p, vsh);
      gl.attachShader(p, fsh);
      gl.linkProgram(p);
      gl.detachShader(p, vsh);
      gl.detachShader(p, fsh);
      gl.deleteShader(vsh);
      gl.deleteShader(fsh);
      if (!gl.getProgramParameter(p, gl.LINK_STATUS)) {
        const msg = gl.getProgramInfoLog(p);
        gl.deleteProgram(p);
        throw new Error(msg);
      }
      return p;
    }

    destroy() {
      if (this._disposed) return;
      this._disposed = true;
      const gl = this.gl;
      if (!gl) return;
      try {
        gl.bindVertexArray(null);
        gl.bindBuffer(gl.ARRAY_BUFFER, null);
        gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, null);
        gl.bindTexture(gl.TEXTURE_2D, null);
        for (const p of [this._sphereProg, this._haloProg, this._arcProg, this._nodeProg, this._fiberProg]) {
          if (p) gl.deleteProgram(p);
        }
        for (const v of [this._sphereVao, this._arcVao, this._nodeVao, this._fiberVao]) {
          if (v) gl.deleteVertexArray(v);
        }
        for (const b of [this.sVbo, this.sEbo, this._arcVbo, this.qVbo, this._nodeInstVbo, this._fiberVbo]) {
          if (b) gl.deleteBuffer(b);
        }
        if (this.earthTex) gl.deleteTexture(this.earthTex);
        const loseExt = gl.getExtension('WEBGL_lose_context');
        if (loseExt) loseExt.loseContext();
      } catch (_) {}
    }

    restore(landRings, borders, fiber) {
      if (this._disposed) return false;
      const gl = this.gl || this.canvas.getContext('webgl2', { antialias: true, alpha: false, powerPreference: 'high-performance' });
      if (!gl || gl.isContextLost()) return false;
      this.gl = gl;
      this.rings = landRings || this.rings;
      this.borders = borders || this.borders;
      this.fiber = fiber || this.fiber;
      this._fiberVertCount = 0;
      this._init();
      if (this.fiber) this._setFiberData(this.fiber);
      this.lost = false;
      return true;
    }

    _init() {
      const gl = this.gl;

      // 1. Outward-facing (CCW) high-resolution sphere mesh (64 x 128)
      const latSteps = 64, lonSteps = 128;
      const sPos = [], sIdx = [];
      for (let i = 0; i <= latSteps; i++) {
        const lat = -90 + (180 * i) / latSteps;
        for (let j = 0; j <= lonSteps; j++) {
          const lon = -180 + (360 * j) / lonSteps;
          const v = GM._latLonToVec(lat, lon);
          sPos.push(v[0], v[1], v[2]);
        }
      }
      for (let i = 0; i < latSteps; i++) {
        for (let j = 0; j < lonSteps; j++) {
          const a = i * (lonSteps + 1) + j;
          const b = a + lonSteps + 1;
          // Outward CCW winding: (a, a+1, b) and (a+1, b+1, b)
          sIdx.push(a, a + 1, b, a + 1, b + 1, b);
        }
      }
      this._sphereIdxCount = sIdx.length;
      this._sphereVao = gl.createVertexArray();
      gl.bindVertexArray(this._sphereVao);
      const sVbo = gl.createBuffer();
      this.sVbo = sVbo;
      gl.bindBuffer(gl.ARRAY_BUFFER, sVbo);
      gl.bufferData(gl.ARRAY_BUFFER, new Float32Array(sPos), gl.STATIC_DRAW);
      gl.enableVertexAttribArray(0);
      gl.vertexAttribPointer(0, 3, gl.FLOAT, false, 0, 0);
      const sEbo = gl.createBuffer();
      this.sEbo = sEbo;
      gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, sEbo);
      gl.bufferData(gl.ELEMENT_ARRAY_BUFFER, new Uint16Array(sIdx), gl.STATIC_DRAW);

      // 2. Earth equirectangular mask texture (Land / Coast / Country Borders)
      this.earthTex = gl.createTexture();
      gl.bindTexture(gl.TEXTURE_2D, this.earthTex);
      gl.pixelStorei(gl.UNPACK_FLIP_Y_WEBGL, false);
      gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, buildEarthMaskCanvas(this.rings, this.borders));
      for (const [k, v] of [[gl.TEXTURE_WRAP_S, gl.REPEAT], [gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE], [gl.TEXTURE_MIN_FILTER, gl.LINEAR_MIPMAP_LINEAR], [gl.TEXTURE_MAG_FILTER, gl.LINEAR]]) {
        gl.texParameteri(gl.TEXTURE_2D, k, v);
      }
      gl.generateMipmap(gl.TEXTURE_2D);
      const aniso = gl.getExtension('EXT_texture_filter_anisotropic');
      if (aniso) gl.texParameterf(gl.TEXTURE_2D, aniso.TEXTURE_MAX_ANISOTROPY_EXT, Math.min(8, gl.getParameter(aniso.MAX_TEXTURE_MAX_ANISOTROPY_EXT) || 4));

      const uLocs = (prog, names) => {
        const out = {};
        for (const k of names.split(',')) out[k] = gl.getUniformLocation(prog, 'u_' + k);
        return out;
      };
      const bindAttr = (specs, stride = 0, div = 0) => {
        for (const [i, n, off] of specs) {
          gl.enableVertexAttribArray(i);
          gl.vertexAttribPointer(i, n, gl.FLOAT, false, stride, off);
          if (div) gl.vertexAttribDivisor(i, div);
        }
      };
      this._sphereProg = this._prog(
        `layout(location=0)in vec3 a_pos;uniform mat4 u_mvp,u_model;out vec3 v_local,v_world;void main(){v_local=a_pos;v_world=(u_model*vec4(a_pos,1.)).xyz;gl_Position=u_mvp*vec4(a_pos,1.);}`,
        `in vec3 v_local,v_world;uniform sampler2D u_earthTex;uniform vec3 u_sun,u_oceanDay,u_oceanNight,u_landDay,u_landNight,u_coastCol,u_borderCol,u_rim;uniform float u_useTerm,u_showBorders;uniform vec4 u_grat;out vec4 fragColor;void main(){vec3 n=normalize(v_local),wn=normalize(v_world);float lat=asin(clamp(n.y,-1.,1.)),lon=atan(-n.z,n.x);vec2 uv=vec2(fract(lon/6.28318530718+.5),clamp(.5-lat/3.14159265359,.001,.999));vec3 mask=texture(u_earthTex,uv).rgb;float land=smoothstep(.28,.65,mask.r),coast=mask.g,border=mask.b*u_showBorders,sunDot=dot(n,normalize(u_sun)),dayMix=u_useTerm>.5?smoothstep(-.22,.26,sunDot):.78;vec3 col=mix(mix(u_oceanNight,u_oceanDay,dayMix),mix(u_landNight,u_landDay,dayMix),land);col=mix(col,u_borderCol,clamp(border*land*mix(.62,.92,dayMix),0.,.9));col=mix(col,u_coastCol,clamp(coast*mix(.58,.92,dayMix),0.,.95));vec3 hv=normalize(normalize(vec3(-.35,.45,.82))+vec3(0.,0.,1.));col+=u_rim*((1.-land)*pow(max(dot(wn,hv),0.),30.)*.06);float gLat=abs(fract(lat/.52359877+.5)-.5),gLon=abs(fract(lon/.52359877+.5)-.5),fLat=max(fwidth(lat/.52359877),.002),fLon=max(fwidth(lon/.52359877),.002);col=mix(col,u_grat.rgb,max(1.-smoothstep(0.,fLat*1.35,gLat),1.-smoothstep(0.,fLon*1.35,gLon))*(1.-land)*u_grat.a);if(u_useTerm>.5)col+=u_rim*(exp(-pow(sunDot*7.5,2.))*.07);fragColor=vec4(col+u_rim*pow(1.-clamp(wn.z,0.,1.),4.4)*.3,1.);}`
      );
      this._uSphere = uLocs(this._sphereProg, 'mvp,model,earthTex,sun,useTerm,showBorders,oceanDay,oceanNight,landDay,landNight,coastCol,borderCol,rim,grat');

      this._haloProg = this._prog(
        `layout(location=0)in vec3 a_pos;uniform mat4 u_mvp,u_model;out vec3 v_world;void main(){v_world=normalize((u_model*vec4(a_pos,1.)).xyz);gl_Position=u_mvp*vec4(a_pos*1.068,1.);}`,
        `in vec3 v_world;uniform vec3 u_rim;out vec4 fragColor;void main(){fragColor=vec4(u_rim,pow(clamp(.72-v_world.z,0.,1.),3.4)*.22);}`
      );
      this._uHalo = uLocs(this._haloProg, 'mvp,model,rim');

      this._arcProg = this._prog(
        `layout(location=0)in vec3 a_p0;layout(location=1)in vec3 a_p1;layout(location=2)in vec2 a_uv;layout(location=3)in float a_width;layout(location=4)in vec4 a_col;uniform mat4 u_mvp;uniform vec2 u_res;out vec4 v_col;out float v_side,v_hw;void main(){vec4 c0=u_mvp*vec4(a_p0,1.),c1=u_mvp*vec4(a_p1,1.);vec2 s0=(c0.xy/max(c0.w,.001))*u_res*.5,s1=(c1.xy/max(c1.w,.001))*u_res*.5,seg=s1-s0;float l=length(seg);vec2 f=l>.001?seg/l:vec2(1.,0.),p=vec2(-f.y,f.x),px=p*(a_uv.y*(a_width+1.))*(2./u_res);vec4 c=mix(c0,c1,a_uv.x);gl_Position=c+vec4(px*c.w,0.,0.);v_col=a_col;v_side=a_uv.y;v_hw=a_width;}`,
        `in vec4 v_col;in float v_side,v_hw;out vec4 fragColor;void main(){float d=abs(v_side)*(v_hw+1.),aa=1.-smoothstep(max(0.,v_hw-.55),v_hw+.85,d);if(aa<=.01)discard;fragColor=vec4(v_col.rgb,v_col.a*aa);}`
      );
      this._uArc = uLocs(this._arcProg, 'mvp,res');

      this._arcVao = gl.createVertexArray();
      this._arcVbo = gl.createBuffer();
      gl.bindVertexArray(this._arcVao);
      gl.bindBuffer(gl.ARRAY_BUFFER, this._arcVbo);
      bindAttr([[0,3,0],[1,3,12],[2,2,24],[3,1,32],[4,4,36]], 52);

      this._nodeProg = this._prog(
        `layout(location=0)in vec2 a_quad;layout(location=1)in vec3 a_center;layout(location=2)in float a_size;layout(location=3)in vec4 a_col;layout(location=4)in float a_kind;uniform mat4 u_mvp,u_model;uniform vec2 u_res;out vec2 v_uv;out vec4 v_col;out float v_kind,v_vis;void main(){vec4 w=u_model*vec4(a_center,1.);float io=step(1.04,length(a_center));v_vis=mix(smoothstep(.04,.16,w.z),w.z>=0.?1.:smoothstep(.99,1.03,length(w.xy)),io);vec4 clip=u_mvp*vec4(a_center,1.);gl_Position=clip+vec4((a_quad*a_size*2./u_res)*clip.w,0.,0.);v_uv=a_quad;v_col=a_col;v_kind=a_kind;}`,
        `in vec2 v_uv;in vec4 v_col;in float v_kind,v_vis;out vec4 fragColor;void main(){if(v_vis<=.01)discard;float d=length(v_uv);if(d>1.)discard;float a=0.;vec3 rgb=v_col.rgb;if(v_kind<.5){float c=1.-smoothstep(.3,.5,d);a=(c+(1.-smoothstep(.35,1.,d))*.48)*v_col.a;rgb=mix(rgb,vec3(1.),c*.35);}else if(v_kind<1.5){a=exp(-pow((d-.72)*7.5,2.))*v_col.a;}else if(v_kind<2.5){a=((1.-smoothstep(.24,.42,d))+exp(-pow((d-.74)*6.5,2.))*.78)*v_col.a;}else{vec2 p=abs(v_uv);float bus=(1.-smoothstep(.14,.22,p.x))*(1.-smoothstep(.2,.28,p.y)),boom=(1.-smoothstep(.86,.94,p.x))*(1.-smoothstep(.03,.08,p.y)),wings=smoothstep(.22,.28,p.x)*(1.-smoothstep(.88,.96,p.x))*(1.-smoothstep(.13,.21,p.y));a=clamp(max(bus,max(wings*.92,boom*.75))+(1.-smoothstep(.15,.78,d))*.28,0.,1.)*v_col.a;rgb=mix(rgb,vec3(1.),bus*.45);}fragColor=vec4(rgb,a*v_vis);}`
      );
      this._uNode = uLocs(this._nodeProg, 'mvp,model,res');

      this._nodeVao = gl.createVertexArray();
      gl.bindVertexArray(this._nodeVao);
      const qVbo = gl.createBuffer();
      this.qVbo = qVbo;
      gl.bindBuffer(gl.ARRAY_BUFFER, qVbo);
      gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1, -1, 1, -1, -1, 1, 1, 1]), gl.STATIC_DRAW);
      bindAttr([[0, 2, 0]]);

      this._nodeInstVbo = gl.createBuffer();
      gl.bindBuffer(gl.ARRAY_BUFFER, this._nodeInstVbo);
      bindAttr([[1,3,0],[2,1,12],[3,4,16],[4,1,32]], 36, 1);

      this._fiberProg = this._prog(
        `layout(location=0)in vec3 a_pos;layout(location=1)in float a_kind;uniform mat4 u_mvp,u_model;out float v_kind,v_vis;void main(){v_vis=smoothstep(-.02,.14,(u_model*vec4(a_pos,1.)).z);v_kind=a_kind;gl_Position=u_mvp*vec4(a_pos,1.);}`,
        `in float v_kind,v_vis;uniform vec4 u_subseaCol,u_overlandCol;uniform float u_showSubsea,u_showOverland;out vec4 fragColor;void main(){if(v_vis<=.01)discard;float il=step(.5,v_kind);if(mix(u_showSubsea,u_showOverland,il)<=.5)discard;vec4 col=mix(u_subseaCol,u_overlandCol,il);fragColor=vec4(col.rgb,col.a*v_vis);}`
      );
      this._uFiber = uLocs(this._fiberProg, 'mvp,model,subseaCol,overlandCol,showSubsea,showOverland');
      this._fiberVao = gl.createVertexArray();
      this._fiberVbo = gl.createBuffer();
      gl.bindVertexArray(this._fiberVao);
      gl.bindBuffer(gl.ARRAY_BUFFER, this._fiberVbo);
      bindAttr([[0, 3, 0], [1, 1, 12]], 16);

      gl.bindVertexArray(null);
    }

    _setFiberData(fiber) {
      this.fiber = fiber;
      const gl = this.gl;
      if (!gl || !fiber || !fiber.edges || fiber.edges.length === 0) {
        this._fiberVertCount = 0;
        return;
      }
      const arr = fiber.graph.vertices();
      if (!arr) {
        this._fiberVertCount = 0;
        return;
      }
      this._fiberVertCount = arr.length / 4;
      gl.bindBuffer(gl.ARRAY_BUFFER, this._fiberVbo);
      gl.bufferData(gl.ARRAY_BUFFER, arr, gl.STATIC_DRAW);
      gl.bindBuffer(gl.ARRAY_BUFFER, null);
    }

    render(scene) {
      if (this.lost) return;
      const gl = this.gl;
      const w = this.canvas.width;
      const h = this.canvas.height;
      if (w <= 0 || h <= 0) return;

      const pal = scene.palette, uM = (l, v) => gl.uniformMatrix4fv(l, false, v), u3 = (l, v) => gl.uniform3fv(l, v), u4 = (l, v) => gl.uniform4fv(l, v), u1 = (l, v) => gl.uniform1f(l, v);
      gl.viewport(0, 0, w, h);
      gl.clearColor(pal.bg[0], pal.bg[1], pal.bg[2], 1.0);
      gl.clear(gl.COLOR_BUFFER_BIT | gl.DEPTH_BUFFER_BIT);

      const model = GM._quatToMat4(scene.quat);
      const view = new Float32Array([1,0,0,0, 0,1,0,0, 0,0,1,0, 0,0,-scene.dist,1]);
      const mvp = GM._mulMat4(GM._perspective(38 * DEG, w / h, 0.1, 20.0), GM._mulMat4(view, model));

      gl.enable(gl.BLEND);
      gl.blendFunc(gl.SRC_ALPHA, gl.ONE);
      gl.disable(gl.DEPTH_TEST);
      gl.enable(gl.CULL_FACE);
      gl.cullFace(gl.FRONT);
      gl.useProgram(this._haloProg);
      gl.bindVertexArray(this._sphereVao);
      uM(this._uHalo.mvp, mvp);
      uM(this._uHalo.model, model);
      u3(this._uHalo.rim, pal.rim);
      gl.drawElements(gl.TRIANGLES, this._sphereIdxCount, gl.UNSIGNED_SHORT, 0);

      gl.enable(gl.DEPTH_TEST);
      gl.depthMask(true);
      gl.cullFace(gl.BACK);
      gl.disable(gl.BLEND);
      gl.useProgram(this._sphereProg);
      gl.bindVertexArray(this._sphereVao);
      gl.activeTexture(gl.TEXTURE0);
      gl.bindTexture(gl.TEXTURE_2D, this.earthTex);
      gl.uniform1i(this._uSphere.earthTex, 0);
      uM(this._uSphere.mvp, mvp);
      uM(this._uSphere.model, model);
      u1(this._uSphere.useTerm, scene._useTerminator ? 1 : 0);
      u1(this._uSphere.showBorders, scene.showBorders ? 1 : 0);
      for (const [k, v] of [['sun', scene.sunDir], ['oceanDay', pal.oceanDay], ['oceanNight', pal.oceanNight], ['landDay', pal.landDay], ['landNight', pal.landNight], ['coastCol', pal.coastCol], ['borderCol', pal.borderCol], ['rim', pal.rim]]) {
        u3(this._uSphere[k], v);
      }
      u4(this._uSphere.grat, pal._graticule);
      gl.drawElements(gl.TRIANGLES, this._sphereIdxCount, gl.UNSIGNED_SHORT, 0);

      gl.enable(gl.BLEND);
      gl.blendFunc(gl.SRC_ALPHA, gl.ONE_MINUS_SRC_ALPHA);
      gl.depthMask(false);
      gl.disable(gl.CULL_FACE);
      if (this._fiberVertCount > 0 && (scene.showSubsea || scene.showOverland)) {
        gl.useProgram(this._fiberProg);
        gl.bindVertexArray(this._fiberVao);
        uM(this._uFiber.mvp, mvp);
        uM(this._uFiber.model, model);
        u4(this._uFiber.subseaCol, pal.subseaCol);
        u4(this._uFiber.overlandCol, pal.overlandCol);
        u1(this._uFiber.showSubsea, scene.showSubsea ? 1 : 0);
        u1(this._uFiber.showOverland, scene.showOverland ? 1 : 0);
        gl.drawArrays(gl.LINES, 0, this._fiberVertCount);
      }

      if (scene._arcVerts.length > 0) {
        gl.useProgram(this._arcProg);
        gl.bindVertexArray(this._arcVao);
        gl.bindBuffer(gl.ARRAY_BUFFER, this._arcVbo);
        gl.bufferData(gl.ARRAY_BUFFER, scene._arcVerts, gl.DYNAMIC_DRAW);
        uM(this._uArc.mvp, mvp);
        gl.uniform2f(this._uArc.res, w, h);
        gl.drawArrays(gl.TRIANGLES, 0, scene._arcVerts.length / 13);
      }

      if (scene._nodeData.length > 0) {
        gl.disable(gl.DEPTH_TEST);
        gl.useProgram(this._nodeProg);
        gl.bindVertexArray(this._nodeVao);
        gl.bindBuffer(gl.ARRAY_BUFFER, this._nodeInstVbo);
        gl.bufferData(gl.ARRAY_BUFFER, scene._nodeData, gl.DYNAMIC_DRAW);
        uM(this._uNode.mvp, mvp);
        uM(this._uNode.model, model);
        gl.uniform2f(this._uNode.res, w, h);
        gl.drawArraysInstanced(gl.TRIANGLE_STRIP, 0, 4, scene._nodeData.length / 9);
      }

      gl.depthMask(true);
      gl.enable(gl.DEPTH_TEST);
      gl.bindVertexArray(null);
    }

    _projectScreen(vec3, scene) {
      const w = this.canvas.width;
      const h = this.canvas.height;
      if (!w || !h) return null;
      const rot = GM.quatRotateVec(scene.quat, vec3);
      if (rot[2] <= 0.05) return null;
      const f = 1 / Math.tan(19 * DEG);
      const aspect = w / h;
      const zCam = rot[2] - scene.dist;
      if (zCam >= -0.05) return null;
      const ndcX = (rot[0] * f / aspect) / -zCam;
      const ndcY = (rot[1] * f) / -zCam;
      const dpr = getDpr();
      return {
        x: ((ndcX + 1) * 0.5) * (w / dpr),
        y: ((1 - ndcY) * 0.5) * (h / dpr),
        z: rot[2],
      };
    }

    _unprojectScreen(cssX, cssY, scene) {
      const w = this.canvas.width, h = this.canvas.height, dpr = getDpr();
      const ndcX = ((cssX * dpr) / w) * 2 - 1, ndcY = 1 - ((cssY * dpr) / h) * 2;
      const f = 1 / Math.tan(19 * DEG), rayDir = GM.norm([(ndcX * (w / h)) / f, ndcY / f, -1]);
      const origin = [0, 0, scene.dist], b = GM.dot(origin, rayDir), disc = b * b - (GM.dot(origin, origin) - 1);
      if (disc < 0) return null;
      const t = -b - Math.sqrt(disc);
      if (t < 0) return null;
      const local = GM.quatRotateVec(GM._quatConjugate(scene.quat), [origin[0] + rayDir[0] * t, origin[1] + rayDir[1] * t, origin[2] + rayDir[2] * t]);
      return GM._vecToLatLon(local[0], local[1], local[2]);
    }
  }

  // ---- Canvas 2D Fallback & Equal Earth 2D Renderer ----
  class GlobeRenderer2D {
    constructor(canvas, landRings, borders, fiber) {
      this.canvas = canvas;
      this.rings = landRings;
      this.borders = borders;
      this.fiber = fiber || null;
      this.ctx = canvas.getContext('2d');
    }

    _setFiberData(fiber) {
      this.fiber = fiber;
    }

    _mapLayout(w, h) {
      const padTop = 98;
      const padBottom = 74;
      const padSide = 26;
      const availH = Math.max(180, h - padTop - padBottom);
      const scale = Math.min((w - padSide * 2) / 2.0, availH / 1.05);
      return { cx: w * 0.5, cy: padTop + availH * 0.5, scale };
    }

    _project2D(lat, lon, w, h) {
      const { cx, cy, scale } = this._mapLayout(w, h);
      const [nx, ny] = GM._equalEarth(lat, lon);
      return { x: cx + nx * scale, y: cy - ny * scale };
    }

    _unproject2D(cssX, cssY) {
      const rect = this._cachedRect || (this._cachedRect = this.canvas.getBoundingClientRect());
      const { cx, cy, scale } = this._mapLayout(rect.width, rect.height);
      const nx = (cssX - cx) / scale;
      const ny = (cy - cssY) / scale;
      const point = geometry.unproject(nx, ny);
      return point ? { lat: point[0], lon: point[1] } : null;
    }

    render(scene, items, homeAnchor) {
      const ctx = this.ctx;
      if (!ctx) return;
      const dpr = getDpr(), w = this.canvas.width / dpr, h = this.canvas.height / dpr;
      if (w <= 0 || h <= 0) return;

      ctx.save();
      ctx.scale(dpr, dpr);
      const pal = scene.palette, { cx, cy, scale } = this._mapLayout(w, h);
      ctx.fillStyle = pal.light ? '#e4ebf3' : '#070b12';
      ctx.fillRect(0, 0, w, h);
      const mapPoint = point => ({ x: cx + point[2] * scale, y: cy - point[3] * scale });
      const stepTo = (lat, lon, mv) => { const p = this._project2D(lat, lon, w, h); ctx[mv ? 'moveTo' : 'lineTo'](p.x, p.y); };

      ctx.beginPath();
      for (let lat = -90; lat <= 90; lat += 4) stepTo(lat, 180, lat === -90);
      for (let lat = 90; lat >= -90; lat -= 4) stepTo(lat, -180, false);
      ctx.closePath();
      ctx.fillStyle = pal.light ? '#c7d6e6' : '#0b1422';
      ctx.fill();
      ctx.strokeStyle = pal.light ? '#94a3b8' : '#1e334d';
      ctx.lineWidth = 1.2;
      ctx.stroke();

      ctx.save();
      ctx.clip();
      ctx.beginPath();
      for (let lat = -60; lat <= 60; lat += 30) for (let lon = -180; lon <= 180; lon += 6) stepTo(lat, lon, lon === -180);
      for (let lon = -150; lon <= 150; lon += 30) for (let lat = -90; lat <= 90; lat += 6) stepTo(lat, lon, lat === -90);
      ctx.strokeStyle = pal.light ? 'rgba(100,116,139,0.22)' : 'rgba(56,92,132,0.22)';
      ctx.lineWidth = 0.7;
      ctx.stroke();

      // Land fill
      ctx.fillStyle = pal.light ? '#eef3f8' : '#21324b';
      for (const ring of this.rings) {
        ctx.beginPath();
        for (let i = 0; i < ring.length; i++) {
          const p = mapPoint(ring[i]);
          if (i === 0) ctx.moveTo(p.x, p.y);
          else ctx.lineTo(p.x, p.y);
        }
        ctx.closePath();
        ctx.fill();
      }

      const strokePts = (lines, color, lw) => {
        if (!lines || lines.length === 0) return;
        ctx.beginPath();
        for (const line of lines) {
          let prevX = 0;
          for (let i = 0; i < line.length; i++) {
            const p = mapPoint(line[i]);
            if (i === 0 || Math.abs(p.x - prevX) > scale * 0.8) ctx.moveTo(p.x, p.y);
            else ctx.lineTo(p.x, p.y);
            prevX = p.x;
          }
        }
        ctx.strokeStyle = color;
        ctx.lineWidth = lw;
        ctx.stroke();
      };
      if (scene.showBorders && this.borders) {
        strokePts(this.borders._stateLines, pal.light ? 'rgba(100,116,139,0.22)' : 'rgba(100,140,185,0.24)', 0.6);
        strokePts(this.borders._intlLines, pal.light ? 'rgba(71,85,105,0.45)' : 'rgba(120,165,215,0.52)', 0.85);
      }
      strokePts(this.rings, pal.light ? 'rgba(51,65,85,0.65)' : 'rgba(98,162,224,0.72)', 1.0);
      if (this.fiber && this.fiber.edges) {
        if (scene.showSubsea) strokePts(this.fiber.edges.filter((e) => e.kind === 0).map((e) => e.pts), pal._subseaHex2d, 0.85);
        if (scene.showOverland) strokePts(this.fiber.edges.filter((e) => e.kind === 1).map((e) => e.pts), pal._overlandHex2d, 0.75);
      }
      ctx.restore();

      const dot2 = (x, y, r, col, a, stroke, lw) => {
        ctx.beginPath();
        ctx.arc(x, y, r, 0, Math.PI * 2);
        ctx.globalAlpha = a;
        if (stroke) { ctx.strokeStyle = col; ctx.lineWidth = lw; ctx.stroke(); }
        else { ctx.fillStyle = col; ctx.fill(); }
      };
      const hp = this._project2D(homeAnchor.lat, homeAnchor.lon, w, h);
      const nowSec = performance.now() * 0.001;
      const strokeArc = (col, it, dim) => { ctx.strokeStyle = col; ctx.globalAlpha = it.alpha * dim; ctx.lineWidth = it.width; ctx.stroke(); };
      for (const it of items) {
        const pp = this._project2D(it.lat, it.lon, w, h), dim = scene._selectedKey && scene._selectedKey !== it.key ? 0.14 : 1;
        const doPulse = !scene._reducedMotion && it.pulseDir !== 0 && !it.isClusterIdle;
        const phase = doPulse ? (nowSec * it.pulseSpeed + it.phaseOffset) % 1 : 0;
        if (it.showArc) {
          const routePts = scene._routeMode === 'fiber' ? (it.hybrid?.fullPtsLatLon || it.route?.ptsLatLon) : null;
          if (routePts?.length >= 2) {
            const pts2 = [], cum2 = [0];
            let prevP = null;
            for (const ll of routePts) {
              const pt = this._project2D(ll[0], ll[1], w, h);
              const jump = prevP && Math.abs(pt.x - prevP.x) > scale * 0.8;
              pts2.push({ x: pt.x, y: pt.y, jump: Boolean(jump) });
              if (pts2.length > 1) cum2.push(cum2[cum2.length - 1] + (prevP && !jump ? Math.hypot(pt.x - prevP.x, pt.y - prevP.y) : 0));
              prevP = pt;
            }
            ctx.beginPath();
            pts2.forEach((pt, i) => ctx[i === 0 || pt.jump ? 'moveTo' : 'lineTo'](pt.x, pt.y));
            strokeArc(it.hybrid ? pal._satBeamHex2d : it.colorHex, it, dim);
            const total2 = cum2[cum2.length - 1];
            if (doPulse && total2 > 2) {
              const target = (it.pulseDir > 0 ? phase : 1 - phase) * total2;
              let lo = 0, hi = cum2.length - 1;
              while (lo + 1 < hi) { const m = (lo + hi) >> 1; if (cum2[m] <= target) lo = m; else hi = m; }
              const span = cum2[hi] - cum2[lo], st = span > 0 ? (target - cum2[lo]) / span : 0;
              dot2(pts2[lo].x + (pts2[hi].x - pts2[lo].x) * st, pts2[lo].y + (pts2[hi].y - pts2[lo].y) * st, 2.6, it.colorHex, 0.95 * dim);
            }
          } else {
            const mx = (hp.x + pp.x) * 0.5, my = (hp.y + pp.y) * 0.5 - Math.hypot(pp.x - hp.x, pp.y - hp.y) * 0.18;
            ctx.beginPath(); ctx.moveTo(hp.x, hp.y); ctx.quadraticCurveTo(mx, my, pp.x, pp.y);
            strokeArc(it.colorHex, it, dim);
            if (doPulse) {
              const t = it.pulseDir > 0 ? 1 - phase : phase, o = 1 - t;
              dot2(o * o * hp.x + 2 * o * t * mx + t * t * pp.x, o * o * hp.y + 2 * o * t * my + t * t * pp.y, 2.6, it.colorHex, 0.95 * dim);
            }
          }
        }
        dot2(pp.x, pp.y, it.nodeSize * 0.5, it.colorHex, (it.isCluster ? 0.94 : 0.88) * dim);
      }

      if (scene._showSatellites && scene.starlinkSats) {
        const drawSat2D = (sp, active) => {
          const ws = active ? 8 : 5.5, wh = active ? 3.2 : 2.4, br = active ? 3.2 : 2.2, a = active ? 0.98 : 0.86;
          const col = active ? pal._satBeamHex2d : (pal.light ? '#0f3b66' : '#bae6fd');
          ctx.globalAlpha = a;
          ctx.fillStyle = col;
          ctx.fillRect(sp.x - ws, sp.y - wh * 0.5, ws - br * 0.7, wh);
          ctx.fillRect(sp.x + br * 0.7, sp.y - wh * 0.5, ws - br * 0.7, wh);
          dot2(sp.x, sp.y, br, col, a);
          if (active) dot2(sp.x, sp.y, 9.5, pal._satBeamHex2d, a, true, 1.4);
        };
        for (const sat of scene.starlinkSats) drawSat2D(this._project2D(sat.lat, sat.lon, w, h), scene.activeSatIds?.has(sat.id));
        for (const sat of (scene.activeSats || [])) if (sat.synth) drawSat2D(this._project2D(sat.lat, sat.lon, w, h), true);
      }

      dot2(hp.x, hp.y, 5, pal.home, 1);
      dot2(hp.x, hp.y, 9 + Math.sin(nowSec * 3) * 2, pal.inbound, 1, true, 1.6);

      ctx.restore();
    }
  }

  // ---- Main Swarm Globe Controller ----
  class SwarmGlobeApp {
    constructor() {
      this.mounted = false;
      this.running = false;
      this.rafId = 0;
      this.ws = null;
      this.landRings = [];
      this.borders = { _intlLines: [], _stateLines: [] };
      this._fiberData = null;
      this._fiberRouter = null;
      this._landLoaded = false;

      Object.assign(this, {
        mode: 'live', proj: '3d', _routeMode: 'fiber', backendFilter: 'all', _dirFilter: 'all', _hashFilter: '', _cumLens: 'net', _historyRange: '24h',
        layers: { subseaCables: true, overlandCables: true, satellites: true, homeStarlink: false, borders: true, geoLabels: true, pulses: true, ripples: true, idleTethers: true, clusters: true, terminator: true, labels: true },
        _privacyMask: document.documentElement?.dataset?.incognito === 'true',
        _armedBanToken: null, _armedBanTimer: 0, _armedWan: false, _autoOrbit: false,
        _reducedMotion: Boolean(window.matchMedia?.('(prefers-reduced-motion: reduce)').matches),
        _dropPinMode: false, _homeDraft: false, _initialHomeSnapped: false, _homeFarSide: null,
        _searchDebounce: 0, _liveUiTimer: 0, _liveNeedsFullSync: false,
        _centerLat: 40.71, _centerLon: -74.01, dist: 3.2, quat: GM._quatForTarget(40.71, -74.01), camera: null,
        home: { lat: 40.71, lon: -74.01, label: 'Local Node', configured: false },
        atlas: null, backends: [], torrents: [], stats: {}, _livePeers: new Map(), _replayRing: [], _livePaused: false, _replayIdx: -1,
        timelapse: null, _tlIndex: 0, _tlPlaying: false, _tlSpeed: 1, _tlLastStep: 0, cumulative: null, ripples: [],
        _selectedKey: null, _hoverKey: null, _tableOpen: false, _settingsOpen: false, _renderedItems: [],
        _settingsTrigger: null, _tableTrigger: null, _inspTrigger: null,
        _glRenderer: null, _c2dRenderer: null, _use2DFallback: false, _glCtxCanvas: null, _onGlContextLost: null, _onGlContextRestored: null,
        _lifecycleGen: 0, _boundSection: null, _boundStage: null, _globalListenersBound: false, _mountPromise: null,
        _stageRect: null, _overlayRect: null, _stageObserver: null, _hoverRaf: 0, _pendingHover: null, _labelWidthCache: new Map(),
        _dirty: true, _hasActivePulses: false, _lastThemeLight: null, _lastTermBucket: -1,
        _wsReconnectTimer: null, _wsStableTimer: 0, _wsAttempt: 0, _wsOpened: false, _wsStopReason: null, _wsDeferred: false, _wsGen: 0,
      });
      if (typeof MutationObserver !== 'undefined' && document.documentElement) {
        this._incognitoObserver = new MutationObserver(() => this.setPrivacyMask(document.documentElement.dataset.incognito === 'true'));
        this._incognitoObserver.observe(document.documentElement, { attributes: true, attributeFilter: ['data-incognito'] });
      }
      window.matchMedia?.('(prefers-reduced-motion: reduce)')?.addEventListener?.('change', (e) => { this._reducedMotion = e.matches; this._markDirty(); });
    }

    _markDirty() {
      this._dirty = true;
    }

    _invalidateRects() {
      this._stageRect = null;
      this._overlayRect = null;
      if (this._c2dRenderer) this._c2dRenderer._cachedRect = null;
    }

    _getStageRect() {
      if (this._stageRect) return this._stageRect;
      const stage = $id('globe-stage');
      if (!stage) return { left: 0, top: 0, width: 0, height: 0 };
      this._stageRect = stage.getBoundingClientRect();
      return this._stageRect;
    }

    _getOverlayRect() {
      if (this._overlayRect) return this._overlayRect;
      const overlay = $id('globe-label-canvas');
      if (!overlay) return { left: 0, top: 0, width: 0, height: 0 };
      this._overlayRect = overlay.getBoundingClientRect();
      return this._overlayRect;
    }

    _measureTextWidth(ctx, font, text) {
      const key = `${font}\0${text}`;
      const cached = this._labelWidthCache.get(key);
      if (cached !== undefined) return cached;
      const w = ctx.measureText(text).width;
      if (this._labelWidthCache.size >= 2048) this._labelWidthCache.clear();
      this._labelWidthCache.set(key, w);
      return w;
    }

    _authHeader() {
      const tok = this._readToken();
      return tok ? { Authorization: 'Bearer ' + tok } : {};
    }

    async _apiJson(url, opts = {}) {
      const headers = Object.assign({}, this._authHeader(), opts.headers || {});
      const method = String(opts.method || 'GET').toUpperCase();
      const fetchOpts = Object.assign({}, opts, { headers });
      if (method !== 'GET' && method !== 'HEAD') {
        fetchOpts.referrerPolicy = 'origin';
        fetchOpts.mode = 'same-origin';
        fetchOpts.redirect = 'error';
      }
      const r = await fetch(url, fetchOpts);
      let body = null;
      try {
        body = await r.json();
      } catch (_) {}
      if (!r.ok) {
        const msg = (body && (body.error || body.message)) || `HTTP ${r.status}`;
        throw new Error(msg);
      }
      return body;
    }

    _toast(msg, tone = 'info') {
      window.monarrGlobeNotice?.(['bad','error'].includes(tone) ? 'danger' : tone, String(msg));
    }

    _announce(text) {
      const el = $id('globe-a11y-live');
      if (el) el.textContent = text;
    }

    _idealDefaultDist() {
      const rect = this._getStageRect();
      if (!rect.width) return 3.2;
      const aspect = rect.width / Math.max(1, rect.height);
      return aspect < 1.15 ? 3.65 : 3.22;
    }

    _unbindGlContextListeners() {
      if (this._glCtxCanvas) {
        if (this._onGlContextLost) {
          this._glCtxCanvas.removeEventListener('webglcontextlost', this._onGlContextLost);
        }
        if (this._onGlContextRestored) {
          this._glCtxCanvas.removeEventListener('webglcontextrestored', this._onGlContextRestored);
        }
        delete this._glCtxCanvas.dataset.glState;
      }
      this._glCtxCanvas = null;
      this._onGlContextLost = null;
      this._onGlContextRestored = null;
    }

    _teardownDom() {
      if (this._searchDebounce) {
        clearTimeout(this._searchDebounce);
        this._searchDebounce = 0;
      }
      if (this._stageObserver) {
        try { this._stageObserver.disconnect(); } catch (_) {}
        this._stageObserver = null;
      }
      this._domAc?.abort();
      this._domAc = null;
      this._lastDpr = 0;
      this._armedWan = false;
      clearTimeout(this._armedWanT);
      this._unbindGlContextListeners();
      if (this._glRenderer) {
        this._glRenderer.destroy();
        this._glRenderer = null;
      }
      this._c2dRenderer = null;
      this._boundSection = null;
      this._boundStage = null;
      this._invalidateRects();
      this.mounted = false;
      this._mountPromise = null;
      this._settingsOpen = false;
      this._tableOpen = false;
      this._dropPinMode = false;
      this._settingsTrigger = null;
      this._tableTrigger = null;
      this._inspTrigger = null;
      this._hoverKey = null;
      this._selectedKey = null;
      clearTimeout(this._armedBanTimer);
      this._armedBanTimer = 0;
      this._armedBanToken = null;
      this._homeFarSide = null;
      this._lastThemeLight = null;
      this._lastTermBucket = -1;
      this._dirty = true;
      $tog('globe-tooltip', 'hidden', true);
    }

    _is2d() { return this.proj === '2d' || this._use2DFallback || !this._glRenderer; }

    async mount(filterHash) {
      if (typeof filterHash === 'string') {
        this._hashFilter = filterHash.trim().toLowerCase();
      }
      const gen = this._lifecycleGen;
      const section = $id('tab-globe');
      const stage = $id('globe-stage');
      const glCanvas = $id('globe-canvas');
      const c2dCanvas = $id('globe-2d-canvas');
      if (!section || !section.isConnected || !stage || !stage.isConnected) {
        return;
      }

      const domChanged =
        !this.mounted ||
        this._boundSection !== section ||
        this._boundStage !== stage ||
        (glCanvas && (!this._glRenderer || this._glRenderer.canvas !== glCanvas || this._glRenderer._disposed)) ||
        (c2dCanvas && (!this._c2dRenderer || this._c2dRenderer.canvas !== c2dCanvas));

      if (domChanged) {
        if (this.mounted || this._glRenderer || this._c2dRenderer || this._stageObserver) {
          this._teardownDom();
        }
        if (!this._mountPromise) {
          this._mountPromise = (async () => {
            try {
              await this._ensureLand();
            } catch (_) {
              if (gen === this._lifecycleGen) {
                const error = 'Globe assets unavailable. Reopen the globe to retry.';
                this._toast(error, 'error');
                this._announce(error);
              }
              return;
            }
            if (gen !== this._lifecycleGen) return;
            const curSection = $id('tab-globe');
            const curStage = $id('globe-stage');
            if (!curSection || !curSection.isConnected || !curStage || !curStage.isConnected) return;
            if (!this.camera) {
              this.camera = geometry.Camera.create(this._centerLat, this._centerLon, this._idealDefaultDist());
              this._syncCamera();
            }
            this._initRenderers();
            this._bindDom();
            this.mounted = true;
          })().finally(() => {
            this._mountPromise = null;
          });
        }
        await this._mountPromise;
      }
      if (gen !== this._lifecycleGen || !this.mounted) return;
      const liveSection = $id('tab-globe');
      if (!liveSection || !liveSection.isConnected) {
        this._teardownDom();
        return;
      }

      this._resize();
      this._privacyMask = this._localMask || document.documentElement?.dataset?.incognito === 'true';
      this.running = true;
      this._markDirty();
      this._startLoop();

      if (this.mode === 'live') {
        this._connectWs();
      } else if (this.mode === 'timelapse') {
        await this.loadHistory('timelapse');
      } else {
        await this.loadHistory('cumulative');
      }
      if (gen !== this._lifecycleGen || !this.running) return;
      this._syncControls();
    }

    pause() {
      this._lifecycleGen++;
      this._wsGen++;
      this.running = false;
      if (this.rafId) {
        cancelAnimationFrame(this.rafId);
        this.rafId = 0;
      }
      if (this._hoverRaf) {
        cancelAnimationFrame(this._hoverRaf);
        this._hoverRaf = 0;
      }
      this._pendingHover = null;
      this._disconnectWs();
      this._teardownDom();
    }

    disconnect() {
      this._wsStopReason = 'stopped';
      this._wsAttempt = 0;
      this._wsDeferred = false;
      this.pause();
    }

    setFilterHash(hash) {
      this._hashFilter = (hash || '').trim().toLowerCase();
      const sel = $id('globe-torrent-select');
      if (sel) sel.value = this._hashFilter;
      this._markDirty();
      this._pushWsFilterOrReload();
    }

    setBackendFilter(backend) {
      const norm = (backend || 'all').trim().toLowerCase();
      this.backendFilter = norm || 'all';
      this._hashFilter = '';
      this._selectedKey = null;
      this._markDirty();
      this._renderInspector();
      this._pushWsFilterOrReload();
      this._syncControls();
    }

    _pushWsFilterOrReload() {
      const backendParam = this.backendFilter === 'all' ? null : this.backendFilter;
      if (this.mode === 'live') {
        if (this.ws && this.ws.readyState === WebSocket.OPEN) {
          this.ws.send(JSON.stringify({ hash: this._hashFilter || null, backend: backendParam || 'all' }));
        } else if (this.running) {
          this._connectWs();
        }
      } else {
        this.loadHistory(this.mode);
      }
    }

    async _ensureLand() {
      if (this._landLoaded) return;
      const request = url => fetch(url, { headers: this._authHeader() }).then(mapAsset).catch(() => null);
      const [land, borders, fiber] = await Promise.all([
        request('/assets/world-land.bin'),
        request('/assets/world-borders.bin'),
        request('/assets/world-fiber.bin'),
        loadGeometry(),
      ]);
      this.landRings = [];
      this.borders = { _intlLines: [], _stateLines: [] };
      const [contTsv, countryTsv, presetTsv, cityTsv] = geometry.geo_tables().split('\x1e');
      const rows = (t) => t.split('\n').filter(Boolean).map((l) => l.split('\t'));
      _geoContinentsCache = rows(contTsv).map(([n, a, b]) => [n, +a, +b]);
      _geoCountriesCache = rows(countryTsv).map(([n, i, a, b, t]) => [n, i, +a, +b, +t]);
      _homePresetsCache = rows(presetTsv).map(([label, a, b]) => ({ label, lat: +a, lon: +b }));
      _offlineCitiesCache = rows(cityTsv).map(([n, a, b]) => [n, +a, +b]);
      if (land) unpackLines(geometry.map_lines(land, false), (_, line) => this.landRings.push(line));
      if (borders) unpackLines(geometry.map_lines(borders, true), (group, line) => {
        (group ? this.borders._stateLines : this.borders._intlLines).push(line);
      });
      const graph = fiber && geometry.FiberGraph.parse(fiber);
      if (graph) {
        const edges = [];
        unpackLines(graph.lines(), (kind, pts) => edges.push({ kind, pts }));
        this._fiberData = { graph, edges };
        this._fiberRouter = new FiberRouter(this._fiberData);
      }
      this._landLoaded = true;
    }

    _initRenderers() {
      const glCanvas = $id('globe-canvas');
      const c2dCanvas = $id('globe-2d-canvas');
      if (this._glRenderer && (this._glRenderer.canvas !== glCanvas || this._glRenderer._disposed)) {
        this._unbindGlContextListeners();
        this._glRenderer.destroy();
        this._glRenderer = null;
      }
      if (this._c2dRenderer && this._c2dRenderer.canvas !== c2dCanvas) {
        this._c2dRenderer = null;
      }
      if (c2dCanvas && !this._c2dRenderer) {
        this._c2dRenderer = new GlobeRenderer2D(c2dCanvas, this.landRings, this.borders, this._fiberData);
      }
      this._use2DFallback = false;
      if (glCanvas) {
        try {
          if (!this._glRenderer) {
            const renderer = new GlobeRendererWebGL2(glCanvas, this.landRings, this.borders, this._fiberData);
            this._glRenderer = renderer;
            this._unbindGlContextListeners();
            this._glCtxCanvas = glCanvas;
            glCanvas.dataset.glState = 'webgl2';
            this._onGlContextLost = (e) => {
              e.preventDefault();
              if (renderer._disposed || this._glRenderer !== renderer) return;
              renderer.lost = true;
              this._use2DFallback = true;
              glCanvas.dataset.glState = 'lost-2d';
              this._announce('WebGL context lost — switched to 2D map fallback');
              this._markDirty();
            };
            this._onGlContextRestored = () => {
              if (renderer._disposed || this._glRenderer !== renderer) return;
              try {
                if (renderer.restore(this.landRings, this.borders, this._fiberData)) {
                  this._use2DFallback = false;
                  glCanvas.dataset.glState = 'webgl2';
                  this._announce('WebGL2 context restored');
                  this._resize();
                  this._markDirty();
                  if (this.running && !document.hidden) this._startLoop();
                  return;
                }
              } catch (_) {}
              renderer.lost = true;
              this._use2DFallback = true;
              glCanvas.dataset.glState = 'lost-2d';
              this._markDirty();
            };
            glCanvas.addEventListener('webglcontextlost', this._onGlContextLost);
            glCanvas.addEventListener('webglcontextrestored', this._onGlContextRestored);
          }
        } catch (_) {
          this._use2DFallback = true;
          glCanvas.dataset.glState = '2d-fallback';
        }
      } else {
        this._use2DFallback = true;
      }
    }

    _resize() {
      this._invalidateRects();
      const host = $id('globe-stage');
      const glCanvas = $id('globe-canvas');
      const c2dCanvas = $id('globe-2d-canvas');
      const overlay = $id('globe-label-canvas');
      if (!host) return;
      const rect = this._getStageRect();
      const dpr = (this._lastDpr = getDpr()), w = Math.max(1, Math.floor(rect.width * dpr)), h = Math.max(1, Math.floor(rect.height * dpr));
      for (const c of [glCanvas, c2dCanvas, overlay]) {
        if (c && (c.width !== w || c.height !== h)) {
          c.width = w;
          c.height = h;
        }
      }
      this._markDirty();
    }

    _bindDom() {
      this._domAc?.abort();
      const o = { signal: (this._domAc = new AbortController()).signal };
      const section = $id('tab-globe');
      this._boundSection = section || null;
      if (section) {
        const gActs = {
          toggleProjection: () => this.toggleProjection(),
          togglePrivacy: () => this.togglePrivacy(),
          toggleTable: () => this.toggleTable(),
          toggleSettings: () => this.toggleSettings(),
          clearSelection: () => this._closeInspector(),
          downloadAtlas: () => this.downloadFreeAtlas('city'),
          downloadAsnAtlas: () => this.downloadFreeAtlas('asn'),
          startDropPin: () => this.startDropPin(),
          resetHomeWan: () => this._resetHomeToWan(),
          exitGlobe: () => { if (window.leaveGlobe) window.leaveGlobe(); },
          searchHomeLocation: () => this.searchHomeLocation(true),
          saveHome: () => this.saveHome($id('globe-home-lat')?.value, $id('globe-home-lon')?.value, $id('globe-home-label')?.value),
          toggleLivePause: () => this.toggleLivePause(),
          toggleTimelapsePlay: () => this.toggleTimelapsePlay(),
          cycleTimelapseSpeed: () => this.cycleTimelapseSpeed(),
          zoomIn: () => this.zoomBy(0.84),
          zoomOut: () => this.zoomBy(1.18),
          toggleOrbit: () => this.toggleOrbit(),
          flyHome: () => this.flyHome(),
          flyTopFlow: () => this.flyTopFlow(),
          resetView: () => this.resetView(),
        };
      $on(section, 'click', (ev) => {
          const btn = ev.target?.closest?.('[data-gbackend],[data-gmode],[data-gdir],[data-groute],[data-grange],[data-glens],[data-gaction]');
          if (!btn || !section.contains(btn)) return;
          const d = btn.dataset;
          for (const [k, m] of [['gbackend','setBackendFilter'],['gmode','setMode'],['gdir','setDirFilter'],['groute','setRouteMode'],['grange','setHistoryRange'],['glens','setCumLens']]) {
            if (d[k]) return this[m](d[k]);
          }
          if (d.gaction && gActs[d.gaction]) gActs[d.gaction]();
        }, o);
        $on(section, 'change', (ev) => {
          const cb = ev.target?.closest?.('[data-glayer]');
          if (cb && section.contains(cb)) this._toggleLayer(cb.dataset.glayer);
        }, o);
        $on($id('globe-torrent-select'), 'change', (e) => this.setFilterHash(e.target.value), o);
        $on($id('globe-replay-slider'), 'input', (e) => this.scrubReplay(e.target.value), o);
        $on($id('globe-tl-slider'), 'input', (e) => this.scrubTimelapse(e.target.value), o);
        $on($id('globe-location'), 'input', (e) => {
          if (e.target.id !== 'globe-home-search') {
            this._homeDraft = true;
            this._clearSearch();
          }
        }, o);
        const hsIn = $id('globe-home-search');
        if (hsIn) {
          $on(hsIn, 'input', () => {
            clearTimeout(this._searchDebounce);
            this.searchHomeLocation(false);
          }, o);
          $on(hsIn, 'keydown', (e) => {
            if (e.key === 'Enter') { e.preventDefault(); this.searchHomeLocation(true); }
          }, o);
        }
      }

      const onResize = () => { this._invalidateRects(); if (this.running) this._resize(); };
      const stage = $id('globe-stage');
      this._boundStage = stage || null;
      if (stage) {
        if (this._stageObserver) {
          try { this._stageObserver.disconnect(); } catch (_) {}
          this._stageObserver = null;
        }
        if (typeof ResizeObserver === 'function') {
          this._stageObserver = new ResizeObserver(onResize);
          this._stageObserver.observe(stage);
        }
        let dragging = false;
        let moved = false;
        let lastX = 0, lastY = 0;

        stage.addEventListener('pointerdown', (e) => {
          if (e.target.closest('.globe-topbar, .globe-filter-bar, .globe-callout-stack, .globe-legend, .globe-dock, .globe-cam-rail, .globe-drawer, .globe-popover, .globe-table-drawer, .globe-leaderboard')) {
            return;
          }
          dragging = true;
          moved = false;
          lastX = e.clientX;
          lastY = e.clientY;
          this.camera.cancel();
          stage.style.cursor = 'grabbing';
          stage.setPointerCapture(e.pointerId);
        }, o);

        stage.addEventListener('pointermove', (e) => {
          const rect = this._getStageRect();
          const cx = e.clientX - rect.left;
          const cy = e.clientY - rect.top;
          if (dragging && this.proj === '3d') {
            const dx = e.clientX - lastX;
            const dy = e.clientY - lastY;
            if (Math.hypot(dx, dy) > 2) moved = true;
            lastX = e.clientX;
            lastY = e.clientY;
            this.camera.drag(dx, dy);
            this._syncCamera();
            this._autoOrbit = false;
            this._syncOrbitBtn();
            this._markDirty();
            return;
          }
          if (!dragging) {
            this._pendingHover = { cx, cy, clientX: e.clientX, clientY: e.clientY };
            if (!this._hoverRaf) {
              this._hoverRaf = requestAnimationFrame(() => {
                this._hoverRaf = 0;
                if (!this.running || !this._pendingHover) return;
                const h = this._pendingHover;
                this._pendingHover = null;
                this._handleHover(h.cx, h.cy, h.clientX, h.clientY);
              });
            }
          }
        }, o);

        const endDrag = (e, click) => {
          if (!dragging) return;
          dragging = false;
          stage.style.cursor = 'grab';
          try { stage.releasePointerCapture(e.pointerId); } catch (_) {}
          if (click && !moved) {
            const rect = this._getStageRect();
            this._handleClick(e.clientX - rect.left, e.clientY - rect.top);
          }
        };
        stage.addEventListener('pointerup', (e) => endDrag(e, true), o);
        stage.addEventListener('pointercancel', (e) => endDrag(e, false), o);
        $on(stage, 'pointerleave', () => this._clearHover(), o);

        stage.addEventListener('wheel', (e) => {
          if (e.target.closest('.globe-drawer, .globe-table-drawer, .globe-popover')) return;
          e.preventDefault();
          if (this.proj === '3d') {
            this.camera.wheel(e.deltaY);
            this._syncCamera();
            this._markDirty();
          }
        }, { passive: false, signal: o.signal });
      }

      if (!this._globalListenersBound) {
        this._globalListenersBound = true;
        window.addEventListener('resize', onResize);
        document.addEventListener('visibilitychange', () => {
          if (!this.mounted || !$id('tab-globe')?.isConnected) return;
          if (document.visibilityState === 'hidden') {
            for (const [k, fn] of [['rafId', cancelAnimationFrame], ['_hoverRaf', cancelAnimationFrame]]) {
              if (this[k]) { fn(this[k]); this[k] = 0; }
            }
          } else if (this.running) {
            this._markDirty();
            this._startLoop();
            if (this.mode === 'live' && this._wsDeferred && !this.ws && this._wsStopReason !== 'auth') {
              this._wsDeferred = false;
              this._connectWs();
            }
          }
        });
        window.addEventListener('offline', () => { this._disconnectWs(); this._liveState('offline'); });
        window.addEventListener('online', () => {
          if (this.running && this.mode === 'live' && this._wsStopReason !== 'auth' && !this.ws) {
            this._wsStopReason = null; this._wsAttempt = 0; this._wsDeferred = false; this._connectWs();
          }
        });
        const panMap = { ArrowLeft: [0, -6], a: [0, -6], ArrowRight: [0, 6], d: [0, 6], ArrowUp: [5, 0], w: [5, 0], ArrowDown: [-5, 0], s: [-5, 0] };
        const actMap = { h: () => this.flyHome(), m: () => this.toggleProjection(), f: () => this.setRouteMode(this._routeMode === 'fiber' ? 'arc' : 'fiber'), p: () => this.togglePrivacy() };
        document.addEventListener('keydown', (e) => {
          if (!this.running || !this.mounted || !$id('tab-globe')?.isConnected) return;
          if (e.key === 'Escape') {
            const cmdPal = $id('cmd-palette');
            if (e.defaultPrevented || document.querySelector('dialog[open],.confirm-layer,.backdrop,.drawer-backdrop') || (cmdPal && !cmdPal.classList.contains('hidden'))) return;
            if (this._dropPinMode) {
              this._dropPinMode = false;
              this._syncControls();
              this._restoreTrigger(this._settingsTrigger, '#globe-settings-btn');
              this._settingsTrigger = null;
            } else if (this._selectedKey) {
              this._closeInspector();
            } else if (this._settingsOpen) {
              this.toggleSettings();
            } else if (this._tableOpen) {
              this.toggleTable();
            } else if (window.leaveGlobe) {
              window.leaveGlobe();
            }
            return;
          }
          if (e.altKey || e.ctrlKey || e.metaKey) return;
          const ae = document.activeElement;
          // Text entry owns every key. Activation controls own Space/Enter (WCAG 2.1.1)
          // and tabs/radios own arrows; letter shortcuts stay available on buttons.
          if (ae && (ae.isContentEditable || ae.matches?.('input,select,textarea,[contenteditable="true"]'))) return;
          const control = ae?.closest?.('button,summary,a[href],[role="button"],[role="tab"],[role="radio"],[tabindex]');
          if (control && control !== document.body) {
            if (e.key === ' ' || e.key === 'Enter') return;
            if (e.key.startsWith('Arrow') && control.matches('[role="tab"],[role="radio"],tr[tabindex]')) return;
          }
          const k = e.key.length === 1 ? e.key.toLowerCase() : e.key;
          if (k === '1') return this.setBackendFilter('all');
          if (k >= '2' && k <= '9') {
            const pills = Array.from($id('globe-backend-seg')?.querySelectorAll('[data-gbackend]') || []);
            const b = pills[Number(k) - 1]?.dataset?.gbackend || (k === '2' ? 'qbittorrent' : '');
            if (b) this.setBackendFilter(b);
            return;
          }
          if (panMap[k]) { this._autoOrbit = false; this._panLatLon(...panMap[k]); return this._syncOrbitBtn(); }
          if (k === '+' || k === '=') return this.zoomBy(0.86);
          if (k === '-' || k === '_') return this.zoomBy(1.16);
          if (k === ' ') {
            e.preventDefault();
            if (this.mode === 'live') this.toggleLivePause();
            else if (this.mode === 'timelapse') this.toggleTimelapsePlay();
          } else if (actMap[k]) {
            actMap[k]();
          }
        });
      }
    }

    _syncCamera() {
      this._centerLat = this.camera.latitude();
      this._centerLon = this.camera.longitude();
      this.dist = this.camera.distance();
      this.quat = GM._quatForTarget(this._centerLat, this._centerLon);
    }

    _panLatLon(dLat, dLon) {
      this.camera.pan(dLat, dLon);
      this._syncCamera();
      this._markDirty();
    }

    zoomBy(factor) {
      if (this.proj !== '3d' || !this.camera) return;
      this.camera.zoom(factor);
      this._syncCamera();
      this._markDirty();
    }

    toggleOrbit() {
      this._autoOrbit = !this._autoOrbit;
      this._syncOrbitBtn();
      this._markDirty();
    }

    _syncOrbitBtn() {
      const btn = $id('globe-orbit-btn');
      if (btn) {
        const rotating = this.proj === '3d' && this._autoOrbit && !this._reducedMotion;
        btn.classList.toggle('active', rotating);
        btn.setAttribute('aria-pressed', String(rotating));
        btn.title = this._reducedMotion ? 'Rotation is off while reduced motion is on' : 'Rotate automatically';
      }
    }

    _flyToLatLon(lat, lon, targetDist = 2.4) {
      if (this.proj !== '3d' || !this.camera) return;
      this.camera.fly(lat, lon, targetDist, performance.now(), this._reducedMotion);
      this._syncCamera();
      this._markDirty();
    }

    flyHome() {
      this._autoOrbit = false;
      this._syncOrbitBtn();
      this._flyToLatLon(this.home.lat, this.home.lon, 2.55);
    }

    flyTopFlow() {
      let best = null;
      let bestScore = -1;
      for (const it of this._renderedItems) {
        if (it.score > bestScore) {
          bestScore = it.score;
          best = it;
        }
      }
      if (best) {
        this._autoOrbit = false;
        this._syncOrbitBtn();
        this._flyToLatLon(best.lat, best.lon, 2.05);
        this._selectItem(best.key);
      }
    }

    resetView() {
      this.camera?.cancel();
      this._autoOrbit = false;
      this._syncOrbitBtn();
      this._flyToLatLon(this.home.lat, this.home.lon, this._idealDefaultDist());
    }

    setMode(mode) {
      this.mode = mode;
      this._selectedKey = null;
      this._clearHover();
      this._renderInspector();
      if (mode === 'live') {
        this._renderedItems = this._buildDisplayItems().items;
        this._renderTable();
        this._connectWs();
      } else {
        this._disconnectWs();
        this.loadHistory(mode);
      }
      this._syncControls();
    }

    toggleProjection() {
      this.proj = this.proj === '3d' ? '2d' : '3d';
      if (this.proj === '2d') this._autoOrbit = false;
      this._markDirty();
      this._syncControls();
    }

    setPrivacyMask(enabled) {
      const locked = document.documentElement.dataset.incognito === 'true';
      const next = locked || Boolean(enabled || this._localMask);
      if (this._privacyMask === next) {
        this._syncPrivacyBtn();
        return;
      }
      this._privacyMask = next;
      this._clearHover();
      this._announce('');
      this._homeDraft = this._dropPinMode = false;
      this._clearSearch();
      $txt('globe-home-feedback', '');
      this._markDirty();
      this._syncControls();
      this._renderInspector();
      this._renderTable();
    }

    _syncPrivacyBtn() {
      const btn = $id('globe-priv-btn');
      if (!btn) return;
      btn.disabled = document.documentElement.dataset.incognito === 'true';
      btn.setAttribute('aria-pressed', String(this._privacyMask));
      btn.title = 'Hides names and networks. Map pins stay visible.';
      $txt('globe-priv-btn', btn.disabled ? 'Private mode on' : this._privacyMask ? 'Show details' : 'Hide details');
      $tog('globe-priv-btn', 'active', this._privacyMask);
      $txt('globe-privacy-note', 'Map pins stay visible. ' + (btn.disabled ? 'Turn off Private mode' : 'Choose Show details') + ' to change your location.');
    }

    togglePrivacy() {
      if (document.documentElement.dataset.incognito === 'true') return;
      this._localMask = !this._privacyMask;
      this.setPrivacyMask(this._localMask);
    }

    toggleLivePause() {
      this._livePaused = !this._livePaused;
      if (!this._livePaused) this._replayIdx = -1;
      this._markDirty();
      this._syncControls();
    }

    scrubReplay(idx) {
      const i = Number(idx);
      if (i >= this._replayRing.length - 1 || i < 0) {
        this._replayIdx = -1;
        this._livePaused = false;
      } else {
        this._replayIdx = i;
        this._livePaused = true;
      }
      this._markDirty();
      this._syncControls();
    }

    setDirFilter(dir) {
      this._dirFilter = dir;
      this._markDirty();
      this._renderedItems = this._buildDisplayItems().items;
      this._syncControls();
      this._renderTable();
    }

    setRouteMode(mode) {
      this._routeMode = mode === 'arc' ? 'arc' : 'fiber';
      this._markDirty();
      this._syncControls();
      if (this._selectedKey) this._renderInspector();
    }

    setHistoryRange(range) {
      this._historyRange = range;
      this._markDirty();
      this._syncControls();
      if (this.mode !== 'live') this.loadHistory(this.mode);
    }

    setCumLens(lens) {
      this._cumLens = lens;
      this._markDirty();
      this._renderedItems = this._buildDisplayItems().items;
      this._syncControls();
      this._renderTable();
    }

    _toggleLayer(key) {
      this.layers[key] = !this.layers[key];
      this._markDirty();
      this._syncControls();
    }

    _captureTrigger(overlayEl, fallbackSel) {
      const ae = document.activeElement;
      const inGlobe = ae && ae !== document.body && $id('tab-globe')?.contains(ae) && (!overlayEl || !overlayEl.contains(ae));
      const el = inGlobe ? ae : (fallbackSel ? document.querySelector(fallbackSel) : null);
      return el ? { el, peerKey: el.dataset?.peerKey || null } : null;
    }

    _restoreTrigger(trig, fallbackSel) {
      let target = trig?.el?.isConnected ? trig.el : null;
      if (!target && trig?.peerKey) {
        for (const node of document.querySelectorAll('[data-peer-key]')) {
          if (node.dataset.peerKey === trig.peerKey) { target = node; break; }
        }
      }
      if (!target && fallbackSel) target = document.querySelector(fallbackSel);
      target?.focus?.({ preventScroll: true });
    }

    toggleTable() {
      const opening = !this._tableOpen;
      if (opening) {
        this._tableTrigger = this._captureTrigger($id('globe-table-drawer'), '#globe-table-btn');
        this._settingsOpen = this._dropPinMode = false;
        $tog('globe-settings-popover', 'hidden', true);
      }
      this._tableOpen = opening;
      this._syncControls();
      $tog('globe-table-drawer', 'hidden', !this._tableOpen);
      $tog('globe-table-btn', 'active', this._tableOpen);
      this._renderTable();
      if (opening) {
        document.querySelector('#globe-table-drawer button[data-gaction="toggleTable"]')?.focus({ preventScroll: true });
      } else {
        this._restoreTrigger(this._tableTrigger, '#globe-table-btn');
        this._tableTrigger = null;
      }
    }

    toggleSettings() {
      const wasDropPin = this._dropPinMode;
      this._dropPinMode = false;
      const opening = !wasDropPin && !this._settingsOpen;
      if (opening) {
        this._settingsTrigger = this._captureTrigger($id('globe-settings-popover'), '#globe-settings-btn');
        this._tableOpen = false;
      }
      this._settingsOpen = opening;
      this._homeDraft = false;
      this._clearSearch();
      $txt('globe-home-feedback', 'Review your selection and save to move the pin.');
      this._syncControls();
      if (this._settingsOpen) { this._selectedKey = null; this._renderInspector(); }
      $tog('globe-settings-popover', 'hidden', !this._settingsOpen);
      if (this._settingsOpen) {
        $id('globe-settings-popover').scrollTop = 0;
        this._refreshStatus();
        $id('globe-home-search')?.focus();
      } else {
        this._restoreTrigger(this._settingsTrigger, '#globe-settings-btn');
        this._settingsTrigger = null;
      }
    }

    startDropPin() {
      this._dropPinMode = true;
      this._settingsOpen = false;
      $tog('globe-settings-popover', 'hidden', true);
      this._autoOrbit = false; this._syncOrbitBtn();
      this._syncControls();
    }

    _clearSearch() {
      this._armedWan = false;
      const inp = $id('globe-home-search');
      if (inp) inp.value = '';
      $id('globe-home-search-results')?.replaceChildren();
      $tog('globe-home-search-results', 'hidden', true);
    }

    _pickHome(lat, lon, label) {
      if (this._privacyMask) return;
      this._clearSearch();
      if (!this._settingsOpen) this.toggleSettings();
      this._homeDraft = true;
      $id('globe-home-label').value = label;
      $id('globe-home-lat').value = Number(lat).toFixed(2);
      $id('globe-home-lon').value = Number(lon).toFixed(2);
      $txt('globe-home-feedback', 'Review the coordinates, then save your location.');
      $id('globe-home-label').focus();
    }

    async searchHomeLocation(remote, worldwide = false) {
      const inp = $id('globe-home-search'), box = $id('globe-home-search-results');
      if (!inp || !box || this._privacyMask) return;
      this._armedWan = false;
      const q = inp.value.trim();
      $txt('globe-home-feedback', remote && q.length < 2 ? 'Enter at least two letters.' : '');
      if (q.length < 2) { box.classList.add('hidden'); return box.replaceChildren(); }
      const offlineHits = _searchOffline(q);
      const renderList = (rows, showMore) => {
        const nodes = rows.map((r) => {
          const btn = $el('button', 'globe-search-item');
          btn.type = 'button';
          btn.append($el('span', 'trunc', r.label), $el('span', 'globe-search-meta mono', `${Number(r.lat).toFixed(2)}, ${Number(r.lon).toFixed(2)}`));
          btn.onclick = () => this._pickHome(r.lat, r.lon, r.label);
          return btn;
        });
        if (showMore) {
          const more = $el('button', 'globe-search-item', 'Search online with OpenStreetMap');
          more.type = 'button'; more.style.color = 'var(--info-fg)';
          more.onclick = () => this.searchHomeLocation(true, true);
          nodes.push(more);
        }
        if (!nodes.length) {
          const empty = $el('div', 'small muted', 'No matching locations found.');
          empty.style.padding = '6px 8px';
          nodes.push(empty);
        }
        box.replaceChildren(...nodes);
        box.classList.remove('hidden');
      };
      if (!remote) return renderList(offlineHits, true);
      if (offlineHits.length === 1 && !worldwide) return this._pickHome(offlineHits[0].lat, offlineHits[0].lon, offlineHits[0].label);
      if (!worldwide) {
        if (!offlineHits.length) $txt('globe-home-feedback', 'No local match. Online search sends your query to OpenStreetMap.');
        return renderList(offlineHits, true);
      }
      const btn = $id('globe-home-search-btn');
      if (btn.disabled) return;
      btn.disabled = true; btn.textContent = 'Searching…';
      try {
        const merged = [...(((await this._apiJson(`/api/v1/globe/geocode?q=${encodeURIComponent(q)}`))?.results) || [])];
        for (const off of offlineHits) {
          if (!merged.some((r) => Math.abs(r.lat - off.lat) < 0.25 && Math.abs(r.lon - off.lon) < 0.25)) merged.push(off);
        }
        if (q === inp.value.trim()) renderList(merged.slice(0, 8), false);
      } catch (e) {
        if (q !== inp.value.trim()) return;
        renderList(offlineHits, true);
        $txt('globe-home-feedback', 'Online search is unavailable. Pick a point on the globe or enter coordinates.');
      } finally {
        if (btn) { btn.disabled = false; btn.textContent = 'Search'; }
      }
    }

    _post(path, body) {
      return this._apiJson(path, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify(body),
      });
    }

    _finishHomeSave(res, toastMsg) {
      this._homeDraft = false;
      this._clearSearch();
      this.home = res;
      this._dropPinMode = this._settingsOpen = false;
      this._initialHomeSnapped = true;
      this._homeSaveVersion = (this._homeSaveVersion || 0) + 1;
      $tog('globe-settings-popover', 'hidden', true);
      this._toast(toastMsg, 'ok');
      $id('globe-settings-btn')?.focus();
      this.flyHome();
      this._syncControls();
    }

    async saveHome(lat, lon, label) {
      const latNum = Number(lat), lonNum = Number(lon);
      const field = $id('globe-location');
      if (field.disabled || this._privacyMask) return;
      if ($id('globe-home-search').value.trim()) {
        return $txt('globe-home-feedback', 'Choose a search result before saving, or clear the search to use the coordinates.');
      }
      if (lat === '' || lon === '' || !(Math.abs(latNum) <= 90 && Math.abs(lonNum) <= 180)) {
        return $txt('globe-home-feedback', 'Latitude must be −90 to 90. Longitude must be −180 to 180.');
      }
      field.disabled = true;
      try {
        const res = await this._post('/api/v1/globe/home', { lat: latNum, lon: lonNum, label: String(label || 'Home') });
        $txt('globe-home-feedback', '');
        this._finishHomeSave(res, 'Home location saved.');
      } catch (e) { $txt('globe-home-feedback', 'Could not save. ' + e.message); }
      finally { field.disabled = false; }
    }

    async _resetHomeToWan() {
      const field = $id('globe-location');
      if (this._privacyMask || field.disabled) return;
      if (!this._armedWan) {
        this._armedWan = true;
        $txt('globe-home-feedback', 'External lookup sees server IP. Choose Use server IP again within 4 seconds to confirm.');
        clearTimeout(this._armedWanT);
        this._armedWanT = setTimeout(() => { this._armedWan = false; }, 4000);
        return;
      }
      this._armedWan = false;
      clearTimeout(this._armedWanT);
      field.disabled = true;
      $txt('globe-home-feedback', 'Locating the server…');
      try {
        const res = await this._post('/api/v1/globe/home', { lookup_once: true });
        if (this._settingsOpen && field.isConnected) this._pickHome(res.lat, res.lon, res.label);
      } catch (e) { $txt('globe-home-feedback', 'Server IP lookup failed. Choose a city or pick a point on the map.'); }
      finally { field.disabled = false; }
    }

    async downloadFreeAtlas(kind = 'city') {
      const buttons = [$id('globe-atlas-dl-btn'), $id('globe-asn-dl-btn')];
      if (buttons[0].disabled) return;
      for (const b of buttons) b.disabled = true;
      const note = (msg) => $txt('globe-download-feedback', msg);
      note('Downloading and verifying ' + (kind === 'asn' ? 'network' : 'city') + ' data…');
      try {
        const res = await this._post('/api/v1/globe/atlas/download', { kind });
        if (!(kind === 'asn' ? res.asn_loaded : res.city_loaded)) throw new Error('Atlas did not activate.');
        this.atlas = res;
        note('Installed and active.');
        if (this.mode === 'live' && this.ws?.readyState === WebSocket.OPEN) {
          this.ws.send(JSON.stringify({ hash: this._hashFilter || null, backend: this.backendFilter === 'all' ? 'all' : this.backendFilter }));
        }
      } catch (e) { note('Could not install. ' + e.message); }
      finally {
        for (const b of buttons) b.disabled = false;
        this._syncControls();
      }
    }

    async _banPeerToken(peerToken) {
      const key = this._selectedKey;
      try {
        await this._post('/api/v1/globe/ban-peer', { peer_token: peerToken });
        this._toast('Peer banned.', 'ok');
        if (key !== this._selectedKey) return;
        const it = this._renderedItems.find(x => x.key === key || x.peers?.some(p => p.peer_token === peerToken));
        if (it) this.ripples.push({ vec: GM._latLonToVec(it.lat, it.lon), colorRgb: themePalette().banRgb, startMs: performance.now(), durationMs: 2400 });
        this._selectItem(null);
        this._markDirty();
      } catch (e) { this._toast('Ban failed: ' + e.message, 'bad'); }
    }

    async _refreshStatus() {
      try {
        const version = this._homeSaveVersion;
        const st = await this._apiJson('/api/v1/globe/status');
        if (st.home && version === this._homeSaveVersion) this.home = st.home;
        if (st.atlas) this.atlas = st.atlas;
        this._markDirty();
        this._syncControls();
      } catch (_) {
        if (!this.atlas) $txt('globe-atlas-status', 'Could not check atlas status. Reopen setup to retry.');
      }
    }

    async loadHistory(mode) {
      const m = mode === 'timelapse' ? 'timelapse' : 'cumulative';
      // A slower earlier range or client must never replace the current one.
      const request = this._historyRequest = {};
      const version = this._homeSaveVersion;
      const active = () => this._historyRequest === request && this.mode === m && this.running;
      this._historyStatus = 'loading';
      this[m] = this._selectedKey = null;
      this._tlPlaying = false;
      this._clearHover();
      this._renderedItems = [];
      this._renderInspector();
      this._renderTable();
      this._syncControls();
      let url = '/api/v1/globe/history?mode=' + m + '&range=' + encodeURIComponent(this._historyRange);
      if (this._hashFilter) url += '&hash=' + encodeURIComponent(this._hashFilter);
      if (this.backendFilter && this.backendFilter !== 'all') url += `&backend=${encodeURIComponent(this.backendFilter)}`;
      try {
        const data = await this._apiJson(url);
        if (!active()) return;
        if (!Array.isArray(m === 'timelapse' ? data?.buckets : data?.flows)) throw new Error();
        this._historyStatus = '';
        if (data.home && version === this._homeSaveVersion) this.home = data.home;
        this[m] = data;
        if (m === 'timelapse') this._tlIndex = Math.max(0, data.buckets.length - 1);
        this._renderedItems = this._buildDisplayItems().items;
        this._markDirty();
        this._syncControls();
        this._renderTable();
      } catch (_) {
        if (!active()) return;
        this._historyStatus = 'failed';
        this._syncControls();
      }
    }

    toggleTimelapsePlay() {
      if (!this.timelapse || !this.timelapse.buckets || this.timelapse.buckets.length === 0) return;
      this._tlPlaying = !this._tlPlaying;
      if (this._tlPlaying && this._tlIndex >= this.timelapse.buckets.length - 1) {
        this._tlIndex = 0;
      }
      this._tlLastStep = performance.now();
      this._markDirty();
      this._syncControls();
    }

    cycleTimelapseSpeed() {
      this._tlSpeed = this._tlSpeed === 1 ? 5 : this._tlSpeed === 5 ? 20 : 1;
      this._syncControls();
    }

    scrubTimelapse(idx) {
      if (!this.timelapse || !this.timelapse.buckets) return;
      this._tlIndex = GM.clamp(Number(idx), 0, Math.max(0, this.timelapse.buckets.length - 1));
      this._tlPlaying = false;
      this._markDirty();
      this._renderedItems = this._buildDisplayItems().items;
      this._syncControls();
      this._renderTable();
    }

    _readToken() {
      for (const s of ['localStorage', 'sessionStorage']) {
        for (const k of ['monarr_token', 'monarr_bearer']) {
          try { const v = window[s]?.getItem(k); if (v) return v; } catch (_) {}
        }
      }
      return '';
    }

    async _mintWsTicket(tok) {
      try {
        const r = await fetch('/api/v1/auth/ws-ticket', {
          method: 'POST',
          credentials: 'include',
          mode: 'same-origin',
          redirect: 'error',
          referrerPolicy: 'origin',
          headers: {
            'Content-Type': 'application/json',
            'Authorization': 'Bearer ' + tok,
          },
          body: JSON.stringify({ scope: 'globe' }),
        });
        if (r.status === 401 || r.status === 403) return { status: 'auth' };
        let body = null;
        try { body = await r.json(); } catch (_) {}
        if (r.status === 429) {
          const ra = parseInt(r.headers.get('retry-after') || '', 10);
          const secs = Number.isFinite(ra) && ra > 0 ? Math.min(ra, 3600) : (body && body.retry_after_secs) || 15;
          return { status: 'rate', delayMs: secs * 1000 };
        }
        if (!r.ok || !body || !body.ticket) return { status: 'retry' };
        return { status: 'ok', ticket: String(body.ticket) };
      } catch (_) {
        return { status: 'retry' };
      }
    }

    async _probeAuthMe() {
      try {
        const r = await fetch('/api/v1/auth/me', { credentials: 'include' });
        if (r.status === 401 || r.status === 403) return { status: 'auth' };
        if (r.status === 429) {
          const ra = parseInt(r.headers.get('retry-after') || '', 10);
          const secs = Number.isFinite(ra) && ra > 0 ? Math.min(ra, 3600) : 15;
          return { status: 'rate', delayMs: secs * 1000 };
        }
        if (!r.ok) return { status: 'retry' };
        const me = await r.json();
        const authed = Boolean(me && (me.authenticated || me.auth_required === false));
        return { status: authed ? 'retry' : 'auth' };
      } catch (_) {
        return { status: 'retry' };
      }
    }

    _scheduleWsDelay(delayMs, myGen) {
      if (myGen !== this._wsGen || !this.running || this.mode !== 'live' || this._wsStopReason === 'auth') return;
      if (!navigator.onLine) {
        return this._liveState('offline');
      }
      if (this._wsReconnectTimer) {
        clearTimeout(this._wsReconnectTimer);
        this._wsReconnectTimer = null;
      }
      this._wsReconnectTimer = setTimeout(() => {
        this._wsReconnectTimer = null;
        if (myGen !== this._wsGen || !this.running || this.mode !== 'live' || this._wsStopReason === 'auth') return;
        if (document.visibilityState === 'hidden') {
          this._wsDeferred = true;
          return;
        }
        if (!this.ws) this._connectWs();
      }, delayMs);
    }

    _scheduleWsBackoff(myGen) {
      const attempt = this._wsAttempt || 0;
      this._wsAttempt = attempt + 1;
      const delay = geometry ? gstep(7, attempt, Math.random())[0] : 1000;
      this._scheduleWsDelay(delay, myGen);
    }

    _clearWsResources() {
      if (this._wsReconnectTimer) {
        clearTimeout(this._wsReconnectTimer);
        this._wsReconnectTimer = null;
      }
      if (this._wsStableTimer) {
        clearTimeout(this._wsStableTimer);
        this._wsStableTimer = 0;
      }
      if (this._liveUiTimer) {
        clearTimeout(this._liveUiTimer);
        this._liveUiTimer = 0;
      }
      if (this.ws) {
        const old = this.ws;
        this.ws = null;
        old.onopen = null;
        old.onmessage = null;
        old.onerror = null;
        old.onclose = null;
        try { old.close(); } catch (_) {}
      }
    }

    _liveState(reason) {
      this._wsStopReason = reason;
      const stamp = $id('globe-replay-label');
      if (!stamp || this.mode !== 'live') return;
      const frame = this._replayRing[this._replayIdx];
      const label = { offline: 'Offline', auth: 'Sign in', waiting: 'Connecting…', error: 'Not live', retry: 'Retrying…' }[reason];
      stamp.textContent = label || (frame ? '-' + Math.round((Date.now() - frame.ts) / 1000) + 's' : this._livePaused ? 'PAUSED' : 'LIVE');
      stamp.classList.toggle('is-paused', Boolean(label || this._livePaused));
    }

    async _connectWs() {
      const myGen = ++this._wsGen;
      this._clearWsResources();
      this._wsOpened = false;
      this._liveState('waiting');
      this._wsDeferred = false;

      if (!this.running || this.mode !== 'live') return;
      if (!navigator.onLine) {
        return this._liveState('offline');
      }
      if (document.visibilityState === 'hidden') {
        this._wsDeferred = true;
        return;
      }

      const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
      const tok = this._readToken();
      let url = `${proto}//${location.host}/ws/globe`;
      const qp = [];
      if (tok) {
        const minted = await this._mintWsTicket(tok);
        if (myGen !== this._wsGen || !this.running || this.mode !== 'live') return;
        if (minted.status === 'auth') {
          return this._liveState('auth');
        }
        if (minted.status === 'rate') {
          this._scheduleWsDelay(minted.delayMs, myGen);
          return;
        }
        if (minted.status !== 'ok') {
          this._scheduleWsBackoff(myGen);
          return;
        }
        qp.push('ticket=' + encodeURIComponent(minted.ticket));
      }
      if (this._hashFilter) qp.push('hash=' + encodeURIComponent(this._hashFilter));
      if (this.backendFilter && this.backendFilter !== 'all') {
        qp.push('backend=' + encodeURIComponent(this.backendFilter));
      }
      if (qp.length) url += '?' + qp.join('&');

      const ws = new WebSocket(url);
      this.ws = ws;
      ws.onopen = () => {
        if (myGen !== this._wsGen || this.ws !== ws) {
          try { ws.close(); } catch (_) {}
          return;
        }
        this._wsOpened = true;
        if (this._wsStableTimer) clearTimeout(this._wsStableTimer);
        this._wsStableTimer = setTimeout(() => {
          this._wsStableTimer = 0;
          if (myGen === this._wsGen && this.ws === ws && this._wsOpened) {
            this._wsAttempt = 0;
          }
        }, 3000);
      };
      ws.onmessage = (ev) => {
        if (myGen !== this._wsGen || this.ws !== ws) return;
        let msg;
        try { msg = JSON.parse(ev.data); } catch (_) { return; }
        if (msg.type === 'error') return this._liveState('error');
        if (this._wsStopReason && ((msg.type === 'snapshot' && msg.data) || msg.type === 'delta')) this._liveState(null);
        const upsertPeers = (arr) => { for (const p of arr || []) this._livePeers.set(`${p.torrent_hash}:${p.peer_token}`, p); };
        if (msg.type === 'snapshot' && msg.data) {
          const s = msg.data;
          this.home = s.home || this.home;
          if (!this._initialHomeSnapped && this.home) {
            this._initialHomeSnapped = true;
            this.camera.fly(this.home.lat ?? 40.71, this.home.lon ?? -74.01, this.dist, 0, true);
            this._syncCamera();
          }
          for (const k of ['atlas', 'backends']) this[k] = s[k] || this[k];
          this.stats = s.stats || {};
          this.torrents = s.torrents || [];
          this._livePeers.clear();
          upsertPeers(s.peers);
          this._pushPulses(s.pulses || []);
          this._recordReplayFrame();
          this._markDirty();
          this._scheduleLiveUiSync(true);
        } else if (msg.type === 'delta') {
          for (const k of ['home', 'backends', 'stats', 'torrents']) if (msg[k]) this[k] = msg[k];
          for (const rk of (msg.remove || [])) this._livePeers.delete(rk);
          upsertPeers(msg.upsert);
          this._pushPulses(msg.pulses || []);
          this._recordReplayFrame();
          if (!this._livePaused) {
            this._markDirty();
            this._scheduleLiveUiSync(false);
          }
        }
      };
      ws.onclose = async (ev) => {
        if (myGen !== this._wsGen) return;
        if (this._wsStableTimer) {
          clearTimeout(this._wsStableTimer);
          this._wsStableTimer = 0;
        }
        if (this.ws === ws) this.ws = null;
        if (!this.running || this.mode !== 'live') return;
        this._liveState('retry');
        if (!navigator.onLine) {
          return this._liveState('offline');
        }
        if (ev && (ev.code === 4401 || ev.code === 4403 || ev.code === 1008)) {
          return this._liveState('auth');
        }
        if (!this._wsOpened && !tok) {
          const probe = await this._probeAuthMe();
          if (myGen !== this._wsGen || !this.running || this.mode !== 'live') return;
          if (probe.status === 'auth') {
            return this._liveState('auth');
          }
          if (probe.status === 'rate') {
            this._scheduleWsDelay(probe.delayMs, myGen);
            return;
          }
        }
        this._scheduleWsBackoff(myGen);
      };
    }

    _scheduleLiveUiSync(full = false) {
      if (full) this._liveNeedsFullSync = true;
      if (this._liveUiTimer) return;
      this._liveUiTimer = setTimeout(() => {
        this._liveUiTimer = 0;
        const doFull = this._liveNeedsFullSync;
        this._liveNeedsFullSync = false;
        if (!this.running || (this._livePaused && !doFull)) return;
        if (this._tableOpen || this._selectedKey) this._renderedItems = this._buildDisplayItems().items;
        if (doFull) {
          this._syncControls();
        } else {
          this._syncStatsOnly();
          this._syncBackendPills();
          this._renderCallouts();
        }
        if (this._tableOpen) this._renderTable();
        if (this._selectedKey) this._renderInspector();
      }, 240);
    }

    _disconnectWs() {
      this._wsGen++;
      this._clearWsResources();
    }

    _pushPulses(pulses) {
      if (!this.layers.pulses || this._reducedMotion) return;
      const now = performance.now();
      const pal = themePalette();
      for (const p of pulses) {
        if (this.ripples.length > 180) this.ripples.shift();
        const colorRgb =
          p.kind === 'banned' ? pal.banRgb : p.kind === 'have' ? pal.haveRgb : pal.inboundRgb;
        this.ripples.push({
          vec: GM._latLonToVec(p.lat, p.lon),
          colorRgb,
          startMs: now,
          durationMs: p.kind === 'banned' ? 2400 : 1200,
        });
      }
    }

    _recordReplayFrame() {
      const peersArr = Array.from(this._livePeers.values());
      this._replayRing.push({
        ts: Date.now(),
        peers: peersArr,
        stats: Object.assign({}, this.stats),
      });
      if (this._replayRing.length > REPLAY_MAX_FRAMES) {
        this._replayRing.shift();
        if (this._replayIdx > 0) this._replayIdx--;
      }
      const slider = $id('globe-replay-slider');
      if (slider) {
        slider.max = String(Math.max(0, this._replayRing.length - 1));
        if (this._replayIdx < 0) slider.value = slider.max;
      }
    }

    _buildDisplayItems() {
      const pal = themePalette();
      let rawPeers = [];
      let sunEpoch = Date.now();

      const mkHist = (f, state) => ({
        peer_token: f.geo_key,
        torrent_hash: this._hashFilter || 'all',
        torrent_name: this._hashFilter || 'All Torrents',
        area_label: f.area_label,
        country_code: f.country_code,
        geo_key: f.geo_key,
        lat: f.lat,
        lon: f.lon,
        dl_bps: f.bytes_in,
        ul_bps: f.bytes_out,
        downloaded_bytes: f.bytes_in,
        uploaded_bytes: f.bytes_out,
        state,
        have_rx_count: f.have_pulses,
        isHistory: true,
      });
      if (this.mode === 'live') {
        if (this._replayIdx >= 0 && this._replayRing[this._replayIdx]) {
          const frame = this._replayRing[this._replayIdx];
          rawPeers = frame.peers;
          sunEpoch = frame.ts;
        } else {
          rawPeers = Array.from(this._livePeers.values());
        }
      } else if (this.mode === 'timelapse') {
        const b = (this.timelapse?.buckets || [])[this._tlIndex];
        if (b) {
          sunEpoch = Date.parse(b.bucket_ts) || Date.now();
          rawPeers = (b.flows || []).map((f) => mkHist(f, f.bytes_in > 0 && f.bytes_out > 0 ? 'bidirectional' : f.bytes_in > 0 ? 'feeding_us' : 'we_feed'));
        }
      } else if (this.mode === 'cumulative') {
        rawPeers = (this.cumulative?.flows || []).map((f) => mkHist(
          f,
          this._cumLens === 'sources' || f.bytes_in > f.bytes_out * 2
            ? 'feeding_us'
            : this._cumLens === 'destinations' || f.bytes_out > f.bytes_in * 2
            ? 'we_feed'
            : 'bidirectional',
        ));
      }

      const filtered = rawPeers.filter((p) => {
        if (this.mode === 'cumulative') {
          if (this._cumLens === 'sources' && (p.downloaded_bytes || 0) === 0) return false;
          if (this._cumLens === 'destinations' && (p.uploaded_bytes || 0) === 0) return false;
        }
        if (this._dirFilter === 'all') return true;
        if (this._dirFilter === 'feeding_us') return p.state === 'feeding_us' || p.state === 'bidirectional';
        if (this._dirFilter === 'we_feed') return p.state === 'we_feed' || p.state === 'bidirectional';
        if (this._dirFilter === 'choked') return p.state === 'choked' || p.state === 'snubbed';
        return true;
      });

      const shouldCluster = this.mode === 'live' && this.layers.clusters && this.proj === '3d' && this.dist > 2.05;
      const items = [];

      if (shouldCluster) {
        const buckets = new Map();
        for (const p of filtered) {
          const bKey = `${Math.round(p.lat * 5)}:${Math.round(p.lon * 5)}`;
          let b = buckets.get(bKey);
          if (!b) {
            b = { key: 'cluster:' + bKey, peers: [], lat: p.lat, lon: p.lon, area: p.area_label, dl: 0, ul: 0 };
            buckets.set(bKey, b);
          }
          b.peers.push(p);
          b.dl += p.dl_bps || 0;
          b.ul += p.ul_bps || 0;
        }
        for (const b of buckets.values()) {
          if (b.peers.length === 1) {
            items.push(this._peerToItem(b.peers[0], b.peers[0].lat, b.peers[0].lon, pal));
          } else {
            const state = b.dl > 0 && b.ul > 0 ? 'bidirectional' : b.dl > 0 ? 'feeding_us' : b.ul > 0 ? 'we_feed' : 'choked';
            const st = this._stateStyle(state, b.dl, b.ul, pal);
            const showArc = state !== 'choked' || this.layers.idleTethers || this._selectedKey === b.key;
            items.push({
              key: b.key,
              isCluster: true,
              count: b.peers.length,
              peers: b.peers,
              lat: b.lat,
              lon: b.lon,
              area_label: `${b.area} (${b.peers.length} peers)`,
              dl_bps: b.dl,
              ul_bps: b.ul,
              state,
              score: b.dl + b.ul + b.peers.length,
              showArc,
              isClusterIdle: state === 'choked',
              isStarlink: b.peers.some((p) => StarlinkShell._isStarlinkNetwork(p.network_label)),
              nodeSize: Math.min(18, 9 + Math.sqrt(b.peers.length) * 2.2),
              ...st,
            });
          }
        }
      } else {
        const seenCoords = new Map();
        for (const p of filtered) {
          const cKey = `${Math.round(p.lat * 20)}:${Math.round(p.lon * 20)}`;
          const idx = seenCoords.get(cKey) || 0;
          seenCoords.set(cKey, idx + 1);
          let lat = p.lat;
          let lon = p.lon;
          if (idx > 0 && this.mode === 'live') {
            const h = GM._hashStr(p.peer_token || String(idx));
            const ang = idx * GOLDEN_ANGLE + (h % 360) * 0.002;
            const rad = 0.28 * Math.sqrt(idx);
            lat = GM.clamp(lat + Math.sin(ang) * rad, -88, 88);
            lon = GM._wrapLon(lon + Math.cos(ang) * rad);
          }
          items.push(this._peerToItem(p, lat, lon, pal));
        }
      }

      items.sort((a, b) => b.score - a.score);
      return { items, sunEpoch };
    }

    _peerToItem(p, lat, lon, pal) {
      const rateIn = p.isHistory ? (p.downloaded_bytes || 0) / 3600 : (p.dl_bps || 0);
      const rateOut = p.isHistory ? (p.uploaded_bytes || 0) / 3600 : (p.ul_bps || 0);
      const st = this._stateStyle(p.state, rateIn, rateOut, pal);
      const isIdle = p.state === 'choked' || p.state === 'snubbed';
      const key = `${p.torrent_hash}:${p.peer_token}`;
      return {
        key,
        isCluster: false,
        count: 1,
        peer: p,
        peers: [p],
        lat,
        lon,
        area_label: p.area_label,
        dl_bps: p.dl_bps || 0,
        ul_bps: p.ul_bps || 0,
        downloaded_bytes: p.downloaded_bytes || 0,
        uploaded_bytes: p.uploaded_bytes || 0,
        state: p.state,
        score: (p.dl_bps || 0) + (p.ul_bps || 0) + (p.downloaded_bytes || 0) * 0.001 + (p.uploaded_bytes || 0) * 0.001 + 1,
        showArc: !isIdle || this.layers.idleTethers || this._selectedKey === key,
        isStarlink: StarlinkShell._isStarlinkNetwork(p.network_label),
        nodeSize: isIdle ? 6.2 : 7.0 + st.strength * 4.5,
        isHistory: Boolean(p.isHistory),
        ...st,
      };
    }

    _stateStyle(state, rateIn, rateOut, pal) {
      const mag = GM._logScore(rateIn + rateOut);
      const isIdle = state === 'choked' || state === 'snubbed';
      let colorHex = pal.choked;
      let colorRgb = pal._chokedRgb;
      let pulseDir = 0;
      if (state === 'feeding_us') {
        colorHex = pal.inbound; colorRgb = pal.inboundRgb; pulseDir = -1;
      } else if (state === 'we_feed') {
        colorHex = pal.outbound; colorRgb = pal._outboundRgb; pulseDir = 1;
      } else if (state === 'bidirectional') {
        colorHex = pal.both; colorRgb = pal._bothRgb; pulseDir = -1;
      }
      return {
        strength: mag,
        width: isIdle ? 1.25 : 1.45 + mag * 2.75,
        alpha: isIdle ? 0.28 : 0.42 + mag * 0.52,
        pulseSpeed: 0.26 + Math.pow(mag, 0.6) * 0.58,
        colorHex,
        colorRgb,
        pulseDir,
        phaseOffset: (GM._hashStr(String(rateIn + rateOut)) % 1000) / 1000,
      };
    }

    _startLoop() {
      if (this.rafId) return;
      const tick = (now) => {
        if (!this.running) { this.rafId = 0; return; }
        this._frame(now);
        this.rafId = requestAnimationFrame(tick);
      };
      this.rafId = requestAnimationFrame(tick);
    }

    _frame(now) {
      let tlStepped = false;
      if (this.mode === 'timelapse' && this._tlPlaying && this.timelapse?.buckets?.length) {
        const stepMs = 950 / this._tlSpeed;
        if (now - this._tlLastStep >= stepMs) {
          this._tlLastStep = now;
          this._tlIndex++;
          if (this._tlIndex >= this.timelapse.buckets.length) {
            this._tlIndex = this.timelapse.buckets.length - 1;
            this._tlPlaying = false;
          }
          tlStepped = true;
          this._syncControls();
        }
      }

      const cameraMoved = this.proj === '3d' &&
        this.camera.advance(now, this._autoOrbit && !this._reducedMotion && !this._selectedKey);
      if (cameraMoved) this._syncCamera();

      if (getDpr() !== this._lastDpr) this._resize();
      const pal = themePalette(), use2D = this._is2d(), themeChanged = pal.light !== this._lastThemeLight;
      const termBucket = this.layers.terminator ? Math.floor(Date.now() / 15000) : -1;
      const hasRipples = Boolean(this.layers.ripples && this.ripples.length);
      const hasPulses = Boolean(this.layers.pulses && !this._reducedMotion && this._hasActivePulses);
      const hasSats = Boolean(this.layers.satellites && !this._reducedMotion);
      if (this.proj === '3d' && !use2D && !this._dirty && !cameraMoved && !tlStepped && !hasRipples && !hasPulses && !hasSats && !themeChanged && termBucket === this._lastTermBucket) return;

      this._lastThemeLight = pal.light;
      if (themeChanged && this.mode === 'timelapse') this._drawSparkline();
      this._lastTermBucket = termBucket;
      this._dirty = false;

      const { items, sunEpoch } = this._buildDisplayItems();
      const homeVec = GM._latLonToVec(this.home.lat, this.home.lon);
      const sats = this.layers.satellites ? StarlinkShell._computeSatellites(now * 0.001) : [];
      const homeSat = (this.layers.satellites && this.layers.homeStarlink) ? StarlinkShell._pickOverheadSatellite(sats, homeVec) : null;
      const activeSatMap = new Map();
      if (homeSat) activeSatMap.set(homeSat.id, homeSat);

      if (this._routeMode === 'fiber' && this._fiberRouter?.ready) {
        this._fiberRouter._setHome(this.home.lat, this.home.lon);
        const cap = Math.min(items.length, MAX_ARCS);
        for (let i = 0; i < cap; i++) {
          const it = items[i];
          if (!it.showArc) continue;
          it.route = this._fiberRouter._routeTo(it.lat, it.lon, `${it.lat.toFixed(2)},${it.lon.toFixed(2)}`);
          const peerVec = GM._latLonToVec(it.lat, it.lon);
          const peerSat = (this.layers.satellites && it.isStarlink) ? StarlinkShell._pickOverheadSatellite(sats, peerVec) : null;
          if (peerSat) activeSatMap.set(peerSat.id, peerSat);
          it.hybrid = (homeSat || peerSat) && it.route ? this._fiberRouter._buildHybridPath(it.route, homeVec, peerVec, homeSat, peerSat) : null;
        }
      }
      this._renderedItems = items;
      if (tlStepped) {
        this._renderTable();
        if (this._selectedKey) this._renderInspector();
      }

      const scene = {
        quat: this.quat, dist: this.dist,
        sunDir: this.layers.terminator ? GM._subsolarDir(sunEpoch) : [0.5, 0.3, 0.8],
        _useTerminator: this.layers.terminator, showBorders: this.layers.borders,
        showSubsea: this.layers.subseaCables, showOverland: this.layers.overlandCables,
        _showSatellites: this.layers.satellites, _routeMode: this._routeMode,
        starlinkSats: sats, activeSatIds: new Set(activeSatMap.keys()), activeSats: Array.from(activeSatMap.values()),
        palette: pal, _selectedKey: this._selectedKey, _reducedMotion: this._reducedMotion,
      };

      const farSide = this.proj === '3d' && GM.quatRotateVec(this.quat, homeVec)[2] <= 0.08;
      if (farSide !== this._homeFarSide) {
        this._homeFarSide = farSide;
        $tog('globe-snap-home-btn', 'is-farside', farSide);
        $txt('globe-snap-home-label', farSide ? 'Snap to Home (Far Side)' : 'Snap to Home');
      }

      const glCanvas = $id('globe-canvas');
      const c2dCanvas = $id('globe-2d-canvas');
      if (glCanvas) glCanvas.style.display = use2D ? 'none' : 'block';
      if (c2dCanvas) c2dCanvas.style.display = use2D ? 'block' : 'none';

      if (use2D) {
        this._c2dRenderer?.render(scene, items.slice(0, MAX_ARCS), this.home);
      } else {
        this._renderWebGL(scene, items, pal, now);
      }
      this._renderOverlayLabels(scene, items);
    }

    _pushRibbonSegment(arcFloats, p0, p1, halfWidth, rgb, alpha) {
      const pushV = (u, side) => {
        arcFloats.push(
          p0[0], p0[1], p0[2],
          p1[0], p1[1], p1[2],
          u, side,
          halfWidth,
          rgb[0], rgb[1], rgb[2], alpha
        );
      };
      // Triangle 1: (0,-1), (1,-1), (0,1)
      pushV(0, -1); pushV(1, -1); pushV(0, 1);
      // Triangle 2: (1,-1), (1,1), (0,1)
      pushV(1, -1); pushV(1, 1); pushV(0, 1);
    }

    _renderWebGL(scene, items, pal, now) {
      const homeVec = GM._latLonToVec(this.home.lat, this.home.lon);
      const arcFloats = [];
      const nodeFloats = [];

      const pushN = (v, scale, sz, rgb, a, kind) =>
        nodeFloats.push(v[0] * scale, v[1] * scale, v[2] * scale, sz, rgb[0], rgb[1], rgb[2], a, kind);
      pushN(homeVec, 1.006, 12.5, pal._homeRgb, 0.98, 2.0);
      const segs = 24, nowSec = now * 0.001, arcCap = Math.min(items.length, MAX_ARCS);
      let anyActivePulses = false;
      const emitPulses = (it, li, lanes, rgb, dim, sampleAt) => {
        if (!this.layers.pulses || this._reducedMotion || it.pulseDir === 0) return;
        anyActivePulses = true;
        const dir = lanes.length === 2 ? (li === 0 ? -1 : 1) : it.pulseDir;
        const num = it.strength > 0.6 ? 2 : 1;
        for (let k = 0; k < num; k++) {
          const ph = (nowSec * it.pulseSpeed + it.phaseOffset + k / num) % 1;
          pushN(sampleAt(dir > 0 ? ph : 1 - ph), 1, 4.8 + it.strength * 2.6, rgb, 0.96 * dim, 0.0);
        }
      };

      for (let idx = 0; idx < items.length; idx++) {
        const it = items[idx];
        const pVec = GM._latLonToVec(it.lat, it.lon);
        const dim = this._selectedKey && this._selectedKey !== it.key ? 0.16 : 1.0;
        pushN(pVec, 1.006, it.nodeSize, it.colorRgb, (it.isCluster ? 0.96 : 0.90) * dim, 0.0);
        if (it.isCluster || this._selectedKey === it.key || this._hoverKey === it.key) {
          pushN(pVec, 1.006, it.nodeSize * 1.85, it.colorRgb, 0.78 * dim, 1.0);
        }
        if (idx >= arcCap || !it.showArc) continue;
        const fiberOn = this._routeMode === 'fiber' && it.route && it.route.pts3D && it.route.pts3D.length >= 2;
        const lanes = it.state === 'bidirectional' ? (fiberOn ? [-0.0024, 0.0024] : [-0.009, 0.009]) : [0];
        const halfW = it.width * 0.72;
        if (fiberOn) {
          const offPt = (p, tan, off) => {
            if (!off) return p;
            const lv = GM.cross(p, tan), ll = Math.hypot(lv[0], lv[1], lv[2]);
            return ll > 1e-6 ? [p[0] + (lv[0] / ll) * off, p[1] + (lv[1] / ll) * off, p[2] + (lv[2] / ll) * off] : p;
          };
          const fPts = it.hybrid ? it.hybrid.fiberPts3D : it.route.pts3D;
          const beams = it.hybrid ? it.hybrid.beamSegs3D : [];
          for (let li = 0; li < lanes.length; li++) {
            const laneOff = lanes[li], rgb = lanes.length === 2 ? (li === 0 ? pal.inboundRgb : pal._outboundRgb) : it.colorRgb, al = it.alpha * 0.92 * dim;
            for (const [arr, w, col, a] of [[fPts.slice(0, -1).map((p, s) => [p, fPts[s + 1]]), halfW, rgb, al], [beams, Math.max(1.1, halfW * 0.85), pal._satBeamRgb, Math.min(1, al * 1.1)]]) {
              for (const [p0, p1] of arr) {
                const tan = [p1[0] - p0[0], p1[1] - p0[1], p1[2] - p0[2]];
                this._pushRibbonSegment(arcFloats, offPt(p0, tan, laneOff), offPt(p1, tan, laneOff), w, col, a);
              }
            }
            emitPulses(it, li, lanes, rgb, dim, (t) => it.hybrid
              ? this._fiberRouter._samplePolyline3D(it.hybrid.fullPts3D, it.hybrid.cumLen, it.hybrid.totalLen, t, laneOff, false)
              : this._fiberRouter._samplePointAtFraction(it.route, t, laneOff));
          }
          if ((this._selectedKey === it.key || this._hoverKey === it.key) && it.route._junctionVecs) {
            for (const jv of it.route._junctionVecs) pushN(jv, 1.006, 6.5, pal.haveRgb, 0.92, 1.0);
          }
        } else {
          const h = GM._arcHeight(homeVec, pVec);
          for (let li = 0; li < lanes.length; li++) {
            const laneOff = lanes[li], rgb = lanes.length === 2 ? (li === 0 ? pal.inboundRgb : pal._outboundRgb) : it.colorRgb;
            for (let s = 0; s < segs; s++) {
              const t0 = s / segs, t1 = (s + 1) / segs;
              const env = 0.42 + 0.58 * Math.sin(Math.PI * ((t0 + t1) * 0.5));
              this._pushRibbonSegment(arcFloats, GM._slerpArcPoint(homeVec, pVec, t0, h, laneOff), GM._slerpArcPoint(homeVec, pVec, t1, h, laneOff), halfW, rgb, it.alpha * env * dim);
            }
            emitPulses(it, li, lanes, rgb, dim, (t) => GM._slerpArcPoint(homeVec, pVec, t, h, laneOff));
          }
        }
      }

      if (scene._showSatellites && scene.starlinkSats) {
        const dpr = getDpr(), amb = 10.5 * dpr, act = 15.5 * dpr, ring = 22 * dpr;
        const drawSat = (sat, on) => {
          if (on) { pushN(sat.vec, 1, act, pal._satActiveRgb, 1, 3); pushN(sat.vec, 1, ring, pal._satBeamRgb, 0.88, 1); }
          else pushN(sat.vec, 1, amb, pal._satDotRgb, 0.92, 3);
        };
        for (const s of scene.starlinkSats) drawSat(s, scene.activeSatIds?.has(s.id));
        for (const s of (scene.activeSats || [])) if (s.synth) drawSat(s, true);
      }

      if (this.layers.ripples) {
        this.ripples = this.ripples.filter((r) => {
          const prog = (now - r.startMs) / r.durationMs;
          if (prog >= 1) return false;
          pushN(r.vec, 1.008, 8 + prog * 28, r.colorRgb, (1 - prog) * 0.85, 1.0);
          return true;
        });
      }

      this._hasActivePulses = anyActivePulses;
      scene._arcVerts = new Float32Array(arcFloats);
      scene._nodeData = new Float32Array(nodeFloats);
      this._glRenderer?.render(scene);
    }

    _drawPillLabel(ctx, text, x, y, bgFill, borderCol, textCol) {
      const boxW = this._measureTextWidth(ctx, ctx.font, text) + 14, bx = x + 10, by = y - 9.5;
      ctx.beginPath();
      if (ctx.roundRect) ctx.roundRect(bx, by, boxW, 19, 5);
      else ctx.rect(bx, by, boxW, 19);
      ctx.fillStyle = bgFill;
      ctx.fill();
      if (borderCol) { ctx.strokeStyle = borderCol; ctx.lineWidth = 1; ctx.stroke(); }
      ctx.fillStyle = textCol;
      ctx.fillText(text, bx + 7, y + 0.5);
    }

    _renderOverlayLabels(scene, items) {
      const overlay = $id('globe-label-canvas');
      if (!overlay) return;
      const ctx = overlay.getContext('2d');
      if (!ctx) return;
      const dpr = getDpr();
      const w = overlay.width / dpr;
      const h = overlay.height / dpr;
      ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
      ctx.clearRect(0, 0, w, h);

      const pal = scene.palette;
      const use2D = this._is2d();
      const project = (lat, lon) => use2D
        ? (this._c2dRenderer?._project2D(lat, lon, w, h) || null)
        : (this._glRenderer?._projectScreen(GM._latLonToVec(lat, lon), scene) || null);

      // Reserve priority bounding boxes for Home & active peers before drawing geographic labels
      const reserved = [];
      const hp = this.layers.labels ? project(this.home.lat, this.home.lon) : null;
      if (hp) reserved.push({ x: hp.x, y: hp.y, w: 120, h: 26 });

      const peerDraws = [];
      if (this.layers.labels) {
        for (const it of items.slice(0, 18)) {
          if (peerDraws.length >= 10 && it.key !== this._selectedKey && it.key !== this._hoverKey) continue;
          const p = project(it.lat, it.lon);
          if (!p) continue;
          if (p.y < 105 || p.y > h - 75) continue;
          if (reserved.some((q) => Math.abs(q.x - p.x) < 110 && Math.abs(q.y - p.y) < 24)) continue;
          reserved.push({ x: p.x, y: p.y, w: 110, h: 24 });
          peerDraws.push({ it, p });
        }
      }

      // 1. Geographic Continent & Country Labels (drawn behind Home/peer pills)
      if (this.layers.geoLabels) {
        const haloCol = pal.light ? 'rgba(241,245,249,0.85)' : 'rgba(6,10,18,0.85)';
        const zoomScale = use2D
          ? GM.clamp(w / 1200, 0.85, 1.35)
          : GM.clamp(Math.pow(3.2 / Math.max(1.42, this.dist), 0.78), 0.68, 1.88);
        const geoPlaced = reserved.map((r) => ({ x: r.x, y: r.y, hw: (r.w || 110) * 0.5, hh: (r.h || 24) * 0.5 }));
        const placeGeo = (txt, lat, lon, px, hwPad, hhScale, minY) => {
          const p = project(lat, lon);
          if (!p || p.y < minY || p.y > h - 68 || (!use2D && p.z < 0.22)) return;
          const hw = this._measureTextWidth(ctx, ctx.font, txt) * 0.5 + px * hwPad, hh = px * hhScale;
          if (geoPlaced.some((q) => Math.abs(q.x - p.x) < q.hw + hw && Math.abs(q.y - p.y) < q.hh + hh)) return;
          geoPlaced.push({ x: p.x, y: p.y, hw, hh });
          ctx.strokeText(txt, p.x, p.y);
          ctx.fillText(txt, p.x, p.y);
        };
        ctx.textAlign = 'center';
        ctx.textBaseline = 'middle';
        ctx.strokeStyle = haloCol;

        const contAlpha = use2D ? 0.52 : GM.clamp((this.dist - 2.45) / 0.65, 0, 1) * 0.54;
        if (contAlpha > 0.04) {
          const contPx = GM.clamp(11.0 * zoomScale, 8.5, 16.0);
          ctx.font = `700 ${contPx.toFixed(1)}px ${SANS}`;
          ctx.lineWidth = Math.max(2.2, contPx * 0.25);
          ctx.fillStyle = `rgba(${pal.light ? '51,65,85' : '148,163,184'},${contAlpha.toFixed(2)})`;
          for (const [cname, lat, lon] of _geoContinentsCache) placeGeo(cname, lat, lon, contPx, 0.6, 0.85, 95);
        }

        const maxTier = use2D ? 2 : (this.dist > 3.1 ? 1 : this.dist > 2.25 ? 2 : 3);
        ctx.fillStyle = pal.light ? 'rgba(30,41,59,0.74)' : 'rgba(203,213,225,0.72)';
        let lastTier = 0, fontPx = 10.5;
        for (const [name, _iso, lat, lon, tier] of _geoCountriesCache) {
          if (tier > maxTier) continue;
          if (tier !== lastTier) {
            lastTier = tier;
            fontPx = GM.clamp((tier === 1 ? 11.5 : tier === 2 ? 10 : 9) * zoomScale, 7.5, 22);
            ctx.font = `${tier === 1 ? 600 : 500} ${fontPx.toFixed(1)}px ${SANS}`;
            ctx.lineWidth = Math.max(2, fontPx * 0.24);
          }
          placeGeo(name, lat, lon, fontPx, 0.55, 0.82, 95);
        }
        ctx.textAlign = 'left';
      }

      // 2. Home & Active Peer Pill Badges
      if (!this.layers.labels) return;
      ctx.font = `600 11px ${SANS}`;
      ctx.textAlign = 'left';
      ctx.textBaseline = 'middle';

      const bgFill = pal.light ? 'rgba(255,255,255,0.90)' : 'rgba(9,13,22,0.86)';
      const borderCol = pal.light ? 'rgba(100,116,139,0.34)' : 'rgba(148,163,184,0.30)';
      const textCol = pal.light ? '#0f172a' : '#e2e8f0';

      if (hp) {
        const lbl = this._privacyMask ? 'Home (Masked)' : this.home.label;
        this._drawPillLabel(
          ctx,
          lbl,
          hp.x,
          hp.y,
          pal.light ? 'rgba(255,255,255,0.95)' : 'rgba(13,19,30,0.94)',
          pal.inbound,
          pal.light ? '#0f172a' : '#ffffff'
        );
      }

      for (const { it, p } of peerDraws) {
        const text = this._privacyMask
          ? (it.isCluster ? `${it.peers?.[0]?.country_code || 'Region'} (${it.count})` : (it.peer?.country_code || 'Region'))
          : it.area_label;
        const activeBorder = (it.key === this._selectedKey || it.key === this._hoverKey) ? it.colorHex : borderCol;
        this._drawPillLabel(ctx, text, p.x, p.y, bgFill, activeBorder, textCol);
      }
    }

    _pickAt(cssX, cssY) {
      const rect = this._getOverlayRect();
      if (!rect.width) return null;
      const scene = { quat: this.quat, dist: this.dist };
      let best = null;
      let bestD = 20;
      for (const it of this._renderedItems) {
        const pt = this._is2d()
          ? this._c2dRenderer?._project2D(it.lat, it.lon, rect.width, rect.height)
          : this._glRenderer?._projectScreen(GM._latLonToVec(it.lat, it.lon), scene);
        if (!pt) continue;
        const d = Math.hypot(pt.x - cssX, pt.y - cssY);
        if (d < bestD) {
          bestD = d;
          best = it;
        }
      }
      return best;
    }

    _clearHover() {
      this._pendingHover = this._hoverKey = null;
      $tog('globe-tooltip', 'hidden', true);
      $txt('globe-tooltip', '');
      this._markDirty();
    }

    _handleHover(cssX, cssY, clientX, clientY) {
      const tip = $id('globe-tooltip');
      if (this._dropPinMode) return $tog('globe-tooltip', 'hidden', true);
      const hit = this._pickAt(cssX, cssY);
      const nextHover = hit ? hit.key : null;
      if (nextHover !== this._hoverKey) { this._hoverKey = nextHover; this._markDirty(); }
      const stage = $id('globe-stage');
      if (stage) stage.style.cursor = hit ? 'pointer' : 'grab';
      if (!tip) return;
      if (!hit) return tip.classList.add('hidden');
      const area = this._privacyMask ? (hit.peer?.country_code || 'Masked Region') : hit.area_label;
      const lines = [area];
      if (hit.isCluster) {
        lines.push(`${hit.count} peers · ↓ ${fmtRate(hit.dl_bps)} · ↑ ${fmtRate(hit.ul_bps)}`);
      } else if (hit.isHistory) {
        lines.push(`In: ${fmtBytes(hit.downloaded_bytes)} · Out: ${fmtBytes(hit.uploaded_bytes)}`);
      } else if (hit.peer) {
        const p = hit.peer;
        const bk = backendNiceName(p.backend);
        const netLabel = p.network_label ? (this._privacyMask ? 'Masked ASN' : p.network_label) : '';
        lines.push(`${bk}${netLabel ? ' · ' + netLabel : ''}`);
        lines.push(`${p.client || 'Peer'} · ↓ ${fmtRate(p.dl_bps)} · ↑ ${fmtRate(p.ul_bps)}`);
        lines.push(`${Math.round((p.progress || 0) * 100)}% · ${p.rtt_ms != null ? p.rtt_ms + ' ms' : p.flags || 'Connected'}`);
      }
      if (!this._privacyMask && this._routeMode === 'fiber' && hit.route) {
        const cList = hit.route.cables || [];
        const satTag = (this.layers.satellites && (hit.isStarlink || this.layers.homeStarlink)) ? ' + Starlink LEO' : '';
        if (cList.length > 0) {
          const cTop = cList.slice(0, 2).join(', ') + (cList.length > 2 ? ` +${cList.length - 2}` : '');
          lines.push(`Fiber: ~${hit.route.totalKm.toLocaleString()} km · ${cTop}${satTag}`);
        } else {
          lines.push(`Fiber: ~${hit.route.totalKm.toLocaleString()} km · Overland${satTag}`);
        }
      }
      tip.textContent = lines.join('\n');
      tip.classList.remove('hidden');
      tip.style.left = Math.max(8, Math.min(window.innerWidth - (tip.offsetWidth || 270) - 8, clientX + 14)) + 'px';
      tip.style.top = Math.max(8, Math.min(window.innerHeight - (tip.offsetHeight || 120) - 8, clientY + 14)) + 'px';
    }

    _handleClick(cssX, cssY) {
      if (this._dropPinMode) {
        const coords = this._is2d()
          ? this._c2dRenderer?._unproject2D(cssX, cssY)
          : this._glRenderer?._unprojectScreen(cssX, cssY, { quat: this.quat, dist: this.dist });
        if (coords) this._pickHome(coords.lat, coords.lon, 'Home');
        else this._toast('Pick a point inside the map.', 'warn');
        return;
      }
      const hit = this._pickAt(cssX, cssY);
      this._selectItem(hit ? hit.key : null);
      if (hit) this._announce('Selected ' + (this._privacyMask ? (hit.peer?.country_code || 'Masked Region') : hit.area_label));
    }

    _selectItem(key) {
      if (key && (!this._selectedKey || !$id('globe-inspector')?.contains(document.activeElement))) {
        this._inspTrigger = this._captureTrigger($id('globe-inspector'), null);
      } else if (!key) {
        this._inspTrigger = null;
      }
      if (this._selectedKey !== key) {
        clearTimeout(this._armedBanTimer);
        this._armedBanTimer = 0;
        this._armedBanToken = null;
      }
      this._selectedKey = key;
      this._markDirty();
      this._renderInspector();
      this._renderTable();
    }

    _closeInspector() {
      const trig = this._inspTrigger;
      this._selectItem(null);
      this._syncControls();
      this._restoreTrigger(trig, this._tableOpen ? '#globe-table-btn' : '#globe-exit-btn');
    }

    _renderInspector() {
      const box = $id('globe-inspector');
      if (!box) return;
      if (!this._selectedKey) return $tog('globe-inspector', 'hidden', true);
      let it = this._renderedItems.find((x) => x.key === this._selectedKey);
      if (!it && this.mode === 'live' && this._livePeers.has(this._selectedKey)) {
        const p = this._livePeers.get(this._selectedKey);
        it = { key: this._selectedKey, lat: p.lat, lon: p.lon, area_label: p.area_label || p.country_code || 'Peer', dl_bps: p.dl_bps || 0, ul_bps: p.ul_bps || 0, peer: p };
      }
      if (!it) {
        this._selectedKey = this._armedBanToken = null;
        box.classList.add('hidden');
        return;
      }
      const prevScrollTop = box.scrollTop;
      this._settingsOpen = false;
      $tog('globe-settings-popover', 'hidden', true);
      box.classList.remove('hidden');
      $txt('globe-insp-title', this._privacyMask ? (it.peer?.country_code || 'Masked Region') : it.area_label);
      $txt('globe-insp-sub', it.isCluster ? `${it.count} peers near this location`
        : it.isHistory ? 'Transfer history · ' + this._historyRange
        : (this._privacyMask ? 'Masked Torrent' : (it.peer?.torrent_name || '')) + ' · ' + backendNiceName(it.peer?.backend));
      const body = $id('globe-insp-body');
      if (!body) return;
      const focusKey = body.contains(document.activeElement) && document.activeElement.dataset.actionKey;
      body.replaceChildren();
      const addRow = (k, v) => { const r = $el('div', 'row small'); r.append($el('span', 'muted', k), $el('strong', 'mono', v)); body.appendChild(r); };

      if (it.isCluster) {
        addRow('Aggregate Download', fmtRate(it.dl_bps));
        addRow('Aggregate Upload', fmtRate(it.ul_bps));
        const list = $el('div', 'stack g-6 mt-8');
        for (const p of it.peers.slice(0, 12)) {
          const netVal = p.network_label ? (this._privacyMask ? 'Masked ASN' : p.network_label) : '';
          const btn = $el('button', 'btn sm', `${p.client || backendNiceName(p.backend)}${netVal ? ' · ' + netVal : ''} · ↓${fmtRate(p.dl_bps)} ↑${fmtRate(p.ul_bps)}`);
          btn.type = 'button';
          btn.dataset.actionKey = `${p.torrent_hash}:${p.peer_token}`;
          btn.style.justifyContent = 'space-between';
          btn.onclick = () => { this._flyToLatLon(it.lat, it.lon, 1.85); this._selectItem(btn.dataset.actionKey); };
          list.appendChild(btn);
        }
        body.appendChild(list);
      } else if (it.isHistory) {
        for (const [k, v] of [['Received', fmtBytes(it.downloaded_bytes)], ['Sent', fmtBytes(it.uploaded_bytes)], ['Piece announcements', String(it.peer?.have_rx_count || 0)]]) addRow(k, v);
      } else if (it.peer) {
        const p = it.peer;
        for (const [k, v] of [
          ['IP address', 'Hidden'],
          ['Your client', backendNiceName(p.backend)],
          ...(p.network_label ? [['Network / ASN', this._privacyMask ? 'Masked ASN' : p.network_label]] : []),
          ['Peer’s client', p.client || 'Unknown'],
          ['Progress', Math.round((p.progress || 0) * 100) + '%'],
          ['Download Rate', fmtRate(p.dl_bps)],
          ['Upload Rate', fmtRate(p.ul_bps)],
          ['Session Down / Up', `${fmtBytes(p.downloaded_bytes)} / ${fmtBytes(p.uploaded_bytes)}`],
          ['RTT / Flags', `${p.rtt_ms != null ? p.rtt_ms + ' ms' : '-'} · ${p.flags || '-'}`],
          ['Piece announcements', String(p.have_rx_count || 0)],
        ]) addRow(k, v);
      }

      if (!this._privacyMask && this._routeMode === 'fiber' && this._fiberRouter && this._fiberRouter.ready) {
        this._fiberRouter._setHome(this.home.lat, this.home.lon);
        const route = it.route || this._fiberRouter._routeTo(it.lat, it.lon, `${it.lat.toFixed(2)},${it.lon.toFixed(2)}`);
        if (route) {
          const capList = (arr, empty) => arr.length ? arr.slice(0, 4).join(' → ') + (arr.length > 4 ? ` (+${arr.length - 4})` : '') : empty;
          addRow('Est. Fiber Path', `${route.totalKm.toLocaleString()} km (${route.subseaKm.toLocaleString()} km subsea · ${route.overlandKm.toLocaleString()} km overland)`);
          addRow('Subsea Cables', capList(route.cables || [], 'Overland Backbone'));
          if ((route.landings || []).length > 0) addRow('Cable Landings', capList(route.landings, ''));
          if (this.layers.satellites && (it.isStarlink || (it.peer && StarlinkShell._isStarlinkNetwork(it.peer.network_label)) || this.layers.homeStarlink)) {
            addRow('Satellite Hop', 'Starlink LEO (53° shell · AS14593)');
          }
          addRow('Path Model', 'Shortest-path physical cable estimate (Zero-IP)');
        }
      }

      if (!it.isCluster && !it.isHistory && it.peer) {
        const p = it.peer;
        const actions = $el('div', 'flex');
        actions.style.gap = '8px';
        actions.style.marginTop = '10px';
        const isArmed = this._armedBanToken === p.peer_token;
        const banBtn = $el('button', 'btn sm danger', isArmed ? 'Confirm ban' : 'Ban peer');
        banBtn.dataset.actionKey = 'ban';
        banBtn.type = 'button';
        banBtn.setAttribute('aria-pressed', isArmed ? 'true' : 'false');
        banBtn.onclick = () => {
          if (this._armedBanToken === p.peer_token) {
            clearTimeout(this._armedBanTimer);
            this._armedBanTimer = 0;
            this._armedBanToken = null;
            this._banPeerToken(p.peer_token);
          } else {
            clearTimeout(this._armedBanTimer);
            this._armedBanToken = p.peer_token;
            banBtn.textContent = 'Confirm ban';
            banBtn.setAttribute('aria-pressed', 'true');
            this._armedBanTimer = setTimeout(() => {
              if (this._armedBanToken === p.peer_token) {
                this._armedBanToken = null;
                this._armedBanTimer = 0;
                this._renderInspector();
              }
            }, 4000);
          }
        };
        const filtBtn = $el('button', 'btn sm', 'Show only this torrent');
        filtBtn.dataset.actionKey = 'filter';
        filtBtn.type = 'button';
        filtBtn.onclick = () => this.setFilterHash(p.torrent_hash);
        actions.append(banBtn, filtBtn);
        body.appendChild(actions);
      }
      if (focusKey) Array.from(body.querySelectorAll('button')).find(b => b.dataset.actionKey === focusKey)?.focus({ preventScroll: true });
      box.scrollTop = prevScrollTop;
    }

    _renderLeaderboard() {
      const card = $id('globe-leaderboard');
      const stage = $id('globe-stage');
      if (!card) return;
      if (this.mode !== 'cumulative' || !this.cumulative?.flows?.length) {
        $tog('globe-leaderboard', 'hidden', true);
        return $tog('globe-stage', 'has-leaderboard', false);
      }
      $tog('globe-leaderboard', 'hidden', false);
      $tog('globe-stage', 'has-leaderboard', true);
      const srcEl = $id('globe-top-sources');
      const dstEl = $id('globe-top-dests');
      const mkList = (rows, isSrc) => (rows || []).slice(0, 5).map((r) => {
        const peerKey = (this._hashFilter || 'all') + ':' + r.geo_key;
        const btn = $el('button', 'globe-rank-row');
        btn.type = 'button';
        btn.dataset.peerKey = peerKey;
        const val = $el('span', 'mono small', fmtBytes(isSrc ? r.bytes_in : r.bytes_out));
        val.style.color = isSrc ? 'var(--info-fg)' : 'var(--warn-fg)';
        btn.append($el('span', 'trunc', this._privacyMask ? (r.country_code || 'Region') : r.area_label), val);
        btn.onclick = () => {
          this._flyToLatLon(r.lat, r.lon, 2.05);
          this._selectItem(peerKey);
        };
        return btn;
      });
      if (srcEl) srcEl.replaceChildren(...mkList(this.cumulative.top_sources, true));
      if (dstEl) dstEl.replaceChildren(...mkList(this.cumulative.top_destinations, false));
    }

    _drawSparkline() {
      const cvs = $id('globe-sparkline');
      if (!cvs) return;
      const ctx = cvs.getContext('2d');
      if (!ctx) return;
      const buckets = this.timelapse?.buckets || [];
      const w = cvs.width, h = cvs.height;
      ctx.clearRect(0, 0, w, h);
      if (buckets.length === 0) return;

      let maxVal = 1;
      for (const b of buckets) {
        maxVal = Math.max(maxVal, b.total_in || 0, b.total_out || 0);
      }
      const pal = themePalette(), barW = Math.max(2, w / buckets.length);
      for (let i = 0; i < buckets.length; i++) {
        const b = buckets[i];
        const x = (i / buckets.length) * w;
        const hIn = ((b.total_in || 0) / maxVal) * (h * 0.48);
        const hOut = ((b.total_out || 0) / maxVal) * (h * 0.48);
        ctx.fillStyle = i === this._tlIndex ? (pal.light ? '#0f172a' : '#fff') : pal.inbound;
        ctx.fillRect(x, h * 0.5 - hIn, barW - 0.5, hIn);
        ctx.fillStyle = i === this._tlIndex ? (pal.light ? '#92400e' : '#fde68a') : pal.outbound;
        ctx.fillRect(x, h * 0.5, barW - 0.5, hOut);
      }
    }

    _renderTable() {
      if (!this._tableOpen) return;
      const tb = $id('globe-peer-tbody');
      if (!tb) return;
      const wrap = tb.closest('.table-wrap');
      const heading = $id('globe-table-drawer')?.querySelector('strong');
      if (heading) heading.textContent = this.mode === 'live' ? 'Connected peers' : 'Transfer history by location';
      const focusKey = tb.contains(document.activeElement) && document.activeElement.dataset.peerKey;
      const prevScrollTop = wrap ? wrap.scrollTop : 0;
      const rows = this._renderedItems.slice(0, 120).map((it) => {
        const tr = $el('tr', this._selectedKey === it.key ? 'active-row' : '');
        tr.tabIndex = 0;
        tr.dataset.peerKey = it.key;
        tr.style.cursor = 'pointer';
        const pick = () => {
          this._flyToLatLon(it.lat, it.lon, 2.05);
          this._selectItem(it.key);
        };
        tr.onclick = pick;
        tr.onkeydown = (e) => {
          if (e.key === 'Enter' || e.key === ' ') {
            e.preventDefault();
            pick();
          }
        };
        tr.append(
          $el('td', '', this._privacyMask ? (it.peer?.country_code || 'Masked') : it.area_label),
          $el('td', 'small', it.isHistory ? '—' : it.isCluster ? `${it.count} peers` : `${it.peer?.client || 'Peer'} (${backendNiceName(it.peer?.backend)})`),
          $el('td', 'small muted', it.isCluster ? 'Cluster' : (it.peer?.network_label ? (this._privacyMask ? 'Masked ASN' : it.peer.network_label) : '-')),
          $el('td', 'mono small', it.isHistory ? fmtBytes(it.downloaded_bytes) : fmtRate(it.dl_bps)),
          $el('td', 'mono small', it.isHistory ? fmtBytes(it.uploaded_bytes) : fmtRate(it.ul_bps)),
          $el('td', 'mono small', it.isHistory ? '-' : `${it.state}${it.peer?.rtt_ms != null ? ' · ' + it.peer.rtt_ms + 'ms' : ''}`),
        );
        return tr;
      });
      tb.replaceChildren(...rows);
      if (focusKey) (rows.find(r => r.dataset.peerKey === focusKey) || $id('globe-table-btn'))?.focus({ preventScroll: true });
      if (wrap) wrap.scrollTop = prevScrollTop;
    }

    _syncBackendPills() {
      const totalAll = this.backends.reduce((acc, b) => acc + (b.mapped_peers || 0), 0);
      const anyReachable = this.backends.some((b) => b.reachable);
      const seg = $id('globe-backend-seg');
      if (seg && this.backends.length) {
        const existingKeys = new Set(Array.from(seg.querySelectorAll('[data-gbackend]'), (el) => (el.dataset.gbackend || '').toLowerCase()));
        const qbitInstances = this.backends.filter((b) => b.backend === 'qbittorrent' && b.instance_id?.trim());
        if (qbitInstances.length > 1) {
          for (const inst of qbitInstances) {
            const key = inst.instance_id.trim().toLowerCase();
            if (existingKeys.has(key)) continue;
            const btn = $el('button', 'globe-seg-btn');
            btn.type = 'button';
            btn.dataset.gbackend = key; btn.dataset.gdyn = '1';
            btn.setAttribute('role', 'tab'); btn.setAttribute('aria-selected', 'false');
            const cnt = $el('span', 'globe-seg-count', '0'); cnt.dataset.gcount = key;
            btn.append($el('span', 'globe-dot idle'), $el('span', 'sensitive-text', inst.label || inst.instance_id), cnt);
            seg.appendChild(btn);
            existingKeys.add(key);
          }
        }
      }
      document.querySelectorAll('[data-gbackend]').forEach((btn, i) => {
        const label = btn.querySelector('.sensitive-text');
        if (label) {
          label._originalLabel ??= label.textContent;
          const text = this._privacyMask ? 'Client ' + i : label._originalLabel;
          if (label.textContent !== text) label.textContent = text;
        }
        const key = (btn.dataset.gbackend || '').toLowerCase(), isActive = key === this.backendFilter;
        btn.classList.toggle('active', isActive);
        btn.setAttribute('aria-selected', String(isActive));
        const dot = btn.querySelector('.globe-dot'), cntEl = btn.querySelector('[data-gcount]');
        if (key === 'all') {
          if (dot) dot.className = 'globe-dot ' + (totalAll > 0 ? 'ok' : anyReachable ? 'idle' : 'bad');
          if (cntEl) cntEl.textContent = String(totalAll);
        } else {
          const matched = this.backends.filter((b) => b.instance_id?.toLowerCase() === key || b.backend?.toLowerCase() === key);
          const mapped = matched.reduce((acc, b) => acc + (b.mapped_peers || 0), 0), reachable = matched.some((b) => b.reachable);
          if (dot) dot.className = 'globe-dot ' + (!matched.length ? 'idle' : !reachable ? 'bad' : mapped > 0 ? 'ok' : 'idle');
          if (cntEl) cntEl.textContent = String(mapped);
        }
      });
    }

    _renderCallouts() {
      const noCity = Boolean(this.atlas && !this.atlas.city_loaded);
      $tog('globe-pin-prompt', 'hidden', !this._dropPinMode);
      $tog('globe-stage', 'pinning', this._dropPinMode);
      $tog('globe-setup-dot', 'hidden', !noCity || !this.stats.unmapped_peers);
      const emptyCard = $id('globe-empty-banner');
      if (!emptyCard) return;

      let showEmpty = false, offerSetup = false, title = '', desc = '';
      const actions = [], addAct = (label, fn, primary = true) => actions.push({ label, fn, primary });

      if (this.mode === 'live') {
        if (this._renderedItems.length === 0 && (this.backends.length > 0 || !this.stats.total_peers)) {
          showEmpty = true;
          const activeEntry = this.backends.find((b) =>
            (b.instance_id && b.instance_id.toLowerCase() === this.backendFilter) ||
            (b.backend && b.backend.toLowerCase() === this.backendFilter)
          );
          const maskClient = (n) => this._privacyMask ? 'Client' : n;
          const activeName = this.backendFilter === 'all' ? 'All clients' : maskClient(activeEntry?.label || backendNiceName(this.backendFilter));
          const hidden = (this.stats.private_peers || 0) + (this.stats.unmapped_peers || 0);
          const backendKey = (b) => ((b.instance_id && b.instance_id.trim()) || b.backend || '').toLowerCase();
          const otherWithPeers = this.backends.find((b) => backendKey(b) !== this.backendFilter && (b.mapped_peers || 0) > 0);
          if ($id('globe-stage')?.dataset.bt === 'false' && $id('globe-stage')?.dataset.swarm !== 'true' && !this.backends.length) {
            offerSetup = true;
            [title, desc] = ['No torrent client connected', 'Connect a client to see the people exchanging files with you.'];
          } else if (this._dirFilter !== 'all' && (this.stats.mapped_peers || 0) > 0) {
            [title, desc] = ['No peers match "' + ({feeding_us:'Inbound', we_feed:'Outbound', choked:'Idle'})[this._dirFilter] + '" filter', `${this.stats.mapped_peers} mapped peers are connected under ${activeName}.`];
            addAct('Show All Directions', () => this.setDirFilter('all'));
          } else if (this.backendFilter !== 'all' && otherWithPeers) {
            const otherLabel = maskClient(otherWithPeers.label);
            [title, desc] = [`${activeName} has 0 connected peers right now`, `${otherLabel} has ${otherWithPeers.mapped_peers} active peers on ${otherWithPeers.active_torrents} torrent(s).`];
            addAct(`Switch to ${otherLabel} (${otherWithPeers.mapped_peers})`, () => this.setBackendFilter(backendKey(otherWithPeers)));
            addAct('Show All Clients', () => this.setBackendFilter('all'), false);
          } else if (hidden > 0) {
            [title, desc] = [`${hidden} peer(s) hidden or unmapped`, 'Private addresses and connections without a known location stay off the map.'];
            if (noCity) addAct('Globe setup', () => this.toggleSettings());
          } else if (this.stats.private_swarm_peers > 0 && !this.stats.total_peers && !this.stats.active_torrents) {
            [title, desc] = ['Private swarm connected', 'Only the number of Mycelium peers is shown. Their locations stay off the map.'];
          } else if (this.backends.some(b => b.reachable)) {
            [title, desc] = ['Waiting for peers', 'Connections appear as transfers start.'];
          } else if ($id('globe-stage')?.dataset.swarm === 'true') {
            [title, desc] = ['No private peers connected', 'When Mycelium connects, only the peer count appears here.'];
          } else {
            offerSetup = true;
            [title, desc] = ['No live connection', 'Explore the map or check your torrent client in Setup.'];
          }
        }
      } else if (this._historyStatus) {
        showEmpty = true;
        title = 'Loading history…';
        if (this._historyStatus === 'failed') {
          title = 'Couldn’t load history';
          addAct('Try again', () => this.loadHistory(this.mode));
          addAct('Back to Live', () => this.setMode('live'), false);
        }
      } else if (this.mode === 'timelapse' && !(this.timelapse?.buckets || []).length) {
        showEmpty = true;
        [title, desc] = ['No Time-Lapse samples in ' + this._historyRange, 'During transfers, Monarr saves a sample once a minute. Try a longer time range.'];
        addAct('Back to Live View', () => this.setMode('live'));
      } else if (this.mode === 'cumulative' && !(this.cumulative?.flows || []).length) {
        showEmpty = true;
        [title, desc] = ['No historical flows in ' + this._historyRange, 'City totals appear after a transfer. Try a longer time range.'];
        addAct('Back to Live View', () => this.setMode('live'));
      }

      $tog('globe-open-connection', 'hidden', !offerSetup);
      $tog('globe-stage', 'no-live-data', this.mode === 'live' && showEmpty && !this._livePaused && this._replayIdx < 0 &&
        !this.stats.total_peers && !this.stats.active_torrents && !this._hashFilter && this._dirFilter === 'all' && this.backendFilter === 'all');
      emptyCard.classList.toggle('hidden', !showEmpty || this._dropPinMode || this._settingsOpen);
      if (showEmpty) {
        $txt('globe-empty-title', title);
        $txt('globe-empty-desc', desc);
        const actEl = $id('globe-empty-actions');
        if (actEl) {
          // Keep keyboard focus when another snapshot offers the same action.
          actions.forEach((a, i) => {
            let b = actEl.children[i];
            if (!b) {
              b = $el('button', '', a.label);
              b.type = 'button';
              actEl.append(b);
            }
            b.className = a.primary ? 'btn sm primary' : 'btn sm';
            if (b.textContent !== a.label) b.textContent = a.label;
            b.onclick = a.fn;
          });
          while (actEl.childElementCount > actions.length) actEl.lastElementChild.remove();
        }
      }
    }

    _syncStatsOnly() {
      const s = this._replayIdx >= 0 && this._replayRing[this._replayIdx] ? this._replayRing[this._replayIdx].stats : this.stats;
      const mp = s.mapped_peers ?? 0, at = s.active_torrents ?? 0, hid = (s.private_peers || 0) + (s.unmapped_peers || 0);
      $txt('globe-stat-mapped', `${mp} peer${mp === 1 ? '' : 's'} · ${at} torrent${at === 1 ? '' : 's'}`);
      $txt('globe-stat-dl', '↓ ' + fmtRate(s.total_dl_bps || 0));
      $txt('globe-stat-ul', '↑ ' + fmtRate(s.total_ul_bps || 0));
      $txt('globe-stat-private', `Local/Unmapped: ${hid}`);
      $tog('globe-stat-private', 'hidden', hid === 0);
      const sw = Number(s.private_swarm_peers ?? this.stats.private_swarm_peers ?? 0) || 0;
      $txt('globe-stat-swarm', `Private Swarm: ${sw}`);
      $tog('globe-stat-swarm', 'hidden', sw <= 0);
      $txt('nav-badge-globe', String(mp));
      $tog('nav-badge-globe', 'hidden', mp === 0);
    }

    _syncControls() {
      this._syncStatsOnly();
      this._syncBackendPills();
      this._syncOrbitBtn();
      this._renderCallouts();
      $tog('globe-table-drawer', 'hidden', !this._tableOpen);
      $tog('globe-table-btn', 'active', this._tableOpen);
      $tog('globe-settings-popover', 'hidden', !this._settingsOpen);
      const rSlider = $id('globe-replay-slider');
      if (rSlider) {
        rSlider.max = String(Math.max(0, this._replayRing.length - 1));
        rSlider.value = this._replayIdx >= 0 ? String(this._replayIdx) : rSlider.max;
      }
      $tog('globe-stage', 'table-open', this._tableOpen);
      $tog('globe-stage', 'has-leaderboard', !$id('globe-leaderboard')?.classList.contains('hidden'));

      for (const [sel, key, val, aria] of [['[data-gmode]','gmode',this.mode,1],['[data-gdir]','gdir',this._dirFilter,0],['[data-groute]','groute',this._routeMode,0],['[data-grange]','grange',this._historyRange,0],['[data-glens]','glens',this._cumLens,0]]) {
        document.querySelectorAll(sel).forEach((b) => {
          const act = b.dataset[key] === val;
          b.classList.toggle('active', act);
          if (aria) b.setAttribute('aria-selected', act ? 'true' : 'false');
        });
      }
      document.querySelectorAll('[data-glayer]').forEach((cb) => {
        if (cb.dataset.glayer in this.layers) cb.checked = Boolean(this.layers[cb.dataset.glayer]);
      });

      $txt('globe-proj-btn', this.proj === '3d' ? '2D Map' : '3D Globe');
      $tog('globe-proj-btn', 'active', this.proj === '2d');
      this._syncPrivacyBtn();
      $id('globe-settings-btn')?.setAttribute('aria-expanded', String(this._settingsOpen));
      $id('globe-table-btn')?.setAttribute('aria-expanded', String(this._tableOpen));
      $tog('globe-location', 'hidden', this._privacyMask);
      $tog('globe-privacy-note', 'hidden', !this._privacyMask);
      $tog('globe-live-bar', 'hidden', this.mode !== 'live');
      $tog('globe-tl-bar', 'hidden', this.mode !== 'timelapse');
      $tog('globe-cum-bar', 'hidden', this.mode !== 'cumulative');
      $txt('globe-live-pause-btn', this._livePaused ? 'Resume' : 'Pause');
      this._liveState(this._wsStopReason);

      if (this.mode === 'timelapse') {
        const buckets = this.timelapse?.buckets || [], sl = $id('globe-tl-slider'), b = buckets[this._tlIndex];
        for (const el of [sl, $id('globe-tl-play-btn'), $id('globe-tl-speed-btn')]) if (el) el.disabled = !b;
        if (sl) { sl.max = String(Math.max(0, buckets.length - 1)); sl.value = String(this._tlIndex); }
        $txt('globe-tl-ts', b ? `${b.bucket_ts} · ↓${fmtBytes(b.total_in)} ↑${fmtBytes(b.total_out)}` : '');
        $txt('globe-tl-play-btn', this._tlPlaying ? 'Pause' : 'Play');
        $txt('globe-tl-speed-btn', this._tlSpeed + 'x');
        this._drawSparkline();
      }
      if (this.mode === 'cumulative') {
        $txt('globe-cum-summary', this.cumulative ? `Received ↓ ${fmtBytes(this.cumulative.total_bytes_in)} · Sent ↑ ${fmtBytes(this.cumulative.total_bytes_out)}` : '');
      }

      const sel = $id('globe-torrent-select');
      if (sel) {
        const cur = this._hashFilter;
        const wantOpts = [['', `All Active Torrents (${this.torrents.length})`]];
        for (let i = 0; i < this.torrents.length; i++) {
          const t = this.torrents[i];
          const label = this._privacyMask
            ? `Torrent #${i + 1} (${t.peer_count} peers)`
            : `${t.name.slice(0, 40)} (${t.peer_count})`;
          wantOpts.push([t.info_hash, label]);
        }
        const needsRebuild =
          sel.options.length !== wantOpts.length ||
          wantOpts.some((w, i) => sel.options[i]?.value !== w[0] || sel.options[i]?.textContent !== w[1]);
        if (needsRebuild) {
          sel.replaceChildren(...wantOpts.map(([val, txt]) => {
            const o = $el('option', '', txt);
            o.value = val;
            return o;
          }));
        }
        sel.value = cur;
      }

      const atlasLoaded = Boolean(this.atlas?.city_loaded), asnLoaded = Boolean(this.atlas?.asn_loaded);
      $tog('globe-atlas-install-wrap', 'hidden', atlasLoaded);
      if (this.atlas) $txt('globe-atlas-status', atlasLoaded ? `City Active · ${this.atlas.attribution}` : 'Country estimates only. Add city data for more precise pins.');
      $tog('globe-asn-install-wrap', 'hidden', asnLoaded);
      if (this.atlas) $txt('globe-asn-status', asnLoaded ? 'ASN/ISP Active · DB-IP Lite ASN' : 'Add ASN data to show network and ISP names.');
      const totalMapped = this.backends.length ? this.backends.reduce((acc, b) => acc + (b.mapped_peers || 0), 0) : (this.stats.mapped_peers || 0);
      $txt('nav-badge-globe', String(totalMapped));
      $tog('nav-badge-globe', 'hidden', totalMapped <= 0);
      $tog('nav-globe-dot', 'live', totalMapped > 0);
      for (const [id, val, ph] of [
        ['globe-home-search'],
        ['globe-home-label', this._privacyMask ? 'Home (Masked)' : (this.home.label || 'Local Node')],
        ['globe-home-lat', this._privacyMask ? '' : String(this.home.lat ?? 40.71), this._privacyMask ? 'Masked' : 'Lat'],
        ['globe-home-lon', this._privacyMask ? '' : String(this.home.lon ?? -74.01), this._privacyMask ? 'Masked' : 'Lon'],
      ]) {
        const el = $id(id);
        if (!el) continue;
        el.style.filter = this._privacyMask ? 'blur(6px)' : '';
        if (val !== undefined && !this._homeDraft && (this._privacyMask || document.activeElement !== el)) el.value = val;
        if (ph) el.placeholder = ph;
      }
      const presetsEl = $id('globe-home-presets');
      if (presetsEl && !presetsEl.childElementCount) {
        for (const p of _homePresetsCache) {
          const b = $el('button', 'chip', p.label);
          b.type = 'button';
          b.onclick = () => this._pickHome(p.lat, p.lon, p.label);
          presetsEl.appendChild(b);
        }
      }

      this._renderLeaderboard();
    }
  }

  window.MonarrGlobe = new SwarmGlobeApp();
})();
