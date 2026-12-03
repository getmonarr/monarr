// Monarr Swarm Globe — Zero-IP WebGL2 + Equal Earth 2D + History Time-Lapse Engine
(() => {
  'use strict';

  const DEG = Math.PI / 180;
  const RAD = 180 / Math.PI;
  const MAX_ARCS = 250;
  const GOLDEN_ANGLE = 137.50776405003785 * DEG;
  const REPLAY_MAX_FRAMES = 120; // 60s @ 500ms

  const HOME_PRESETS = [
    { label: 'New York, US', lat: 40.71, lon: -74.01 },
    { label: 'London, GB', lat: 51.51, lon: -0.13 },
    { label: 'Amsterdam, NL', lat: 52.37, lon: 4.90 },
    { label: 'Frankfurt, DE', lat: 50.11, lon: 8.68 },
    { label: 'Tokyo, JP', lat: 35.68, lon: 139.77 },
    { label: 'Singapore, SG', lat: 1.35, lon: 103.82 },
    { label: 'Sydney, AU', lat: -33.87, lon: 151.21 },
  ];

  // ---- Pure Geodesy & Quaternion Math ----
  const GlobeMath = {
    clamp(v, lo, hi) {
      return v < lo ? lo : v > hi ? hi : v;
    },
    latLonToVec(latDeg, lonDeg) {
      const phi = latDeg * DEG;
      const lam = lonDeg * DEG;
      const cp = Math.cos(phi);
      return [cp * Math.cos(lam), Math.sin(phi), -cp * Math.sin(lam)];
    },
    vecToLatLon(x, y, z) {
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
    quatNorm(q) {
      const l = Math.hypot(q[0], q[1], q[2], q[3]) || 1;
      return [q[0] / l, q[1] / l, q[2] / l, q[3] / l];
    },
    quatMul(a, b) {
      return [
        a[3] * b[0] + a[0] * b[3] + a[1] * b[2] - a[2] * b[1],
        a[3] * b[1] - a[0] * b[2] + a[1] * b[3] + a[2] * b[0],
        a[3] * b[2] + a[0] * b[1] - a[1] * b[0] + a[2] * b[3],
        a[3] * b[3] - a[0] * b[0] - a[1] * b[1] - a[2] * b[2],
      ];
    },
    quatAxisAngle(ax, ay, az, rad) {
      const half = rad * 0.5;
      const s = Math.sin(half);
      const l = Math.hypot(ax, ay, az) || 1;
      return [(ax / l) * s, (ay / l) * s, (az / l) * s, Math.cos(half)];
    },
    quatConjugate(q) {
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
    quatSlerp(a, b, t) {
      let cosHalf = a[0] * b[0] + a[1] * b[1] + a[2] * b[2] + a[3] * b[3];
      let b2 = b;
      if (cosHalf < 0) {
        b2 = [-b[0], -b[1], -b[2], -b[3]];
        cosHalf = -cosHalf;
      }
      if (cosHalf > 0.9995) {
        return this.quatNorm([
          a[0] + t * (b2[0] - a[0]),
          a[1] + t * (b2[1] - a[1]),
          a[2] + t * (b2[2] - a[2]),
          a[3] + t * (b2[3] - a[3]),
        ]);
      }
      const half = Math.acos(this.clamp(cosHalf, -1, 1));
      const sinHalf = Math.sqrt(1 - cosHalf * cosHalf);
      const rA = Math.sin((1 - t) * half) / sinHalf;
      const rB = Math.sin(t * half) / sinHalf;
      return [
        a[0] * rA + b2[0] * rB,
        a[1] * rA + b2[1] * rB,
        a[2] * rA + b2[2] * rB,
        a[3] * rA + b2[3] * rB,
      ];
    },
    quatForTarget(latDeg, lonDeg) {
      // Orient camera so target (lat, lon) faces +Z toward viewer
      const qYaw = this.quatAxisAngle(0, 1, 0, (lonDeg - 90) * DEG);
      const qPitch = this.quatAxisAngle(1, 0, 0, latDeg * DEG);
      return this.quatNorm(this.quatMul(qPitch, qYaw));
    },
    quatToMat4(q) {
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
    perspective(fovyRad, aspect, near, far) {
      const f = 1 / Math.tan(fovyRad * 0.5);
      const nf = 1 / (near - far);
      return new Float32Array([
        f / aspect, 0, 0, 0,
        0, f, 0, 0,
        0, 0, (far + near) * nf, -1,
        0, 0, 2 * far * near * nf, 0,
      ]);
    },
    mulMat4(a, b) {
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
    arcHeight(u0, u1) {
      const theta = Math.acos(this.clamp(this.dot(u0, u1), -1, 1));
      return this.clamp(0.04 + 0.34 * Math.pow(theta / Math.PI, 0.75), 0.04, 0.42);
    },
    slerpArcPoint(u0, u1, t, altScale, binormalOffset) {
      let d = this.clamp(this.dot(u0, u1), -1, 1);
      let dir;
      if (d > 0.99995) {
        dir = this.norm([u0[0] + (u1[0] - u0[0]) * t, u0[1] + (u1[1] - u0[1]) * t, u0[2] + (u1[2] - u0[2]) * t]);
      } else if (d < -0.9995) {
        // Antipodal guard: pick deterministic orthogonal axis
        const up = Math.abs(u0[1]) < 0.9 ? [0, 1, 0] : [1, 0, 0];
        const ortho = this.norm(this.cross(u0, up));
        const ang = Math.PI * t;
        dir = [
          u0[0] * Math.cos(ang) + ortho[0] * Math.sin(ang),
          u0[1] * Math.cos(ang) + ortho[1] * Math.sin(ang),
          u0[2] * Math.cos(ang) + ortho[2] * Math.sin(ang),
        ];
      } else {
        const theta = Math.acos(d);
        const s = Math.sin(theta);
        const w0 = Math.sin((1 - t) * theta) / s;
        const w1 = Math.sin(t * theta) / s;
        dir = [u0[0] * w0 + u1[0] * w1, u0[1] * w0 + u1[1] * w1, u0[2] * w0 + u1[2] * w1];
      }
      const lift = Math.sin(Math.PI * t);
      const r = 1.0 + altScale * lift;
      let px = dir[0] * r, py = dir[1] * r, pz = dir[2] * r;
      if (binormalOffset !== 0) {
        const b = this.cross(u0, u1);
        const bl = Math.hypot(b[0], b[1], b[2]);
        if (bl > 1e-4) {
          const off = binormalOffset * lift;
          px += (b[0] / bl) * off;
          py += (b[1] / bl) * off;
          pz += (b[2] / bl) * off;
        }
      }
      return [px, py, pz];
    },
    subsolarDir(epochMs) {
      const d = new Date(epochMs || Date.now());
      const start = Date.UTC(d.getUTCFullYear(), 0, 1);
      const doy = (epochMs - start) / 86400000;
      const decl = -23.44 * Math.cos(((360 / 365) * (doy + 10)) * DEG);
      const utcHrs = d.getUTCHours() + d.getUTCMinutes() / 60 + d.getUTCSeconds() / 3600;
      const subLon = (12 - utcHrs) * 15;
      return this.latLonToVec(decl, subLon);
    },
    // Equal Earth projection normalized to [-1, 1] x [-0.51, 0.51]
    equalEarth(latDeg, lonDeg) {
      const A1 = 1.340264, A2 = -0.081106, A3 = 0.000893, A4 = 0.003796;
      const sinTheta = (Math.sqrt(3) / 2) * Math.sin(latDeg * DEG);
      const theta = Math.asin(this.clamp(sinTheta, -1, 1));
      const t2 = theta * theta;
      const t6 = t2 * t2 * t2;
      const lam = lonDeg * DEG;
      const x = (2 * Math.sqrt(3) * lam * Math.cos(theta)) / (3 * (A1 + 3 * A2 * t2 + t6 * (7 * A3 + 9 * A4 * t2)));
      const y = theta * (A1 + A2 * t2 + t6 * (A3 + A4 * t2));
      return [x / 2.75, y / 2.75];
    },
    equalEarthInverse(nx, ny) {
      // Newton iteration for inverse Equal Earth
      const x = nx * 2.75;
      const y = ny * 2.75;
      if (Math.abs(y) > 1.32) return null;
      const A1 = 1.340264, A2 = -0.081106, A3 = 0.000893, A4 = 0.003796;
      let theta = y / A1;
      for (let i = 0; i < 6; i++) {
        const t2 = theta * theta;
        const t6 = t2 * t2 * t2;
        const f = theta * (A1 + A2 * t2 + t6 * (A3 + A4 * t2)) - y;
        const df = A1 + 3 * A2 * t2 + t6 * (7 * A3 + 9 * A4 * t2);
        theta -= f / (df || 1);
      }
      const t2 = theta * theta;
      const t6 = t2 * t2 * t2;
      const denom = 2 * Math.sqrt(3) * Math.cos(theta);
      if (Math.abs(denom) < 1e-5) return null;
      const lam = (3 * x * (A1 + 3 * A2 * t2 + t6 * (7 * A3 + 9 * A4 * t2))) / denom;
      if (Math.abs(lam) > Math.PI) return null;
      const sinLat = (2 / Math.sqrt(3)) * Math.sin(theta);
      if (Math.abs(sinLat) > 1) return null;
      return { lat: Math.asin(sinLat) * RAD, lon: lam * RAD };
    },
    hashStr(s) {
      let h = 2166136261;
      for (let i = 0; i < s.length; i++) {
        h ^= s.charCodeAt(i);
        h = Math.imul(h, 16777619);
      }
      return h >>> 0;
    },
    logScore(rateBps) {
      if (!rateBps || rateBps <= 0) return 0.12;
      const s = Math.log10(1 + rateBps / 1024) / Math.log10(1 + 100000);
      return this.clamp(s, 0.14, 1.0);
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

  function themePalette() {
    const light = document.documentElement.dataset.theme === 'light';
    return {
      light,
      bg: light ? [0.91, 0.93, 0.96] : [0.043, 0.055, 0.075],
      oceanDay: light ? [0.80, 0.86, 0.92] : [0.075, 0.115, 0.175],
      oceanNight: light ? [0.64, 0.72, 0.82] : [0.032, 0.050, 0.082],
      coast: light ? [0.42, 0.50, 0.60, 0.85] : [0.22, 0.31, 0.43, 0.82],
      graticule: light ? [0.62, 0.70, 0.80, 0.25] : [0.18, 0.25, 0.35, 0.28],
      rim: light ? [0.10, 0.55, 0.82] : [0.20, 0.77, 0.95],
      inbound: light ? '#0284c7' : '#35c5f4',
      outbound: light ? '#d97706' : '#f59e0b',
      both: light ? '#7c3aed' : '#a78bfa',
      choked: light ? '#64748b' : '#64748b',
      ban: '#f05050',
      have: light ? '#0d9488' : '#5eead4',
      home: light ? '#0f172a' : '#ffffff',
      inboundRgb: light ? [0.01, 0.52, 0.78] : [0.21, 0.77, 0.96],
      outboundRgb: light ? [0.85, 0.47, 0.02] : [0.96, 0.62, 0.04],
      bothRgb: light ? [0.49, 0.23, 0.93] : [0.65, 0.55, 0.98],
      chokedRgb: [0.40, 0.46, 0.55],
      homeRgb: light ? [0.06, 0.09, 0.16] : [1.0, 1.0, 1.0],
      haveRgb: light ? [0.05, 0.58, 0.53] : [0.37, 0.92, 0.83],
      banRgb: [0.94, 0.31, 0.31],
    };
  }

  // Parse MWLD binary coastline asset
  function parseWorldLand(buf) {
    const dv = new DataView(buf);
    if (buf.byteLength < 6) return [];
    const magic = String.fromCharCode(dv.getUint8(0), dv.getUint8(1), dv.getUint8(2), dv.getUint8(3));
    if (magic !== 'MWLD') return [];
    const ringCount = dv.getUint16(4, true);
    let off = 6;
    const rings = [];
    for (let r = 0; r < ringCount && off + 2 <= buf.byteLength; r++) {
      const ptCount = dv.getUint16(off, true);
      off += 2;
      const pts = [];
      for (let i = 0; i < ptCount && off + 4 <= buf.byteLength; i++) {
        const lon = dv.getInt16(off, true) / 100;
        const lat = dv.getInt16(off + 2, true) / 100;
        off += 4;
        pts.push([lat, lon]);
      }
      if (pts.length >= 2) rings.push(pts);
    }
    return rings;
  }

  // ---- WebGL2 3D Renderer ----
  class GlobeRendererWebGL2 {
    constructor(canvas, landRings) {
      this.canvas = canvas;
      this.rings = landRings;
      this.gl = canvas.getContext('webgl2', { antialias: true, alpha: false, powerPreference: 'high-performance' });
      this.lost = false;
      if (!this.gl) throw new Error('WebGL2 unavailable');
      this._init();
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
      const gl = this.gl;
      const p = gl.createProgram();
      gl.attachShader(p, this._compile(gl.VERTEX_SHADER, vs));
      gl.attachShader(p, this._compile(gl.FRAGMENT_SHADER, fs));
      gl.linkProgram(p);
      if (!gl.getProgramParameter(p, gl.LINK_STATUS)) {
        throw new Error(gl.getProgramInfoLog(p));
      }
      return p;
    }

    _init() {
      const gl = this.gl;

      // 1. Sphere geometry (lat/lon grid)
      const latSteps = 48, lonSteps = 96;
      const sPos = [], sIdx = [];
      for (let i = 0; i <= latSteps; i++) {
        const lat = -90 + (180 * i) / latSteps;
        for (let j = 0; j <= lonSteps; j++) {
          const lon = -180 + (360 * j) / lonSteps;
          const v = GlobeMath.latLonToVec(lat, lon);
          sPos.push(v[0], v[1], v[2]);
        }
      }
      for (let i = 0; i < latSteps; i++) {
        for (let j = 0; j < lonSteps; j++) {
          const a = i * (lonSteps + 1) + j;
          const b = a + lonSteps + 1;
          sIdx.push(a, b, a + 1, b, b + 1, a + 1);
        }
      }
      this.sphereIdxCount = sIdx.length;
      this.sphereVao = gl.createVertexArray();
      gl.bindVertexArray(this.sphereVao);
      const sVbo = gl.createBuffer();
      gl.bindBuffer(gl.ARRAY_BUFFER, sVbo);
      gl.bufferData(gl.ARRAY_BUFFER, new Float32Array(sPos), gl.STATIC_DRAW);
      gl.enableVertexAttribArray(0);
      gl.vertexAttribPointer(0, 3, gl.FLOAT, false, 0, 0);
      const sEbo = gl.createBuffer();
      gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, sEbo);
      gl.bufferData(gl.ELEMENT_ARRAY_BUFFER, new Uint16Array(sIdx), gl.STATIC_DRAW);

      this.sphereProg = this._prog(
        `#version 300 es
         layout(location=0) in vec3 a_pos;
         uniform mat4 u_mvp;
         uniform mat4 u_model;
         out vec3 v_local;
         out vec3 v_world;
         void main() {
           v_local = a_pos;
           v_world = (u_model * vec4(a_pos, 1.0)).xyz;
           gl_Position = u_mvp * vec4(a_pos, 1.0);
         }`,
        `#version 300 es
         precision highp float;
         in vec3 v_local;
         in vec3 v_world;
         uniform vec3 u_sun;
         uniform vec3 u_oceanDay;
         uniform vec3 u_oceanNight;
         uniform vec3 u_rim;
         uniform vec4 u_grat;
         out vec4 fragColor;
         void main() {
           vec3 n = normalize(v_local);
           float sunDot = dot(n, normalize(u_sun));
           float dayMix = smoothstep(-0.18, 0.24, sunDot);
           vec3 col = mix(u_oceanNight, u_oceanDay, dayMix);
           // Subtle twilight glow along solar terminator
           float twi = exp(-pow(sunDot * 5.2, 2.0)) * 0.22;
           col += u_rim * twi;
           // Graticule every 30 degrees
           float lat = asin(clamp(n.y, -1.0, 1.0));
           float lon = atan(-n.z, n.x);
           float gLat = abs(fract(lat / 0.52359877 + 0.5) - 0.5);
           float gLon = abs(fract(lon / 0.52359877 + 0.5) - 0.5);
           float gLine = 1.0 - smoothstep(0.0, 0.015, min(gLat, gLon));
           col = mix(col, u_grat.rgb, gLine * u_grat.a);
           // Fresnel atmosphere rim
           vec3 wn = normalize(v_world);
           float fresnel = pow(1.0 - max(wn.z, 0.0), 3.4);
           col += u_rim * fresnel * 0.45;
           fragColor = vec4(col, 1.0);
         }`
      );

      // 2. Coastlines + graticule lines VAO
      const lineVerts = [];
      for (const ring of this.rings) {
        for (let i = 0; i < ring.length - 1; i++) {
          const a = GlobeMath.latLonToVec(ring[i][0], ring[i][1]);
          const b = GlobeMath.latLonToVec(ring[i + 1][0], ring[i + 1][1]);
          lineVerts.push(a[0] * 1.002, a[1] * 1.002, a[2] * 1.002);
          lineVerts.push(b[0] * 1.002, b[1] * 1.002, b[2] * 1.002);
        }
      }
      this.coastVertCount = lineVerts.length / 3;
      this.coastVao = gl.createVertexArray();
      gl.bindVertexArray(this.coastVao);
      const cVbo = gl.createBuffer();
      gl.bindBuffer(gl.ARRAY_BUFFER, cVbo);
      gl.bufferData(gl.ARRAY_BUFFER, new Float32Array(lineVerts), gl.STATIC_DRAW);
      gl.enableVertexAttribArray(0);
      gl.vertexAttribPointer(0, 3, gl.FLOAT, false, 0, 0);

      this.lineProg = this._prog(
        `#version 300 es
         layout(location=0) in vec3 a_pos;
         uniform mat4 u_mvp;
         uniform mat4 u_model;
         out float v_z;
         void main() {
           v_z = (u_model * vec4(a_pos, 1.0)).z;
           gl_Position = u_mvp * vec4(a_pos, 1.0);
         }`,
        `#version 300 es
         precision highp float;
         in float v_z;
         uniform vec4 u_color;
         out vec4 fragColor;
         void main() {
           float vis = smoothstep(-0.1, 0.18, v_z);
           if (vis <= 0.01) discard;
           fragColor = vec4(u_color.rgb, u_color.a * vis);
         }`
      );

      // 3. Dynamic line/arc & point/pulse programs
      this.arcProg = this._prog(
        `#version 300 es
         layout(location=0) in vec3 a_pos;
         layout(location=1) in vec4 a_col;
         uniform mat4 u_mvp;
         out vec4 v_col;
         void main() {
           v_col = a_col;
           gl_Position = u_mvp * vec4(a_pos, 1.0);
         }`,
        `#version 300 es
         precision highp float;
         in vec4 v_col;
         out vec4 fragColor;
         void main() {
           fragColor = v_col;
         }`
      );

      this.arcVao = gl.createVertexArray();
      this.arcVbo = gl.createBuffer();
      gl.bindVertexArray(this.arcVao);
      gl.bindBuffer(gl.ARRAY_BUFFER, this.arcVbo);
      gl.enableVertexAttribArray(0);
      gl.vertexAttribPointer(0, 3, gl.FLOAT, false, 28, 0);
      gl.enableVertexAttribArray(1);
      gl.vertexAttribPointer(1, 4, gl.FLOAT, false, 28, 12);

      // 4. Instanced SDF Nodes / Pulses / Ripples
      this.nodeProg = this._prog(
        `#version 300 es
         layout(location=0) in vec2 a_quad;
         layout(location=1) in vec3 a_center;
         layout(location=2) in float a_size;
         layout(location=3) in vec4 a_col;
         layout(location=4) in float a_kind; // 0=dot, 1=ring/ripple, 2=home
         uniform mat4 u_mvp;
         uniform mat4 u_model;
         uniform vec2 u_res;
         out vec2 v_uv;
         out vec4 v_col;
         out float v_kind;
         out float v_vis;
         void main() {
           vec4 w = u_model * vec4(a_center, 1.0);
           v_vis = smoothstep(-0.08, 0.14, w.z);
           vec4 clip = u_mvp * vec4(a_center, 1.0);
           vec2 px = a_quad * a_size * 2.0 / u_res;
           gl_Position = clip + vec4(px * clip.w, 0.0, 0.0);
           v_uv = a_quad;
           v_col = a_col;
           v_kind = a_kind;
         }`,
        `#version 300 es
         precision highp float;
         in vec2 v_uv;
         in vec4 v_col;
         in float v_kind;
         in float v_vis;
         out vec4 fragColor;
         void main() {
           if (v_vis <= 0.01) discard;
           float d = length(v_uv);
           if (d > 1.0) discard;
           float alpha = 0.0;
           vec3 rgb = v_col.rgb;
           if (v_kind < 0.5) {
             // Core dot + soft halo
             float core = 1.0 - smoothstep(0.32, 0.52, d);
             float halo = (1.0 - smoothstep(0.35, 1.0, d)) * 0.45;
             alpha = (core + halo) * v_col.a;
             rgb = mix(rgb, vec3(1.0), core * 0.35);
           } else if (v_kind < 1.5) {
             // Expanding ring / cluster halo
             float ring = exp(-pow((d - 0.72) * 7.5, 2.0));
             alpha = ring * v_col.a;
           } else {
             // Home anchor beacon
             float core = 1.0 - smoothstep(0.26, 0.44, d);
             float ring = exp(-pow((d - 0.74) * 6.5, 2.0)) * 0.75;
             alpha = (core + ring) * v_col.a;
           }
           fragColor = vec4(rgb, alpha * v_vis);
         }`
      );

      this.nodeVao = gl.createVertexArray();
      gl.bindVertexArray(this.nodeVao);
      const qVbo = gl.createBuffer();
      gl.bindBuffer(gl.ARRAY_BUFFER, qVbo);
      gl.bufferData(gl.ARRAY_BUFFER, new Float32Array([-1, -1, 1, -1, -1, 1, 1, 1]), gl.STATIC_DRAW);
      gl.enableVertexAttribArray(0);
      gl.vertexAttribPointer(0, 2, gl.FLOAT, false, 0, 0);

      this.nodeInstVbo = gl.createBuffer();
      gl.bindBuffer(gl.ARRAY_BUFFER, this.nodeInstVbo);
      const stride = 9 * 4;
      gl.enableVertexAttribArray(1);
      gl.vertexAttribPointer(1, 3, gl.FLOAT, false, stride, 0);
      gl.vertexAttribDivisor(1, 1);
      gl.enableVertexAttribArray(2);
      gl.vertexAttribPointer(2, 1, gl.FLOAT, false, stride, 12);
      gl.vertexAttribDivisor(2, 1);
      gl.enableVertexAttribArray(3);
      gl.vertexAttribPointer(3, 4, gl.FLOAT, false, stride, 16);
      gl.vertexAttribDivisor(3, 1);
      gl.enableVertexAttribArray(4);
      gl.vertexAttribPointer(4, 1, gl.FLOAT, false, stride, 32);
      gl.vertexAttribDivisor(4, 1);

      gl.bindVertexArray(null);
    }

    render(scene) {
      if (this.lost) return;
      const gl = this.gl;
      const w = this.canvas.width;
      const h = this.canvas.height;
      if (w <= 0 || h <= 0) return;

      const pal = scene.palette;
      gl.viewport(0, 0, w, h);
      gl.clearColor(pal.bg[0], pal.bg[1], pal.bg[2], 1.0);
      gl.clear(gl.COLOR_BUFFER_BIT | gl.DEPTH_BUFFER_BIT);

      const model = GlobeMath.quatToMat4(scene.quat);
      const view = new Float32Array([
        1, 0, 0, 0,
        0, 1, 0, 0,
        0, 0, 1, 0,
        0, 0, -scene.dist, 1,
      ]);
      const proj = GlobeMath.perspective(38 * DEG, w / h, 0.1, 20.0);
      const mv = GlobeMath.mulMat4(view, model);
      const mvp = GlobeMath.mulMat4(proj, mv);

      gl.enable(gl.DEPTH_TEST);
      gl.enable(gl.CULL_FACE);
      gl.cullFace(gl.BACK);
      gl.disable(gl.BLEND);

      // 1. Ocean + Solar Terminator Sphere
      gl.useProgram(this.sphereProg);
      gl.bindVertexArray(this.sphereVao);
      gl.uniformMatrix4fv(gl.getUniformLocation(this.sphereProg, 'u_mvp'), false, mvp);
      gl.uniformMatrix4fv(gl.getUniformLocation(this.sphereProg, 'u_model'), false, model);
      gl.uniform3fv(gl.getUniformLocation(this.sphereProg, 'u_sun'), scene.sunDir);
      gl.uniform3fv(gl.getUniformLocation(this.sphereProg, 'u_oceanDay'), pal.oceanDay);
      gl.uniform3fv(gl.getUniformLocation(this.sphereProg, 'u_oceanNight'), pal.oceanNight);
      gl.uniform3fv(gl.getUniformLocation(this.sphereProg, 'u_rim'), pal.rim);
      gl.uniform4fv(gl.getUniformLocation(this.sphereProg, 'u_grat'), pal.graticule);
      gl.drawElements(gl.TRIANGLES, this.sphereIdxCount, gl.UNSIGNED_SHORT, 0);

      // 2. Coastlines
      gl.enable(gl.BLEND);
      gl.blendFunc(gl.SRC_ALPHA, gl.ONE_MINUS_SRC_ALPHA);
      gl.depthMask(false);
      gl.useProgram(this.lineProg);
      gl.bindVertexArray(this.coastVao);
      gl.uniformMatrix4fv(gl.getUniformLocation(this.lineProg, 'u_mvp'), false, mvp);
      gl.uniformMatrix4fv(gl.getUniformLocation(this.lineProg, 'u_model'), false, model);
      gl.uniform4fv(gl.getUniformLocation(this.lineProg, 'u_color'), pal.coast);
      gl.drawArrays(gl.LINES, 0, this.coastVertCount);

      // 3. Geodesic Arcs
      if (scene.arcVerts.length > 0) {
        gl.useProgram(this.arcProg);
        gl.bindVertexArray(this.arcVao);
        gl.bindBuffer(gl.ARRAY_BUFFER, this.arcVbo);
        gl.bufferData(gl.ARRAY_BUFFER, scene.arcVerts, gl.DYNAMIC_DRAW);
        gl.uniformMatrix4fv(gl.getUniformLocation(this.arcProg, 'u_mvp'), false, mvp);
        gl.drawArrays(gl.LINES, 0, scene.arcVerts.length / 7);
      }

      // 4. Nodes, Pulses & Ripples (Instanced)
      if (scene.nodeData.length > 0) {
        gl.disable(gl.DEPTH_TEST);
        gl.disable(gl.CULL_FACE);
        gl.useProgram(this.nodeProg);
        gl.bindVertexArray(this.nodeVao);
        gl.bindBuffer(gl.ARRAY_BUFFER, this.nodeInstVbo);
        gl.bufferData(gl.ARRAY_BUFFER, scene.nodeData, gl.DYNAMIC_DRAW);
        gl.uniformMatrix4fv(gl.getUniformLocation(this.nodeProg, 'u_mvp'), false, mvp);
        gl.uniformMatrix4fv(gl.getUniformLocation(this.nodeProg, 'u_model'), false, model);
        gl.uniform2f(gl.getUniformLocation(this.nodeProg, 'u_res'), w, h);
        gl.drawArraysInstanced(gl.TRIANGLE_STRIP, 0, 4, scene.nodeData.length / 9);
      }

      gl.depthMask(true);
      gl.enable(gl.DEPTH_TEST);
      gl.bindVertexArray(null);
    }

    projectScreen(vec3, scene) {
      const w = this.canvas.width;
      const h = this.canvas.height;
      if (!w || !h) return null;
      const rot = GlobeMath.quatRotateVec(scene.quat, vec3);
      if (rot[2] < -0.05) return null; // Back hemisphere occluded
      const f = 1 / Math.tan(19 * DEG);
      const aspect = w / h;
      const zCam = rot[2] - scene.dist;
      if (zCam >= -0.05) return null;
      const ndcX = (rot[0] * f / aspect) / -zCam;
      const ndcY = (rot[1] * f) / -zCam;
      const dpr = window.devicePixelRatio || 1;
      return {
        x: ((ndcX + 1) * 0.5) * (w / dpr),
        y: ((1 - ndcY) * 0.5) * (h / dpr),
        z: rot[2],
      };
    }

    unprojectScreen(cssX, cssY, scene) {
      const w = this.canvas.width;
      const h = this.canvas.height;
      const dpr = window.devicePixelRatio || 1;
      const ndcX = ((cssX * dpr) / w) * 2 - 1;
      const ndcY = 1 - ((cssY * dpr) / h) * 2;
      const f = 1 / Math.tan(19 * DEG);
      const aspect = w / h;
      const rayDir = GlobeMath.norm([(ndcX * aspect) / f, ndcY / f, -1]);
      const origin = [0, 0, scene.dist];
      const b = GlobeMath.dot(origin, rayDir);
      const c = GlobeMath.dot(origin, origin) - 1.0;
      const disc = b * b - c;
      if (disc < 0) return null;
      const t = -b - Math.sqrt(disc);
      if (t < 0) return null;
      const hitCam = [origin[0] + rayDir[0] * t, origin[1] + rayDir[1] * t, origin[2] + rayDir[2] * t];
      const local = GlobeMath.quatRotateVec(GlobeMath.quatConjugate(scene.quat), hitCam);
      return GlobeMath.vecToLatLon(local[0], local[1], local[2]);
    }
  }

  // ---- Canvas 2D Fallback & Equal Earth 2D Renderer ----
  class GlobeRenderer2D {
    constructor(canvas, landRings) {
      this.canvas = canvas;
      this.rings = landRings;
      this.ctx = canvas.getContext('2d');
    }

    _mapLayout(w, h) {
      const pad = 24;
      const scale = Math.min((w - pad * 2) / 2.0, (h - pad * 2) / 1.05);
      return { cx: w * 0.5, cy: h * 0.5, scale };
    }

    project2D(lat, lon, w, h) {
      const { cx, cy, scale } = this._mapLayout(w, h);
      const [nx, ny] = GlobeMath.equalEarth(lat, lon);
      return { x: cx + nx * scale, y: cy - ny * scale };
    }

    unproject2D(cssX, cssY) {
      const rect = this.canvas.getBoundingClientRect();
      const { cx, cy, scale } = this._mapLayout(rect.width, rect.height);
      const nx = (cssX - cx) / scale;
      const ny = (cy - cssY) / scale;
      return GlobeMath.equalEarthInverse(nx, ny);
    }

    render(scene, items, homeAnchor) {
      const ctx = this.ctx;
      if (!ctx) return;
      const dpr = window.devicePixelRatio || 1;
      const w = this.canvas.width / dpr;
      const h = this.canvas.height / dpr;
      if (w <= 0 || h <= 0) return;

      ctx.save();
      ctx.scale(dpr, dpr);
      const pal = scene.palette;
      ctx.fillStyle = pal.light ? '#e8edf3' : '#0b0e13';
      ctx.fillRect(0, 0, w, h);

      const { cx, cy, scale } = this._mapLayout(w, h);

      // Equal Earth oval outline
      ctx.beginPath();
      for (let lat = -90; lat <= 90; lat += 5) {
        const p = this.project2D(lat, 180, w, h);
        if (lat === -90) ctx.moveTo(p.x, p.y);
        else ctx.lineTo(p.x, p.y);
      }
      for (let lat = 90; lat >= -90; lat -= 5) {
        const p = this.project2D(lat, -180, w, h);
        ctx.lineTo(p.x, p.y);
      }
      ctx.closePath();
      ctx.fillStyle = pal.light ? '#cfdbe8' : '#101824';
      ctx.fill();
      ctx.strokeStyle = pal.light ? '#94a3b8' : '#263549';
      ctx.lineWidth = 1;
      ctx.stroke();

      // Coastlines
      ctx.beginPath();
      for (const ring of this.rings) {
        for (let i = 0; i < ring.length; i++) {
          const p = this.project2D(ring[i][0], ring[i][1], w, h);
          if (i === 0) ctx.moveTo(p.x, p.y);
          else {
            const prev = this.project2D(ring[i - 1][0], ring[i - 1][1], w, h);
            if (Math.abs(p.x - prev.x) < scale * 0.8) ctx.lineTo(p.x, p.y);
            else ctx.moveTo(p.x, p.y);
          }
        }
      }
      ctx.strokeStyle = pal.light ? 'rgba(71,85,105,0.55)' : 'rgba(94,124,158,0.5)';
      ctx.lineWidth = 0.8;
      ctx.stroke();

      // Home anchor
      const hp = this.project2D(homeAnchor.lat, homeAnchor.lon, w, h);

      // Arcs & nodes
      const nowSec = performance.now() * 0.001;
      for (const it of items) {
        const pp = this.project2D(it.lat, it.lon, w, h);
        const dim = scene.selectedKey && scene.selectedKey !== it.key ? 0.14 : 1.0;
        if (it.showArc) {
          const mx = (hp.x + pp.x) * 0.5;
          const my = (hp.y + pp.y) * 0.5 - Math.hypot(pp.x - hp.x, pp.y - hp.y) * 0.18;
          ctx.beginPath();
          ctx.moveTo(hp.x, hp.y);
          ctx.quadraticCurveTo(mx, my, pp.x, pp.y);
          ctx.strokeStyle = it.colorHex;
          ctx.globalAlpha = it.alpha * dim;
          ctx.lineWidth = it.width;
          ctx.stroke();

          if (!scene.reducedMotion && it.pulseDir !== 0 && !it.isClusterIdle) {
            const phase = (nowSec * it.pulseSpeed + it.phaseOffset) % 1;
            const t = it.pulseDir > 0 ? 1 - phase : phase;
            const omt = 1 - t;
            const px = omt * omt * hp.x + 2 * omt * t * mx + t * t * pp.x;
            const py = omt * omt * hp.y + 2 * omt * t * my + t * t * pp.y;
            ctx.beginPath();
            ctx.arc(px, py, 2.4, 0, Math.PI * 2);
            ctx.fillStyle = it.colorHex;
            ctx.globalAlpha = 0.95 * dim;
            ctx.fill();
          }
        }
        ctx.beginPath();
        ctx.arc(pp.x, pp.y, it.nodeSize * 0.48, 0, Math.PI * 2);
        ctx.fillStyle = it.colorHex;
        ctx.globalAlpha = (it.isCluster ? 0.92 : 0.85) * dim;
        ctx.fill();
      }

      // Home beacon
      ctx.globalAlpha = 1.0;
      ctx.beginPath();
      ctx.arc(hp.x, hp.y, 5, 0, Math.PI * 2);
      ctx.fillStyle = pal.home;
      ctx.fill();
      ctx.beginPath();
      ctx.arc(hp.x, hp.y, 9 + Math.sin(nowSec * 3) * 2, 0, Math.PI * 2);
      ctx.strokeStyle = pal.inbound;
      ctx.lineWidth = 1.5;
      ctx.stroke();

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
      this.landLoaded = false;

      this.mode = 'live'; // live | timelapse | cumulative
      this.proj = '3d'; // 3d | 2d
      this.dirFilter = 'all'; // all | feeding_us | we_feed | choked
      this.hashFilter = '';
      this.cumLens = 'net'; // net | sources | destinations
      this.historyRange = '24h';
      this.layers = {
        pulses: true,
        ripples: true,
        clusters: true,
        terminator: true,
        labels: true,
      };
      this.privacyMask = false;
      this.autoOrbit = true;
      this.reducedMotion = window.matchMedia && window.matchMedia('(prefers-reduced-motion: reduce)').matches;
      this.dropPinMode = false;

      // Camera state
      this.quat = GlobeMath.quatForTarget(30, -25);
      this.velX = 0;
      this.velY = 0;
      this.dist = 2.45;
      this.flyAnim = null;

      // Data state
      this.home = { lat: 40.71, lon: -74.01, label: 'Local Node', configured: false };
      this.atlas = null;
      this.torrents = [];
      this.stats = {};
      this.livePeers = new Map(); // composite key -> GlobePeerView
      this.replayRing = []; // 60s ring buffer of { ts, peers, stats }
      this.livePaused = false;
      this.replayIdx = -1; // -1 = live head

      this.timelapse = null; // { buckets: [] }
      this.tlIndex = 0;
      this.tlPlaying = false;
      this.tlSpeed = 1;
      this.tlLastStep = 0;

      this.cumulative = null; // GlobeCumulativeResponse
      this.ripples = []; // { vec, colorRgb, startMs, durationMs }
      this.selectedKey = null;
      this.hoverKey = null;
      this.tableOpen = false;
      this.settingsOpen = false;

      this.renderedItems = []; // current projected items for picking/labels
      this.glRenderer = null;
      this.c2dRenderer = null;
      this.use2DFallback = false;
      this._mountPromise = null;
    }

    _authHeader() {
      const tok =
        localStorage.getItem('monarr_token') ||
        sessionStorage.getItem('monarr_token') ||
        localStorage.getItem('monarr_bearer') ||
        sessionStorage.getItem('monarr_bearer') ||
        '';
      return tok ? { Authorization: 'Bearer ' + tok } : {};
    }

    async _apiJson(url, opts = {}) {
      const headers = Object.assign({}, this._authHeader(), opts.headers || {});
      const r = await fetch(url, Object.assign({}, opts, { headers }));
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
      const stack = document.getElementById('toast-stack');
      if (!stack) return;
      const div = document.createElement('div');
      div.className = 'toast ' + tone;
      div.textContent = msg;
      stack.appendChild(div);
      setTimeout(() => div.remove(), 4000);
    }

    _announce(text) {
      const el = document.getElementById('globe-a11y-live');
      if (el) el.textContent = text;
    }

    async mount(filterHash) {
      if (typeof filterHash === 'string') {
        this.hashFilter = filterHash.trim().toLowerCase();
      }
      if (!this.mounted) {
        if (!this._mountPromise) {
          this._mountPromise = (async () => {
            await this._ensureLand();
            this._initRenderers();
            this._bindDom();
            this.mounted = true;
          })().finally(() => {
            this._mountPromise = null;
          });
        }
        await this._mountPromise;
      }
      this._resize();
      this.running = true;
      this._startLoop();

      if (this.mode === 'live') {
        this._connectWs();
      } else if (this.mode === 'timelapse') {
        await this.loadHistory('timelapse');
      } else {
        await this.loadHistory('cumulative');
      }
      this._syncControls();
    }

    pause() {
      this.running = false;
      if (this.rafId) {
        cancelAnimationFrame(this.rafId);
        this.rafId = 0;
      }
      this._disconnectWs();
    }

    setFilterHash(hash) {
      this.hashFilter = (hash || '').trim().toLowerCase();
      const sel = document.getElementById('globe-torrent-select');
      if (sel) sel.value = this.hashFilter;
      if (this.mode === 'live') {
        if (this.ws && this.ws.readyState === WebSocket.OPEN) {
          this.ws.send(JSON.stringify({ hash: this.hashFilter || null }));
        } else if (this.running) {
          this._connectWs();
        }
      } else {
        this.loadHistory(this.mode);
      }
    }

    async _ensureLand() {
      if (this.landLoaded) return;
      try {
        const res = await fetch('/assets/world-land.bin', { headers: this._authHeader() });
        if (res.ok) {
          const buf = await res.arrayBuffer();
          this.landRings = parseWorldLand(buf);
        }
      } catch (_) {}
      this.landLoaded = true;
    }

    _initRenderers() {
      const glCanvas = document.getElementById('globe-canvas');
      const c2dCanvas = document.getElementById('globe-2d-canvas');
      if (c2dCanvas && !this.c2dRenderer) {
        this.c2dRenderer = new GlobeRenderer2D(c2dCanvas, this.landRings);
      }
      if (glCanvas) {
        try {
          // WebGL2 requires its own dedicated canvas; never request a 2d context on glCanvas.
          if (!this.glRenderer && !this.use2DFallback) {
            this.glRenderer = new GlobeRendererWebGL2(glCanvas, this.landRings);
            glCanvas.addEventListener('webglcontextlost', (e) => {
              e.preventDefault();
              if (this.glRenderer) this.glRenderer.lost = true;
              this.use2DFallback = true;
            });
          }
        } catch (_) {
          this.use2DFallback = true;
        }
      } else {
        this.use2DFallback = true;
      }
    }

    _resize() {
      const host = document.getElementById('globe-stage');
      const glCanvas = document.getElementById('globe-canvas');
      const c2dCanvas = document.getElementById('globe-2d-canvas');
      const overlay = document.getElementById('globe-label-canvas');
      if (!host) return;
      const rect = host.getBoundingClientRect();
      const dpr = Math.min(window.devicePixelRatio || 1, 2);
      const w = Math.max(1, Math.floor(rect.width * dpr));
      const h = Math.max(1, Math.floor(rect.height * dpr));
      for (const c of [glCanvas, c2dCanvas, overlay]) {
        if (c && (c.width !== w || c.height !== h)) {
          c.width = w;
          c.height = h;
        }
      }
    }

    _bindDom() {
      const section = document.getElementById('tab-globe');
      if (section) {
        section.querySelectorAll('[data-gmode]').forEach((b) => {
          b.addEventListener('click', () => this.setMode(b.dataset.gmode));
        });
        section.querySelectorAll('[data-gdir]').forEach((b) => {
          b.addEventListener('click', () => this.setDirFilter(b.dataset.gdir));
        });
        section.querySelectorAll('[data-grange]').forEach((b) => {
          b.addEventListener('click', () => this.setHistoryRange(b.dataset.grange));
        });
        section.querySelectorAll('[data-glens]').forEach((b) => {
          b.addEventListener('click', () => this.setCumLens(b.dataset.glens));
        });
        section.querySelectorAll('[data-glayer]').forEach((cb) => {
          cb.addEventListener('change', () => this.toggleLayer(cb.dataset.glayer));
        });
        section.querySelectorAll('[data-gaction]').forEach((b) => {
          b.addEventListener('click', () => {
            switch (b.dataset.gaction) {
              case 'toggleProjection': this.toggleProjection(); break;
              case 'togglePrivacy': this.togglePrivacy(); break;
              case 'toggleTable': this.toggleTable(); break;
              case 'toggleSettings': this.toggleSettings(); break;
              case 'clearSelection': this.selectItem(null); break;
              case 'downloadAtlas': this.downloadFreeAtlas(); break;
              case 'startDropPin': this.startDropPin(); break;
              case 'saveHome': {
                const lat = document.getElementById('globe-home-lat')?.value;
                const lon = document.getElementById('globe-home-lon')?.value;
                const lbl = document.getElementById('globe-home-label')?.value;
                this.saveHome(lat, lon, lbl);
                break;
              }
              case 'toggleLivePause': this.toggleLivePause(); break;
              case 'toggleTimelapsePlay': this.toggleTimelapsePlay(); break;
              case 'cycleTimelapseSpeed': this.cycleTimelapseSpeed(); break;
              case 'flyHome': this.flyHome(); break;
              case 'flyTopFlow': this.flyTopFlow(); break;
              case 'resetView': this.resetView(); break;
            }
          });
        });
        const sel = document.getElementById('globe-torrent-select');
        if (sel) sel.addEventListener('change', () => this.setFilterHash(sel.value));
        const rSl = document.getElementById('globe-replay-slider');
        if (rSl) rSl.addEventListener('input', () => this.scrubReplay(rSl.value));
        const tlSl = document.getElementById('globe-tl-slider');
        if (tlSl) tlSl.addEventListener('input', () => this.scrubTimelapse(tlSl.value));
      }

      window.addEventListener('resize', () => {
        if (this.running) this._resize();
      });
      document.addEventListener('visibilitychange', () => {
        if (!this.mounted) return;
        if (document.visibilityState === 'hidden') {
          if (this.rafId) {
            cancelAnimationFrame(this.rafId);
            this.rafId = 0;
          }
        } else if (this.running) {
          this._startLoop();
        }
      });

      const stage = document.getElementById('globe-stage');
      if (stage) {
        let dragging = false;
        let moved = false;
        let lastX = 0, lastY = 0;

        stage.addEventListener('pointerdown', (e) => {
          if (e.target.closest('.globe-hud, .globe-drawer, .globe-dock, .globe-popover, .globe-table-drawer, .globe-leaderboard')) {
            return;
          }
          dragging = true;
          moved = false;
          lastX = e.clientX;
          lastY = e.clientY;
          this.velX = 0;
          this.velY = 0;
          this.flyAnim = null;
          stage.setPointerCapture(e.pointerId);
        });

        stage.addEventListener('pointermove', (e) => {
          const rect = stage.getBoundingClientRect();
          const cx = e.clientX - rect.left;
          const cy = e.clientY - rect.top;
          if (dragging && this.proj === '3d') {
            const dx = e.clientX - lastX;
            const dy = e.clientY - lastY;
            if (Math.hypot(dx, dy) > 2) moved = true;
            lastX = e.clientX;
            lastY = e.clientY;
            const sens = 0.0042 * Math.max(0.25, this.dist - 1.0);
            this._rotateBy(dx * sens, dy * sens);
            this.velX = dx * sens;
            this.velY = dy * sens;
            this.autoOrbit = false;
            return;
          }
          if (!dragging) {
            this._handleHover(cx, cy, e.clientX, e.clientY);
          }
        });

        stage.addEventListener('pointerup', (e) => {
          if (!dragging) return;
          dragging = false;
          try { stage.releasePointerCapture(e.pointerId); } catch (_) {}
          if (!moved) {
            const rect = stage.getBoundingClientRect();
            this._handleClick(e.clientX - rect.left, e.clientY - rect.top);
          }
        });

        stage.addEventListener('wheel', (e) => {
          if (e.target.closest('.globe-drawer, .globe-table-drawer, .globe-popover')) return;
          e.preventDefault();
          if (this.proj === '3d') {
            const factor = Math.exp(e.deltaY * 0.0012);
            this.dist = GlobeMath.clamp(this.dist * factor, 1.28, 3.6);
          }
        }, { passive: false });
      }

      // Keyboard navigation when Globe tab active
      document.addEventListener('keydown', (e) => {
        if (!this.running) return;
        const tag = (document.activeElement && document.activeElement.tagName) || '';
        if (tag === 'INPUT' || tag === 'SELECT' || tag === 'TEXTAREA') return;
        switch (e.key) {
          case 'ArrowLeft': case 'a': case 'A':
            this.autoOrbit = false; this._rotateBy(0.08, 0); break;
          case 'ArrowRight': case 'd': case 'D':
            this.autoOrbit = false; this._rotateBy(-0.08, 0); break;
          case 'ArrowUp': case 'w': case 'W':
            this.autoOrbit = false; this._rotateBy(0, 0.08); break;
          case 'ArrowDown': case 's': case 'S':
            this.autoOrbit = false; this._rotateBy(0, -0.08); break;
          case '+': case '=':
            this.dist = GlobeMath.clamp(this.dist * 0.88, 1.28, 3.6); break;
          case '-': case '_':
            this.dist = GlobeMath.clamp(this.dist * 1.12, 1.28, 3.6); break;
          case ' ':
            e.preventDefault();
            if (this.mode === 'live') this.toggleLivePause();
            else if (this.mode === 'timelapse') this.toggleTimelapsePlay();
            break;
          case 'h': case 'H':
            this.flyHome(); break;
          case 'm': case 'M':
            this.toggleProjection(); break;
          case 'p': case 'P':
            this.togglePrivacy(); break;
          case 'Escape':
            this.dropPinMode = false;
            this.selectItem(null);
            break;
        }
      });
    }

    _rotateBy(dx, dy) {
      const qYaw = GlobeMath.quatAxisAngle(0, 1, 0, dx);
      const qPitch = GlobeMath.quatAxisAngle(1, 0, 0, dy);
      this.quat = GlobeMath.quatNorm(GlobeMath.quatMul(qYaw, GlobeMath.quatMul(qPitch, this.quat)));
    }

    flyToLatLon(lat, lon, targetDist = 2.15) {
      if (this.proj !== '3d') return;
      const toQuat = GlobeMath.quatForTarget(lat, lon);
      if (this.reducedMotion) {
        this.quat = toQuat;
        this.dist = targetDist;
        return;
      }
      this.flyAnim = {
        fromQ: this.quat,
        toQ: toQuat,
        fromD: this.dist,
        toD: targetDist,
        start: performance.now(),
        dur: 650,
      };
    }

    flyHome() {
      this.autoOrbit = false;
      this.flyToLatLon(this.home.lat, this.home.lon, 2.25);
    }

    flyTopFlow() {
      let best = null;
      let bestScore = -1;
      for (const it of this.renderedItems) {
        if (it.score > bestScore) {
          bestScore = it.score;
          best = it;
        }
      }
      if (best) {
        this.autoOrbit = false;
        this.flyToLatLon(best.lat, best.lon, 1.85);
        this.selectItem(best.key);
      }
    }

    resetView() {
      this.velX = 0;
      this.velY = 0;
      this.autoOrbit = !this.reducedMotion;
      this.flyToLatLon(26, -20, 2.45);
    }

    setMode(mode) {
      this.mode = mode;
      this.selectedKey = null;
      this._renderInspector();
      if (mode === 'live') {
        this._connectWs();
      } else {
        this._disconnectWs();
        this.loadHistory(mode);
      }
      this._syncControls();
    }

    toggleProjection() {
      this.proj = this.proj === '3d' ? '2d' : '3d';
      if (this.proj === '2d') this.autoOrbit = false;
      this._syncControls();
    }

    togglePrivacy() {
      this.privacyMask = !this.privacyMask;
      this._syncControls();
      this._renderInspector();
      this._renderTable();
    }

    toggleLivePause() {
      this.livePaused = !this.livePaused;
      if (!this.livePaused) this.replayIdx = -1;
      this._syncControls();
    }

    scrubReplay(idx) {
      const i = Number(idx);
      if (i >= this.replayRing.length - 1 || i < 0) {
        this.replayIdx = -1;
        this.livePaused = false;
      } else {
        this.replayIdx = i;
        this.livePaused = true;
      }
      this._syncControls();
    }

    setDirFilter(dir) {
      this.dirFilter = dir;
      this._syncControls();
      this._renderTable();
    }

    setHistoryRange(range) {
      this.historyRange = range;
      this._syncControls();
      if (this.mode !== 'live') this.loadHistory(this.mode);
    }

    setCumLens(lens) {
      this.cumLens = lens;
      this._syncControls();
      this._renderLeaderboard();
    }

    toggleLayer(key) {
      this.layers[key] = !this.layers[key];
      this._syncControls();
    }

    toggleTable() {
      this.tableOpen = !this.tableOpen;
      const d = document.getElementById('globe-table-drawer');
      if (d) d.classList.toggle('hidden', !this.tableOpen);
      this._renderTable();
    }

    toggleSettings() {
      this.settingsOpen = !this.settingsOpen;
      const p = document.getElementById('globe-settings-popover');
      if (p) p.classList.toggle('hidden', !this.settingsOpen);
      if (this.settingsOpen) this._refreshStatus();
    }

    startDropPin() {
      this.dropPinMode = true;
      this.settingsOpen = false;
      const p = document.getElementById('globe-settings-popover');
      if (p) p.classList.add('hidden');
      this._toast('Click anywhere on the globe or map to place your Home Anchor', 'info');
      this._syncControls();
    }

    async saveHome(lat, lon, label) {
      try {
        const res = await this._apiJson('/api/v1/globe/home', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ lat: Number(lat), lon: Number(lon), label: String(label || 'Local Node') }),
        });
        this.home = res;
        this.dropPinMode = false;
        this._toast(`Home Anchor placed at ${res.label} (${res.lat.toFixed(2)}, ${res.lon.toFixed(2)})`, 'ok');
        this.flyHome();
        this._syncControls();
      } catch (e) {
        this._toast('Failed setting home: ' + e.message, 'bad');
      }
    }

    async downloadFreeAtlas() {
      const btn = document.getElementById('globe-atlas-dl-btn');
      const st = document.getElementById('globe-atlas-status');
      if (btn) { btn.disabled = true; btn.textContent = 'Downloading & verifying MMDB...'; }
      try {
        const res = await this._apiJson('/api/v1/globe/atlas/download', { method: 'POST' });
        this.atlas = res;
        this._toast('DB-IP Lite City Atlas installed & activated!', 'ok');
        if (st) st.textContent = `City MMDB Active · ${res.attribution}`;
        if (this.mode === 'live' && this.ws && this.ws.readyState === WebSocket.OPEN) {
          this.ws.send(JSON.stringify({ hash: this.hashFilter || null }));
        }
      } catch (e) {
        this._toast('Atlas download failed: ' + e.message, 'bad');
      } finally {
        if (btn) { btn.disabled = false; btn.textContent = 'Download Free City Atlas (DB-IP Lite)'; }
        this._syncControls();
      }
    }

    async banPeerToken(peerToken) {
      try {
        await this._apiJson('/api/v1/globe/ban-peer', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ peer_token: peerToken }),
        });
        this._toast('Peer banned via opaque token (IP never exposed)', 'ok');
        const it = this.renderedItems.find(x => x.key === this.selectedKey || (x.peers && x.peers.some(p => p.peer_token === peerToken)));
        if (it) {
          this.ripples.push({
            vec: GlobeMath.latLonToVec(it.lat, it.lon),
            colorRgb: themePalette().banRgb,
            startMs: performance.now(),
            durationMs: 2400,
          });
        }
        this.selectItem(null);
      } catch (e) {
        this._toast('Ban failed: ' + e.message, 'bad');
      }
    }

    async _refreshStatus() {
      try {
        const st = await this._apiJson('/api/v1/globe/status');
        if (st.home) this.home = st.home;
        if (st.atlas) this.atlas = st.atlas;
        this._syncControls();
      } catch (_) {}
    }

    async loadHistory(mode) {
      const m = mode === 'timelapse' ? 'timelapse' : 'cumulative';
      let url = `/api/v1/globe/history?mode=${m}&range=${encodeURIComponent(this.historyRange)}`;
      if (this.hashFilter) url += `&hash=${encodeURIComponent(this.hashFilter)}`;
      try {
        const data = await this._apiJson(url);
        if (data.home) this.home = data.home;
        if (m === 'timelapse') {
          this.timelapse = data;
          this.tlIndex = Math.max(0, (data.buckets?.length || 1) - 1);
          this.tlPlaying = false;
          this._drawSparkline();
        } else {
          this.cumulative = data;
          this._renderLeaderboard();
        }
        this._syncControls();
        this._renderTable();
      } catch (e) {
        this._toast('History load failed: ' + e.message, 'bad');
      }
    }

    toggleTimelapsePlay() {
      if (!this.timelapse || !this.timelapse.buckets || this.timelapse.buckets.length === 0) return;
      this.tlPlaying = !this.tlPlaying;
      if (this.tlPlaying && this.tlIndex >= this.timelapse.buckets.length - 1) {
        this.tlIndex = 0;
      }
      this.tlLastStep = performance.now();
      this._syncControls();
    }

    cycleTimelapseSpeed() {
      this.tlSpeed = this.tlSpeed === 1 ? 5 : this.tlSpeed === 5 ? 20 : 1;
      this._syncControls();
    }

    scrubTimelapse(idx) {
      if (!this.timelapse || !this.timelapse.buckets) return;
      this.tlIndex = GlobeMath.clamp(Number(idx), 0, Math.max(0, this.timelapse.buckets.length - 1));
      this.tlPlaying = false;
      this._syncControls();
      this._renderTable();
    }

    _connectWs() {
      this._disconnectWs();
      const proto = location.protocol === 'https:' ? 'wss:' : 'ws:';
      const tok =
        localStorage.getItem('monarr_token') ||
        sessionStorage.getItem('monarr_token') ||
        localStorage.getItem('monarr_bearer') ||
        sessionStorage.getItem('monarr_bearer') ||
        '';
      let url = `${proto}//${location.host}/ws/globe`;
      const qp = [];
      if (tok) qp.push('token=' + encodeURIComponent(tok));
      if (this.hashFilter) qp.push('hash=' + encodeURIComponent(this.hashFilter));
      if (qp.length) url += '?' + qp.join('&');

      const ws = new WebSocket(url);
      this.ws = ws;
      ws.onmessage = (ev) => {
        let msg;
        try { msg = JSON.parse(ev.data); } catch (_) { return; }
        if (msg.type === 'snapshot' && msg.data) {
          const s = msg.data;
          this.home = s.home || this.home;
          this.atlas = s.atlas || this.atlas;
          this.stats = s.stats || {};
          this.torrents = s.torrents || [];
          this.livePeers.clear();
          for (const p of (s.peers || [])) {
            this.livePeers.set(`${p.torrent_hash}:${p.peer_token}`, p);
          }
          this._pushPulses(s.pulses || []);
          this._recordReplayFrame();
          this._syncControls();
          this._renderTable();
          this._renderInspector();
        } else if (msg.type === 'delta') {
          if (msg.home) this.home = msg.home;
          if (msg.stats) this.stats = msg.stats;
          if (msg.torrents) this.torrents = msg.torrents;
          for (const rk of (msg.remove || [])) {
            this.livePeers.delete(rk);
          }
          for (const p of (msg.upsert || [])) {
            this.livePeers.set(`${p.torrent_hash}:${p.peer_token}`, p);
          }
          this._pushPulses(msg.pulses || []);
          this._recordReplayFrame();
          if (!this.livePaused) {
            this._syncStatsOnly();
            if (this.tableOpen) this._renderTable();
            if (this.selectedKey) this._renderInspector();
          }
        }
      };
      ws.onclose = () => {
        if (this.ws === ws) this.ws = null;
        if (this.running && this.mode === 'live') {
          setTimeout(() => {
            if (this.running && this.mode === 'live' && !this.ws) this._connectWs();
          }, 2500);
        }
      };
    }

    _disconnectWs() {
      if (this.ws) {
        const old = this.ws;
        this.ws = null;
        try { old.close(); } catch (_) {}
      }
    }

    _pushPulses(pulses) {
      if (!this.layers.pulses || this.reducedMotion) return;
      const now = performance.now();
      const pal = themePalette();
      for (const p of pulses) {
        if (this.ripples.length > 180) this.ripples.shift();
        const colorRgb =
          p.kind === 'banned' ? pal.banRgb : p.kind === 'have' ? pal.haveRgb : pal.inboundRgb;
        this.ripples.push({
          vec: GlobeMath.latLonToVec(p.lat, p.lon),
          colorRgb,
          startMs: now,
          durationMs: p.kind === 'banned' ? 2400 : 1200,
        });
      }
    }

    _recordReplayFrame() {
      const peersArr = Array.from(this.livePeers.values());
      this.replayRing.push({
        ts: Date.now(),
        peers: peersArr,
        stats: Object.assign({}, this.stats),
      });
      if (this.replayRing.length > REPLAY_MAX_FRAMES) {
        this.replayRing.shift();
        if (this.replayIdx > 0) this.replayIdx--;
      }
      const slider = document.getElementById('globe-replay-slider');
      if (slider) {
        slider.max = String(Math.max(0, this.replayRing.length - 1));
        if (this.replayIdx < 0) slider.value = slider.max;
      }
    }

    // Build unified render items for current mode, applying direction filter & datacenter clustering
    _buildDisplayItems() {
      const pal = themePalette();
      let rawPeers = [];
      let sunEpoch = Date.now();

      if (this.mode === 'live') {
        if (this.replayIdx >= 0 && this.replayRing[this.replayIdx]) {
          const frame = this.replayRing[this.replayIdx];
          rawPeers = frame.peers;
          sunEpoch = frame.ts;
        } else {
          rawPeers = Array.from(this.livePeers.values());
        }
      } else if (this.mode === 'timelapse') {
        const buckets = this.timelapse?.buckets || [];
        const b = buckets[this.tlIndex];
        if (b) {
          sunEpoch = Date.parse(b.bucket_ts) || Date.now();
          rawPeers = (b.flows || []).map((f) => ({
            peer_token: f.geo_key,
            torrent_hash: this.hashFilter || 'all',
            torrent_name: this.hashFilter || 'All Torrents',
            area_label: f.area_label,
            country_code: f.country_code,
            geo_key: f.geo_key,
            lat: f.lat,
            lon: f.lon,
            dl_bps: f.bytes_in,
            ul_bps: f.bytes_out,
            downloaded_bytes: f.bytes_in,
            uploaded_bytes: f.bytes_out,
            state: f.bytes_in > 0 && f.bytes_out > 0 ? 'bidirectional' : f.bytes_in > 0 ? 'feeding_us' : 'we_feed',
            have_rx_count: f.have_pulses,
            isHistory: true,
          }));
        }
      } else if (this.mode === 'cumulative') {
        const flows = this.cumulative?.flows || [];
        rawPeers = flows.map((f) => {
          let state = 'bidirectional';
          if (this.cumLens === 'sources') state = 'feeding_us';
          else if (this.cumLens === 'destinations') state = 'we_feed';
          else if (f.bytes_in > f.bytes_out * 2) state = 'feeding_us';
          else if (f.bytes_out > f.bytes_in * 2) state = 'we_feed';
          return {
            peer_token: f.geo_key,
            torrent_hash: this.hashFilter || 'all',
            torrent_name: this.hashFilter || 'All Torrents',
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
          };
        });
      }

      // Direction filter
      const filtered = rawPeers.filter((p) => {
        if (this.mode === 'cumulative') {
          if (this.cumLens === 'sources' && (p.downloaded_bytes || 0) === 0) return false;
          if (this.cumLens === 'destinations' && (p.uploaded_bytes || 0) === 0) return false;
        }
        if (this.dirFilter === 'all') return true;
        if (this.dirFilter === 'feeding_us') return p.state === 'feeding_us' || p.state === 'bidirectional';
        if (this.dirFilter === 'we_feed') return p.state === 'we_feed' || p.state === 'bidirectional';
        if (this.dirFilter === 'choked') return p.state === 'choked' || p.state === 'snubbed';
        return true;
      });

      // Cluster peers when zoomed out (dist > 1.75) and clusters layer is on
      const shouldCluster = this.mode === 'live' && this.layers.clusters && this.proj === '3d' && this.dist > 1.75;
      const items = [];

      if (shouldCluster) {
        const buckets = new Map();
        for (const p of filtered) {
          const bKey = `${Math.round(p.lat * 6)}:${Math.round(p.lon * 6)}`;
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
            const style = this._stateStyle(state, b.dl, b.ul, pal);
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
              score: b.dl + b.ul,
              showArc: true,
              nodeSize: Math.min(18, 9 + Math.sqrt(b.peers.length) * 2.2),
              ...style,
            });
          }
        }
      } else {
        // Deterministic golden-angle phyllotaxis expansion for colocated coordinates
        const seenCoords = new Map();
        for (const p of filtered) {
          const cKey = `${Math.round(p.lat * 20)}:${Math.round(p.lon * 20)}`;
          const idx = seenCoords.get(cKey) || 0;
          seenCoords.set(cKey, idx + 1);
          let lat = p.lat;
          let lon = p.lon;
          if (idx > 0 && this.mode === 'live') {
            const h = GlobeMath.hashStr(p.peer_token || String(idx));
            const ang = idx * GOLDEN_ANGLE + (h % 360) * 0.002;
            const rad = 0.22 * Math.sqrt(idx);
            lat = GlobeMath.clamp(lat + Math.sin(ang) * rad, -88, 88);
            lon = ((lon + Math.cos(ang) * rad + 540) % 360) - 180;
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
      const style = this._stateStyle(p.state, rateIn, rateOut, pal);
      return {
        key: `${p.torrent_hash}:${p.peer_token}`,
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
        score: (p.dl_bps || 0) + (p.ul_bps || 0) + (p.downloaded_bytes || 0) * 0.001 + (p.uploaded_bytes || 0) * 0.001,
        showArc: p.state !== 'choked' || (this.selectedKey === `${p.torrent_hash}:${p.peer_token}`),
        nodeSize: p.state === 'choked' ? 5.5 : 6.5 + style.strength * 4.5,
        isHistory: Boolean(p.isHistory),
        ...style,
      };
    }

    _stateStyle(state, rateIn, rateOut, pal) {
      const mag = GlobeMath.logScore(rateIn + rateOut);
      let colorHex = pal.choked;
      let colorRgb = pal.chokedRgb;
      let pulseDir = 0; // -1 = toward home (in), +1 = from home (out)
      if (state === 'feeding_us') {
        colorHex = pal.inbound; colorRgb = pal.inboundRgb; pulseDir = -1;
      } else if (state === 'we_feed') {
        colorHex = pal.outbound; colorRgb = pal.outboundRgb; pulseDir = 1;
      } else if (state === 'bidirectional') {
        colorHex = pal.both; colorRgb = pal.bothRgb; pulseDir = -1;
      }
      return {
        strength: mag,
        width: 0.9 + mag * 2.6,
        alpha: state === 'choked' ? 0.28 : 0.35 + mag * 0.58,
        pulseSpeed: 0.24 + Math.pow(mag, 0.6) * 0.6,
        colorHex,
        colorRgb,
        pulseDir,
        phaseOffset: (GlobeMath.hashStr(String(rateIn + rateOut)) % 1000) / 1000,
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
      // Time-lapse playback advance
      if (this.mode === 'timelapse' && this.tlPlaying && this.timelapse?.buckets?.length) {
        const stepMs = 950 / this.tlSpeed;
        if (now - this.tlLastStep >= stepMs) {
          this.tlLastStep = now;
          this.tlIndex++;
          if (this.tlIndex >= this.timelapse.buckets.length) {
            this.tlIndex = this.timelapse.buckets.length - 1;
            this.tlPlaying = false;
          }
          this._syncControls();
        }
      }

      // Camera animation & inertia
      if (this.proj === '3d') {
        if (this.flyAnim) {
          const t = GlobeMath.clamp((now - this.flyAnim.start) / this.flyAnim.dur, 0, 1);
          const ease = 1 - Math.pow(1 - t, 3);
          this.quat = GlobeMath.quatSlerp(this.flyAnim.fromQ, this.flyAnim.toQ, ease);
          this.dist = this.flyAnim.fromD + (this.flyAnim.toD - this.flyAnim.fromD) * ease;
          if (t >= 1) this.flyAnim = null;
        } else if (Math.abs(this.velX) > 1e-5 || Math.abs(this.velY) > 1e-5) {
          this._rotateBy(this.velX, this.velY);
          this.velX *= 0.92;
          this.velY *= 0.92;
        } else if (this.autoOrbit && !this.reducedMotion && !this.selectedKey) {
          this._rotateBy(-0.0007, 0);
        }
      }

      const pal = themePalette();
      const { items, sunEpoch } = this._buildDisplayItems();
      this.renderedItems = items;

      const scene = {
        quat: this.quat,
        dist: this.dist,
        sunDir: this.layers.terminator ? GlobeMath.subsolarDir(sunEpoch) : [0.5, 0.3, 0.8],
        palette: pal,
        selectedKey: this.selectedKey,
        reducedMotion: this.reducedMotion,
      };

      const use2D = this.proj === '2d' || this.use2DFallback || !this.glRenderer;
      const glCanvas = document.getElementById('globe-canvas');
      const c2dCanvas = document.getElementById('globe-2d-canvas');
      if (glCanvas) glCanvas.style.display = use2D ? 'none' : 'block';
      if (c2dCanvas) c2dCanvas.style.display = use2D ? 'block' : 'none';

      if (use2D) {
        this.c2dRenderer?.render(scene, items.slice(0, MAX_ARCS), this.home);
      } else {
        this._renderWebGL(scene, items, pal, now);
      }
      this._renderOverlayLabels(scene, items);
    }

    _renderWebGL(scene, items, pal, now) {
      const homeVec = GlobeMath.latLonToVec(this.home.lat, this.home.lon);
      const arcFloats = [];
      const nodeFloats = [];

      // Home beacon
      nodeFloats.push(
        homeVec[0] * 1.006, homeVec[1] * 1.006, homeVec[2] * 1.006,
        12.0,
        pal.homeRgb[0], pal.homeRgb[1], pal.homeRgb[2], 0.96,
        2.0
      );

      const segs = 28;
      const nowSec = now * 0.001;
      const arcCap = Math.min(items.length, MAX_ARCS);

      for (let idx = 0; idx < items.length; idx++) {
        const it = items[idx];
        const pVec = GlobeMath.latLonToVec(it.lat, it.lon);
        const dim = this.selectedKey && this.selectedKey !== it.key ? 0.15 : 1.0;

        // Peer or cluster node
        nodeFloats.push(
          pVec[0] * 1.006, pVec[1] * 1.006, pVec[2] * 1.006,
          it.nodeSize,
          it.colorRgb[0], it.colorRgb[1], it.colorRgb[2], (it.isCluster ? 0.95 : 0.88) * dim,
          0.0
        );
        if (it.isCluster || this.selectedKey === it.key || this.hoverKey === it.key) {
          nodeFloats.push(
            pVec[0] * 1.006, pVec[1] * 1.006, pVec[2] * 1.006,
            it.nodeSize * 1.85,
            it.colorRgb[0], it.colorRgb[1], it.colorRgb[2], 0.72 * dim,
            1.0
          );
        }

        if (idx < arcCap && it.showArc) {
          const h = GlobeMath.arcHeight(homeVec, pVec);
          const lanes = it.state === 'bidirectional' ? [-0.009, 0.009] : [0];
          for (let li = 0; li < lanes.length; li++) {
            const laneOff = lanes[li];
            const rgb = lanes.length === 2
              ? (li === 0 ? pal.inboundRgb : pal.outboundRgb)
              : it.colorRgb;
            for (let s = 0; s < segs; s++) {
              const t0 = s / segs;
              const t1 = (s + 1) / segs;
              const a = GlobeMath.slerpArcPoint(homeVec, pVec, t0, h, laneOff);
              const b = GlobeMath.slerpArcPoint(homeVec, pVec, t1, h, laneOff);
              const env = 0.45 + 0.55 * Math.sin(Math.PI * ((t0 + t1) * 0.5));
              const al = it.alpha * env * dim;
              arcFloats.push(a[0], a[1], a[2], rgb[0], rgb[1], rgb[2], al);
              arcFloats.push(b[0], b[1], b[2], rgb[0], rgb[1], rgb[2], al);
            }

            // Directional photon pulses
            if (this.layers.pulses && !this.reducedMotion && it.pulseDir !== 0) {
              const dir = lanes.length === 2 ? (li === 0 ? -1 : 1) : it.pulseDir;
              const numPulses = it.strength > 0.6 ? 2 : 1;
              for (let k = 0; k < numPulses; k++) {
                const ph = (nowSec * it.pulseSpeed + it.phaseOffset + k / numPulses) % 1;
                const t = dir > 0 ? ph : 1 - ph;
                const pt = GlobeMath.slerpArcPoint(homeVec, pVec, t, h, laneOff);
                nodeFloats.push(
                  pt[0], pt[1], pt[2],
                  4.5 + it.strength * 2.5,
                  rgb[0], rgb[1], rgb[2], 0.95 * dim,
                  0.0
                );
              }
            }
          }
        }
      }

      // Expanding HAVE / Ban ripples
      if (this.layers.ripples) {
        const alive = [];
        for (const r of this.ripples) {
          const age = now - r.startMs;
          if (age < r.durationMs) {
            alive.push(r);
            const prog = age / r.durationMs;
            nodeFloats.push(
              r.vec[0] * 1.008, r.vec[1] * 1.008, r.vec[2] * 1.008,
              8 + prog * 28,
              r.colorRgb[0], r.colorRgb[1], r.colorRgb[2], (1 - prog) * 0.85,
              1.0
            );
          }
        }
        this.ripples = alive;
      }

      scene.arcVerts = new Float32Array(arcFloats);
      scene.nodeData = new Float32Array(nodeFloats);
      this.glRenderer?.render(scene);
    }

    _renderOverlayLabels(scene, items) {
      const overlay = document.getElementById('globe-label-canvas');
      if (!overlay) return;
      const ctx = overlay.getContext('2d');
      if (!ctx) return;
      const dpr = Math.min(window.devicePixelRatio || 1, 2);
      const w = overlay.width / dpr;
      const h = overlay.height / dpr;
      ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
      ctx.clearRect(0, 0, w, h);

      if (!this.layers.labels) return;
      const pal = scene.palette;
      ctx.font = '600 11px ui-sans-serif, system-ui, sans-serif';
      ctx.textBaseline = 'middle';

      const project = (lat, lon) => {
        if (this.proj === '2d' || this.use2DFallback || !this.glRenderer) {
          return this.c2dRenderer?.project2D(lat, lon, w, h) || null;
        }
        return this.glRenderer?.projectScreen(GlobeMath.latLonToVec(lat, lon), scene) || null;
      };

      // Home label
      const hp = project(this.home.lat, this.home.lon);
      if (hp) {
        const lbl = this.privacyMask ? 'Home (Masked)' : this.home.label;
        ctx.fillStyle = pal.light ? 'rgba(15,23,42,0.85)' : 'rgba(255,255,255,0.92)';
        ctx.fillText(lbl, hp.x + 11, hp.y);
      }

      // Top 8 non-overlapping city/cluster labels
      const placed = [];
      for (const it of items.slice(0, 18)) {
        if (placed.length >= 8 && it.key !== this.selectedKey && it.key !== this.hoverKey) continue;
        const p = project(it.lat, it.lon);
        if (!p) continue;
        if (placed.some((q) => Math.abs(q.x - p.x) < 95 && Math.abs(q.y - p.y) < 18)) continue;
        placed.push(p);
        const text = this.privacyMask && !it.isCluster
          ? (it.peer?.country_code || 'Region')
          : it.area_label;
        ctx.fillStyle = pal.light ? 'rgba(30,41,59,0.88)' : 'rgba(226,232,240,0.88)';
        ctx.fillText(text, p.x + 9, p.y);
      }
    }

    _pickAt(cssX, cssY) {
      const overlay = document.getElementById('globe-label-canvas');
      if (!overlay) return null;
      const rect = overlay.getBoundingClientRect();
      const scene = { quat: this.quat, dist: this.dist };
      let best = null;
      let bestD = 18;
      for (const it of this.renderedItems) {
        const pt =
          this.proj === '2d' || this.use2DFallback || !this.glRenderer
            ? this.c2dRenderer?.project2D(it.lat, it.lon, rect.width, rect.height)
            : this.glRenderer?.projectScreen(GlobeMath.latLonToVec(it.lat, it.lon), scene);
        if (!pt) continue;
        const d = Math.hypot(pt.x - cssX, pt.y - cssY);
        if (d < bestD) {
          bestD = d;
          best = it;
        }
      }
      return best;
    }

    _handleHover(cssX, cssY, clientX, clientY) {
      const tip = document.getElementById('globe-tooltip');
      if (this.dropPinMode) {
        if (tip) tip.classList.add('hidden');
        return;
      }
      const hit = this._pickAt(cssX, cssY);
      this.hoverKey = hit ? hit.key : null;
      const stage = document.getElementById('globe-stage');
      if (stage) stage.style.cursor = hit ? 'pointer' : 'grab';
      if (!tip) return;
      if (!hit) {
        tip.classList.add('hidden');
        return;
      }
      const area = this.privacyMask ? (hit.peer?.country_code || 'Masked Region') : hit.area_label;
      const lines = [area];
      if (hit.isCluster) {
        lines.push(`${hit.count} peers · ↓ ${fmtRate(hit.dl_bps)} · ↑ ${fmtRate(hit.ul_bps)}`);
      } else if (hit.isHistory) {
        lines.push(`In: ${fmtBytes(hit.downloaded_bytes)} · Out: ${fmtBytes(hit.uploaded_bytes)}`);
      } else if (hit.peer) {
        const p = hit.peer;
        if (p.network_label) lines.push(p.network_label);
        lines.push(`${p.client || 'Unknown'} · ↓ ${fmtRate(p.dl_bps)} · ↑ ${fmtRate(p.ul_bps)}`);
        lines.push(`${Math.round((p.progress || 0) * 100)}% · ${p.rtt_ms != null ? p.rtt_ms + ' ms' : p.flags || '-'}`);
      }
      tip.textContent = lines.join('\n');
      tip.style.left = Math.min(window.innerWidth - 260, clientX + 14) + 'px';
      tip.style.top = Math.min(window.innerHeight - 110, clientY + 14) + 'px';
      tip.classList.remove('hidden');
    }

    _handleClick(cssX, cssY) {
      if (this.dropPinMode) {
        const coords =
          this.proj === '2d' || this.use2DFallback || !this.glRenderer
            ? this.c2dRenderer?.unproject2D(cssX, cssY)
            : this.glRenderer?.unprojectScreen(cssX, cssY, { quat: this.quat, dist: this.dist });
        if (coords) {
          this.saveHome(coords.lat, coords.lon, this.home.label || 'Local Node');
        }
        return;
      }
      const hit = this._pickAt(cssX, cssY);
      this.selectItem(hit ? hit.key : null);
      if (hit) {
        this._announce(`Selected ${hit.area_label}`);
      }
    }

    selectItem(key) {
      this.selectedKey = key;
      this._renderInspector();
      this._renderTable();
    }

    _renderInspector() {
      const box = document.getElementById('globe-inspector');
      if (!box) return;
      if (!this.selectedKey) {
        box.classList.add('hidden');
        return;
      }
      const it = this.renderedItems.find((x) => x.key === this.selectedKey);
      if (!it) {
        box.classList.add('hidden');
        return;
      }
      box.classList.remove('hidden');
      const title = document.getElementById('globe-insp-title');
      const sub = document.getElementById('globe-insp-sub');
      const body = document.getElementById('globe-insp-body');
      if (title) title.textContent = this.privacyMask ? (it.peer?.country_code || 'Masked Region') : it.area_label;
      if (sub) {
        sub.textContent = it.isCluster
          ? `${it.count} colocated peers · Zero-IP privacy active`
          : it.isHistory
          ? `Historical Flow Bucket · ${it.peer?.geo_key || ''}`
          : `${it.peer?.torrent_name || ''} · Token ${it.peer?.peer_token || ''}`;
      }
      if (!body) return;
      body.replaceChildren();

      const addRow = (k, v) => {
        const row = document.createElement('div');
        row.className = 'row small';
        const kl = document.createElement('span');
        kl.className = 'muted';
        kl.textContent = k;
        const vr = document.createElement('strong');
        vr.className = 'mono';
        vr.textContent = v;
        row.append(kl, vr);
        body.appendChild(row);
      };

      if (it.isCluster) {
        addRow('Aggregate Download', fmtRate(it.dl_bps));
        addRow('Aggregate Upload', fmtRate(it.ul_bps));
        const list = document.createElement('div');
        list.className = 'view-stack';
        list.style.gap = '6px';
        list.style.marginTop = '8px';
        for (const p of it.peers.slice(0, 12)) {
          const btn = document.createElement('button');
          btn.type = 'button';
          btn.className = 'btn sm';
          btn.style.justifyContent = 'space-between';
          btn.textContent = `${p.client || 'Peer'} · ↓${fmtRate(p.dl_bps)} ↑${fmtRate(p.ul_bps)}`;
          btn.onclick = () => {
            this.flyToLatLon(it.lat, it.lon, 1.55);
            this.selectItem(`${p.torrent_hash}:${p.peer_token}`);
          };
          list.appendChild(btn);
        }
        body.appendChild(list);
      } else if (it.isHistory) {
        addRow('Data Received (In)', fmtBytes(it.downloaded_bytes));
        addRow('Data Fed (Out)', fmtBytes(it.uploaded_bytes));
        addRow('Swarm HAVE Pulses', String(it.peer?.have_rx_count || 0));
      } else if (it.peer) {
        const p = it.peer;
        addRow('Privacy Mode', 'Zero-IP (City/District only)');
        if (p.network_label) addRow('Network / ASN', p.network_label);
        addRow('Client', p.client || 'Unknown');
        addRow('Backend', p.backend || '-');
        addRow('Progress', Math.round((p.progress || 0) * 100) + '%');
        addRow('Download Rate', fmtRate(p.dl_bps));
        addRow('Upload Rate', fmtRate(p.ul_bps));
        addRow('Session Down / Up', `${fmtBytes(p.downloaded_bytes)} / ${fmtBytes(p.uploaded_bytes)}`);
        addRow('RTT / Flags', `${p.rtt_ms != null ? p.rtt_ms + ' ms' : '-'} · ${p.flags || '-'}`);
        addRow('HAVE Ripples', String(p.have_rx_count || 0));

        const actions = document.createElement('div');
        actions.className = 'flex';
        actions.style.gap = '8px';
        actions.style.marginTop = '10px';
        const banBtn = document.createElement('button');
        banBtn.type = 'button';
        banBtn.className = 'btn sm bad';
        banBtn.textContent = 'Ban Peer (via Token)';
        banBtn.onclick = () => this.banPeerToken(p.peer_token);
        const filtBtn = document.createElement('button');
        filtBtn.type = 'button';
        filtBtn.className = 'btn sm';
        filtBtn.textContent = 'Isolate Torrent';
        filtBtn.onclick = () => this.setFilterHash(p.torrent_hash);
        actions.append(banBtn, filtBtn);
        body.appendChild(actions);
      }
    }

    _renderLeaderboard() {
      const card = document.getElementById('globe-leaderboard');
      if (!card) return;
      if (this.mode !== 'cumulative' || !this.cumulative) {
        card.classList.add('hidden');
        return;
      }
      card.classList.remove('hidden');
      const srcEl = document.getElementById('globe-top-sources');
      const dstEl = document.getElementById('globe-top-dests');
      const mkList = (rows, isSrc) => {
        const nodes = [];
        for (const r of (rows || []).slice(0, 5)) {
          const btn = document.createElement('button');
          btn.type = 'button';
          btn.className = 'globe-rank-row';
          const lbl = document.createElement('span');
          lbl.className = 'trunc';
          lbl.textContent = this.privacyMask ? (r.country_code || 'Region') : r.area_label;
          const val = document.createElement('span');
          val.className = 'mono small';
          val.style.color = isSrc ? 'var(--accent)' : 'var(--warn)';
          val.textContent = fmtBytes(isSrc ? r.bytes_in : r.bytes_out);
          btn.append(lbl, val);
          btn.onclick = () => {
            this.flyToLatLon(r.lat, r.lon, 1.9);
            this.selectItem(`${this.hashFilter || 'all'}:${r.geo_key}`);
          };
          nodes.push(btn);
        }
        return nodes;
      };
      if (srcEl) srcEl.replaceChildren(...mkList(this.cumulative.top_sources, true));
      if (dstEl) dstEl.replaceChildren(...mkList(this.cumulative.top_destinations, false));
    }

    _drawSparkline() {
      const cvs = document.getElementById('globe-sparkline');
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
      const barW = Math.max(2, w / buckets.length);
      for (let i = 0; i < buckets.length; i++) {
        const b = buckets[i];
        const x = (i / buckets.length) * w;
        const hIn = ((b.total_in || 0) / maxVal) * (h * 0.48);
        const hOut = ((b.total_out || 0) / maxVal) * (h * 0.48);
        ctx.fillStyle = i === this.tlIndex ? '#ffffff' : 'rgba(53, 197, 244, 0.78)';
        ctx.fillRect(x, h * 0.5 - hIn, barW - 0.5, hIn);
        ctx.fillStyle = i === this.tlIndex ? '#fde68a' : 'rgba(245, 158, 11, 0.78)';
        ctx.fillRect(x, h * 0.5, barW - 0.5, hOut);
      }
    }

    _renderTable() {
      if (!this.tableOpen) return;
      const tb = document.getElementById('globe-peer-tbody');
      if (!tb) return;
      const rows = this.renderedItems.slice(0, 120).map((it) => {
        const tr = document.createElement('tr');
        if (this.selectedKey === it.key) tr.className = 'active-row';
        tr.style.cursor = 'pointer';
        tr.onclick = () => {
          this.flyToLatLon(it.lat, it.lon, 1.9);
          this.selectItem(it.key);
        };
        const c1 = document.createElement('td');
        c1.textContent = this.privacyMask ? (it.peer?.country_code || 'Masked') : it.area_label;
        const c2 = document.createElement('td');
        c2.className = 'small muted';
        c2.textContent = it.isCluster ? `${it.count} peers` : (it.peer?.network_label || it.peer?.client || '-');
        const c3 = document.createElement('td');
        c3.className = 'mono small';
        c3.textContent = it.isHistory ? fmtBytes(it.downloaded_bytes) : fmtRate(it.dl_bps);
        const c4 = document.createElement('td');
        c4.className = 'mono small';
        c4.textContent = it.isHistory ? fmtBytes(it.uploaded_bytes) : fmtRate(it.ul_bps);
        const c5 = document.createElement('td');
        c5.className = 'mono small';
        c5.textContent = it.isHistory ? '-' : (it.peer?.rtt_ms != null ? it.peer.rtt_ms + 'ms' : (it.peer?.flags || '-'));
        tr.append(c1, c2, c3, c4, c5);
        return tr;
      });
      tb.replaceChildren(...rows);
    }

    _syncStatsOnly() {
      const s = this.replayIdx >= 0 && this.replayRing[this.replayIdx]
        ? this.replayRing[this.replayIdx].stats
        : this.stats;
      const elMapped = document.getElementById('globe-stat-mapped');
      const elDl = document.getElementById('globe-stat-dl');
      const elUl = document.getElementById('globe-stat-ul');
      const elPriv = document.getElementById('globe-stat-private');
      if (elMapped) elMapped.textContent = `${s.mapped_peers ?? 0} mapped · ${s.candidate_peers ?? 0} swarm`;
      if (elDl) elDl.textContent = '↓ ' + fmtRate(s.total_dl_bps || 0);
      if (elUl) elUl.textContent = '↑ ' + fmtRate(s.total_ul_bps || 0);
      if (elPriv) {
        const hid = (s.private_peers || 0) + (s.unmapped_peers || 0);
        elPriv.textContent = `Local/Hidden: ${hid}`;
        elPriv.classList.toggle('hidden', hid === 0);
      }
      const badge = document.getElementById('nav-badge-globe');
      if (badge) {
        const n = s.mapped_peers || 0;
        badge.textContent = String(n);
        badge.classList.toggle('hidden', n === 0);
      }
    }

    _syncControls() {
      this._syncStatsOnly();

      document.querySelectorAll('[data-gmode]').forEach((b) => {
        b.classList.toggle('active', b.dataset.gmode === this.mode);
      });
      document.querySelectorAll('[data-gdir]').forEach((b) => {
        b.classList.toggle('active', b.dataset.gdir === this.dirFilter);
      });
      document.querySelectorAll('[data-grange]').forEach((b) => {
        b.classList.toggle('active', b.dataset.grange === this.historyRange);
      });
      document.querySelectorAll('[data-glens]').forEach((b) => {
        b.classList.toggle('active', b.dataset.glens === this.cumLens);
      });

      const projBtn = document.getElementById('globe-proj-btn');
      if (projBtn) projBtn.textContent = this.proj === '3d' ? '2D Map' : '3D Globe';
      const privBtn = document.getElementById('globe-priv-btn');
      if (privBtn) privBtn.classList.toggle('active', this.privacyMask);
      const dropBtn = document.getElementById('globe-droppin-btn');
      if (dropBtn) dropBtn.classList.toggle('active', this.dropPinMode);

      // Mode-specific bars
      const liveBar = document.getElementById('globe-live-bar');
      const tlBar = document.getElementById('globe-tl-bar');
      const rangeBar = document.getElementById('globe-range-bar');
      const lensBar = document.getElementById('globe-lens-bar');
      if (liveBar) liveBar.classList.toggle('hidden', this.mode !== 'live');
      if (tlBar) tlBar.classList.toggle('hidden', this.mode !== 'timelapse');
      if (rangeBar) rangeBar.classList.toggle('hidden', this.mode === 'live');
      if (lensBar) lensBar.classList.toggle('hidden', this.mode !== 'cumulative');

      const livePauseBtn = document.getElementById('globe-live-pause-btn');
      if (livePauseBtn) livePauseBtn.textContent = this.livePaused ? 'Resume Live' : 'Pause';
      const liveStamp = document.getElementById('globe-replay-label');
      if (liveStamp) {
        if (this.replayIdx >= 0 && this.replayRing[this.replayIdx]) {
          const ago = Math.round((Date.now() - this.replayRing[this.replayIdx].ts) / 1000);
          liveStamp.textContent = `-${ago}s`;
        } else {
          liveStamp.textContent = 'LIVE';
        }
      }

      if (this.mode === 'timelapse' && this.timelapse?.buckets) {
        const buckets = this.timelapse.buckets;
        const sl = document.getElementById('globe-tl-slider');
        if (sl) {
          sl.max = String(Math.max(0, buckets.length - 1));
          sl.value = String(this.tlIndex);
        }
        const b = buckets[this.tlIndex];
        const tsEl = document.getElementById('globe-tl-ts');
        if (tsEl) tsEl.textContent = b ? `${b.bucket_ts} · ↓${fmtBytes(b.total_in)} ↑${fmtBytes(b.total_out)}` : 'No history yet (samples flush every 60s)';
        const playBtn = document.getElementById('globe-tl-play-btn');
        if (playBtn) playBtn.textContent = this.tlPlaying ? 'Pause' : 'Play';
        const spdBtn = document.getElementById('globe-tl-speed-btn');
        if (spdBtn) spdBtn.textContent = `${this.tlSpeed}x`;
        this._drawSparkline();
      }

      if (this.mode === 'cumulative' && this.cumulative) {
        const cumEl = document.getElementById('globe-cum-summary');
        if (cumEl) {
          cumEl.textContent = `Sources ↓ ${fmtBytes(this.cumulative.total_bytes_in)} · Fed ↑ ${fmtBytes(this.cumulative.total_bytes_out)}`;
        }
      }

      // Torrent scope dropdown
      const sel = document.getElementById('globe-torrent-select');
      if (sel) {
        const cur = this.hashFilter;
        const wantOpts = [['', `All Active Torrents (${this.torrents.length})`]];
        for (const t of this.torrents) {
          wantOpts.push([t.info_hash, `${t.name.slice(0, 42)} (${t.peer_count})`]);
        }
        if (sel.options.length !== wantOpts.length) {
          sel.replaceChildren();
          for (const [val, txt] of wantOpts) {
            const o = document.createElement('option');
            o.value = val;
            o.textContent = txt;
            sel.appendChild(o);
          }
        }
        sel.value = cur;
      }

      // Atlas & Home settings status
      const atlasSt = document.getElementById('globe-atlas-status');
      if (atlasSt && this.atlas) {
        atlasSt.textContent = this.atlas.city_loaded
          ? `City/District MMDB Active · ${this.atlas.attribution}`
          : 'Country Centroid Fallback (click below to enable City/District precision)';
      }
      const homeLabelIn = document.getElementById('globe-home-label');
      const homeLatIn = document.getElementById('globe-home-lat');
      const homeLonIn = document.getElementById('globe-home-lon');
      if (homeLabelIn && document.activeElement !== homeLabelIn) homeLabelIn.value = this.home.label || 'Local Node';
      if (homeLatIn && document.activeElement !== homeLatIn) homeLatIn.value = String(this.home.lat ?? 40.71);
      if (homeLonIn && document.activeElement !== homeLonIn) homeLonIn.value = String(this.home.lon ?? -74.01);

      const presetsEl = document.getElementById('globe-home-presets');
      if (presetsEl && presetsEl.childElementCount === 0) {
        for (const p of HOME_PRESETS) {
          const b = document.createElement('button');
          b.type = 'button';
          b.className = 'chip';
          b.textContent = p.label;
          b.onclick = () => this.saveHome(p.lat, p.lon, p.label);
          presetsEl.appendChild(b);
        }
      }

      this._renderLeaderboard();
    }
  }

  window.MonarrGlobe = new SwarmGlobeApp();
})();
