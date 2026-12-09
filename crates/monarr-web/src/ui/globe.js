// Monarr Swarm Globe — Zero-IP WebGL2 Cartography + Equal Earth 2D + History Time-Lapse Engine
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

  const GEO_CONTINENTS = [
    ['NORTH AMERICA', 46, -101],
    ['SOUTH AMERICA', -15, -59],
    ['EUROPE', 51, 15],
    ['AFRICA', 7, 21],
    ['ASIA', 44, 92],
    ['OCEANIA', -25, 136],
  ];

  // Natural Earth 110m countries: [name, iso2, labelLat, labelLon, tier (1=major, 2=regional, 3=detail)]
  const GEO_COUNTRIES = [["Argentina","AR",-33.5,-64.17,1],["Australia","AU",-24.13,134.05,1],["Brazil","BR",-12.1,-49.56,1],["Canada","CA",60.32,-101.91,1],["Chile","CL",-38.15,-72.32,1],["China","CN",32.5,106.34,1],["Colombia","CO",3.37,-73.17,1],["Egypt","EG",26.19,29.45,1],["Ethiopia","ET",8.03,39.09,1],["Finland","FI",63.25,27.28,1],["France","FR",46.7,2.55,1],["Germany","DE",50.96,9.68,1],["India","IN",22.69,79.36,1],["Indonesia","ID",-0.95,101.89,1],["Italy","IT",44.73,11.08,1],["Japan","JP",36.14,138.44,1],["Kenya","KE",0.55,37.91,1],["Mexico","MX",23.92,-102.29,1],["Netherlands","NL",52.42,5.61,1],["New Zealand","NZ",-39.76,172.79,1],["Nigeria","NG",9.44,7.5,1],["Norway","NO",61.36,9.68,1],["Peru","PE",-12.98,-72.9,1],["Poland","PL",51.99,19.49,1],["Russia","RU",58.25,44.69,1],["Saudi Arabia","SA",23.81,44.7,1],["South Africa","ZA",-29.71,23.67,1],["South Korea","KR",36.38,128.13,1],["Spain","ES",40.09,-3.46,1],["Sweden","SE",65.86,19.02,1],["Thailand","TH",15.46,101.07,1],["Turkey","TR",39.35,34.51,1],["Ukraine","UA",49.72,32.14,1],["United Kingdom","GB",54.4,-2.12,1],["United States","US",39.54,-97.48,1],["Vietnam","VN",21.72,105.39,1],["Afghanistan","AF",34.16,66.5,2],["Algeria","DZ",27.4,2.81,2],["Angola","AO",-12.18,17.98,2],["Austria","AT",47.52,14.13,2],["Bahamas","BS",26.4,-77.15,2],["Bangladesh","BD",24.21,89.68,2],["Belarus","BY",53.82,28.42,2],["Belgium","BE",50.79,4.8,2],["Bolivia","BO",-16.67,-64.59,2],["Botswana","BW",-22.1,24.18,2],["Bulgaria","BG",42.51,25.16,2],["Burkina Faso","BF",12.67,-1.36,2],["Cambodia","KH",12.65,104.5,2],["Cameroon","CM",4.59,12.47,2],["Central African Rep.","CF",6.99,20.91,2],["Chad","TD",15.14,18.65,2],["Congo","CG",0.14,15.9,2],["Cuba","CU",21.33,-77.98,2],["DR Congo","CD",-1.86,23.46,2],["Denmark","DK",55.97,9.02,2],["Ecuador","EC",-1.26,-78.19,2],["Eq. Guinea","GQ",2.33,8.99,2],["Eritrea","ER",15.79,38.29,2],["Gabon","GA",-0.44,11.84,2],["Ghana","GH",7.72,-1.04,2],["Greece","GR",39.49,21.73,2],["Greenland","GL",74.32,-39.34,2],["Guatemala","GT",14.98,-90.5,2],["Guinea","GN",10.62,-10.02,2],["Guyana","GY",5.12,-58.94,2],["Iceland","IS",64.78,-18.67,2],["Iran","IR",32.17,54.93,2],["Iraq","IQ",33.09,43.26,2],["Ireland","IE",53.08,-7.8,2],["Israel","IL",30.91,34.85,2],["Ivory Coast","CI",7.49,-5.57,2],["Jamaica","JM",18.14,-77.32,2],["Jordan","JO",30.81,36.38,2],["Kazakhstan","KZ",49.05,68.69,2],["Kyrgyzstan","KG",41.67,74.53,2],["Laos","LA",19.43,102.53,2],["Liberia","LR",6.45,-9.46,2],["Libya","LY",26.64,18.01,2],["Madagascar","MG",-18.63,46.7,2],["Malaysia","MY",2.53,113.84,2],["Mali","ML",18.69,-2.04,2],["Mauritania","MR",19.59,-9.74,2],["Mongolia","MN",46.0,104.15,2],["Morocco","MA",31.65,-7.19,2],["Mozambique","MZ",-13.94,37.84,2],["Myanmar","MM",21.57,95.8,2],["Namibia","NA",-20.58,17.11,2],["Nepal","NP",28.3,83.64,2],["New Caledonia","NC",-21.06,165.08,2],["Niger","NE",17.45,9.5,2],["North Korea","KP",39.89,126.44,2],["Oman","OM",22.12,57.34,2],["Pakistan","PK",29.33,68.55,2],["Panama","PA",8.72,-80.35,2],["Papua New Guinea","PG",-5.7,143.91,2],["Paraguay","PY",-21.67,-60.15,2],["Philippines","PH",11.2,122.47,2],["Portugal","PT",39.61,-8.27,2],["Romania","RO",45.73,24.97,2],["Rwanda","RW",-1.9,30.1,2],["Senegal","SN",15.14,-14.78,2],["Sierra Leone","SL",8.62,-11.76,2],["Solomon Is.","SB",-8.03,159.17,2],["South Sudan","SS",7.23,30.39,2],["Sri Lanka","LK",7.58,80.7,2],["Sudan","SD",16.33,29.26,2],["Suriname","SR",4.14,-55.91,2],["Switzerland","CH",46.72,7.46,2],["Syria","SY",35.01,38.28,2],["Taiwan","TW",23.65,120.87,2],["Tajikistan","TJ",38.2,72.59,2],["Tanzania","TZ",-6.05,34.96,2],["Tunisia","TN",33.69,9.01,2],["Turkmenistan","TM",39.86,58.68,2],["Uganda","UG",1.97,32.95,2],["United Arab Emirates","AE",23.47,54.55,2],["Uruguay","UY",-32.96,-55.97,2],["Uzbekistan","UZ",41.69,64.01,2],["Vanuatu","VU",-15.37,166.91,2],["Venezuela","VE",7.18,-64.6,2],["Yemen","YE",15.33,45.87,2],["Zambia","ZM",-14.66,26.4,2],["Zimbabwe","ZW",-18.91,29.93,2],["eSwatini","SZ",-26.53,31.47,2],["Albania","AL",40.65,20.11,3],["Armenia","AM",40.46,44.8,3],["Azerbaijan","AZ",40.4,47.21,3],["Belize","BZ",17.2,-88.71,3],["Benin","BJ",10.32,2.35,3],["Bhutan","BT",27.54,90.04,3],["Bosnia & Herz.","BA",44.09,18.07,3],["Brunei","BN",4.45,114.55,3],["Burundi","BI",-3.33,29.92,3],["Costa Rica","CR",10.07,-84.08,3],["Croatia","HR",45.81,16.37,3],["Cyprus","CY",34.91,33.08,3],["Czechia","CZ",49.88,15.38,3],["Djibouti","DJ",11.98,42.5,3],["Dominican Rep.","DO",19.1,-70.65,3],["El Salvador","SV",13.69,-88.89,3],["Estonia","EE",58.72,25.87,3],["Falkland Is.","FK",-51.61,-58.74,3],["Fiji","FJ",-17.83,177.98,3],["Gambia","GM",13.64,-15.0,3],["Georgia","GE",41.87,43.74,3],["Guinea-Bissau","GW",12.16,-14.52,3],["Haiti","HT",19.26,-72.22,3],["Honduras","HN",14.79,-86.89,3],["Hungary","HU",47.09,19.45,3],["Kosovo","XK",42.59,20.86,3],["Kuwait","KW",29.41,47.31,3],["Latvia","LV",57.07,25.46,3],["Lebanon","LB",34.13,35.99,3],["Lesotho","LS",-29.48,28.25,3],["Lithuania","LT",55.1,24.09,3],["Luxembourg","LU",49.73,6.08,3],["Malawi","MW",-13.39,33.61,3],["Moldova","MD",47.43,28.49,3],["Montenegro","ME",42.8,19.14,3],["Nicaragua","NI",12.67,-85.07,3],["North Macedonia","MK",41.56,21.56,3],["Palestine","PS",32.05,35.29,3],["Puerto Rico","PR",18.23,-66.48,3],["Qatar","QA",25.24,51.14,3],["Serbia","RS",44.19,20.79,3],["Slovakia","SK",48.73,19.05,3],["Slovenia","SI",46.06,14.92,3],["Somalia","SO",3.57,45.19,3],["Timor-Leste","TL",-8.8,125.85,3],["Togo","TG",8.81,1.06,3],["Trinidad and Tobago","TT",11.0,-60.92,3],["W. Sahara","EH",23.97,-12.63,3]];

  const OFFLINE_CITIES = [
    ['New York, NY, US', 40.71, -74.01], ['Los Angeles, CA, US', 34.05, -118.24],
    ['Chicago, IL, US', 41.88, -87.63], ['Houston, TX, US', 29.76, -95.37],
    ['Phoenix, AZ, US', 33.45, -112.07], ['Philadelphia, PA, US', 39.95, -75.17],
    ['San Antonio, TX, US', 29.42, -98.49], ['San Diego, CA, US', 32.72, -117.16],
    ['Dallas, TX, US', 32.78, -96.80], ['Austin, TX, US', 30.27, -97.74],
    ['San Jose, CA, US', 37.34, -121.89], ['San Francisco, CA, US', 37.77, -122.42],
    ['Seattle, WA, US', 47.61, -122.33], ['Denver, CO, US', 39.74, -104.99],
    ['Washington, DC, US', 38.91, -77.04], ['Boston, MA, US', 42.36, -71.06],
    ['Atlanta, GA, US', 33.75, -84.39], ['Miami, FL, US', 25.76, -80.19],
    ['Orlando, FL, US', 28.54, -81.38], ['Tampa, FL, US', 27.95, -82.46],
    ['Charlotte, NC, US', 35.23, -80.84], ['Raleigh, NC, US', 35.78, -78.64],
    ['Nashville, TN, US', 36.16, -86.78], ['Detroit, MI, US', 42.33, -83.05],
    ['Minneapolis, MN, US', 44.98, -93.27], ['Portland, OR, US', 45.52, -122.68],
    ['Las Vegas, NV, US', 36.17, -115.14], ['Salt Lake City, UT, US', 40.76, -111.89],
    ['Kansas City, MO, US', 39.10, -94.58], ['St. Louis, MO, US', 38.63, -90.20],
    ['Pittsburgh, PA, US', 40.44, -80.00], ['Columbus, OH, US', 39.96, -83.00],
    ['Cleveland, OH, US', 41.50, -81.69], ['Indianapolis, IN, US', 39.77, -86.16],
    ['New Orleans, LA, US', 29.95, -90.07], ['Honolulu, HI, US', 21.31, -157.86],
    ['Anchorage, AK, US', 61.22, -149.90],
    ['Toronto, ON, CA', 43.65, -79.38], ['Montreal, QC, CA', 45.50, -73.57],
    ['Vancouver, BC, CA', 49.28, -123.12], ['Calgary, AB, CA', 51.04, -114.07],
    ['Ottawa, ON, CA', 45.42, -75.70], ['Edmonton, AB, CA', 53.55, -113.49],
    ['Mexico City, MX', 19.43, -99.13], ['Guadalajara, MX', 20.66, -103.35],
    ['Monterrey, MX', 25.69, -100.32], ['Sao Paulo, BR', -23.55, -46.63],
    ['Rio de Janeiro, BR', -22.91, -43.17], ['Buenos Aires, AR', -34.60, -58.38],
    ['Santiago, CL', -33.45, -70.67], ['Bogota, CO', 4.71, -74.07],
    ['Lima, PE', -12.05, -77.04],
    ['London, GB', 51.51, -0.13], ['Manchester, GB', 53.48, -2.24],
    ['Edinburgh, GB', 55.95, -3.19], ['Dublin, IE', 53.35, -6.26],
    ['Amsterdam, NL', 52.37, 4.90], ['Rotterdam, NL', 51.92, 4.48],
    ['Brussels, BE', 50.85, 4.35], ['Paris, FR', 48.86, 2.35],
    ['Lyon, FR', 45.76, 4.84], ['Marseille, FR', 43.30, 5.37],
    ['Frankfurt, DE', 50.11, 8.68], ['Berlin, DE', 52.52, 13.40],
    ['Munich, DE', 48.14, 11.58], ['Hamburg, DE', 53.55, 9.99],
    ['Zurich, CH', 47.37, 8.54], ['Geneva, CH', 46.20, 6.14],
    ['Vienna, AT', 48.21, 16.37], ['Madrid, ES', 40.42, -3.70],
    ['Barcelona, ES', 41.39, 2.17], ['Lisbon, PT', 38.72, -9.14],
    ['Rome, IT', 41.90, 12.50], ['Milan, IT', 45.46, 9.19],
    ['Stockholm, SE', 59.33, 18.07], ['Oslo, NO', 59.91, 10.75],
    ['Copenhagen, DK', 55.68, 12.57], ['Helsinki, FI', 60.17, 24.94],
    ['Warsaw, PL', 52.23, 21.01], ['Prague, CZ', 50.08, 14.44],
    ['Bucharest, RO', 44.43, 26.10], ['Athens, GR', 37.98, 23.73],
    ['Istanbul, TR', 41.01, 28.98], ['Kyiv, UA', 50.45, 30.52],
    ['Moscow, RU', 55.76, 37.62], ['Cairo, EG', 30.04, 31.24],
    ['Johannesburg, ZA', -26.20, 28.05], ['Cape Town, ZA', -33.92, 18.42],
    ['Lagos, NG', 6.52, 3.38], ['Nairobi, KE', -1.29, 36.82],
    ['Dubai, AE', 25.20, 55.27], ['Tel Aviv, IL', 32.09, 34.78],
    ['Riyadh, SA', 24.71, 46.68], ['Mumbai, IN', 19.08, 72.88],
    ['New Delhi, IN', 28.61, 77.21], ['Bengaluru, IN', 12.97, 77.59],
    ['Singapore, SG', 1.35, 103.82], ['Bangkok, TH', 13.76, 100.50],
    ['Jakarta, ID', -6.21, 106.85], ['Manila, PH', 14.60, 120.98],
    ['Kuala Lumpur, MY', 3.14, 101.69], ['Ho Chi Minh City, VN', 10.82, 106.63],
    ['Hong Kong, HK', 22.32, 114.17], ['Taipei, TW', 25.03, 121.57],
    ['Shanghai, CN', 31.23, 121.47], ['Beijing, CN', 39.90, 116.41],
    ['Seoul, KR', 37.57, 126.98], ['Tokyo, JP', 35.68, 139.77],
    ['Osaka, JP', 34.69, 135.50], ['Sydney, AU', -33.87, 151.21],
    ['Melbourne, AU', -37.81, 144.96], ['Brisbane, AU', -27.47, 153.03],
    ['Perth, AU', -31.95, 115.86], ['Auckland, NZ', -36.85, 174.76],
  ];

  // ---- Pure Geodesy & Quaternion Math ----
  const GlobeMath = {
    clamp(v, lo, hi) {
      return v < lo ? lo : v > hi ? hi : v;
    },
    wrapLon(lonDeg) {
      return ((((lonDeg + 180) % 360) + 360) % 360) - 180;
    },
    shortestLonDelta(fromDeg, toDeg) {
      let d = ((toDeg - fromDeg + 540) % 360) - 180;
      return d < -180 ? d + 360 : d;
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
    quatForTarget(latDeg, lonDeg) {
      // North-up camera orientation: brings (latDeg, lonDeg) to +Z with North (+Y) upright.
      const qYaw = this.quatAxisAngle(0, 1, 0, -(lonDeg + 90) * DEG);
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
      return this.clamp(0.035 + 0.30 * Math.pow(theta / Math.PI, 0.78), 0.035, 0.36);
    },
    slerpArcPoint(u0, u1, t, altScale, binormalOffset) {
      const d = this.clamp(this.dot(u0, u1), -1, 1);
      let dir;
      if (d > 0.99995) {
        dir = this.norm([
          u0[0] + (u1[0] - u0[0]) * t,
          u0[1] + (u1[1] - u0[1]) * t,
          u0[2] + (u1[2] - u0[2]) * t,
        ]);
      } else if (d < -0.9995) {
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
      const r = 1.005 + altScale * lift;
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
      const ms = epochMs || Date.now();
      const d = new Date(ms);
      const start = Date.UTC(d.getUTCFullYear(), 0, 1);
      const doy = (ms - start) / 86400000;
      const decl = -23.44 * Math.cos(((360 / 365) * (doy + 10)) * DEG);
      const utcHrs = d.getUTCHours() + d.getUTCMinutes() / 60 + d.getUTCSeconds() / 3600;
      const subLon = (12 - utcHrs) * 15;
      return this.latLonToVec(decl, subLon);
    },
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
      if (!rateBps || rateBps <= 0) return 0.14;
      const s = Math.log10(1 + rateBps / 1024) / Math.log10(1 + 100000);
      return this.clamp(s, 0.16, 1.0);
    },
    greatCircleKm(lat1, lon1, lat2, lon2) {
      const p1 = lat1 * DEG;
      const p2 = lat2 * DEG;
      const dp = p2 - p1;
      const dl = (lon2 - lon1) * DEG;
      const sp = Math.sin(dp * 0.5);
      const sl = Math.sin(dl * 0.5);
      const a = sp * sp + Math.cos(p1) * Math.cos(p2) * sl * sl;
      return 12742.0 * Math.asin(Math.min(1.0, Math.sqrt(Math.max(0.0, a))));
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

  function themePalette() {
    const light = document.documentElement.dataset.theme === 'light';
    return {
      light,
      bg: light ? [0.89, 0.92, 0.96] : [0.025, 0.037, 0.062],
      oceanDay: light ? [0.74, 0.83, 0.92] : [0.043, 0.094, 0.165],
      oceanNight: light ? [0.62, 0.72, 0.84] : [0.022, 0.048, 0.088],
      landDay: light ? [0.94, 0.96, 0.99] : [0.165, 0.248, 0.365],
      landNight: light ? [0.82, 0.87, 0.93] : [0.105, 0.160, 0.242],
      coastCol: light ? [0.32, 0.44, 0.58] : [0.38, 0.62, 0.86],
      borderCol: light ? [0.56, 0.65, 0.76] : [0.30, 0.45, 0.63],
      graticule: light ? [0.46, 0.56, 0.70, 0.22] : [0.22, 0.34, 0.48, 0.22],
      rim: light ? [0.08, 0.52, 0.82] : [0.22, 0.74, 0.97],
      subseaCol: light ? [0.05, 0.44, 0.58, 0.34] : [0.10, 0.56, 0.68, 0.36],
      overlandCol: light ? [0.38, 0.46, 0.56, 0.26] : [0.42, 0.54, 0.70, 0.26],
      subseaHex2d: light ? 'rgba(14, 116, 144, 0.36)' : 'rgba(34, 180, 210, 0.34)',
      overlandHex2d: light ? 'rgba(100, 116, 139, 0.28)' : 'rgba(125, 155, 195, 0.26)',
      satBeamRgb: light ? [0.02, 0.58, 0.85] : [0.45, 0.88, 1.0],
      satBeamHex2d: light ? '#0284c7' : '#7dd3fc',
      satDotRgb: light ? [0.06, 0.24, 0.44] : [0.82, 0.94, 1.0],
      satActiveRgb: light ? [0.01, 0.48, 0.78] : [0.95, 0.99, 1.0],
      inbound: light ? '#0284c7' : '#38bdf8',
      outbound: light ? '#d97706' : '#f59e0b',
      both: light ? '#7c3aed' : '#a78bfa',
      choked: light ? '#64748b' : '#64748b',
      ban: '#ef4444',
      have: light ? '#0d9488' : '#2dd4bf',
      home: light ? '#0f172a' : '#ffffff',
      inboundRgb: light ? [0.01, 0.52, 0.78] : [0.22, 0.74, 0.97],
      outboundRgb: light ? [0.85, 0.47, 0.02] : [0.96, 0.62, 0.04],
      bothRgb: light ? [0.49, 0.23, 0.93] : [0.65, 0.55, 0.98],
      chokedRgb: [0.42, 0.50, 0.61],
      homeRgb: light ? [0.06, 0.09, 0.16] : [1.0, 1.0, 1.0],
      haveRgb: light ? [0.05, 0.58, 0.53] : [0.18, 0.83, 0.75],
      banRgb: [0.94, 0.27, 0.27],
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

  // Parse MWBD binary country & state borders asset
  function parseWorldBorders(buf) {
    const dv = new DataView(buf);
    if (buf.byteLength < 8) return { intlLines: [], stateLines: [] };
    const magic = String.fromCharCode(dv.getUint8(0), dv.getUint8(1), dv.getUint8(2), dv.getUint8(3));
    if (magic !== 'MWBD') return { intlLines: [], stateLines: [] };
    let off = 4;
    const readGroup = () => {
      if (off + 2 > buf.byteLength) return [];
      const count = dv.getUint16(off, true);
      off += 2;
      const out = [];
      for (let r = 0; r < count && off + 2 <= buf.byteLength; r++) {
        const ptCount = dv.getUint16(off, true);
        off += 2;
        const pts = [];
        for (let i = 0; i < ptCount && off + 4 <= buf.byteLength; i++) {
          const lon = dv.getInt16(off, true) / 100;
          const lat = dv.getInt16(off + 2, true) / 100;
          off += 4;
          pts.push([lat, lon]);
        }
        if (pts.length >= 2) out.push(pts);
      }
      return out;
    };
    const intlLines = readGroup();
    const stateLines = readGroup();
    return { intlLines, stateLines };
  }

  // Parse MWFB v1 global undersea + overland fiber topology binary asset
  function parseWorldFiber(buf) {
    const dv = new DataView(buf);
    if (buf.byteLength < 12) return null;
    const magic = String.fromCharCode(dv.getUint8(0), dv.getUint8(1), dv.getUint8(2), dv.getUint8(3));
    if (magic !== 'MWFB') return null;
    const version = dv.getUint16(4, true);
    if (version !== 1) return null;
    const nodeCount = dv.getUint16(6, true);
    const edgeCount = dv.getUint16(8, true);
    const nameCount = dv.getUint16(10, true);
    let off = 12;
    const dec = typeof TextDecoder === 'function' ? new TextDecoder('utf-8') : null;
    const readStr = (len) => {
      if (len === 0) return '';
      const slice = new Uint8Array(buf, off, len);
      off += len;
      if (dec) return dec.decode(slice);
      let s = '';
      for (let i = 0; i < slice.length; i++) s += String.fromCharCode(slice[i]);
      return s;
    };

    const cableNames = [];
    for (let i = 0; i < nameCount && off < buf.byteLength; i++) {
      const len = dv.getUint8(off++);
      cableNames.push(readStr(len));
    }

    const nodes = [];
    for (let i = 0; i < nodeCount && off + 6 <= buf.byteLength; i++) {
      const lon = dv.getInt16(off, true) / 100;
      const lat = dv.getInt16(off + 2, true) / 100;
      const kind = dv.getUint8(off + 4);
      const nlen = dv.getUint8(off + 5);
      off += 6;
      const name = readStr(nlen);
      nodes.push({ lat, lon, kind, name, vec: GlobeMath.latLonToVec(lat, lon) });
    }

    const edges = [];
    const adj = Array.from({ length: nodes.length }, () => []);
    for (let i = 0; i < edgeCount && off + 11 <= buf.byteLength; i++) {
      const u = dv.getUint16(off, true);
      const v = dv.getUint16(off + 2, true);
      const kind = dv.getUint8(off + 4);
      const nameIdx = dv.getUint16(off + 5, true);
      const distKm = dv.getUint16(off + 7, true);
      const ptCount = dv.getUint16(off + 9, true);
      off += 11;
      const pts = [];
      if (u < nodes.length) pts.push([nodes[u].lat, nodes[u].lon]);
      for (let k = 0; k < ptCount && off + 4 <= buf.byteLength; k++) {
        const lon = dv.getInt16(off, true) / 100;
        const lat = dv.getInt16(off + 2, true) / 100;
        off += 4;
        pts.push([lat, lon]);
      }
      if (v < nodes.length) pts.push([nodes[v].lat, nodes[v].lon]);
      const eIdx = edges.length;
      const cableName = cableNames[nameIdx] || '';
      edges.push({ u, v, kind, name: cableName, distKm, pts });
      if (u < nodes.length && v < nodes.length && u !== v) {
        const w = distKm * (kind === 0 ? 1.0 : 1.06);
        adj[u].push({ to: v, edgeIdx: eIdx, weight: w });
        adj[v].push({ to: u, edgeIdx: eIdx, weight: w });
      }
    }
    return { nodes, edges, cableNames, adj };
  }

  // ---- Starlink LEO Orbital Constellation Helper ----
  const StarlinkShell = {
    ORBIT_R: 1.105,
    INCLINATION: 53.2 * DEG,
    isStarlinkNetwork(label) {
      return /\bAS14593\b|\bstarlink\b|\bspacex\b/i.test(label || '');
    },
    computeSatellites(nowSec) {
      const planes = 6;
      const perPlane = 6;
      const inc = this.INCLINATION;
      const sinI = Math.sin(inc);
      const cosI = Math.cos(inc);
      const r = this.ORBIT_R;
      const sats = [];
      const phaseSpin = (nowSec || 0) * 0.022;
      for (let p = 0; p < planes; p++) {
        const raan = (p * Math.PI) / 3;
        const cosO = Math.cos(raan);
        const sinO = Math.sin(raan);
        for (let s = 0; s < perPlane; s++) {
          const u = (s * 2 * Math.PI) / perPlane + p * (Math.PI / 6) + phaseSpin;
          const x0 = Math.cos(u);
          const su = Math.sin(u);
          const y0 = su * sinI;
          const z0 = su * cosI;
          const ux = x0 * cosO - z0 * sinO;
          const uy = y0;
          const uz = x0 * sinO + z0 * cosO;
          const ll = GlobeMath.vecToLatLon(ux, uy, uz);
          sats.push({
            id: `SL-${p + 1}.${s + 1}`,
            unitVec: [ux, uy, uz],
            vec: [ux * r, uy * r, uz * r],
            lat: ll.lat,
            lon: ll.lon,
            synth: false,
          });
        }
      }
      return sats;
    },
    pickOverheadSatellite(sats, targetUnitVec) {
      let best = null;
      let bestDot = -1;
      if (sats && sats.length > 0) {
        for (let i = 0; i < sats.length; i++) {
          const d = GlobeMath.dot(sats[i].unitVec, targetUnitVec);
          if (d > bestDot) {
            bestDot = d;
            best = sats[i];
          }
        }
      }
      if (best && bestDot > 0.90) return best;
      const u = GlobeMath.norm(targetUnitVec);
      const ll = GlobeMath.vecToLatLon(u[0], u[1], u[2]);
      return {
        id: 'SL-ZENITH',
        unitVec: u,
        vec: [u[0] * this.ORBIT_R, u[1] * this.ORBIT_R, u[2] * this.ORBIT_R],
        lat: ll.lat,
        lon: ll.lon,
        synth: true,
      };
    },
  };

  // ---- Shortest-Path Global Fiber Router (Single-Source Dijkstra from Home) ----
  class FiberRouter {
    constructor(fiber) {
      this.fiber = fiber;
      this.ready = Boolean(fiber && fiber.nodes && fiber.nodes.length > 0);
      this.homeKey = '';
      this.homeLat = 0;
      this.homeLon = 0;
      const n = this.ready ? fiber.nodes.length : 0;
      this.distToNode = new Float64Array(n);
      this.prevNode = new Int32Array(n);
      this.prevEdge = new Int32Array(n);
      this.routeCache = new Map();
    }

    _nearestNodes(lat, lon, maxCount = 6, maxKm = 1800) {
      const nodes = this.fiber.nodes;
      const within = [];
      for (let i = 0; i < nodes.length; i++) {
        const n = nodes[i];
        if (Math.abs(n.lat - lat) > maxKm / 90) continue;
        const d = GlobeMath.greatCircleKm(lat, lon, n.lat, n.lon);
        if (d <= maxKm) within.push({ idx: i, distKm: d });
      }
      if (within.length > 0) {
        within.sort((a, b) => a.distKm - b.distKm);
        return within.slice(0, maxCount);
      }
      const fallback = [];
      for (let i = 0; i < nodes.length; i++) {
        const n = nodes[i];
        fallback.push({ idx: i, distKm: GlobeMath.greatCircleKm(lat, lon, n.lat, n.lon) });
      }
      fallback.sort((a, b) => a.distKm - b.distKm);
      return fallback.slice(0, Math.min(3, maxCount));
    }

    setHome(lat, lon) {
      if (!this.ready) return;
      const key = `${lat.toFixed(2)},${lon.toFixed(2)}`;
      if (key === this.homeKey) return;
      this.homeKey = key;
      this.homeLat = lat;
      this.homeLon = lon;
      this.routeCache.clear();

      const adj = this.fiber.adj;
      const dist = this.distToNode;
      const prevN = this.prevNode;
      const prevE = this.prevEdge;
      dist.fill(Infinity);
      prevN.fill(-1);
      prevE.fill(-1);

      const heap = [];
      const push = (w, node) => {
        heap.push([w, node]);
        let i = heap.length - 1;
        while (i > 0) {
          const p = (i - 1) >> 1;
          if (heap[p][0] <= heap[i][0]) break;
          const tmp = heap[p];
          heap[p] = heap[i];
          heap[i] = tmp;
          i = p;
        }
      };
      const pop = () => {
        const top = heap[0];
        const last = heap.pop();
        if (heap.length > 0) {
          heap[0] = last;
          let i = 0;
          const len = heap.length;
          while (true) {
            let s = i;
            const l = i * 2 + 1;
            const r = l + 1;
            if (l < len && heap[l][0] < heap[s][0]) s = l;
            if (r < len && heap[r][0] < heap[s][0]) s = r;
            if (s === i) break;
            const tmp = heap[i];
            heap[i] = heap[s];
            heap[s] = tmp;
            i = s;
          }
        }
        return top;
      };

      const seeds = this._nearestNodes(lat, lon, 6, 1800);
      for (const s of seeds) {
        const w0 = s.distKm * 1.35;
        if (w0 < dist[s.idx]) {
          dist[s.idx] = w0;
          push(w0, s.idx);
        }
      }

      while (heap.length > 0) {
        const [d, cur] = pop();
        if (d > dist[cur]) continue;
        const nbrs = adj[cur];
        for (let i = 0; i < nbrs.length; i++) {
          const nb = nbrs[i];
          const nd = d + nb.weight;
          if (nd < dist[nb.to]) {
            dist[nb.to] = nd;
            prevN[nb.to] = cur;
            prevE[nb.to] = nb.edgeIdx;
            push(nd, nb.to);
          }
        }
      }
    }

    _densify3D(ptsLatLon, r = 1.0045) {
      const pts3D = [];
      const cumLen = [];
      let totalLen = 0;
      const pushPt = (v) => {
        const p = [v[0] * r, v[1] * r, v[2] * r];
        if (pts3D.length > 0) {
          const prev = pts3D[pts3D.length - 1];
          const seg = Math.hypot(p[0] - prev[0], p[1] - prev[1], p[2] - prev[2]);
          if (seg < 1e-5) return;
          totalLen += seg;
        }
        pts3D.push(p);
        cumLen.push(totalLen);
      };

      for (let i = 0; i < ptsLatLon.length; i++) {
        const v1 = GlobeMath.latLonToVec(ptsLatLon[i][0], ptsLatLon[i][1]);
        if (i === 0) {
          pushPt(v1);
          continue;
        }
        const v0 = GlobeMath.latLonToVec(ptsLatLon[i - 1][0], ptsLatLon[i - 1][1]);
        const dot = GlobeMath.clamp(GlobeMath.dot(v0, v1), -1, 1);
        const theta = Math.acos(dot);
        const steps = Math.max(1, Math.ceil(theta / (1.5 * DEG)));
        if (steps === 1) {
          pushPt(v1);
        } else {
          const sinT = Math.sin(theta) || 1;
          for (let s = 1; s <= steps; s++) {
            const t = s / steps;
            const w0 = Math.sin((1 - t) * theta) / sinT;
            const w1 = Math.sin(t * theta) / sinT;
            pushPt([
              v0[0] * w0 + v1[0] * w1,
              v0[1] * w0 + v1[1] * w1,
              v0[2] * w0 + v1[2] * w1,
            ]);
          }
        }
      }
      return { pts3D, cumLen: new Float32Array(cumLen), totalLen };
    }

    _directRoute(peerLat, peerLon, directKm) {
      const ptsLatLon = [[this.homeLat, this.homeLon], [peerLat, peerLon]];
      const geom = this._densify3D(ptsLatLon, 1.0045);
      return {
        ptsLatLon,
        pts3D: geom.pts3D,
        cumLen: geom.cumLen,
        totalLen: geom.totalLen,
        totalKm: Math.round(directKm),
        subseaKm: 0,
        overlandKm: Math.round(directKm),
        cables: [],
        landings: [],
        junctionVecs: [],
      };
    }

    routeTo(peerLat, peerLon, cacheKey) {
      if (!this.ready) return null;
      const cKey = cacheKey || `${peerLat.toFixed(2)},${peerLon.toFixed(2)}`;
      const cached = this.routeCache.get(cKey);
      if (cached) return cached;

      const directKm = GlobeMath.greatCircleKm(this.homeLat, this.homeLon, peerLat, peerLon);
      let route = null;
      if (directKm < 160) {
        route = this._directRoute(peerLat, peerLon, directKm);
      } else {
        const ends = this._nearestNodes(peerLat, peerLon, 6, 1800);
        let bestIdx = -1;
        let bestCost = Infinity;
        for (const e of ends) {
          const d = this.distToNode[e.idx];
          if (!Number.isFinite(d)) continue;
          const tot = d + e.distKm * 1.35;
          if (tot < bestCost) {
            bestCost = tot;
            bestIdx = e.idx;
          }
        }
        if (bestIdx < 0 || bestCost > Math.max(4500, directKm * 3.2)) {
          route = this._directRoute(peerLat, peerLon, directKm);
        } else {
          const edgeSeq = [];
          let cur = bestIdx;
          while (this.prevEdge[cur] !== -1) {
            edgeSeq.push({ edgeIdx: this.prevEdge[cur], toNode: cur, fromNode: this.prevNode[cur] });
            cur = this.prevNode[cur];
          }
          edgeSeq.reverse();

          const nodes = this.fiber.nodes;
          const edges = this.fiber.edges;
          const startNode = cur;
          const firstMileKm = GlobeMath.greatCircleKm(this.homeLat, this.homeLon, nodes[startNode].lat, nodes[startNode].lon);
          const lastMileKm = GlobeMath.greatCircleKm(nodes[bestIdx].lat, nodes[bestIdx].lon, peerLat, peerLon);
          let subseaKm = 0;
          let overlandKm = firstMileKm + lastMileKm;
          const cables = [];
          const cableSet = new Set();
          const landings = [];
          const landingSet = new Set();
          const junctionVecs = [];

          const ptsLatLon = [[this.homeLat, this.homeLon]];
          const pushLatLon = (pt) => {
            const last = ptsLatLon[ptsLatLon.length - 1];
            if (!last || Math.abs(last[0] - pt[0]) > 1e-4 || Math.abs(last[1] - pt[1]) > 1e-4) {
              ptsLatLon.push(pt);
            }
          };

          if (edgeSeq.length === 0) {
            pushLatLon([nodes[startNode].lat, nodes[startNode].lon]);
          } else {
            for (const step of edgeSeq) {
              const e = edges[step.edgeIdx];
              const forward = e.u === step.fromNode;
              const ePts = e.pts;
              if (forward) {
                for (let k = 0; k < ePts.length; k++) pushLatLon(ePts[k]);
              } else {
                for (let k = ePts.length - 1; k >= 0; k--) pushLatLon(ePts[k]);
              }
              if (e.kind === 0) {
                subseaKm += e.distKm;
                if (e.name && !cableSet.has(e.name)) {
                  cableSet.add(e.name);
                  cables.push(e.name);
                }
                for (const nid of [step.fromNode, step.toNode]) {
                  const nd = nodes[nid];
                  if (nd && nd.kind === 0) {
                    const jKey = `${nd.lat.toFixed(2)},${nd.lon.toFixed(2)}`;
                    if (!landingSet.has(jKey)) {
                      landingSet.add(jKey);
                      if (nd.name) landings.push(nd.name);
                      junctionVecs.push(nd.vec);
                    }
                  }
                }
              } else {
                overlandKm += e.distKm;
              }
            }
          }
          pushLatLon([peerLat, peerLon]);

          const geom = this._densify3D(ptsLatLon, 1.0045);
          route = {
            ptsLatLon,
            pts3D: geom.pts3D,
            cumLen: geom.cumLen,
            totalLen: geom.totalLen,
            totalKm: Math.round(subseaKm + overlandKm),
            subseaKm: Math.round(subseaKm),
            overlandKm: Math.round(overlandKm),
            cables,
            landings,
            junctionVecs,
          };
        }
      }

      if (this.routeCache.size >= 2048) this.routeCache.clear();
      this.routeCache.set(cKey, route);
      return route;
    }

    buildHybridPath(route, homeVec, peerVec, homeSat, peerSat) {
      const fPts = route.pts3D;
      const beamSegs3D = [];
      const fullPts3D = [];
      const fullPtsLatLon = [];
      const push3D = (pt) => {
        fullPts3D.push(pt);
      };

      const startGround = fPts.length >= 2 ? fPts[1] : fPts[0];
      const endGround = fPts.length >= 2 ? fPts[fPts.length - 2] : fPts[fPts.length - 1];
      const homeSurface = [homeVec[0] * 1.006, homeVec[1] * 1.006, homeVec[2] * 1.006];
      const peerSurface = [peerVec[0] * 1.006, peerVec[1] * 1.006, peerVec[2] * 1.006];

      let fibStartIdx = 0;
      let fibEndIdx = fPts.length - 1;

      if (homeSat) {
        push3D(homeSurface);
        push3D(homeSat.vec);
        beamSegs3D.push([homeSurface, homeSat.vec]);
        beamSegs3D.push([homeSat.vec, startGround]);
        fibStartIdx = fPts.length >= 2 ? 1 : 0;
        fullPtsLatLon.push([this.homeLat, this.homeLon], [homeSat.lat, homeSat.lon]);
      }

      const llStart = homeSat && route.ptsLatLon.length >= 2 ? 1 : 0;
      const llEnd = peerSat && route.ptsLatLon.length >= 2 ? route.ptsLatLon.length - 2 : route.ptsLatLon.length - 1;
      for (let i = llStart; i <= llEnd; i++) {
        fullPtsLatLon.push(route.ptsLatLon[i]);
      }

      if (peerSat && fPts.length >= 2) {
        fibEndIdx = fPts.length - 2;
      }

      const fiberPts3D = [];
      for (let i = fibStartIdx; i <= fibEndIdx; i++) {
        push3D(fPts[i]);
        fiberPts3D.push(fPts[i]);
      }

      if (peerSat) {
        push3D(peerSat.vec);
        push3D(peerSurface);
        beamSegs3D.push([endGround, peerSat.vec]);
        beamSegs3D.push([peerSat.vec, peerSurface]);
        fullPtsLatLon.push([peerSat.lat, peerSat.lon], route.ptsLatLon[route.ptsLatLon.length - 1]);
      }

      const cumLen = new Float32Array(fullPts3D.length);
      let totalLen = 0;
      for (let i = 1; i < fullPts3D.length; i++) {
        const a = fullPts3D[i - 1];
        const b = fullPts3D[i];
        totalLen += Math.hypot(b[0] - a[0], b[1] - a[1], b[2] - a[2]);
        cumLen[i] = totalLen;
      }
      return { fiberPts3D, beamSegs3D, fullPts3D, cumLen, totalLen, fullPtsLatLon };
    }

    samplePolyline3D(pts, cum, totalLen, frac, lateralOff = 0, clampToSurface = true) {
      if (!pts || pts.length === 0) return [0, 0, 0];
      if (pts.length === 1 || totalLen <= 1e-6) return pts[0];
      const target = GlobeMath.clamp(frac, 0, 1) * totalLen;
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
      const pos = GlobeMath.norm([px, py, pz]);
      if (clampToSurface) {
        const r = 1.0065;
        px = pos[0] * r;
        py = pos[1] * r;
        pz = pos[2] * r;
      }
      if (lateralOff !== 0) {
        const tan = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
        const latVec = GlobeMath.cross(pos, tan);
        const ll = Math.hypot(latVec[0], latVec[1], latVec[2]);
        if (ll > 1e-6) {
          px += (latVec[0] / ll) * lateralOff;
          py += (latVec[1] / ll) * lateralOff;
          pz += (latVec[2] / ll) * lateralOff;
        }
      }
      return [px, py, pz];
    }

    samplePointAtFraction(route, frac, lateralOff = 0) {
      return this.samplePolyline3D(route.pts3D, route.cumLen, route.totalLen, frac, lateralOff, true);
    }
  }

  // Build 4096x2048 equirectangular RGB mask texture from MWLD landmass rings & MWBD borders:
  // R = filled land, G = crisp coastline stroke, B = international + state borders.
  function buildEarthMaskCanvas(rings, borders) {
    const W = 4096;
    const H = 2048;
    const cvs = document.createElement('canvas');
    cvs.width = W;
    cvs.height = H;
    const ctx = cvs.getContext('2d');
    if (!ctx || !rings || rings.length === 0) return cvs;

    const toX = (lon) => ((lon + 180) / 360) * W;
    const toY = (lat) => ((90 - lat) / 180) * H;

    ctx.fillStyle = '#000000';
    ctx.fillRect(0, 0, W, H);

    // 1. Red channel: crisp filled landmass polygons
    ctx.save();
    ctx.globalCompositeOperation = 'lighter';
    ctx.fillStyle = '#ff0000';
    for (const ring of rings) {
      ctx.beginPath();
      for (let i = 0; i < ring.length; i++) {
        const x = toX(ring[i][1]);
        const y = toY(ring[i][0]);
        if (i === 0) ctx.moveTo(x, y);
        else ctx.lineTo(x, y);
      }
      ctx.closePath();
      ctx.fill();
    }
    ctx.restore();

    // 2. Green channel: sharp coastline contours (skip antimeridian edge jump)
    ctx.save();
    ctx.globalCompositeOperation = 'lighter';
    ctx.strokeStyle = '#00ff00';
    ctx.lineWidth = 2.6;
    ctx.lineJoin = 'round';
    ctx.lineCap = 'round';
    ctx.beginPath();
    for (const ring of rings) {
      let prevX = 0;
      for (let i = 0; i < ring.length; i++) {
        const x = toX(ring[i][1]);
        const y = toY(ring[i][0]);
        if (i === 0 || Math.abs(x - prevX) > W * 0.5) {
          ctx.moveTo(x, y);
        } else {
          ctx.lineTo(x, y);
        }
        prevX = x;
      }
    }
    ctx.stroke();
    ctx.restore();

    // 3. Blue channel: international borders (bright) + US/CA state lines (subtle)
    const strokeLines = (lines, color, lineWidth) => {
      if (!lines || lines.length === 0) return;
      ctx.save();
      ctx.globalCompositeOperation = 'lighter';
      ctx.strokeStyle = color;
      ctx.lineWidth = lineWidth;
      ctx.lineJoin = 'round';
      ctx.lineCap = 'round';
      ctx.beginPath();
      for (const line of lines) {
        let prevX = 0;
        for (let i = 0; i < line.length; i++) {
          const x = toX(line[i][1]);
          const y = toY(line[i][0]);
          if (i === 0 || Math.abs(x - prevX) > W * 0.5) {
            ctx.moveTo(x, y);
          } else {
            ctx.lineTo(x, y);
          }
          prevX = x;
        }
      }
      ctx.stroke();
      ctx.restore();
    };
    if (borders) {
      strokeLines(borders.stateLines, 'rgba(0,0,255,0.42)', 1.25);
      strokeLines(borders.intlLines, '#0000ff', 2.0);
    }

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
      this.disposed = false;
      this.fiberVertCount = 0;
      if (!this.gl) throw new Error('WebGL2 unavailable');
      this._init();
      if (this.fiber) this.setFiberData(this.fiber);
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
      const vsh = this._compile(gl.VERTEX_SHADER, vs);
      const fsh = this._compile(gl.FRAGMENT_SHADER, fs);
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
      if (this.disposed) return;
      this.disposed = true;
      const gl = this.gl;
      if (!gl) return;
      try {
        gl.bindVertexArray(null);
        gl.bindBuffer(gl.ARRAY_BUFFER, null);
        gl.bindBuffer(gl.ELEMENT_ARRAY_BUFFER, null);
        gl.bindTexture(gl.TEXTURE_2D, null);
        for (const p of [this.sphereProg, this.haloProg, this.arcProg, this.nodeProg, this.fiberProg]) {
          if (p) gl.deleteProgram(p);
        }
        for (const v of [this.sphereVao, this.arcVao, this.nodeVao, this.fiberVao]) {
          if (v) gl.deleteVertexArray(v);
        }
        for (const b of [this.sVbo, this.sEbo, this.arcVbo, this.qVbo, this.nodeInstVbo, this.fiberVbo]) {
          if (b) gl.deleteBuffer(b);
        }
        if (this.earthTex) gl.deleteTexture(this.earthTex);
        const loseExt = gl.getExtension('WEBGL_lose_context');
        if (loseExt) loseExt.loseContext();
      } catch (_) {}
    }

    restore(landRings, borders, fiber) {
      if (this.disposed) return false;
      const gl = this.gl || this.canvas.getContext('webgl2', { antialias: true, alpha: false, powerPreference: 'high-performance' });
      if (!gl || gl.isContextLost()) return false;
      this.gl = gl;
      this.rings = landRings || this.rings;
      this.borders = borders || this.borders;
      this.fiber = fiber || this.fiber;
      this.fiberVertCount = 0;
      this._init();
      if (this.fiber) this.setFiberData(this.fiber);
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
          const v = GlobeMath.latLonToVec(lat, lon);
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
      this.sphereIdxCount = sIdx.length;
      this.sphereVao = gl.createVertexArray();
      gl.bindVertexArray(this.sphereVao);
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
      const maskCanvas = buildEarthMaskCanvas(this.rings, this.borders);
      this.earthTex = gl.createTexture();
      gl.bindTexture(gl.TEXTURE_2D, this.earthTex);
      gl.pixelStorei(gl.UNPACK_FLIP_Y_WEBGL, false);
      gl.texImage2D(gl.TEXTURE_2D, 0, gl.RGBA, gl.RGBA, gl.UNSIGNED_BYTE, maskCanvas);
      gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_S, gl.REPEAT);
      gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_WRAP_T, gl.CLAMP_TO_EDGE);
      gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MIN_FILTER, gl.LINEAR_MIPMAP_LINEAR);
      gl.texParameteri(gl.TEXTURE_2D, gl.TEXTURE_MAG_FILTER, gl.LINEAR);
      gl.generateMipmap(gl.TEXTURE_2D);
      const aniso = gl.getExtension('EXT_texture_filter_anisotropic');
      if (aniso) {
        const maxA = gl.getParameter(aniso.MAX_TEXTURE_MAX_ANISOTROPY_EXT);
        gl.texParameterf(gl.TEXTURE_2D, aniso.TEXTURE_MAX_ANISOTROPY_EXT, Math.min(8, maxA || 4));
      }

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
         uniform sampler2D u_earthTex;
         uniform vec3 u_sun;
         uniform float u_useTerm;
         uniform float u_showBorders;
         uniform vec3 u_oceanDay;
         uniform vec3 u_oceanNight;
         uniform vec3 u_landDay;
         uniform vec3 u_landNight;
         uniform vec3 u_coastCol;
         uniform vec3 u_borderCol;
         uniform vec3 u_rim;
         uniform vec4 u_grat;
         out vec4 fragColor;
         void main() {
           vec3 n = normalize(v_local);
           vec3 wn = normalize(v_world);
           float lat = asin(clamp(n.y, -1.0, 1.0));
           float lon = atan(-n.z, n.x);
           vec2 uv = vec2(fract(lon / 6.28318530718 + 0.5), clamp(0.5 - lat / 3.14159265359, 0.001, 0.999));

           vec3 mask = texture(u_earthTex, uv).rgb;
           float land = smoothstep(0.28, 0.65, mask.r);
           float coast = mask.g;
           float border = mask.b * u_showBorders;

           float sunDot = dot(n, normalize(u_sun));
           float dayMix = u_useTerm > 0.5 ? smoothstep(-0.22, 0.26, sunDot) : 0.78;

           vec3 ocean = mix(u_oceanNight, u_oceanDay, dayMix);
           vec3 landCol = mix(u_landNight, u_landDay, dayMix);
           vec3 col = mix(ocean, landCol, land);

           // Country & state borders over landmasses
           col = mix(col, u_borderCol, clamp(border * land * mix(0.62, 0.92, dayMix), 0.0, 0.90));

           // Crisp coastline highlight
           col = mix(col, u_coastCol, clamp(coast * mix(0.58, 0.92, dayMix), 0.0, 0.95));

           // Subtle ocean specular sheen from camera-aligned key light
           vec3 keyDir = normalize(vec3(-0.35, 0.45, 0.82));
           vec3 halfVec = normalize(keyDir + vec3(0.0, 0.0, 1.0));
           float spec = (1.0 - land) * pow(max(dot(wn, halfVec), 0.0), 30.0) * 0.06;
           col += u_rim * spec;

           // Anti-aliased 30-degree cartographic graticule (ocean-only so borders stay clean)
           float gLat = abs(fract(lat / 0.52359877 + 0.5) - 0.5);
           float gLon = abs(fract(lon / 0.52359877 + 0.5) - 0.5);
           float fwLat = max(fwidth(lat / 0.52359877), 0.002);
           float fwLon = max(fwidth(lon / 0.52359877), 0.002);
           float lLat = 1.0 - smoothstep(0.0, fwLat * 1.35, gLat);
           float lLon = 1.0 - smoothstep(0.0, fwLon * 1.35, gLon);
           float gLine = max(lLat, lLon) * (1.0 - land);
           col = mix(col, u_grat.rgb, gLine * u_grat.a);

           // Subtle solar terminator twilight band
           if (u_useTerm > 0.5) {
             float twi = exp(-pow(sunDot * 7.5, 2.0)) * 0.07;
             col += u_rim * twi;
           }

           // Tight atmospheric Fresnel limb on front face
           float fresnel = pow(1.0 - clamp(wn.z, 0.0, 1.0), 4.4);
           col += u_rim * fresnel * 0.30;
           fragColor = vec4(col, 1.0);
         }`
      );
      this.uSphere = {
        mvp: gl.getUniformLocation(this.sphereProg, 'u_mvp'),
        model: gl.getUniformLocation(this.sphereProg, 'u_model'),
        earthTex: gl.getUniformLocation(this.sphereProg, 'u_earthTex'),
        sun: gl.getUniformLocation(this.sphereProg, 'u_sun'),
        useTerm: gl.getUniformLocation(this.sphereProg, 'u_useTerm'),
        showBorders: gl.getUniformLocation(this.sphereProg, 'u_showBorders'),
        oceanDay: gl.getUniformLocation(this.sphereProg, 'u_oceanDay'),
        oceanNight: gl.getUniformLocation(this.sphereProg, 'u_oceanNight'),
        landDay: gl.getUniformLocation(this.sphereProg, 'u_landDay'),
        landNight: gl.getUniformLocation(this.sphereProg, 'u_landNight'),
        coastCol: gl.getUniformLocation(this.sphereProg, 'u_coastCol'),
        borderCol: gl.getUniformLocation(this.sphereProg, 'u_borderCol'),
        rim: gl.getUniformLocation(this.sphereProg, 'u_rim'),
        grat: gl.getUniformLocation(this.sphereProg, 'u_grat'),
      };

      // 3. Outer Atmosphere Halo Program (back-sphere additive scatter)
      this.haloProg = this._prog(
        `#version 300 es
         layout(location=0) in vec3 a_pos;
         uniform mat4 u_mvp;
         uniform mat4 u_model;
         out vec3 v_world;
         void main() {
           vec3 p = a_pos * 1.068;
           v_world = normalize((u_model * vec4(a_pos, 1.0)).xyz);
           gl_Position = u_mvp * vec4(p, 1.0);
         }`,
        `#version 300 es
         precision highp float;
         in vec3 v_world;
         uniform vec3 u_rim;
         out vec4 fragColor;
         void main() {
           float intensity = pow(clamp(0.72 - v_world.z, 0.0, 1.0), 3.4);
           fragColor = vec4(u_rim, intensity * 0.22);
         }`
      );
      this.uHalo = {
        mvp: gl.getUniformLocation(this.haloProg, 'u_mvp'),
        model: gl.getUniformLocation(this.haloProg, 'u_model'),
        rim: gl.getUniformLocation(this.haloProg, 'u_rim'),
      };

      // 4. Camera-Facing Anti-Aliased Arc Ribbon Program
      this.arcProg = this._prog(
        `#version 300 es
         layout(location=0) in vec3 a_p0;
         layout(location=1) in vec3 a_p1;
         layout(location=2) in vec2 a_uv;
         layout(location=3) in float a_width;
         layout(location=4) in vec4 a_col;
         uniform mat4 u_mvp;
         uniform vec2 u_res;
         out vec4 v_col;
         out float v_side;
         out float v_hw;
         void main() {
           vec4 c0 = u_mvp * vec4(a_p0, 1.0);
           vec4 c1 = u_mvp * vec4(a_p1, 1.0);
           vec2 s0 = (c0.xy / max(c0.w, 0.001)) * u_res * 0.5;
           vec2 s1 = (c1.xy / max(c1.w, 0.001)) * u_res * 0.5;
           vec2 seg = s1 - s0;
           float segLen = length(seg);
           vec2 fwd = segLen > 0.001 ? seg / segLen : vec2(1.0, 0.0);
           vec2 perp = vec2(-fwd.y, fwd.x);
           vec4 c = mix(c0, c1, a_uv.x);
           float pad = a_width + 1.0;
           vec2 pxOff = perp * (a_uv.y * pad) * (2.0 / u_res);
           gl_Position = c + vec4(pxOff * c.w, 0.0, 0.0);
           v_col = a_col;
           v_side = a_uv.y;
           v_hw = a_width;
         }`,
        `#version 300 es
         precision highp float;
         in vec4 v_col;
         in float v_side;
         in float v_hw;
         out vec4 fragColor;
         void main() {
           float distPx = abs(v_side) * (v_hw + 1.0);
           float aa = 1.0 - smoothstep(max(0.0, v_hw - 0.55), v_hw + 0.85, distPx);
           if (aa <= 0.01) discard;
           fragColor = vec4(v_col.rgb, v_col.a * aa);
         }`
      );
      this.uArc = {
        mvp: gl.getUniformLocation(this.arcProg, 'u_mvp'),
        res: gl.getUniformLocation(this.arcProg, 'u_res'),
      };

      this.arcVao = gl.createVertexArray();
      this.arcVbo = gl.createBuffer();
      gl.bindVertexArray(this.arcVao);
      gl.bindBuffer(gl.ARRAY_BUFFER, this.arcVbo);
      const arcStride = 13 * 4;
      gl.enableVertexAttribArray(0);
      gl.vertexAttribPointer(0, 3, gl.FLOAT, false, arcStride, 0);
      gl.enableVertexAttribArray(1);
      gl.vertexAttribPointer(1, 3, gl.FLOAT, false, arcStride, 12);
      gl.enableVertexAttribArray(2);
      gl.vertexAttribPointer(2, 2, gl.FLOAT, false, arcStride, 24);
      gl.enableVertexAttribArray(3);
      gl.vertexAttribPointer(3, 1, gl.FLOAT, false, arcStride, 32);
      gl.enableVertexAttribArray(4);
      gl.vertexAttribPointer(4, 4, gl.FLOAT, false, arcStride, 36);

      // 5. Instanced SDF Nodes / Pulses / Ripples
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
           float isOrbit = step(1.04, length(a_center));
           float surfVis = smoothstep(0.04, 0.16, w.z);
           float orbVis = w.z >= 0.0 ? 1.0 : smoothstep(0.99, 1.03, length(w.xy));
           v_vis = mix(surfVis, orbVis, isOrbit);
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
             float core = 1.0 - smoothstep(0.30, 0.50, d);
             float halo = (1.0 - smoothstep(0.35, 1.0, d)) * 0.48;
             alpha = (core + halo) * v_col.a;
             rgb = mix(rgb, vec3(1.0), core * 0.35);
           } else if (v_kind < 1.5) {
             float ring = exp(-pow((d - 0.72) * 7.5, 2.0));
             alpha = ring * v_col.a;
           } else if (v_kind < 2.5) {
             float core = 1.0 - smoothstep(0.24, 0.42, d);
             float ring = exp(-pow((d - 0.74) * 6.5, 2.0)) * 0.78;
             alpha = (core + ring) * v_col.a;
           } else {
             vec2 p = abs(v_uv);
             float bus = (1.0 - smoothstep(0.14, 0.22, p.x)) * (1.0 - smoothstep(0.20, 0.28, p.y));
             float boom = (1.0 - smoothstep(0.86, 0.94, p.x)) * (1.0 - smoothstep(0.03, 0.08, p.y));
             float wingX = smoothstep(0.22, 0.28, p.x) * (1.0 - smoothstep(0.88, 0.96, p.x));
             float wingY = 1.0 - smoothstep(0.13, 0.21, p.y);
             float wings = wingX * wingY;
             float glow = (1.0 - smoothstep(0.15, 0.78, d)) * 0.28;
             float shape = max(bus, max(wings * 0.92, boom * 0.75));
             alpha = clamp(shape + glow, 0.0, 1.0) * v_col.a;
             rgb = mix(rgb, vec3(1.0), bus * 0.45);
           }
           fragColor = vec4(rgb, alpha * v_vis);
         }`
      );
      this.uNode = {
        mvp: gl.getUniformLocation(this.nodeProg, 'u_mvp'),
        model: gl.getUniformLocation(this.nodeProg, 'u_model'),
        res: gl.getUniformLocation(this.nodeProg, 'u_res'),
      };

      this.nodeVao = gl.createVertexArray();
      gl.bindVertexArray(this.nodeVao);
      const qVbo = gl.createBuffer();
      this.qVbo = qVbo;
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

      // 6. Global Undersea & Overland Fiberoptic Cable Network (Static GL_LINES)
      this.fiberProg = this._prog(
        `#version 300 es
         layout(location=0) in vec3 a_pos;
         layout(location=1) in float a_kind;
         uniform mat4 u_mvp;
         uniform mat4 u_model;
         out float v_kind;
         out float v_vis;
         void main() {
           vec4 w = u_model * vec4(a_pos, 1.0);
           v_vis = smoothstep(-0.02, 0.14, w.z);
           v_kind = a_kind;
           gl_Position = u_mvp * vec4(a_pos, 1.0);
         }`,
        `#version 300 es
         precision highp float;
         in float v_kind;
         in float v_vis;
         uniform vec4 u_subseaCol;
         uniform vec4 u_overlandCol;
         uniform float u_showSubsea;
         uniform float u_showOverland;
         out vec4 fragColor;
         void main() {
           if (v_vis <= 0.01) discard;
           float isLand = step(0.5, v_kind);
           float visFlag = mix(u_showSubsea, u_showOverland, isLand);
           if (visFlag <= 0.5) discard;
           vec4 col = mix(u_subseaCol, u_overlandCol, isLand);
           fragColor = vec4(col.rgb, col.a * v_vis);
         }`
      );
      this.uFiber = {
        mvp: gl.getUniformLocation(this.fiberProg, 'u_mvp'),
        model: gl.getUniformLocation(this.fiberProg, 'u_model'),
        subseaCol: gl.getUniformLocation(this.fiberProg, 'u_subseaCol'),
        overlandCol: gl.getUniformLocation(this.fiberProg, 'u_overlandCol'),
        showSubsea: gl.getUniformLocation(this.fiberProg, 'u_showSubsea'),
        showOverland: gl.getUniformLocation(this.fiberProg, 'u_showOverland'),
      };
      this.fiberVao = gl.createVertexArray();
      this.fiberVbo = gl.createBuffer();
      gl.bindVertexArray(this.fiberVao);
      gl.bindBuffer(gl.ARRAY_BUFFER, this.fiberVbo);
      gl.enableVertexAttribArray(0);
      gl.vertexAttribPointer(0, 3, gl.FLOAT, false, 16, 0);
      gl.enableVertexAttribArray(1);
      gl.vertexAttribPointer(1, 1, gl.FLOAT, false, 16, 12);

      gl.bindVertexArray(null);
    }

    setFiberData(fiber) {
      this.fiber = fiber;
      const gl = this.gl;
      if (!gl || !fiber || !fiber.edges || fiber.edges.length === 0) {
        this.fiberVertCount = 0;
        return;
      }
      const verts = [];
      const r = 1.0018;
      const pushSeg = (a, b, kind) => {
        verts.push(a[0] * r, a[1] * r, a[2] * r, kind, b[0] * r, b[1] * r, b[2] * r, kind);
      };
      for (let ei = 0; ei < fiber.edges.length; ei++) {
        const e = fiber.edges[ei];
        const pts = e.pts;
        const kind = e.kind === 0 ? 0.0 : 1.0;
        for (let i = 0; i < pts.length - 1; i++) {
          const v0 = GlobeMath.latLonToVec(pts[i][0], pts[i][1]);
          const v1 = GlobeMath.latLonToVec(pts[i + 1][0], pts[i + 1][1]);
          const dot = GlobeMath.clamp(GlobeMath.dot(v0, v1), -1, 1);
          const theta = Math.acos(dot);
          const steps = Math.max(1, Math.ceil(theta / (2.0 * DEG)));
          if (steps === 1) {
            pushSeg(v0, v1, kind);
          } else {
            const sinT = Math.sin(theta) || 1;
            let prev = v0;
            for (let s = 1; s <= steps; s++) {
              const t = s / steps;
              const w0 = Math.sin((1 - t) * theta) / sinT;
              const w1 = Math.sin(t * theta) / sinT;
              const cur = [
                v0[0] * w0 + v1[0] * w1,
                v0[1] * w0 + v1[1] * w1,
                v0[2] * w0 + v1[2] * w1,
              ];
              pushSeg(prev, cur, kind);
              prev = cur;
            }
          }
        }
      }
      const arr = new Float32Array(verts);
      this.fiberVertCount = arr.length / 4;
      gl.bindBuffer(gl.ARRAY_BUFFER, this.fiberVbo);
      gl.bufferData(gl.ARRAY_BUFFER, arr, gl.STATIC_DRAW);
      gl.bindBuffer(gl.ARRAY_BUFFER, null);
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

      // 1. Outer atmospheric halo (back-face sphere slightly enlarged)
      gl.enable(gl.BLEND);
      gl.blendFunc(gl.SRC_ALPHA, gl.ONE);
      gl.disable(gl.DEPTH_TEST);
      gl.enable(gl.CULL_FACE);
      gl.cullFace(gl.FRONT);
      gl.useProgram(this.haloProg);
      gl.bindVertexArray(this.sphereVao);
      gl.uniformMatrix4fv(this.uHalo.mvp, false, mvp);
      gl.uniformMatrix4fv(this.uHalo.model, false, model);
      gl.uniform3fv(this.uHalo.rim, pal.rim);
      gl.drawElements(gl.TRIANGLES, this.sphereIdxCount, gl.UNSIGNED_SHORT, 0);

      // 2. Main Earth Sphere (Land, Coastlines, Ocean, Graticule, Solar Terminator)
      gl.enable(gl.DEPTH_TEST);
      gl.depthMask(true);
      gl.cullFace(gl.BACK);
      gl.disable(gl.BLEND);
      gl.useProgram(this.sphereProg);
      gl.bindVertexArray(this.sphereVao);
      gl.activeTexture(gl.TEXTURE0);
      gl.bindTexture(gl.TEXTURE_2D, this.earthTex);
      gl.uniform1i(this.uSphere.earthTex, 0);
      gl.uniformMatrix4fv(this.uSphere.mvp, false, mvp);
      gl.uniformMatrix4fv(this.uSphere.model, false, model);
      gl.uniform3fv(this.uSphere.sun, scene.sunDir);
      gl.uniform1f(this.uSphere.useTerm, scene.useTerminator ? 1.0 : 0.0);
      gl.uniform1f(this.uSphere.showBorders, scene.showBorders ? 1.0 : 0.0);
      gl.uniform3fv(this.uSphere.oceanDay, pal.oceanDay);
      gl.uniform3fv(this.uSphere.oceanNight, pal.oceanNight);
      gl.uniform3fv(this.uSphere.landDay, pal.landDay);
      gl.uniform3fv(this.uSphere.landNight, pal.landNight);
      gl.uniform3fv(this.uSphere.coastCol, pal.coastCol);
      gl.uniform3fv(this.uSphere.borderCol, pal.borderCol);
      gl.uniform3fv(this.uSphere.rim, pal.rim);
      gl.uniform4fv(this.uSphere.grat, pal.graticule);
      gl.drawElements(gl.TRIANGLES, this.sphereIdxCount, gl.UNSIGNED_SHORT, 0);

      // 2b. Global Undersea & Overland Fiberoptic Cable Network
      gl.enable(gl.BLEND);
      gl.blendFunc(gl.SRC_ALPHA, gl.ONE_MINUS_SRC_ALPHA);
      gl.depthMask(false);
      gl.disable(gl.CULL_FACE);
      if (this.fiberVertCount > 0 && (scene.showSubsea || scene.showOverland)) {
        gl.useProgram(this.fiberProg);
        gl.bindVertexArray(this.fiberVao);
        gl.uniformMatrix4fv(this.uFiber.mvp, false, mvp);
        gl.uniformMatrix4fv(this.uFiber.model, false, model);
        gl.uniform4fv(this.uFiber.subseaCol, pal.subseaCol);
        gl.uniform4fv(this.uFiber.overlandCol, pal.overlandCol);
        gl.uniform1f(this.uFiber.showSubsea, scene.showSubsea ? 1.0 : 0.0);
        gl.uniform1f(this.uFiber.showOverland, scene.showOverland ? 1.0 : 0.0);
        gl.drawArrays(gl.LINES, 0, this.fiberVertCount);
      }

      // 3. Geodesic Arc / Fiber Ribbons (depth-tested against sphere, depthMask false)
      if (scene.arcVerts.length > 0) {
        gl.useProgram(this.arcProg);
        gl.bindVertexArray(this.arcVao);
        gl.bindBuffer(gl.ARRAY_BUFFER, this.arcVbo);
        gl.bufferData(gl.ARRAY_BUFFER, scene.arcVerts, gl.DYNAMIC_DRAW);
        gl.uniformMatrix4fv(this.uArc.mvp, false, mvp);
        gl.uniform2f(this.uArc.res, w, h);
        gl.drawArrays(gl.TRIANGLES, 0, scene.arcVerts.length / 13);
      }

      // 4. Nodes, Pulses & Ripples (Instanced)
      if (scene.nodeData.length > 0) {
        gl.disable(gl.DEPTH_TEST);
        gl.useProgram(this.nodeProg);
        gl.bindVertexArray(this.nodeVao);
        gl.bindBuffer(gl.ARRAY_BUFFER, this.nodeInstVbo);
        gl.bufferData(gl.ARRAY_BUFFER, scene.nodeData, gl.DYNAMIC_DRAW);
        gl.uniformMatrix4fv(this.uNode.mvp, false, mvp);
        gl.uniformMatrix4fv(this.uNode.model, false, model);
        gl.uniform2f(this.uNode.res, w, h);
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
      if (rot[2] <= 0.05) return null;
      const f = 1 / Math.tan(19 * DEG);
      const aspect = w / h;
      const zCam = rot[2] - scene.dist;
      if (zCam >= -0.05) return null;
      const ndcX = (rot[0] * f / aspect) / -zCam;
      const ndcY = (rot[1] * f) / -zCam;
      const dpr = Math.min(window.devicePixelRatio || 1, 2);
      return {
        x: ((ndcX + 1) * 0.5) * (w / dpr),
        y: ((1 - ndcY) * 0.5) * (h / dpr),
        z: rot[2],
      };
    }

    unprojectScreen(cssX, cssY, scene) {
      const w = this.canvas.width;
      const h = this.canvas.height;
      const dpr = Math.min(window.devicePixelRatio || 1, 2);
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
    constructor(canvas, landRings, borders, fiber) {
      this.canvas = canvas;
      this.rings = landRings;
      this.borders = borders;
      this.fiber = fiber || null;
      this.ctx = canvas.getContext('2d');
    }

    setFiberData(fiber) {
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

    project2D(lat, lon, w, h) {
      const { cx, cy, scale } = this._mapLayout(w, h);
      const [nx, ny] = GlobeMath.equalEarth(lat, lon);
      return { x: cx + nx * scale, y: cy - ny * scale };
    }

    unproject2D(cssX, cssY) {
      const rect = this._cachedRect || (this._cachedRect = this.canvas.getBoundingClientRect());
      const { cx, cy, scale } = this._mapLayout(rect.width, rect.height);
      const nx = (cssX - cx) / scale;
      const ny = (cy - cssY) / scale;
      return GlobeMath.equalEarthInverse(nx, ny);
    }

    render(scene, items, homeAnchor) {
      const ctx = this.ctx;
      if (!ctx) return;
      const dpr = Math.min(window.devicePixelRatio || 1, 2);
      const w = this.canvas.width / dpr;
      const h = this.canvas.height / dpr;
      if (w <= 0 || h <= 0) return;

      ctx.save();
      ctx.scale(dpr, dpr);
      const pal = scene.palette;
      ctx.fillStyle = pal.light ? '#e4ebf3' : '#070b12';
      ctx.fillRect(0, 0, w, h);

      const { scale } = this._mapLayout(w, h);

      // Equal Earth ocean oval
      ctx.beginPath();
      for (let lat = -90; lat <= 90; lat += 4) {
        const p = this.project2D(lat, 180, w, h);
        if (lat === -90) ctx.moveTo(p.x, p.y);
        else ctx.lineTo(p.x, p.y);
      }
      for (let lat = 90; lat >= -90; lat -= 4) {
        const p = this.project2D(lat, -180, w, h);
        ctx.lineTo(p.x, p.y);
      }
      ctx.closePath();
      ctx.fillStyle = pal.light ? '#c7d6e6' : '#0b1422';
      ctx.fill();
      ctx.strokeStyle = pal.light ? '#94a3b8' : '#1e334d';
      ctx.lineWidth = 1.2;
      ctx.stroke();

      // Clip to oval and draw 30-degree graticule + filled landmasses + coastlines
      ctx.save();
      ctx.clip();

      ctx.beginPath();
      for (let lat = -60; lat <= 60; lat += 30) {
        for (let lon = -180; lon <= 180; lon += 6) {
          const p = this.project2D(lat, lon, w, h);
          if (lon === -180) ctx.moveTo(p.x, p.y);
          else ctx.lineTo(p.x, p.y);
        }
      }
      for (let lon = -150; lon <= 150; lon += 30) {
        for (let lat = -90; lat <= 90; lat += 6) {
          const p = this.project2D(lat, lon, w, h);
          if (lat === -90) ctx.moveTo(p.x, p.y);
          else ctx.lineTo(p.x, p.y);
        }
      }
      ctx.strokeStyle = pal.light ? 'rgba(100,116,139,0.22)' : 'rgba(56,92,132,0.22)';
      ctx.lineWidth = 0.7;
      ctx.stroke();

      // Land fill
      ctx.fillStyle = pal.light ? '#eef3f8' : '#21324b';
      for (const ring of this.rings) {
        ctx.beginPath();
        for (let i = 0; i < ring.length; i++) {
          const p = this.project2D(ring[i][0], ring[i][1], w, h);
          if (i === 0) ctx.moveTo(p.x, p.y);
          else ctx.lineTo(p.x, p.y);
        }
        ctx.closePath();
        ctx.fill();
      }

      // Country & state borders
      if (scene.showBorders && this.borders) {
        const drawBorderSet = (lines, color, lw) => {
          if (!lines || lines.length === 0) return;
          ctx.beginPath();
          for (const line of lines) {
            let prevX = 0;
            for (let i = 0; i < line.length; i++) {
              const p = this.project2D(line[i][0], line[i][1], w, h);
              if (i === 0 || Math.abs(p.x - prevX) > scale * 0.8) ctx.moveTo(p.x, p.y);
              else ctx.lineTo(p.x, p.y);
              prevX = p.x;
            }
          }
          ctx.strokeStyle = color;
          ctx.lineWidth = lw;
          ctx.stroke();
        };
        drawBorderSet(this.borders.stateLines, pal.light ? 'rgba(100,116,139,0.22)' : 'rgba(100,140,185,0.24)', 0.6);
        drawBorderSet(this.borders.intlLines, pal.light ? 'rgba(71,85,105,0.45)' : 'rgba(120,165,215,0.52)', 0.85);
      }

      // Crisp coastlines
      ctx.beginPath();
      for (const ring of this.rings) {
        let prevX = 0;
        for (let i = 0; i < ring.length; i++) {
          const p = this.project2D(ring[i][0], ring[i][1], w, h);
          if (i === 0 || Math.abs(p.x - prevX) > scale * 0.8) {
            ctx.moveTo(p.x, p.y);
          } else {
            ctx.lineTo(p.x, p.y);
          }
          prevX = p.x;
        }
      }
      ctx.strokeStyle = pal.light ? 'rgba(51,65,85,0.65)' : 'rgba(98,162,224,0.72)';
      ctx.lineWidth = 1.0;
      ctx.stroke();

      // Global undersea & overland fiberoptic cable backdrop
      if (this.fiber && this.fiber.edges && (scene.showSubsea || scene.showOverland)) {
        const strokeFiberKind = (kindVal, strokeStyle, lw) => {
          ctx.beginPath();
          for (const e of this.fiber.edges) {
            if (e.kind !== kindVal) continue;
            const pts = e.pts;
            let prevX = 0;
            for (let i = 0; i < pts.length; i++) {
              const p = this.project2D(pts[i][0], pts[i][1], w, h);
              if (i === 0 || Math.abs(p.x - prevX) > scale * 0.8) {
                ctx.moveTo(p.x, p.y);
              } else {
                ctx.lineTo(p.x, p.y);
              }
              prevX = p.x;
            }
          }
          ctx.strokeStyle = strokeStyle;
          ctx.lineWidth = lw;
          ctx.stroke();
        };
        if (scene.showSubsea) strokeFiberKind(0, pal.subseaHex2d, 0.85);
        if (scene.showOverland) strokeFiberKind(1, pal.overlandHex2d, 0.75);
      }
      ctx.restore();

      const hp = this.project2D(homeAnchor.lat, homeAnchor.lon, w, h);
      const nowSec = performance.now() * 0.001;
      for (const it of items) {
        const pp = this.project2D(it.lat, it.lon, w, h);
        const dim = scene.selectedKey && scene.selectedKey !== it.key ? 0.14 : 1.0;
        if (it.showArc) {
          const routePts =
            scene.routeMode === 'fiber' && it.hybrid && it.hybrid.fullPtsLatLon
              ? it.hybrid.fullPtsLatLon
              : scene.routeMode === 'fiber' && it.route && it.route.ptsLatLon
              ? it.route.ptsLatLon
              : null;
          if (routePts && routePts.length >= 2) {
            const pts2 = [];
            const cum2 = [0];
            let prevP = null;
            for (const ll of routePts) {
              const pt = this.project2D(ll[0], ll[1], w, h);
              const prevLen = cum2[cum2.length - 1];
              const jump = prevP && Math.abs(pt.x - prevP.x) > scale * 0.8;
              const seg = prevP && !jump ? Math.hypot(pt.x - prevP.x, pt.y - prevP.y) : 0;
              pts2.push({ x: pt.x, y: pt.y, jump: Boolean(jump) });
              if (pts2.length > 1) cum2.push(prevLen + seg);
              prevP = pt;
            }
            ctx.beginPath();
            for (let i = 0; i < pts2.length; i++) {
              if (i === 0 || pts2[i].jump) ctx.moveTo(pts2[i].x, pts2[i].y);
              else ctx.lineTo(pts2[i].x, pts2[i].y);
            }
            ctx.strokeStyle = it.hybrid ? pal.satBeamHex2d : it.colorHex;
            ctx.globalAlpha = it.alpha * dim;
            ctx.lineWidth = it.width;
            ctx.stroke();

            const total2 = cum2[cum2.length - 1];
            if (!scene.reducedMotion && it.pulseDir !== 0 && !it.isClusterIdle && total2 > 2) {
              const phase = (nowSec * it.pulseSpeed + it.phaseOffset) % 1;
              const t = it.pulseDir > 0 ? phase : 1 - phase;
              const target = t * total2;
              let lo = 0;
              let hi = cum2.length - 1;
              while (lo + 1 < hi) {
                const mid = (lo + hi) >> 1;
                if (cum2[mid] <= target) lo = mid;
                else hi = mid;
              }
              const span = cum2[hi] - cum2[lo];
              const st = span > 0 ? (target - cum2[lo]) / span : 0;
              const px = pts2[lo].x + (pts2[hi].x - pts2[lo].x) * st;
              const py = pts2[lo].y + (pts2[hi].y - pts2[lo].y) * st;
              ctx.beginPath();
              ctx.arc(px, py, 2.6, 0, Math.PI * 2);
              ctx.fillStyle = it.colorHex;
              ctx.globalAlpha = 0.95 * dim;
              ctx.fill();
            }
          } else {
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
              ctx.arc(px, py, 2.6, 0, Math.PI * 2);
              ctx.fillStyle = it.colorHex;
              ctx.globalAlpha = 0.95 * dim;
              ctx.fill();
            }
          }
        }
        ctx.beginPath();
        ctx.arc(pp.x, pp.y, it.nodeSize * 0.5, 0, Math.PI * 2);
        ctx.fillStyle = it.colorHex;
        ctx.globalAlpha = (it.isCluster ? 0.94 : 0.88) * dim;
        ctx.fill();
      }

      // Starlink LEO satellites (2D projection — scaled solar-wing icons)
      if (scene.showSatellites && scene.starlinkSats) {
        const drawSat2D = (sp, active) => {
          const wingSpan = active ? 8.0 : 5.5;
          const wingH = active ? 3.2 : 2.4;
          const busR = active ? 3.2 : 2.2;
          const col = active ? pal.satBeamHex2d : (pal.light ? '#0f3b66' : '#bae6fd');
          ctx.globalAlpha = active ? 0.98 : 0.86;
          ctx.fillStyle = col;
          ctx.fillRect(sp.x - wingSpan, sp.y - wingH * 0.5, wingSpan - busR * 0.7, wingH);
          ctx.fillRect(sp.x + busR * 0.7, sp.y - wingH * 0.5, wingSpan - busR * 0.7, wingH);
          ctx.beginPath();
          ctx.arc(sp.x, sp.y, busR, 0, Math.PI * 2);
          ctx.fill();
          if (active) {
            ctx.beginPath();
            ctx.arc(sp.x, sp.y, 9.5, 0, Math.PI * 2);
            ctx.strokeStyle = pal.satBeamHex2d;
            ctx.lineWidth = 1.4;
            ctx.stroke();
          }
        };
        for (const sat of scene.starlinkSats) {
          const sp = this.project2D(sat.lat, sat.lon, w, h);
          const active = Boolean(scene.activeSatIds && scene.activeSatIds.has(sat.id));
          drawSat2D(sp, active);
        }
        if (scene.activeSats) {
          for (const sat of scene.activeSats) {
            if (!sat.synth) continue;
            drawSat2D(this.project2D(sat.lat, sat.lon, w, h), true);
          }
        }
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
      ctx.lineWidth = 1.6;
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
      this.borders = { intlLines: [], stateLines: [] };
      this.fiberData = null;
      this.fiberRouter = null;
      this.landLoaded = false;

      this.mode = 'live'; // live | timelapse | cumulative
      this.proj = '3d'; // 3d | 2d
      this.routeMode = 'fiber'; // fiber | arc
      this.backendFilter = 'all'; // all | qbittorrent | <instance_id> | transmission
      this.dirFilter = 'all'; // all | feeding_us | we_feed | choked
      this.hashFilter = '';
      this.cumLens = 'net'; // net | sources | destinations
      this.historyRange = '24h';
      this.layers = {
        subseaCables: true,
        overlandCables: true,
        satellites: true,
        homeStarlink: false,
        borders: true,
        geoLabels: true,
        pulses: true,
        ripples: true,
        idleTethers: true,
        clusters: true,
        terminator: true,
        labels: true,
      };
      this.privacyMask = document.documentElement?.dataset?.incognito === 'true';
      this._armedBanToken = null;
      this._armedBanTimer = 0;
      if (typeof MutationObserver !== 'undefined' && document.documentElement) {
        this._incognitoObserver = new MutationObserver(() => {
          const active = document.documentElement.dataset.incognito === 'true';
          this.setPrivacyMask(active);
        });
        this._incognitoObserver.observe(document.documentElement, {
          attributes: true,
          attributeFilter: ['data-incognito'],
        });
      }
      this.autoOrbit = false;
      this.reducedMotion = window.matchMedia && window.matchMedia('(prefers-reduced-motion: reduce)').matches;
      this.dropPinMode = false;
      this.atlasBannerDismissed = false;
      this._initialHomeSnapped = false;
      this._homeFarSide = null;
      this._searchDebounce = 0;
      this._liveUiTimer = 0;
      this._liveNeedsFullSync = false;

      // North-up camera state (centerLat/centerLon -> quat)
      this.centerLat = 40.71;
      this.centerLon = -74.01;
      this.velLat = 0;
      this.velLon = 0;
      this.dist = 3.2;
      this.quat = GlobeMath.quatForTarget(this.centerLat, this.centerLon);
      this.flyAnim = null;

      // Data state
      this.home = { lat: 40.71, lon: -74.01, label: 'Local Node', configured: false };
      this.atlas = null;
      this.backends = [];
      this.torrents = [];
      this.stats = {};
      this.livePeers = new Map();
      this.replayRing = [];
      this.livePaused = false;
      this.replayIdx = -1;

      this.timelapse = null;
      this.tlIndex = 0;
      this.tlPlaying = false;
      this.tlSpeed = 1;
      this.tlLastStep = 0;

      this.cumulative = null;
      this.ripples = [];
      this.selectedKey = null;
      this.hoverKey = null;
      this.tableOpen = false;
      this.settingsOpen = false;

      this.renderedItems = [];
      this.glRenderer = null;
      this.c2dRenderer = null;
      this.use2DFallback = false;
      this._glCtxCanvas = null;
      this._onGlContextLost = null;
      this._onGlContextRestored = null;
      this._everMounted = false;
      this._lifecycleGen = 0;
      this._boundSection = null;
      this._boundStage = null;
      this._globalListenersBound = false;
      this._mountPromise = null;
      this._stageRect = null;
      this._overlayRect = null;
      this._stageObserver = null;
      this._hoverRaf = 0;
      this._pendingHover = null;
      this._labelWidthCache = new Map();
      this._dirty = true;
      this._hasActivePulses = false;
      this._lastThemeLight = null;
      this._lastTermBucket = -1;
      this._wsReconnectTimer = null;
      this._wsStableTimer = 0;
      this._wsAttempt = 0;
      this._wsOpened = false;
      this._wsStopReason = null;
      this._wsDeferred = false;
      this._wsGen = 0;
    }

    _markDirty() {
      this._dirty = true;
    }

    _invalidateRects() {
      this._stageRect = null;
      this._overlayRect = null;
      if (this.c2dRenderer) this.c2dRenderer._cachedRect = null;
    }

    _getStageRect() {
      if (this._stageRect) return this._stageRect;
      const stage = document.getElementById('globe-stage');
      if (!stage) return { left: 0, top: 0, width: 0, height: 0 };
      this._stageRect = stage.getBoundingClientRect();
      return this._stageRect;
    }

    _getOverlayRect() {
      if (this._overlayRect) return this._overlayRect;
      const overlay = document.getElementById('globe-label-canvas');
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
      this._unbindGlContextListeners();
      if (this.glRenderer) {
        this.glRenderer.destroy();
        this.glRenderer = null;
      }
      this.c2dRenderer = null;
      this._boundSection = null;
      this._boundStage = null;
      this._invalidateRects();
      this.mounted = false;
      this._mountPromise = null;
      this.settingsOpen = false;
      this.tableOpen = false;
      this.dropPinMode = false;
      this.hoverKey = null;
      this.selectedKey = null;
      clearTimeout(this._armedBanTimer);
      this._armedBanTimer = 0;
      this._armedBanToken = null;
      this._homeFarSide = null;
      this._lastThemeLight = null;
      this._lastTermBucket = -1;
      this._dirty = true;
      const tip = document.getElementById('globe-tooltip');
      if (tip) tip.classList.add('hidden');
    }

    async mount(filterHash) {
      if (typeof filterHash === 'string') {
        this.hashFilter = filterHash.trim().toLowerCase();
      }
      const gen = this._lifecycleGen;
      const section = document.getElementById('tab-globe');
      const stage = document.getElementById('globe-stage');
      const glCanvas = document.getElementById('globe-canvas');
      const c2dCanvas = document.getElementById('globe-2d-canvas');
      if (!section || !section.isConnected || !stage || !stage.isConnected) {
        return;
      }

      const domChanged =
        !this.mounted ||
        this._boundSection !== section ||
        this._boundStage !== stage ||
        (glCanvas && (!this.glRenderer || this.glRenderer.canvas !== glCanvas || this.glRenderer.disposed)) ||
        (c2dCanvas && (!this.c2dRenderer || this.c2dRenderer.canvas !== c2dCanvas));

      if (domChanged) {
        if (this.mounted || this.glRenderer || this.c2dRenderer || this._stageObserver) {
          this._teardownDom();
        }
        if (!this._mountPromise) {
          this._mountPromise = (async () => {
            await this._ensureLand();
            if (gen !== this._lifecycleGen) return;
            const curSection = document.getElementById('tab-globe');
            const curStage = document.getElementById('globe-stage');
            if (!curSection || !curSection.isConnected || !curStage || !curStage.isConnected) return;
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
      const liveSection = document.getElementById('tab-globe');
      if (!liveSection || !liveSection.isConnected) {
        this._teardownDom();
        return;
      }

      this._resize();
      this.privacyMask = document.documentElement?.dataset?.incognito === 'true';
      if (!this._everMounted) {
        this._everMounted = true;
        this.dist = this._idealDefaultDist();
      }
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
      this.hashFilter = (hash || '').trim().toLowerCase();
      const sel = document.getElementById('globe-torrent-select');
      if (sel) sel.value = this.hashFilter;
      this._markDirty();
      this._pushWsFilterOrReload();
    }

    setBackendFilter(backend) {
      const norm = (backend || 'all').trim().toLowerCase();
      this.backendFilter = norm || 'all';
      this.hashFilter = '';
      this.selectedKey = null;
      this._markDirty();
      this._renderInspector();
      this._pushWsFilterOrReload();
      this._syncControls();
    }

    _pushWsFilterOrReload() {
      const backendParam = this.backendFilter === 'all' ? null : this.backendFilter;
      if (this.mode === 'live') {
        if (this.ws && this.ws.readyState === WebSocket.OPEN) {
          this.ws.send(JSON.stringify({ hash: this.hashFilter || null, backend: backendParam || 'all' }));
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
        const [landRes, borderRes, fiberRes] = await Promise.all([
          fetch('/assets/world-land.bin', { headers: this._authHeader() }),
          fetch('/assets/world-borders.bin', { headers: this._authHeader() }).catch(() => null),
          fetch('/assets/world-fiber.bin', { headers: this._authHeader() }).catch(() => null),
        ]);
        if (landRes && landRes.ok) {
          const buf = await landRes.arrayBuffer();
          this.landRings = parseWorldLand(buf);
        }
        if (borderRes && borderRes.ok) {
          const bBuf = await borderRes.arrayBuffer();
          this.borders = parseWorldBorders(bBuf);
        }
        if (fiberRes && fiberRes.ok) {
          const fBuf = await fiberRes.arrayBuffer();
          this.fiberData = parseWorldFiber(fBuf);
          if (this.fiberData) {
            this.fiberRouter = new FiberRouter(this.fiberData);
            if (this.glRenderer) this.glRenderer.setFiberData(this.fiberData);
            if (this.c2dRenderer) this.c2dRenderer.setFiberData(this.fiberData);
          }
        }
      } catch (_) {}
      this.landLoaded = true;
    }

    _initRenderers() {
      const glCanvas = document.getElementById('globe-canvas');
      const c2dCanvas = document.getElementById('globe-2d-canvas');
      if (this.glRenderer && (this.glRenderer.canvas !== glCanvas || this.glRenderer.disposed)) {
        this._unbindGlContextListeners();
        this.glRenderer.destroy();
        this.glRenderer = null;
      }
      if (this.c2dRenderer && this.c2dRenderer.canvas !== c2dCanvas) {
        this.c2dRenderer = null;
      }
      if (c2dCanvas && !this.c2dRenderer) {
        this.c2dRenderer = new GlobeRenderer2D(c2dCanvas, this.landRings, this.borders, this.fiberData);
      }
      this.use2DFallback = false;
      if (glCanvas) {
        try {
          if (!this.glRenderer) {
            const renderer = new GlobeRendererWebGL2(glCanvas, this.landRings, this.borders, this.fiberData);
            this.glRenderer = renderer;
            this._unbindGlContextListeners();
            this._glCtxCanvas = glCanvas;
            this._onGlContextLost = (e) => {
              e.preventDefault();
              if (renderer.disposed || this.glRenderer !== renderer) return;
              renderer.lost = true;
              this.use2DFallback = true;
              this._markDirty();
            };
            this._onGlContextRestored = () => {
              if (renderer.disposed || this.glRenderer !== renderer) return;
              try {
                if (renderer.restore(this.landRings, this.borders, this.fiberData)) {
                  this.use2DFallback = false;
                  this._resize();
                  if (this.running && !document.hidden) this._startLoop();
                  return;
                }
              } catch (_) {}
              renderer.lost = true;
              this.use2DFallback = true;
              this._markDirty();
            };
            glCanvas.addEventListener('webglcontextlost', this._onGlContextLost);
            glCanvas.addEventListener('webglcontextrestored', this._onGlContextRestored);
          }
        } catch (_) {
          this.use2DFallback = true;
        }
      } else {
        this.use2DFallback = true;
      }
    }

    _resize() {
      this._invalidateRects();
      const host = document.getElementById('globe-stage');
      const glCanvas = document.getElementById('globe-canvas');
      const c2dCanvas = document.getElementById('globe-2d-canvas');
      const overlay = document.getElementById('globe-label-canvas');
      if (!host) return;
      const rect = this._getStageRect();
      const dpr = Math.min(window.devicePixelRatio || 1, 2);
      const w = Math.max(1, Math.floor(rect.width * dpr));
      const h = Math.max(1, Math.floor(rect.height * dpr));
      for (const c of [glCanvas, c2dCanvas, overlay]) {
        if (c && (c.width !== w || c.height !== h)) {
          c.width = w;
          c.height = h;
        }
      }
      this._markDirty();
    }

    _bindDom() {
      const section = document.getElementById('tab-globe');
      this._boundSection = section || null;
      if (section) {
        section.addEventListener('click', (ev) => {
          const btn = ev.target && ev.target.closest ? ev.target.closest('[data-gbackend]') : null;
          if (btn && section.contains(btn)) {
            this.setBackendFilter(btn.dataset.gbackend);
          }
        });
        section.querySelectorAll('[data-gmode]').forEach((b) => {
          b.addEventListener('click', () => this.setMode(b.dataset.gmode));
        });
        section.querySelectorAll('[data-gdir]').forEach((b) => {
          b.addEventListener('click', () => this.setDirFilter(b.dataset.gdir));
        });
        section.querySelectorAll('[data-groute]').forEach((b) => {
          b.addEventListener('click', () => this.setRouteMode(b.dataset.groute));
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
              case 'downloadAtlas': this.downloadFreeAtlas('city'); break;
              case 'downloadAsnAtlas': this.downloadFreeAtlas('asn'); break;
              case 'dismissAtlasBanner':
                this.atlasBannerDismissed = true;
                this._syncControls();
                break;
              case 'startDropPin': this.startDropPin(); break;
              case 'resetHomeWan': this.resetHomeToWan(); break;
              case 'exitGlobe': if (window.leaveGlobe) window.leaveGlobe(); break;
              case 'searchHomeLocation': this.searchHomeLocation(true); break;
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
              case 'zoomIn': this.zoomBy(0.84); break;
              case 'zoomOut': this.zoomBy(1.18); break;
              case 'toggleOrbit': this.toggleOrbit(); break;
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
        const hsIn = document.getElementById('globe-home-search');
        if (hsIn) {
          hsIn.addEventListener('input', () => {
            clearTimeout(this._searchDebounce);
            this._searchDebounce = setTimeout(() => this.searchHomeLocation(false), 80);
          });
          hsIn.addEventListener('keydown', (e) => {
            if (e.key === 'Enter') {
              e.preventDefault();
              this.searchHomeLocation(true);
            }
          });
        }
      }

      const stage = document.getElementById('globe-stage');
      this._boundStage = stage || null;
      if (stage) {
        if (this._stageObserver) {
          try { this._stageObserver.disconnect(); } catch (_) {}
          this._stageObserver = null;
        }
        if (typeof ResizeObserver === 'function') {
          this._stageObserver = new ResizeObserver(() => {
            this._invalidateRects();
            if (this.running) this._resize();
          });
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
          this.velLat = 0;
          this.velLon = 0;
          this.flyAnim = null;
          stage.style.cursor = 'grabbing';
          stage.setPointerCapture(e.pointerId);
        });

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
            const degPerPx = 0.16 * Math.max(0.32, (this.dist - 1.0) * 0.55);
            const dLon = -dx * degPerPx;
            const dLat = dy * degPerPx;
            this._panLatLon(dLat, dLon);
            this.velLat = dLat;
            this.velLon = dLon;
            this.autoOrbit = false;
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
        });

        stage.addEventListener('pointerup', (e) => {
          if (!dragging) return;
          dragging = false;
          stage.style.cursor = 'grab';
          try { stage.releasePointerCapture(e.pointerId); } catch (_) {}
          if (!moved) {
            const rect = this._getStageRect();
            this._handleClick(e.clientX - rect.left, e.clientY - rect.top);
          }
        });

        stage.addEventListener('wheel', (e) => {
          if (e.target.closest('.globe-drawer, .globe-table-drawer, .globe-popover')) return;
          e.preventDefault();
          if (this.proj === '3d') {
            const factor = Math.exp(e.deltaY * 0.0011);
            this.dist = GlobeMath.clamp(this.dist * factor, 1.42, 5.2);
            this._markDirty();
          }
        }, { passive: false });
      }

      if (!this._globalListenersBound) {
        this._globalListenersBound = true;
        window.addEventListener('resize', () => {
          this._invalidateRects();
          if (this.running) this._resize();
        });
        document.addEventListener('visibilitychange', () => {
          if (!this.mounted || !document.getElementById('tab-globe')?.isConnected) return;
          if (document.visibilityState === 'hidden') {
            if (this.rafId) {
              cancelAnimationFrame(this.rafId);
              this.rafId = 0;
            }
            if (this._hoverRaf) {
              cancelAnimationFrame(this._hoverRaf);
              this._hoverRaf = 0;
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
        window.addEventListener('offline', () => {
          this._wsStopReason = 'offline';
          this._disconnectWs();
        });
        window.addEventListener('online', () => {
          if (this.running && this.mode === 'live' && this._wsStopReason !== 'auth' && !this.ws) {
            this._wsStopReason = null;
            this._wsAttempt = 0;
            this._wsDeferred = false;
            this._connectWs();
          }
        });
        document.addEventListener('keydown', (e) => {
          if (!this.running || !this.mounted || !document.getElementById('tab-globe')?.isConnected) return;
          const tag = (document.activeElement && document.activeElement.tagName) || '';
          if (tag === 'INPUT' || tag === 'SELECT' || tag === 'TEXTAREA') return;
          switch (e.key) {
            case '1': this.setBackendFilter('all'); break;
            case '2':
            case '3':
            case '4':
            case '5':
            case '6':
            case '7':
            case '8':
            case '9': {
              const seg = document.getElementById('globe-backend-seg');
              const pills = seg ? Array.from(seg.querySelectorAll('[data-gbackend]')) : [];
              const target = pills[Number(e.key) - 1];
              if (target && target.dataset.gbackend) {
                this.setBackendFilter(target.dataset.gbackend);
              } else if (e.key === '2') {
                this.setBackendFilter('qbittorrent');
              }
              break;
            }
            case 'ArrowLeft': case 'a': case 'A':
              this.autoOrbit = false; this._panLatLon(0, -6); this._syncOrbitBtn(); break;
            case 'ArrowRight': case 'd': case 'D':
              this.autoOrbit = false; this._panLatLon(0, 6); this._syncOrbitBtn(); break;
            case 'ArrowUp': case 'w': case 'W':
              this.autoOrbit = false; this._panLatLon(5, 0); this._syncOrbitBtn(); break;
            case 'ArrowDown': case 's': case 'S':
              this.autoOrbit = false; this._panLatLon(-5, 0); this._syncOrbitBtn(); break;
            case '+': case '=':
              this.zoomBy(0.86); break;
            case '-': case '_':
              this.zoomBy(1.16); break;
            case ' ':
              e.preventDefault();
              if (this.mode === 'live') this.toggleLivePause();
              else if (this.mode === 'timelapse') this.toggleTimelapsePlay();
              break;
            case 'h': case 'H':
              this.flyHome(); break;
            case 'm': case 'M':
              this.toggleProjection(); break;
            case 'f': case 'F':
              this.setRouteMode(this.routeMode === 'fiber' ? 'arc' : 'fiber'); break;
            case 'p': case 'P':
              this.togglePrivacy(); break;
            case 'Escape': {
              const cmdPal = document.getElementById('cmd-palette');
              if (e.defaultPrevented || (cmdPal && !cmdPal.classList.contains('hidden'))) break;
              const hadOverlay = Boolean(this.dropPinMode || this.settingsOpen || this.tableOpen || this.selectedKey);
              if (hadOverlay) {
                this.dropPinMode = false;
                this.settingsOpen = false;
                this.tableOpen = false;
                this.selectItem(null);
                this._syncControls();
              } else if (window.leaveGlobe) {
                window.leaveGlobe();
              }
              break;
            }
          }
        });
      }
    }

    _panLatLon(dLat, dLon) {
      this.centerLat = GlobeMath.clamp(this.centerLat + dLat, -82, 82);
      this.centerLon = GlobeMath.wrapLon(this.centerLon + dLon);
      this.quat = GlobeMath.quatForTarget(this.centerLat, this.centerLon);
      this._markDirty();
    }

    zoomBy(factor) {
      if (this.proj !== '3d') return;
      this.dist = GlobeMath.clamp(this.dist * factor, 1.42, 5.2);
      this._markDirty();
    }

    toggleOrbit() {
      this.autoOrbit = !this.autoOrbit;
      this._syncOrbitBtn();
      this._markDirty();
    }

    _syncOrbitBtn() {
      const btn = document.getElementById('globe-orbit-btn');
      if (btn) btn.classList.toggle('active', this.autoOrbit && !this.reducedMotion);
    }

    flyToLatLon(lat, lon, targetDist = 2.4) {
      if (this.proj !== '3d') return;
      const toLat = GlobeMath.clamp(lat, -82, 82);
      const toLon = GlobeMath.wrapLon(lon);
      this._markDirty();
      if (this.reducedMotion) {
        this.centerLat = toLat;
        this.centerLon = toLon;
        this.dist = targetDist;
        this.quat = GlobeMath.quatForTarget(toLat, toLon);
        return;
      }
      this.flyAnim = {
        fromLat: this.centerLat,
        fromLon: this.centerLon,
        toLat,
        dLon: GlobeMath.shortestLonDelta(this.centerLon, toLon),
        fromD: this.dist,
        toD: targetDist,
        start: performance.now(),
        dur: 620,
      };
    }

    flyHome() {
      this.autoOrbit = false;
      this._syncOrbitBtn();
      this.flyToLatLon(this.home.lat, this.home.lon, 2.55);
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
        this._syncOrbitBtn();
        this.flyToLatLon(best.lat, best.lon, 2.05);
        this.selectItem(best.key);
      }
    }

    resetView() {
      this.velLat = 0;
      this.velLon = 0;
      this.autoOrbit = false;
      this._syncOrbitBtn();
      this.flyToLatLon(this.home.lat, this.home.lon, this._idealDefaultDist());
    }

    setMode(mode) {
      this.mode = mode;
      this.selectedKey = null;
      this._markDirty();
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
      this._markDirty();
      this._syncControls();
    }

    setPrivacyMask(enabled) {
      const next = Boolean(enabled);
      if (this.privacyMask === next) return;
      this.privacyMask = next;
      this._markDirty();
      this._syncControls();
      this._renderInspector();
      this._renderTable();
    }

    togglePrivacy() {
      this.setPrivacyMask(!this.privacyMask);
    }

    toggleLivePause() {
      this.livePaused = !this.livePaused;
      if (!this.livePaused) this.replayIdx = -1;
      this._markDirty();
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
      this._markDirty();
      this._syncControls();
    }

    setDirFilter(dir) {
      this.dirFilter = dir;
      this._markDirty();
      this._syncControls();
      this._renderTable();
    }

    setRouteMode(mode) {
      this.routeMode = mode === 'arc' ? 'arc' : 'fiber';
      this._markDirty();
      this._syncControls();
      if (this.selectedKey) this._renderInspector(true);
    }

    setHistoryRange(range) {
      this.historyRange = range;
      this._markDirty();
      this._syncControls();
      if (this.mode !== 'live') this.loadHistory(this.mode);
    }

    setCumLens(lens) {
      this.cumLens = lens;
      this._markDirty();
      this._syncControls();
      this._renderLeaderboard();
    }

    toggleLayer(key) {
      this.layers[key] = !this.layers[key];
      this._markDirty();
      this._syncControls();
    }

    toggleTable() {
      this.tableOpen = !this.tableOpen;
      if (this.tableOpen) {
        this.settingsOpen = false;
        const p = document.getElementById('globe-settings-popover');
        if (p) p.classList.add('hidden');
      }
      const d = document.getElementById('globe-table-drawer');
      if (d) d.classList.toggle('hidden', !this.tableOpen);
      const tb = document.getElementById('globe-table-btn');
      if (tb) tb.classList.toggle('active', this.tableOpen);
      this._renderTable();
    }

    toggleSettings() {
      this.settingsOpen = !this.settingsOpen;
      if (this.settingsOpen) {
        this.selectedKey = null;
        this._renderInspector();
      }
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

    async searchHomeLocation(remote) {
      const inp = document.getElementById('globe-home-search');
      const box = document.getElementById('globe-home-search-results');
      if (!inp || !box) return;
      const q = inp.value.trim();
      if (q.length < 2) {
        box.classList.add('hidden');
        box.replaceChildren();
        return;
      }

      const qLow = q.toLowerCase();
      const offlineHits = [];
      for (const [label, lat, lon] of OFFLINE_CITIES) {
        if (label.toLowerCase().includes(qLow)) {
          offlineHits.push({ label, detail: 'Major City', lat, lon });
        }
        if (offlineHits.length >= 6) break;
      }
      if (offlineHits.length < 6) {
        for (const [name, iso, lat, lon] of GEO_COUNTRIES) {
          if (name.toLowerCase().includes(qLow) || (iso && iso.toLowerCase() === qLow)) {
            offlineHits.push({ label: iso ? `${name}, ${iso}` : name, detail: 'Country', lat, lon });
          }
          if (offlineHits.length >= 8) break;
        }
      }

      const renderList = (rows, showRemoteBtn) => {
        const nodes = [];
        for (const r of rows) {
          const btn = document.createElement('button');
          btn.type = 'button';
          btn.className = 'globe-search-item';
          const left = document.createElement('span');
          left.className = 'trunc';
          left.textContent = r.label;
          const right = document.createElement('span');
          right.className = 'globe-search-meta mono';
          right.textContent = `${Number(r.lat).toFixed(2)}, ${Number(r.lon).toFixed(2)}`;
          btn.append(left, right);
          btn.onclick = () => this.saveHome(r.lat, r.lon, r.label);
          nodes.push(btn);
        }
        if (showRemoteBtn) {
          const more = document.createElement('button');
          more.type = 'button';
          more.className = 'globe-search-item';
          more.style.color = 'var(--info-fg)';
          more.textContent = `Search worldwide for "${q}"...`;
          more.onclick = () => this.searchHomeLocation(true);
          nodes.push(more);
        }
        if (nodes.length === 0) {
          const empty = document.createElement('div');
          empty.className = 'small muted';
          empty.style.padding = '6px 8px';
          empty.textContent = 'No matching locations found.';
          nodes.push(empty);
        }
        box.replaceChildren(...nodes);
        box.classList.remove('hidden');
      };

      if (!remote) {
        renderList(offlineHits, true);
        return;
      }

      const btn = document.getElementById('globe-home-search-btn');
      if (btn) { btn.disabled = true; btn.textContent = 'Searching...'; }
      try {
        const data = await this._apiJson(`/api/v1/globe/geocode?q=${encodeURIComponent(q)}`);
        const remoteRows = (data && data.results) || [];
        const merged = [...remoteRows];
        for (const off of offlineHits) {
          if (!merged.some((r) => Math.abs(r.lat - off.lat) < 0.25 && Math.abs(r.lon - off.lon) < 0.25)) {
            merged.push(off);
          }
        }
        renderList(merged.slice(0, 8), false);
      } catch (e) {
        renderList(offlineHits, false);
        this._toast('Worldwide lookup unavailable: ' + e.message, 'warn');
      } finally {
        if (btn) { btn.disabled = false; btn.textContent = 'Search'; }
      }
    }

    async saveHome(lat, lon, label) {
      const latNum = Number(lat);
      const lonNum = Number(lon);
      if (
        lat === '' ||
        lon === '' ||
        lat == null ||
        lon == null ||
        !Number.isFinite(latNum) ||
        !Number.isFinite(lonNum)
      ) {
        this._toast('Disable Privacy Mask or enter valid coordinates before saving Home', 'warn');
        return;
      }
      try {
        const res = await this._apiJson('/api/v1/globe/home', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ lat: latNum, lon: lonNum, label: String(label || 'Local Node') }),
        });
        this.home = res;
        this.dropPinMode = false;
        this._initialHomeSnapped = true;
        const box = document.getElementById('globe-home-search-results');
        if (box) { box.classList.add('hidden'); box.replaceChildren(); }
        this.settingsOpen = false;
        const p = document.getElementById('globe-settings-popover');
        if (p) p.classList.add('hidden');
        this._toast(
          this.privacyMask
            ? 'Home Anchor updated (Masked)'
            : `Home Anchor placed at ${res.label} (${res.lat.toFixed(2)}, ${res.lon.toFixed(2)})`,
          'ok'
        );
        this.flyHome();
        this._syncControls();
      } catch (e) {
        this._toast('Failed setting home: ' + e.message, 'bad');
      }
    }

    async resetHomeToWan() {
      try {
        const res = await this._apiJson('/api/v1/globe/home', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ auto: true }),
        });
        this.home = res;
        this.dropPinMode = false;
        this._initialHomeSnapped = true;
        const box = document.getElementById('globe-home-search-results');
        if (box) { box.classList.add('hidden'); box.replaceChildren(); }
        this.settingsOpen = false;
        const p = document.getElementById('globe-settings-popover');
        if (p) p.classList.add('hidden');
        this._toast(`Anchored to WAN location: ${res.label} (${res.lat.toFixed(2)}, ${res.lon.toFixed(2)})`, 'ok');
        this.flyHome();
        this._syncControls();
      } catch (e) {
        this._toast('Failed resolving WAN location: ' + e.message, 'bad');
      }
    }

    async downloadFreeAtlas(kind = 'city') {
      const k = kind === 'asn' ? 'asn' : 'city';
      const btn = document.getElementById('globe-atlas-dl-btn');
      const asnBtn = document.getElementById('globe-asn-dl-btn');
      const bannerBtn = document.getElementById('globe-atlas-banner-btn');
      const st = document.getElementById('globe-atlas-status');
      const asnSt = document.getElementById('globe-asn-status');
      if (k === 'asn') {
        if (asnBtn) { asnBtn.disabled = true; asnBtn.textContent = 'Downloading & verifying ASN MMDB...'; }
      } else {
        if (btn) { btn.disabled = true; btn.textContent = 'Downloading & verifying MMDB...'; }
        if (bannerBtn) { bannerBtn.disabled = true; bannerBtn.textContent = 'Installing...'; }
      }
      try {
        const res = await this._apiJson('/api/v1/globe/atlas/download', {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ kind: k }),
        });
        this.atlas = res;
        this._toast(
          k === 'asn'
            ? 'DB-IP Lite ASN/ISP Atlas installed & activated!'
            : 'DB-IP Lite City Atlas installed & activated!',
          'ok'
        );
        if (k === 'asn') {
          if (asnSt) asnSt.textContent = 'ASN/ISP Active · DB-IP Lite ASN';
        } else if (st) {
          st.textContent = `City MMDB Active · ${res.attribution}`;
        }
        if (this.mode === 'live' && this.ws && this.ws.readyState === WebSocket.OPEN) {
          this.ws.send(JSON.stringify({
            hash: this.hashFilter || null,
            backend: this.backendFilter === 'all' ? 'all' : this.backendFilter,
          }));
        }
      } catch (e) {
        this._toast('Atlas download failed: ' + e.message, 'bad');
      } finally {
        if (btn) { btn.disabled = false; btn.textContent = 'Download Free City Atlas (DB-IP Lite)'; }
        if (asnBtn) { asnBtn.disabled = false; asnBtn.textContent = 'Download Free ASN/ISP Atlas (DB-IP Lite)'; }
        if (bannerBtn) { bannerBtn.disabled = false; bannerBtn.textContent = 'Install City Atlas'; }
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
        this._markDirty();
      } catch (e) {
        this._toast('Ban failed: ' + e.message, 'bad');
      }
    }

    async _refreshStatus() {
      try {
        const st = await this._apiJson('/api/v1/globe/status');
        if (st.home) this.home = st.home;
        if (st.atlas) this.atlas = st.atlas;
        this._markDirty();
        this._syncControls();
      } catch (_) {}
    }

    async loadHistory(mode) {
      const m = mode === 'timelapse' ? 'timelapse' : 'cumulative';
      let url = `/api/v1/globe/history?mode=${m}&range=${encodeURIComponent(this.historyRange)}`;
      if (this.hashFilter) url += `&hash=${encodeURIComponent(this.hashFilter)}`;
      if (this.backendFilter && this.backendFilter !== 'all') url += `&backend=${encodeURIComponent(this.backendFilter)}`;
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
        this._markDirty();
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
      this._markDirty();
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
      this._markDirty();
      this._syncControls();
      this._renderTable();
    }

    _readToken() {
      return (
        localStorage.getItem('monarr_token') ||
        sessionStorage.getItem('monarr_token') ||
        localStorage.getItem('monarr_bearer') ||
        sessionStorage.getItem('monarr_bearer') ||
        ''
      );
    }

    async _mintWsTicket(tok) {
      try {
        const r = await fetch('/api/v1/auth/ws-ticket', {
          method: 'POST',
          credentials: 'include',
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
        this._wsStopReason = 'offline';
        return;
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
      const sched = [1000, 2000, 4000, 8000, 16000, 30000];
      const base = sched[Math.min(this._wsAttempt || 0, sched.length - 1)];
      this._wsAttempt = (this._wsAttempt || 0) + 1;
      const delay = Math.round(base * (0.75 + Math.random() * 0.5));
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

    async _connectWs() {
      const myGen = ++this._wsGen;
      this._clearWsResources();
      this._wsOpened = false;
      this._wsStopReason = null;
      this._wsDeferred = false;

      if (!this.running || this.mode !== 'live') return;
      if (!navigator.onLine) {
        this._wsStopReason = 'offline';
        return;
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
          this._wsStopReason = 'auth';
          return;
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
      if (this.hashFilter) qp.push('hash=' + encodeURIComponent(this.hashFilter));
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
        if (msg.type === 'snapshot' && msg.data) {
          const s = msg.data;
          this.home = s.home || this.home;
          if (!this._initialHomeSnapped && this.home) {
            this._initialHomeSnapped = true;
            this.centerLat = GlobeMath.clamp(this.home.lat ?? 40.71, -82, 82);
            this.centerLon = GlobeMath.wrapLon(this.home.lon ?? -74.01);
            this.quat = GlobeMath.quatForTarget(this.centerLat, this.centerLon);
          }
          this.atlas = s.atlas || this.atlas;
          this.backends = s.backends || this.backends;
          this.stats = s.stats || {};
          this.torrents = s.torrents || [];
          this.livePeers.clear();
          for (const p of (s.peers || [])) {
            this.livePeers.set(`${p.torrent_hash}:${p.peer_token}`, p);
          }
          this._pushPulses(s.pulses || []);
          this._recordReplayFrame();
          this._markDirty();
          this._scheduleLiveUiSync(true);
        } else if (msg.type === 'delta') {
          if (msg.home) this.home = msg.home;
          if (msg.backends) this.backends = msg.backends;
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
        if (!navigator.onLine) {
          this._wsStopReason = 'offline';
          return;
        }
        if (ev && (ev.code === 4401 || ev.code === 4403 || ev.code === 1008)) {
          this._wsStopReason = 'auth';
          return;
        }
        if (!this._wsOpened && !tok) {
          const probe = await this._probeAuthMe();
          if (myGen !== this._wsGen || !this.running || this.mode !== 'live') return;
          if (probe.status === 'auth') {
            this._wsStopReason = 'auth';
            return;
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
        if (!this.running || (this.livePaused && !doFull)) return;
        if (this.tableOpen || this.selectedKey) {
          this._buildDisplayItems();
        }
        if (doFull) {
          this._syncControls();
        } else {
          this._syncStatsOnly();
          this._syncBackendPills();
          this._renderCallouts();
        }
        if (this.tableOpen) this._renderTable();
        if (this.selectedKey) this._renderInspector(true);
      }, 240);
    }

    _disconnectWs() {
      this._wsGen++;
      this._clearWsResources();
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
            const showArc = state !== 'choked' || this.layers.idleTethers || this.selectedKey === b.key;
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
              isStarlink: b.peers.some((p) => StarlinkShell.isStarlinkNetwork(p.network_label)),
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
            const h = GlobeMath.hashStr(p.peer_token || String(idx));
            const ang = idx * GOLDEN_ANGLE + (h % 360) * 0.002;
            const rad = 0.28 * Math.sqrt(idx);
            lat = GlobeMath.clamp(lat + Math.sin(ang) * rad, -88, 88);
            lon = GlobeMath.wrapLon(lon + Math.cos(ang) * rad);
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
        showArc: !isIdle || this.layers.idleTethers || this.selectedKey === key,
        isStarlink: StarlinkShell.isStarlinkNetwork(p.network_label),
        nodeSize: isIdle ? 6.2 : 7.0 + st.strength * 4.5,
        isHistory: Boolean(p.isHistory),
        ...st,
      };
    }

    _stateStyle(state, rateIn, rateOut, pal) {
      const mag = GlobeMath.logScore(rateIn + rateOut);
      const isIdle = state === 'choked' || state === 'snubbed';
      let colorHex = pal.choked;
      let colorRgb = pal.chokedRgb;
      let pulseDir = 0;
      if (state === 'feeding_us') {
        colorHex = pal.inbound; colorRgb = pal.inboundRgb; pulseDir = -1;
      } else if (state === 'we_feed') {
        colorHex = pal.outbound; colorRgb = pal.outboundRgb; pulseDir = 1;
      } else if (state === 'bidirectional') {
        colorHex = pal.both; colorRgb = pal.bothRgb; pulseDir = -1;
      }
      return {
        strength: mag,
        width: isIdle ? 1.25 : 1.45 + mag * 2.75,
        alpha: isIdle ? 0.28 : 0.42 + mag * 0.52,
        pulseSpeed: 0.26 + Math.pow(mag, 0.6) * 0.58,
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
      let tlStepped = false;
      if (this.mode === 'timelapse' && this.tlPlaying && this.timelapse?.buckets?.length) {
        const stepMs = 950 / this.tlSpeed;
        if (now - this.tlLastStep >= stepMs) {
          this.tlLastStep = now;
          this.tlIndex++;
          if (this.tlIndex >= this.timelapse.buckets.length) {
            this.tlIndex = this.timelapse.buckets.length - 1;
            this.tlPlaying = false;
          }
          tlStepped = true;
          this._syncControls();
        }
      }

      let cameraMoved = false;
      if (this.proj === '3d') {
        if (this.flyAnim) {
          const t = GlobeMath.clamp((now - this.flyAnim.start) / this.flyAnim.dur, 0, 1);
          const ease = 1 - Math.pow(1 - t, 3);
          this.centerLat = this.flyAnim.fromLat + (this.flyAnim.toLat - this.flyAnim.fromLat) * ease;
          this.centerLon = GlobeMath.wrapLon(this.flyAnim.fromLon + this.flyAnim.dLon * ease);
          this.dist = this.flyAnim.fromD + (this.flyAnim.toD - this.flyAnim.fromD) * ease;
          this.quat = GlobeMath.quatForTarget(this.centerLat, this.centerLon);
          if (t >= 1) this.flyAnim = null;
          cameraMoved = true;
        } else if (Math.abs(this.velLat) > 1e-3 || Math.abs(this.velLon) > 1e-3) {
          this._panLatLon(this.velLat, this.velLon);
          this.velLat *= 0.91;
          this.velLon *= 0.91;
          if (Math.abs(this.velLat) <= 1e-3) this.velLat = 0;
          if (Math.abs(this.velLon) <= 1e-3) this.velLon = 0;
          cameraMoved = true;
        } else if (this.autoOrbit && !this.reducedMotion && !this.selectedKey) {
          this._panLatLon(0, 0.04);
          cameraMoved = true;
        }
      }

      const pal = themePalette();
      const use2D = this.proj === '2d' || this.use2DFallback || !this.glRenderer;
      const termBucket = this.layers.terminator ? Math.floor(Date.now() / 15000) : -1;
      const hasRipples = Boolean(this.layers.ripples && this.ripples.length > 0);
      const hasPulses = Boolean(this.layers.pulses && !this.reducedMotion && this._hasActivePulses);
      const hasSats = Boolean(this.layers.satellites && !this.reducedMotion);
      const envChanged = pal.light !== this._lastThemeLight || termBucket !== this._lastTermBucket;

      if (this.proj === '3d' && !use2D && !this._dirty && !cameraMoved && !tlStepped && !hasRipples && !hasPulses && !hasSats && !envChanged) {
        return;
      }

      this._lastThemeLight = pal.light;
      this._lastTermBucket = termBucket;
      this._dirty = false;

      const { items, sunEpoch } = this._buildDisplayItems();
      const homeVec = GlobeMath.latLonToVec(this.home.lat, this.home.lon);
      const sats = this.layers.satellites ? StarlinkShell.computeSatellites(now * 0.001) : [];
      const homeSat = (this.layers.satellites && this.layers.homeStarlink)
        ? StarlinkShell.pickOverheadSatellite(sats, homeVec)
        : null;
      const activeSatMap = new Map();
      if (homeSat) activeSatMap.set(homeSat.id, homeSat);

      if (this.routeMode === 'fiber' && this.fiberRouter && this.fiberRouter.ready) {
        this.fiberRouter.setHome(this.home.lat, this.home.lon);
        const cap = Math.min(items.length, MAX_ARCS);
        for (let i = 0; i < cap; i++) {
          const it = items[i];
          if (it.showArc) {
            it.route = this.fiberRouter.routeTo(
              it.lat,
              it.lon,
              `${it.lat.toFixed(2)},${it.lon.toFixed(2)}`
            );
            const peerSat = (this.layers.satellites && it.isStarlink)
              ? StarlinkShell.pickOverheadSatellite(sats, GlobeMath.latLonToVec(it.lat, it.lon))
              : null;
            if (peerSat) activeSatMap.set(peerSat.id, peerSat);
            if ((homeSat || peerSat) && it.route) {
              it.hybrid = this.fiberRouter.buildHybridPath(
                it.route,
                homeVec,
                GlobeMath.latLonToVec(it.lat, it.lon),
                homeSat,
                peerSat
              );
            } else {
              it.hybrid = null;
            }
          }
        }
      }
      this.renderedItems = items;

      const scene = {
        quat: this.quat,
        dist: this.dist,
        sunDir: this.layers.terminator ? GlobeMath.subsolarDir(sunEpoch) : [0.5, 0.3, 0.8],
        useTerminator: this.layers.terminator,
        showBorders: this.layers.borders,
        showSubsea: this.layers.subseaCables,
        showOverland: this.layers.overlandCables,
        showSatellites: this.layers.satellites,
        routeMode: this.routeMode,
        starlinkSats: sats,
        activeSatIds: new Set(activeSatMap.keys()),
        activeSats: Array.from(activeSatMap.values()),
        palette: pal,
        selectedKey: this.selectedKey,
        reducedMotion: this.reducedMotion,
      };

      if (this.proj === '3d') {
        const homeVec = GlobeMath.latLonToVec(this.home.lat, this.home.lon);
        const homeRot = GlobeMath.quatRotateVec(this.quat, homeVec);
        const farSide = homeRot[2] <= 0.08;
        if (farSide !== this._homeFarSide) {
          this._homeFarSide = farSide;
          const btn = document.getElementById('globe-snap-home-btn');
          const lbl = document.getElementById('globe-snap-home-label');
          if (btn) btn.classList.toggle('is-farside', farSide);
          if (lbl) lbl.textContent = farSide ? 'Snap to Home (Far Side)' : 'Snap to Home';
        }
      } else if (this._homeFarSide) {
        this._homeFarSide = false;
        const btn = document.getElementById('globe-snap-home-btn');
        const lbl = document.getElementById('globe-snap-home-label');
        if (btn) btn.classList.remove('is-farside');
        if (lbl) lbl.textContent = 'Snap to Home';
      }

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
      const homeVec = GlobeMath.latLonToVec(this.home.lat, this.home.lon);
      const arcFloats = [];
      const nodeFloats = [];

      // Home beacon
      nodeFloats.push(
        homeVec[0] * 1.006, homeVec[1] * 1.006, homeVec[2] * 1.006,
        12.5,
        pal.homeRgb[0], pal.homeRgb[1], pal.homeRgb[2], 0.98,
        2.0
      );

      const segs = 24;
      const nowSec = now * 0.001;
      const arcCap = Math.min(items.length, MAX_ARCS);
      let anyActivePulses = false;

      for (let idx = 0; idx < items.length; idx++) {
        const it = items[idx];
        const pVec = GlobeMath.latLonToVec(it.lat, it.lon);
        const dim = this.selectedKey && this.selectedKey !== it.key ? 0.16 : 1.0;

        nodeFloats.push(
          pVec[0] * 1.006, pVec[1] * 1.006, pVec[2] * 1.006,
          it.nodeSize,
          it.colorRgb[0], it.colorRgb[1], it.colorRgb[2], (it.isCluster ? 0.96 : 0.90) * dim,
          0.0
        );
        if (it.isCluster || this.selectedKey === it.key || this.hoverKey === it.key) {
          nodeFloats.push(
            pVec[0] * 1.006, pVec[1] * 1.006, pVec[2] * 1.006,
            it.nodeSize * 1.85,
            it.colorRgb[0], it.colorRgb[1], it.colorRgb[2], 0.78 * dim,
            1.0
          );
        }

        if (idx < arcCap && it.showArc) {
          if (this.routeMode === 'fiber' && it.route && it.route.pts3D && it.route.pts3D.length >= 2) {
            const lanes = it.state === 'bidirectional' ? [-0.0024, 0.0024] : [0];
            const halfW = it.width * 0.72;
            const offsetSurfacePt = (p, tan, off) => {
              if (off === 0) return p;
              const latV = GlobeMath.cross(p, tan);
              const ll = Math.hypot(latV[0], latV[1], latV[2]);
              if (ll <= 1e-6) return p;
              return [
                p[0] + (latV[0] / ll) * off,
                p[1] + (latV[1] / ll) * off,
                p[2] + (latV[2] / ll) * off,
              ];
            };
            const fPts = it.hybrid ? it.hybrid.fiberPts3D : it.route.pts3D;
            const beams = it.hybrid ? it.hybrid.beamSegs3D : [];
            for (let li = 0; li < lanes.length; li++) {
              const laneOff = lanes[li];
              const rgb = lanes.length === 2
                ? (li === 0 ? pal.inboundRgb : pal.outboundRgb)
                : it.colorRgb;
              const al = it.alpha * 0.92 * dim;
              for (let s = 0; s < fPts.length - 1; s++) {
                const p0 = fPts[s];
                const p1 = fPts[s + 1];
                const tan = [p1[0] - p0[0], p1[1] - p0[1], p1[2] - p0[2]];
                const a = offsetSurfacePt(p0, tan, laneOff);
                const b = offsetSurfacePt(p1, tan, laneOff);
                this._pushRibbonSegment(arcFloats, a, b, halfW, rgb, al);
              }
              for (let bi = 0; bi < beams.length; bi++) {
                const p0 = beams[bi][0];
                const p1 = beams[bi][1];
                const tan = [p1[0] - p0[0], p1[1] - p0[1], p1[2] - p0[2]];
                const a = offsetSurfacePt(p0, tan, laneOff);
                const b = offsetSurfacePt(p1, tan, laneOff);
                this._pushRibbonSegment(arcFloats, a, b, Math.max(1.1, halfW * 0.85), pal.satBeamRgb, Math.min(1, al * 1.1));
              }
              if (this.layers.pulses && !this.reducedMotion && it.pulseDir !== 0) {
                anyActivePulses = true;
                const dir = lanes.length === 2 ? (li === 0 ? -1 : 1) : it.pulseDir;
                const numPulses = it.strength > 0.6 ? 2 : 1;
                for (let k = 0; k < numPulses; k++) {
                  const ph = (nowSec * it.pulseSpeed + it.phaseOffset + k / numPulses) % 1;
                  const t = dir > 0 ? ph : 1 - ph;
                  const pt = it.hybrid
                    ? this.fiberRouter.samplePolyline3D(it.hybrid.fullPts3D, it.hybrid.cumLen, it.hybrid.totalLen, t, laneOff, false)
                    : this.fiberRouter.samplePointAtFraction(it.route, t, laneOff);
                  nodeFloats.push(
                    pt[0], pt[1], pt[2],
                    4.8 + it.strength * 2.6,
                    rgb[0], rgb[1], rgb[2], 0.96 * dim,
                    0.0
                  );
                }
              }
            }
            if ((this.selectedKey === it.key || this.hoverKey === it.key) && it.route.junctionVecs) {
              for (const jv of it.route.junctionVecs) {
                nodeFloats.push(
                  jv[0] * 1.006, jv[1] * 1.006, jv[2] * 1.006,
                  6.5,
                  pal.haveRgb[0], pal.haveRgb[1], pal.haveRgb[2], 0.92,
                  1.0
                );
              }
            }
          } else {
            const h = GlobeMath.arcHeight(homeVec, pVec);
            const lanes = it.state === 'bidirectional' ? [-0.009, 0.009] : [0];
            const halfW = it.width * 0.72;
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
                const env = 0.42 + 0.58 * Math.sin(Math.PI * ((t0 + t1) * 0.5));
                const al = it.alpha * env * dim;
                this._pushRibbonSegment(arcFloats, a, b, halfW, rgb, al);
              }

              if (this.layers.pulses && !this.reducedMotion && it.pulseDir !== 0) {
                anyActivePulses = true;
                const dir = lanes.length === 2 ? (li === 0 ? -1 : 1) : it.pulseDir;
                const numPulses = it.strength > 0.6 ? 2 : 1;
                for (let k = 0; k < numPulses; k++) {
                  const ph = (nowSec * it.pulseSpeed + it.phaseOffset + k / numPulses) % 1;
                  const t = dir > 0 ? ph : 1 - ph;
                  const pt = GlobeMath.slerpArcPoint(homeVec, pVec, t, h, laneOff);
                  nodeFloats.push(
                    pt[0], pt[1], pt[2],
                    4.8 + it.strength * 2.6,
                    rgb[0], rgb[1], rgb[2], 0.96 * dim,
                    0.0
                  );
                }
              }
            }
          }
        }
      }

      // Starlink LEO satellites in space (r = 1.105, DPR-scaled solar-wing icons)
      if (scene.showSatellites && scene.starlinkSats) {
        const dpr = Math.min(window.devicePixelRatio || 1, 2);
        const ambSize = 10.5 * dpr;
        const actSize = 15.5 * dpr;
        const ringSize = 22.0 * dpr;
        for (const sat of scene.starlinkSats) {
          const isActive = scene.activeSatIds && scene.activeSatIds.has(sat.id);
          if (isActive) {
            nodeFloats.push(
              sat.vec[0], sat.vec[1], sat.vec[2],
              actSize,
              pal.satActiveRgb[0], pal.satActiveRgb[1], pal.satActiveRgb[2], 1.0,
              3.0
            );
            nodeFloats.push(
              sat.vec[0], sat.vec[1], sat.vec[2],
              ringSize,
              pal.satBeamRgb[0], pal.satBeamRgb[1], pal.satBeamRgb[2], 0.88,
              1.0
            );
          } else {
            nodeFloats.push(
              sat.vec[0], sat.vec[1], sat.vec[2],
              ambSize,
              pal.satDotRgb[0], pal.satDotRgb[1], pal.satDotRgb[2], 0.92,
              3.0
            );
          }
        }
        if (scene.activeSats) {
          for (const sat of scene.activeSats) {
            if (!sat.synth) continue;
            nodeFloats.push(
              sat.vec[0], sat.vec[1], sat.vec[2],
              actSize,
              pal.satActiveRgb[0], pal.satActiveRgb[1], pal.satActiveRgb[2], 1.0,
              3.0
            );
            nodeFloats.push(
              sat.vec[0], sat.vec[1], sat.vec[2],
              ringSize,
              pal.satBeamRgb[0], pal.satBeamRgb[1], pal.satBeamRgb[2], 0.88,
              1.0
            );
          }
        }
      }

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

      this._hasActivePulses = anyActivePulses;
      scene.arcVerts = new Float32Array(arcFloats);
      scene.nodeData = new Float32Array(nodeFloats);
      this.glRenderer?.render(scene);
    }

    _drawPillLabel(ctx, text, x, y, bgFill, borderCol, textCol) {
      const padX = 7;
      const boxH = 19;
      const tw = this._measureTextWidth(ctx, ctx.font, text);
      const boxW = tw + padX * 2;
      const bx = x + 10;
      const by = y - boxH * 0.5;
      const r = 5;

      ctx.beginPath();
      ctx.moveTo(bx + r, by);
      ctx.lineTo(bx + boxW - r, by);
      ctx.quadraticCurveTo(bx + boxW, by, bx + boxW, by + r);
      ctx.lineTo(bx + boxW, by + boxH - r);
      ctx.quadraticCurveTo(bx + boxW, by + boxH, bx + boxW - r, by + boxH);
      ctx.lineTo(bx + r, by + boxH);
      ctx.quadraticCurveTo(bx, by + boxH, bx, by + boxH - r);
      ctx.lineTo(bx, by + r);
      ctx.quadraticCurveTo(bx, by, bx + r, by);
      ctx.closePath();

      ctx.fillStyle = bgFill;
      ctx.fill();
      if (borderCol) {
        ctx.strokeStyle = borderCol;
        ctx.lineWidth = 1;
        ctx.stroke();
      }
      ctx.fillStyle = textCol;
      ctx.fillText(text, bx + padX, y + 0.5);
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

      const pal = scene.palette;
      const use2D = this.proj === '2d' || this.use2DFallback || !this.glRenderer;
      const project = (lat, lon) => {
        if (use2D) {
          return this.c2dRenderer?.project2D(lat, lon, w, h) || null;
        }
        return this.glRenderer?.projectScreen(GlobeMath.latLonToVec(lat, lon), scene) || null;
      };

      // Reserve priority bounding boxes for Home & active peers before drawing geographic labels
      const reserved = [];
      const hp = this.layers.labels ? project(this.home.lat, this.home.lon) : null;
      if (hp) reserved.push({ x: hp.x, y: hp.y, w: 120, h: 26 });

      const peerDraws = [];
      if (this.layers.labels) {
        for (const it of items.slice(0, 18)) {
          if (peerDraws.length >= 10 && it.key !== this.selectedKey && it.key !== this.hoverKey) continue;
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
          ? GlobeMath.clamp(w / 1200, 0.85, 1.35)
          : GlobeMath.clamp(Math.pow(3.2 / Math.max(1.42, this.dist), 0.78), 0.68, 1.88);
        const geoPlaced = reserved.map((r) => ({
          x: r.x,
          y: r.y,
          hw: (r.w || 110) * 0.5,
          hh: (r.h || 24) * 0.5,
        }));
        const collides = (x, y, hw, hh) =>
          geoPlaced.some((q) => Math.abs(q.x - x) < (q.hw + hw) && Math.abs(q.y - y) < (q.hh + hh));

        ctx.textAlign = 'center';
        ctx.textBaseline = 'middle';

        // Continents (visible at overview zoom, smoothly fading as you zoom in)
        const contAlpha = use2D ? 0.52 : GlobeMath.clamp((this.dist - 2.45) / 0.65, 0, 1) * 0.54;
        if (contAlpha > 0.04) {
          const contPx = GlobeMath.clamp(11.0 * zoomScale, 8.5, 16.0);
          ctx.font = `700 ${contPx.toFixed(1)}px ui-sans-serif, system-ui, -apple-system, sans-serif`;
          ctx.lineWidth = Math.max(2.2, contPx * 0.25);
          ctx.strokeStyle = haloCol;
          ctx.fillStyle = pal.light
            ? `rgba(51,65,85,${contAlpha.toFixed(2)})`
            : `rgba(148,163,184,${contAlpha.toFixed(2)})`;
          for (const [cname, lat, lon] of GEO_CONTINENTS) {
            const p = project(lat, lon);
            if (!p || p.y < 95 || p.y > h - 68) continue;
            if (!use2D && p.z < 0.22) continue;
            const hw = this._measureTextWidth(ctx, ctx.font, cname) * 0.5 + contPx * 0.6;
            const hh = contPx * 0.85;
            if (collides(p.x, p.y, hw, hh)) continue;
            geoPlaced.push({ x: p.x, y: p.y, hw, hh });
            ctx.strokeText(cname, p.x, p.y);
            ctx.fillText(cname, p.x, p.y);
          }
        }

        // Countries (zoom-tiered LOD with zoom-scaled font sizing)
        const maxTier = use2D ? 2 : (this.dist > 3.1 ? 1 : this.dist > 2.25 ? 2 : 3);
        ctx.strokeStyle = haloCol;
        ctx.fillStyle = pal.light ? 'rgba(30,41,59,0.74)' : 'rgba(203,213,225,0.72)';
        let lastTier = 0;
        let fontPx = 10.5;
        for (const [name, _iso, lat, lon, tier] of GEO_COUNTRIES) {
          if (tier > maxTier) continue;
          if (tier !== lastTier) {
            lastTier = tier;
            const basePx = tier === 1 ? 11.5 : tier === 2 ? 10.0 : 9.0;
            const weight = tier === 1 ? 600 : 500;
            fontPx = GlobeMath.clamp(basePx * zoomScale, 7.5, 22.0);
            ctx.font = `${weight} ${fontPx.toFixed(1)}px ui-sans-serif, system-ui, -apple-system, sans-serif`;
            ctx.lineWidth = Math.max(2.0, fontPx * 0.24);
          }
          const p = project(lat, lon);
          if (!p || p.y < 95 || p.y > h - 68) continue;
          if (!use2D && p.z < 0.22) continue;
          const tw = this._measureTextWidth(ctx, ctx.font, name);
          const hw = tw * 0.5 + fontPx * 0.55;
          const hh = fontPx * 0.82;
          if (collides(p.x, p.y, hw, hh)) continue;
          geoPlaced.push({ x: p.x, y: p.y, hw, hh });
          ctx.strokeText(name, p.x, p.y);
          ctx.fillText(name, p.x, p.y);
        }
        ctx.textAlign = 'left';
      }

      // 2. Home & Active Peer Pill Badges
      if (!this.layers.labels) return;
      ctx.font = '600 11px ui-sans-serif, system-ui, -apple-system, sans-serif';
      ctx.textAlign = 'left';
      ctx.textBaseline = 'middle';

      const bgFill = pal.light ? 'rgba(255,255,255,0.90)' : 'rgba(9,13,22,0.86)';
      const borderCol = pal.light ? 'rgba(100,116,139,0.34)' : 'rgba(148,163,184,0.30)';
      const textCol = pal.light ? '#0f172a' : '#e2e8f0';

      if (hp) {
        const lbl = this.privacyMask ? 'Home (Masked)' : this.home.label;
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
        const text = this.privacyMask && !it.isCluster
          ? (it.peer?.country_code || 'Region')
          : it.area_label;
        const activeBorder = (it.key === this.selectedKey || it.key === this.hoverKey) ? it.colorHex : borderCol;
        this._drawPillLabel(ctx, text, p.x, p.y, bgFill, activeBorder, textCol);
      }
    }

    _pickAt(cssX, cssY) {
      const rect = this._getOverlayRect();
      if (!rect.width) return null;
      const scene = { quat: this.quat, dist: this.dist };
      let best = null;
      let bestD = 20;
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
      const nextHover = hit ? hit.key : null;
      if (nextHover !== this.hoverKey) {
        this.hoverKey = nextHover;
        this._markDirty();
      }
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
        const bk = backendNiceName(p.backend);
        const netLabel = p.network_label ? (this.privacyMask ? 'Masked ASN' : p.network_label) : '';
        lines.push(`${bk}${netLabel ? ' · ' + netLabel : ''}`);
        lines.push(`${p.client || 'Peer'} · ↓ ${fmtRate(p.dl_bps)} · ↑ ${fmtRate(p.ul_bps)}`);
        lines.push(`${Math.round((p.progress || 0) * 100)}% · ${p.rtt_ms != null ? p.rtt_ms + ' ms' : p.flags || 'Connected'}`);
      }
      if (this.routeMode === 'fiber' && hit.route) {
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
      tip.style.left = Math.min(window.innerWidth - 270, clientX + 14) + 'px';
      tip.style.top = Math.min(window.innerHeight - 120, clientY + 14) + 'px';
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
        const announced = this.privacyMask ? (hit.peer?.country_code || 'Masked Region') : hit.area_label;
        this._announce(`Selected ${announced}`);
      }
    }

    selectItem(key) {
      if (this.selectedKey !== key) {
        clearTimeout(this._armedBanTimer);
        this._armedBanTimer = 0;
        this._armedBanToken = null;
      }
      this.selectedKey = key;
      this._markDirty();
      this._renderInspector();
      this._renderTable();
    }

    _renderInspector(fromLiveSync = false) {
      const box = document.getElementById('globe-inspector');
      if (!box) return;
      if (!this.selectedKey) {
        box.classList.add('hidden');
        return;
      }
      let it = this.renderedItems.find((x) => x.key === this.selectedKey);
      if (!it && this.livePeers.has(this.selectedKey)) {
        const p = this.livePeers.get(this.selectedKey);
        it = {
          key: this.selectedKey,
          lat: p.lat,
          lon: p.lon,
          area_label: p.area_label || p.country_code || 'Peer',
          dl_bps: p.dl_bps || 0,
          ul_bps: p.ul_bps || 0,
          isCluster: false,
          isHistory: false,
          peer: p,
        };
      }
      if (!it) {
        if (!fromLiveSync) box.classList.add('hidden');
        return;
      }
      const prevScrollTop = box.scrollTop;
      this.settingsOpen = false;
      const pop = document.getElementById('globe-settings-popover');
      if (pop) pop.classList.add('hidden');

      box.classList.remove('hidden');
      const title = document.getElementById('globe-insp-title');
      const sub = document.getElementById('globe-insp-sub');
      const body = document.getElementById('globe-insp-body');
      if (title) title.textContent = this.privacyMask ? (it.peer?.country_code || 'Masked Region') : it.area_label;
      if (sub) {
        sub.textContent = it.isCluster
          ? `${it.count} colocated peers · Zero-IP privacy active`
          : it.isHistory
          ? `Historical Flow Bucket · ${this.privacyMask ? 'Masked' : (it.peer?.geo_key || '')}`
          : `${this.privacyMask ? 'Masked Torrent' : (it.peer?.torrent_name || '')} · ${backendNiceName(it.peer?.backend)}`;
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
          const netVal = p.network_label ? (this.privacyMask ? 'Masked ASN' : p.network_label) : '';
          const net = netVal ? ` · ${netVal}` : '';
          btn.textContent = `${p.client || backendNiceName(p.backend)}${net} · ↓${fmtRate(p.dl_bps)} ↑${fmtRate(p.ul_bps)}`;
          btn.onclick = () => {
            this.flyToLatLon(it.lat, it.lon, 1.85);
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
        addRow('Privacy Mode', 'Zero-IP (No raw IP stored)');
        addRow('Backend', backendNiceName(p.backend));
        if (p.network_label) addRow('Network / ASN', this.privacyMask ? 'Masked ASN' : p.network_label);
        addRow('Client', p.client || 'Unknown');
        addRow('Progress', Math.round((p.progress || 0) * 100) + '%');
        addRow('Download Rate', fmtRate(p.dl_bps));
        addRow('Upload Rate', fmtRate(p.ul_bps));
        addRow('Session Down / Up', `${fmtBytes(p.downloaded_bytes)} / ${fmtBytes(p.uploaded_bytes)}`);
        addRow('RTT / Flags', `${p.rtt_ms != null ? p.rtt_ms + ' ms' : '-'} · ${p.flags || '-'}`);
        addRow('HAVE Ripples', String(p.have_rx_count || 0));
      }

      if (this.routeMode === 'fiber' && this.fiberRouter && this.fiberRouter.ready) {
        this.fiberRouter.setHome(this.home.lat, this.home.lon);
        const route = it.route || this.fiberRouter.routeTo(it.lat, it.lon, `${it.lat.toFixed(2)},${it.lon.toFixed(2)}`);
        if (route) {
          addRow(
            'Est. Fiber Path',
            `${route.totalKm.toLocaleString()} km (${route.subseaKm.toLocaleString()} km subsea · ${route.overlandKm.toLocaleString()} km overland)`
          );
          const cables = route.cables || [];
          const cableTxt = cables.length
            ? cables.slice(0, 4).join(' → ') + (cables.length > 4 ? ` (+${cables.length - 4})` : '')
            : 'Overland Backbone';
          addRow('Subsea Cables', cableTxt);
          const landings = route.landings || [];
          if (landings.length > 0) {
            const landTxt = landings.slice(0, 4).join(' → ') + (landings.length > 4 ? ` (+${landings.length - 4})` : '');
            addRow('Cable Landings', landTxt);
          }
          if (this.layers.satellites && (it.isStarlink || (it.peer && StarlinkShell.isStarlinkNetwork(it.peer.network_label)) || this.layers.homeStarlink)) {
            addRow('Satellite Hop', 'Starlink LEO (53° shell · AS14593)');
          }
          addRow('Path Model', 'Shortest-path physical cable estimate (Zero-IP)');
        }
      }

      if (!it.isCluster && !it.isHistory && it.peer) {
        const p = it.peer;
        const actions = document.createElement('div');
        actions.className = 'flex';
        actions.style.gap = '8px';
        actions.style.marginTop = '10px';
        const banBtn = document.createElement('button');
        banBtn.type = 'button';
        banBtn.className = 'btn sm danger';
        const isArmed = this._armedBanToken === p.peer_token;
        banBtn.textContent = isArmed ? 'Click again to ban' : 'Ban Peer (Token)';
        banBtn.setAttribute('aria-pressed', isArmed ? 'true' : 'false');
        banBtn.onclick = () => {
          if (this._armedBanToken === p.peer_token) {
            clearTimeout(this._armedBanTimer);
            this._armedBanTimer = 0;
            this._armedBanToken = null;
            this.banPeerToken(p.peer_token);
          } else {
            clearTimeout(this._armedBanTimer);
            this._armedBanToken = p.peer_token;
            banBtn.textContent = 'Click again to ban';
            banBtn.setAttribute('aria-pressed', 'true');
            this._armedBanTimer = setTimeout(() => {
              if (this._armedBanToken === p.peer_token) {
                this._armedBanToken = null;
                this._armedBanTimer = 0;
                if (banBtn.isConnected) {
                  banBtn.textContent = 'Ban Peer (Token)';
                  banBtn.setAttribute('aria-pressed', 'false');
                }
              }
            }, 4000);
          }
        };
        const filtBtn = document.createElement('button');
        filtBtn.type = 'button';
        filtBtn.className = 'btn sm';
        filtBtn.textContent = 'Isolate Torrent';
        filtBtn.onclick = () => this.setFilterHash(p.torrent_hash);
        actions.append(banBtn, filtBtn);
        body.appendChild(actions);
      }
      box.scrollTop = prevScrollTop;
    }

    _renderLeaderboard() {
      const card = document.getElementById('globe-leaderboard');
      const stage = document.getElementById('globe-stage');
      if (!card) return;
      if (this.mode !== 'cumulative' || !this.cumulative || (this.cumulative.flows || []).length === 0) {
        card.classList.add('hidden');
        if (stage) stage.classList.remove('has-leaderboard');
        return;
      }
      card.classList.remove('hidden');
      if (stage) stage.classList.add('has-leaderboard');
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
          val.style.color = isSrc ? 'var(--info-fg)' : 'var(--warn-fg)';
          val.textContent = fmtBytes(isSrc ? r.bytes_in : r.bytes_out);
          btn.append(lbl, val);
          btn.onclick = () => {
            this.flyToLatLon(r.lat, r.lon, 2.05);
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
        ctx.fillStyle = i === this.tlIndex ? '#ffffff' : 'rgba(56, 189, 248, 0.80)';
        ctx.fillRect(x, h * 0.5 - hIn, barW - 0.5, hIn);
        ctx.fillStyle = i === this.tlIndex ? '#fde68a' : 'rgba(245, 158, 11, 0.80)';
        ctx.fillRect(x, h * 0.5, barW - 0.5, hOut);
      }
    }

    _renderTable() {
      if (!this.tableOpen) return;
      const tb = document.getElementById('globe-peer-tbody');
      if (!tb) return;
      const wrap = tb.closest('.table-wrap');
      const prevScrollTop = wrap ? wrap.scrollTop : 0;
      const rows = this.renderedItems.slice(0, 120).map((it) => {
        const tr = document.createElement('tr');
        if (this.selectedKey === it.key) tr.className = 'active-row';
        tr.style.cursor = 'pointer';
        tr.onclick = () => {
          this.flyToLatLon(it.lat, it.lon, 2.05);
          this.selectItem(it.key);
        };
        const c1 = document.createElement('td');
        c1.textContent = this.privacyMask ? (it.peer?.country_code || 'Masked') : it.area_label;
        const c2 = document.createElement('td');
        c2.className = 'small';
        c2.textContent = it.isCluster
          ? `${it.count} peers`
          : `${it.peer?.client || 'Peer'} (${backendNiceName(it.peer?.backend)})`;
        const c3 = document.createElement('td');
        c3.className = 'small muted';
        c3.textContent = it.isCluster
          ? 'Cluster'
          : (it.peer?.network_label ? (this.privacyMask ? 'Masked ASN' : it.peer.network_label) : '-');
        const c4 = document.createElement('td');
        c4.className = 'mono small';
        c4.textContent = it.isHistory ? fmtBytes(it.downloaded_bytes) : fmtRate(it.dl_bps);
        const c5 = document.createElement('td');
        c5.className = 'mono small';
        c5.textContent = it.isHistory ? fmtBytes(it.uploaded_bytes) : fmtRate(it.ul_bps);
        const c6 = document.createElement('td');
        c6.className = 'mono small';
        c6.textContent = it.isHistory
          ? '-'
          : `${it.state}${it.peer?.rtt_ms != null ? ' · ' + it.peer.rtt_ms + 'ms' : ''}`;
        tr.append(c1, c2, c3, c4, c5, c6);
        return tr;
      });
      tb.replaceChildren(...rows);
      if (wrap) wrap.scrollTop = prevScrollTop;
    }

    _syncBackendPills() {
      const totalAll = this.backends.reduce((acc, b) => acc + (b.mapped_peers || 0), 0);
      const anyReachable = this.backends.some((b) => b.reachable);
      const seg = document.getElementById('globe-backend-seg');
      if (seg && this.backends.length > 0) {
        const existingKeys = new Set(
          Array.from(seg.querySelectorAll('[data-gbackend]')).map((el) =>
            (el.dataset.gbackend || '').toLowerCase()
          )
        );
        const qbitInstances = this.backends.filter(
          (b) => b.backend === 'qbittorrent' && b.instance_id && b.instance_id.trim() !== ''
        );
        if (qbitInstances.length > 1) {
          for (const inst of qbitInstances) {
            const key = inst.instance_id.trim().toLowerCase();
            if (!existingKeys.has(key)) {
              const btn = document.createElement('button');
              btn.type = 'button';
              btn.className = 'seg-btn';
              btn.dataset.gbackend = key;
              btn.dataset.gdyn = '1';
              btn.setAttribute('role', 'tab');
              btn.setAttribute('aria-selected', 'false');
              const dot = document.createElement('span');
              dot.className = 'globe-dot idle';
              const lbl = document.createElement('span');
              lbl.textContent = inst.label || inst.instance_id;
              const cnt = document.createElement('span');
              cnt.className = 'globe-pill-count';
              cnt.dataset.gcount = key;
              cnt.textContent = '0';
              btn.append(dot, lbl, cnt);
              seg.appendChild(btn);
              existingKeys.add(key);
            }
          }
        }
      }
      document.querySelectorAll('[data-gbackend]').forEach((btn) => {
        const key = (btn.dataset.gbackend || '').toLowerCase();
        const isActive = key === this.backendFilter;
        btn.classList.toggle('active', isActive);
        btn.setAttribute('aria-selected', isActive ? 'true' : 'false');

        const dot = btn.querySelector('.globe-dot');
        const cntEl = btn.querySelector('[data-gcount]');
        if (key === 'all') {
          if (dot) dot.className = 'globe-dot ' + (totalAll > 0 ? 'ok' : anyReachable ? 'idle' : 'bad');
          if (cntEl) cntEl.textContent = String(totalAll);
        } else {
          const matched = this.backends.filter(
            (b) =>
              (b.instance_id && b.instance_id.toLowerCase() === key) ||
              (b.backend && b.backend.toLowerCase() === key)
          );
          const mapped = matched.reduce((acc, b) => acc + (b.mapped_peers || 0), 0);
          const reachable = matched.some((b) => b.reachable);
          if (dot) {
            if (matched.length === 0) dot.className = 'globe-dot idle';
            else if (!reachable) dot.className = 'globe-dot bad';
            else if (mapped > 0) dot.className = 'globe-dot ok';
            else dot.className = 'globe-dot idle';
          }
          if (cntEl) cntEl.textContent = String(mapped);
        }
      });
    }

    _renderCallouts() {
      const atlasBanner = document.getElementById('globe-atlas-banner');
      if (atlasBanner) {
        const showAtlas = Boolean(this.atlas && !this.atlas.city_loaded && !this.atlasBannerDismissed && this.mode === 'live');
        atlasBanner.classList.toggle('hidden', !showAtlas);
      }

      const setupDot = document.getElementById('globe-setup-dot');
      if (setupDot) {
        const needsSetup = Boolean(this.atlas && !this.atlas.city_loaded);
        setupDot.classList.toggle('hidden', !needsSetup);
      }

      const emptyCard = document.getElementById('globe-empty-banner');
      if (!emptyCard) return;
      const titleEl = document.getElementById('globe-empty-title');
      const descEl = document.getElementById('globe-empty-desc');
      const actEl = document.getElementById('globe-empty-actions');

      let showEmpty = false;
      let title = '';
      let desc = '';
      const actions = [];

      if (this.mode === 'live') {
        const visibleCount = this.renderedItems.length;
        if (visibleCount === 0 && (this.backends.length > 0 || this.stats.total_peers === 0)) {
          showEmpty = true;
          const activeEntry = this.backends.find(
            (b) =>
              (b.instance_id && b.instance_id.toLowerCase() === this.backendFilter) ||
              (b.backend && b.backend.toLowerCase() === this.backendFilter)
          );
          const activeName =
            this.backendFilter === 'all'
              ? 'All clients'
              : activeEntry?.label || backendNiceName(this.backendFilter);
          if (this.dirFilter !== 'all' && (this.stats.mapped_peers || 0) > 0) {
            title = `No peers match "${this.dirFilter.replace('_', ' ')}" filter`;
            desc = `${this.stats.mapped_peers} mapped peers are connected under ${activeName}.`;
            actions.push({ label: 'Show All Directions', fn: () => this.setDirFilter('all'), primary: true });
          } else {
            const backendKey = (b) =>
              ((b.instance_id && b.instance_id.trim()) || b.backend || '').toLowerCase();
            const otherWithPeers = this.backends.find(
              (b) => backendKey(b) !== this.backendFilter && (b.mapped_peers || 0) > 0
            );
            if (this.backendFilter !== 'all' && otherWithPeers) {
              title = `${activeName} has 0 connected peers right now`;
              desc = `${otherWithPeers.label} currently has ${otherWithPeers.mapped_peers} active peers on ${otherWithPeers.active_torrents} torrent(s).`;
              actions.push({
                label: `Switch to ${otherWithPeers.label} (${otherWithPeers.mapped_peers})`,
                fn: () => this.setBackendFilter(backendKey(otherWithPeers)),
                primary: true,
              });
              actions.push({ label: 'Show All Clients', fn: () => this.setBackendFilter('all'), primary: false });
            } else if ((this.stats.private_peers || 0) + (this.stats.unmapped_peers || 0) > 0) {
              const hidden = (this.stats.private_peers || 0) + (this.stats.unmapped_peers || 0);
              title = `${hidden} peer(s) hidden or unmapped`;
              desc = 'Private/LAN IPs are excluded by Zero-IP privacy, or peers lacked GeoIP location.';
              if (this.atlas && !this.atlas.city_loaded) {
                actions.push({ label: 'Install City Atlas', fn: () => this.downloadFreeAtlas(), primary: true });
              }
            } else {
              title = `${activeName}: waiting for peer connections`;
              desc = 'Transfers are idle right now. As soon as a torrent exchanges pieces or handshakes with remote peers, arcs and nodes will appear automatically.';
            }
          }
        }
      } else if (this.mode === 'timelapse') {
        const buckets = this.timelapse?.buckets || [];
        if (buckets.length === 0) {
          showEmpty = true;
          title = `No Time-Lapse samples in ${this.historyRange}`;
          desc = 'Flow deltas flush to SQLite every 60 seconds while transfers exchange traffic.';
          actions.push({ label: 'Back to Live View', fn: () => this.setMode('live'), primary: true });
        }
      } else if (this.mode === 'cumulative') {
        const flows = this.cumulative?.flows || [];
        if (flows.length === 0) {
          showEmpty = true;
          title = `No historical flows in ${this.historyRange}`;
          desc = 'Historical city totals accumulate automatically while torrents transfer data.';
          actions.push({ label: 'Back to Live View', fn: () => this.setMode('live'), primary: true });
        }
      }

      emptyCard.classList.toggle('hidden', !showEmpty);
      if (showEmpty) {
        if (titleEl) titleEl.textContent = title;
        if (descEl) descEl.textContent = desc;
        if (actEl) {
          actEl.replaceChildren(...actions.map((a) => {
            const b = document.createElement('button');
            b.type = 'button';
            b.className = a.primary ? 'btn sm primary' : 'btn sm';
            b.textContent = a.label;
            b.onclick = a.fn;
            return b;
          }));
        }
      }
    }

    _syncStatsOnly() {
      const s = this.replayIdx >= 0 && this.replayRing[this.replayIdx]
        ? this.replayRing[this.replayIdx].stats
        : this.stats;
      const elMapped = document.getElementById('globe-stat-mapped');
      const elDl = document.getElementById('globe-stat-dl');
      const elUl = document.getElementById('globe-stat-ul');
      const elPriv = document.getElementById('globe-stat-private');
      if (elMapped) {
        const mp = s.mapped_peers ?? 0;
        const at = s.active_torrents ?? 0;
        elMapped.textContent = `${mp} peer${mp === 1 ? '' : 's'} · ${at} torrent${at === 1 ? '' : 's'}`;
      }
      if (elDl) elDl.textContent = '↓ ' + fmtRate(s.total_dl_bps || 0);
      if (elUl) elUl.textContent = '↑ ' + fmtRate(s.total_ul_bps || 0);
      if (elPriv) {
        const hid = (s.private_peers || 0) + (s.unmapped_peers || 0);
        elPriv.textContent = `Local/Unmapped: ${hid}`;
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
      this._syncBackendPills();
      this._syncOrbitBtn();
      this._renderCallouts();
      const tblDrawer = document.getElementById('globe-table-drawer');
      if (tblDrawer) tblDrawer.classList.toggle('hidden', !this.tableOpen);
      const tblBtn = document.getElementById('globe-table-btn');
      if (tblBtn) tblBtn.classList.toggle('active', this.tableOpen);
      const setPop = document.getElementById('globe-settings-popover');
      if (setPop) setPop.classList.toggle('hidden', !this.settingsOpen);
      const rSlider = document.getElementById('globe-replay-slider');
      if (rSlider) {
        rSlider.max = String(Math.max(0, this.replayRing.length - 1));
        rSlider.value = this.replayIdx >= 0 ? String(this.replayIdx) : rSlider.max;
      }

      const stageEl = document.getElementById('globe-stage');
      if (stageEl) {
        stageEl.classList.toggle('table-open', Boolean(this.tableOpen));
        const lbEl = document.getElementById('globe-leaderboard');
        stageEl.classList.toggle('has-leaderboard', Boolean(lbEl && !lbEl.classList.contains('hidden')));
      }

      document.querySelectorAll('[data-gmode]').forEach((b) => {
        const act = b.dataset.gmode === this.mode;
        b.classList.toggle('active', act);
        b.setAttribute('aria-selected', act ? 'true' : 'false');
      });
      document.querySelectorAll('[data-gdir]').forEach((b) => {
        b.classList.toggle('active', b.dataset.gdir === this.dirFilter);
      });
      document.querySelectorAll('[data-groute]').forEach((b) => {
        b.classList.toggle('active', b.dataset.groute === this.routeMode);
      });
      document.querySelectorAll('[data-glayer]').forEach((cb) => {
        if (cb.dataset.glayer in this.layers) cb.checked = Boolean(this.layers[cb.dataset.glayer]);
      });
      document.querySelectorAll('[data-grange]').forEach((b) => {
        b.classList.toggle('active', b.dataset.grange === this.historyRange);
      });
      document.querySelectorAll('[data-glens]').forEach((b) => {
        b.classList.toggle('active', b.dataset.glens === this.cumLens);
      });

      const projBtn = document.getElementById('globe-proj-btn');
      if (projBtn) {
        projBtn.textContent = this.proj === '3d' ? '2D Map' : '3D Globe';
        projBtn.classList.toggle('active', this.proj === '2d');
      }
      const privBtn = document.getElementById('globe-priv-btn');
      if (privBtn) {
        privBtn.classList.toggle('active', this.privacyMask);
        privBtn.textContent = this.privacyMask ? 'Masked' : 'Zero-IP';
      }
      const dropBtn = document.getElementById('globe-droppin-btn');
      if (dropBtn) dropBtn.classList.toggle('active', this.dropPinMode);

      const liveBar = document.getElementById('globe-live-bar');
      const tlBar = document.getElementById('globe-tl-bar');
      const cumBar = document.getElementById('globe-cum-bar');
      if (liveBar) liveBar.classList.toggle('hidden', this.mode !== 'live');
      if (tlBar) tlBar.classList.toggle('hidden', this.mode !== 'timelapse');
      if (cumBar) cumBar.classList.toggle('hidden', this.mode !== 'cumulative');

      const livePauseBtn = document.getElementById('globe-live-pause-btn');
      if (livePauseBtn) livePauseBtn.textContent = this.livePaused ? 'Resume' : 'Pause';
      const liveStamp = document.getElementById('globe-replay-label');
      if (liveStamp) {
        if (this.replayIdx >= 0 && this.replayRing[this.replayIdx]) {
          const ago = Math.round((Date.now() - this.replayRing[this.replayIdx].ts) / 1000);
          liveStamp.textContent = `-${ago}s`;
          liveStamp.classList.add('is-paused');
        } else {
          liveStamp.textContent = this.livePaused ? 'PAUSED' : 'LIVE';
          liveStamp.classList.toggle('is-paused', this.livePaused);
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

      const sel = document.getElementById('globe-torrent-select');
      if (sel) {
        const cur = this.hashFilter;
        const wantOpts = [['', `All Active Torrents (${this.torrents.length})`]];
        for (let i = 0; i < this.torrents.length; i++) {
          const t = this.torrents[i];
          const label = this.privacyMask
            ? `Torrent #${i + 1} (${t.peer_count} peers)`
            : `${t.name.slice(0, 40)} (${t.peer_count})`;
          wantOpts.push([t.info_hash, label]);
        }
        const needsRebuild =
          sel.options.length !== wantOpts.length ||
          wantOpts.some((w, i) => sel.options[i]?.value !== w[0] || sel.options[i]?.textContent !== w[1]);
        if (needsRebuild) {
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

      const atlasLoaded = Boolean(this.atlas && this.atlas.city_loaded);
      const atlasWrap = document.getElementById('globe-atlas-install-wrap');
      if (atlasWrap) atlasWrap.classList.toggle('hidden', atlasLoaded);
      const atlasSt = document.getElementById('globe-atlas-status');
      if (atlasSt && this.atlas) {
        atlasSt.textContent = atlasLoaded
          ? `City Active · ${this.atlas.attribution}`
          : 'Country centroid fallback — install free offline atlas for city precision.';
      }
      const asnLoaded = Boolean(this.atlas && this.atlas.asn_loaded);
      const asnWrap = document.getElementById('globe-asn-install-wrap');
      if (asnWrap) asnWrap.classList.toggle('hidden', asnLoaded);
      const asnSt = document.getElementById('globe-asn-status');
      if (asnSt && this.atlas) {
        asnSt.textContent = asnLoaded
          ? 'ASN/ISP Active · DB-IP Lite ASN'
          : 'ASN/ISP labels optional — install offline DB-IP ASN Lite (~4 MB).';
      }
      const totalMapped = this.backends.length
        ? this.backends.reduce((acc, b) => acc + (b.mapped_peers || 0), 0)
        : (this.stats.mapped_peers || 0);
      const navBadge = document.getElementById('nav-badge-globe');
      if (navBadge) {
        navBadge.textContent = String(totalMapped);
        navBadge.classList.toggle('hidden', totalMapped <= 0);
      }
      const navDot = document.getElementById('nav-globe-dot');
      if (navDot) navDot.classList.toggle('live', totalMapped > 0);
      const homeSearchIn = document.getElementById('globe-home-search');
      const homeLabelIn = document.getElementById('globe-home-label');
      const homeLatIn = document.getElementById('globe-home-lat');
      const homeLonIn = document.getElementById('globe-home-lon');
      for (const el of [homeSearchIn, homeLabelIn, homeLatIn, homeLonIn]) {
        if (!el) continue;
        el.style.filter = this.privacyMask ? 'blur(6px)' : '';
      }
      if (homeLabelIn && document.activeElement !== homeLabelIn) {
        homeLabelIn.value = this.privacyMask ? 'Home (Masked)' : (this.home.label || 'Local Node');
      }
      if (homeLatIn && document.activeElement !== homeLatIn) {
        homeLatIn.value = this.privacyMask ? '' : String(this.home.lat ?? 40.71);
        homeLatIn.placeholder = this.privacyMask ? 'Masked' : 'Lat';
      }
      if (homeLonIn && document.activeElement !== homeLonIn) {
        homeLonIn.value = this.privacyMask ? '' : String(this.home.lon ?? -74.01);
        homeLonIn.placeholder = this.privacyMask ? 'Masked' : 'Lon';
      }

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
