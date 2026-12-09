#!/usr/bin/env python3
"""
Build the offline global undersea + overland fiber-optic topology asset:
  crates/monarr-web/src/ui/world_fiber.bin (MWFB v1)

Provenance (MIT OR Apache-2.0 cleanroom generator):
  - 100% offline, deterministic, zero network fetches, zero third-party datasets.
  - Uses original curated public-geography city, port, island, and IXP metro
    coordinates rounded to 0.01 deg alongside procedural ocean-mask A* routing
    with great-circle visibility smoothing against the repository's committed
    MWLD land mask (crates/monarr-web/src/ui/world_land.bin).
  - Terrestrial backbone corridors and regional sparsified meshes are validated
    against the MWLD land mask and respect major geographic barriers such as
    the Darien Gap.
"""

from __future__ import annotations

import gzip
import hashlib
import heapq
import math
import struct
from collections import defaultdict, deque
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
LAND_BIN = ROOT / "crates/monarr-web/src/ui/world_land.bin"
OUT_BIN = ROOT / "crates/monarr-web/src/ui/world_fiber.bin"

NODE_LANDING = 0
NODE_BRANCH = 1
NODE_POP = 2

EDGE_UNDERSEA = 0
EDGE_OVERLAND = 1

EARTH_R_KM = 6371.0
MAX_RAW_BYTES = 350 * 1024
MAX_GZ_BYTES = 103 * 1024


def haversine_km(lat1: float, lon1: float, lat2: float, lon2: float) -> float:
    p1 = math.radians(lat1)
    p2 = math.radians(lat2)
    dp = math.radians(lat2 - lat1)
    dl = math.radians(lon2 - lon1)
    a = math.sin(dp * 0.5) ** 2 + math.cos(p1) * math.cos(p2) * math.sin(dl * 0.5) ** 2
    return 2.0 * EARTH_R_KM * math.asin(min(1.0, math.sqrt(max(0.0, a))))


def polyline_km(pts: list[tuple[float, float]]) -> float:
    total = 0.0
    for i in range(len(pts) - 1):
        total += haversine_km(pts[i][0], pts[i][1], pts[i + 1][0], pts[i + 1][1])
    return total


def wrap_lon(lon: float) -> float:
    w = ((lon + 180.0) % 360.0) - 180.0
    if w == -180.0 and lon > 0.0:
        return 180.0
    return w


def latlon_to_vec(lat: float, lon: float) -> tuple[float, float, float]:
    p = math.radians(lat)
    l = math.radians(lon)
    cp = math.cos(p)
    return (cp * math.cos(l), math.sin(p), -cp * math.sin(l))


def vec_to_latlon(x: float, y: float, z: float) -> tuple[float, float]:
    r = math.hypot(x, y, z) or 1.0
    lat = math.degrees(math.asin(max(-1.0, min(1.0, y / r))))
    lon = math.degrees(math.atan2(-z, x))
    return (lat, lon)


def great_circle_samples(
    lat1: float, lon1: float, lat2: float, lon2: float, n: int = 9
) -> list[tuple[float, float]]:
    if n <= 2:
        return [(lat1, lon1), (lat2, lon2)]
    v1 = latlon_to_vec(lat1, lon1)
    v2 = latlon_to_vec(lat2, lon2)
    dot = max(-1.0, min(1.0, v1[0] * v2[0] + v1[1] * v2[1] + v1[2] * v2[2]))
    theta = math.acos(dot)
    if theta < 1e-6:
        return [(lat1, lon1), (lat2, lon2)]
    sin_t = math.sin(theta)
    out: list[tuple[float, float]] = []
    for i in range(n):
        t = i / (n - 1)
        w1 = math.sin((1.0 - t) * theta) / sin_t
        w2 = math.sin(t * theta) / sin_t
        out.append(
            vec_to_latlon(
                v1[0] * w1 + v2[0] * w2,
                v1[1] * w1 + v2[1] * w2,
                v1[2] * w1 + v2[2] * w2,
            )
        )
    return out


def interpolate_antimeridian_lat(
    lat1: float, lon1: float, lat2: float, lon2: float
) -> float:
    """Compute latitude where the shortest unwrapped segment crosses +/-180 deg."""
    u1 = lon1 if lon1 >= 0.0 else lon1 + 360.0
    u2 = lon2 if lon2 >= 0.0 else lon2 + 360.0
    denom = u2 - u1
    if abs(denom) < 1e-9:
        return 0.5 * (lat1 + lat2)
    t = max(0.0, min(1.0, (180.0 - u1) / denom))
    return lat1 + t * (lat2 - lat1)


def concise_name(raw: str, max_bytes: int = 44) -> str:
    s = " ".join(raw.strip().split())
    if len(s.encode("utf-8")) <= max_bytes:
        return s
    parts = [p.strip() for p in s.split(",") if p.strip()]
    if len(parts) >= 2:
        cand = f"{parts[0]}, {parts[-1]}"
        if len(cand.encode("utf-8")) <= max_bytes:
            return cand
        cand = parts[0]
        if len(cand.encode("utf-8")) <= max_bytes:
            return cand
    out = s
    while len(out.encode("utf-8")) > max_bytes and out:
        out = out[:-1]
    return out.rstrip(" ,-/")


class LandMask:
    """Grid-indexed point-in-polygon + coastal tolerance check loaded from world_land.bin (MWLD)."""

    def __init__(self, path: Path) -> None:
        raw = path.read_bytes()
        if len(raw) < 6 or raw[:4] != b"MWLD":
            raise ValueError(f"Invalid MWLD file: {path}")
        ring_count = struct.unpack_from("<H", raw, 4)[0]
        off = 6
        self.rings: list[list[tuple[float, float]]] = []
        self.bboxes: list[tuple[float, float, float, float]] = []
        self.grid: dict[tuple[int, int], list[int]] = defaultdict(list)

        for _ in range(ring_count):
            if off + 2 > len(raw):
                break
            pt_count = struct.unpack_from("<H", raw, off)[0]
            off += 2
            pts: list[tuple[float, float]] = []
            for _ in range(pt_count):
                lon_e2, lat_e2 = struct.unpack_from("<hh", raw, off)
                off += 4
                pts.append((lat_e2 / 100.0, lon_e2 / 100.0))
            if len(pts) < 3:
                continue
            lats = [p[0] for p in pts]
            lons = [p[1] for p in pts]
            min_lat, max_lat = min(lats), max(lats)
            min_lon, max_lon = min(lons), max(lons)
            idx = len(self.rings)
            self.rings.append(pts)
            self.bboxes.append((min_lat, max_lat, min_lon, max_lon))
            for gi in range(math.floor(min_lat - 1.5), math.floor(max_lat + 1.5) + 1):
                for gj in range(math.floor(min_lon - 1.5), math.floor(max_lon + 1.5) + 1):
                    self.grid[(gi, gj)].append(idx)

    @staticmethod
    def _point_in_ring(lat: float, lon: float, ring: list[tuple[float, float]]) -> bool:
        inside = False
        n = len(ring)
        j = n - 1
        for i in range(n):
            yi, xi = ring[i]
            yj, xj = ring[j]
            if abs(xi - xj) > 180.0:
                j = i
                continue
            if ((yi > lat) != (yj > lat)) and (
                lon
                < (xj - xi) * (lat - yi) / ((yj - yi) if abs(yj - yi) > 1e-12 else 1e-12)
                + xi
            ):
                inside = not inside
            j = i
        return inside

    @staticmethod
    def _point_seg_dist_deg(
        lat: float, lon: float, a: tuple[float, float], b: tuple[float, float]
    ) -> float:
        ax, ay = a[1], a[0]
        bx, by = b[1], b[0]
        if abs(ax - bx) > 180.0:
            return min(math.hypot(lon - ax, lat - ay), math.hypot(lon - bx, lat - by))
        dx = bx - ax
        dy = by - ay
        l2 = dx * dx + dy * dy
        if l2 < 1e-12:
            return math.hypot(lon - ax, lat - ay)
        t = max(0.0, min(1.0, ((lon - ax) * dx + (lat - ay) * dy) / l2))
        px = ax + t * dx
        py = ay + t * dy
        return math.hypot(lon - px, lat - py)

    def is_strictly_land(self, lat: float, lon: float) -> bool:
        if lat <= -62.5:
            return True
        lon = wrap_lon(lon)
        cell = (math.floor(lat), math.floor(lon))
        cand_rings = self.grid.get(cell, ())
        for ridx in cand_rings:
            min_lat, max_lat, min_lon, max_lon = self.bboxes[ridx]
            if lat < min_lat or lat > max_lat or lon < min_lon or lon > max_lon:
                continue
            if self._point_in_ring(lat, lon, self.rings[ridx]):
                return True
        return False

    def is_on_or_near_land(self, lat: float, lon: float, tol_deg: float = 0.75) -> bool:
        lon = wrap_lon(lon)
        cell = (math.floor(lat), math.floor(lon))
        seen: set[int] = set()
        for di in (-1, 0, 1):
            for dj in (-1, 0, 1):
                for ridx in self.grid.get((cell[0] + di, cell[1] + dj), ()):
                    if ridx in seen:
                        continue
                    seen.add(ridx)
                    min_lat, max_lat, min_lon, max_lon = self.bboxes[ridx]
                    if lat < min_lat - tol_deg or lat > max_lat + tol_deg:
                        continue
                    if lon < min_lon - tol_deg or lon > max_lon + tol_deg:
                        continue
                    ring = self.rings[ridx]
                    if self._point_in_ring(lat, lon, ring):
                        return True
                    for i in range(len(ring)):
                        a = ring[i]
                        b = ring[(i + 1) % len(ring)]
                        if self._point_seg_dist_deg(lat, lon, a, b) <= tol_deg:
                            return True
        return False

    @staticmethod
    def _crosses_darien_gap(lat1: float, lon1: float, lat2: float, lon2: float) -> bool:
        return (
            4.0 < lat1 < 12.5
            and 4.0 < lat2 < 12.5
            and ((lon1 <= -77.5 and lon2 > -77.5) or (lon2 <= -77.5 and lon1 > -77.5))
        )

    @staticmethod
    def _crosses_blocked_strait(lat1: float, lon1: float, lat2: float, lon2: float) -> bool:
        """Keep narrow inter-island / inter-continental water gaps as subsea edges."""
        # Strait of Gibraltar (Europe <-> Africa)
        if 34.0 < lat1 < 38.0 and 34.0 < lat2 < 38.0 and -9.5 < lon1 < -2.0 and -9.5 < lon2 < -2.0:
            if (lat1 < 35.95 < lat2) or (lat2 < 35.95 < lat1):
                return True
        # Bab-el-Mandeb (Red Sea <-> Horn of Africa)
        if 10.5 < lat1 < 14.5 and 10.5 < lat2 < 14.5 and 41.5 < lon1 < 45.5 and 41.5 < lon2 < 45.5:
            if (lon1 < 43.35 < lon2) or (lon2 < 43.35 < lon1):
                return True
        # English Channel / Irish Sea / North Sea (GB/IE <-> continental Europe)
        def _is_british_isles(lat: float, lon: float) -> bool:
            if not (-10.8 <= lon <= 1.8 and 49.9 <= lat <= 60.8):
                return False
            # Exclude northern France (Brittany/Normandy/Pas-de-Calais) south of Channel centerline
            if lon >= -1.8 and lat < 50.35 + max(0.0, lon) * 0.42:
                return False
            return True

        gb_a = _is_british_isles(lat1, lon1)
        gb_b = _is_british_isles(lat2, lon2)
        if gb_a != gb_b and haversine_km(lat1, lon1, lat2, lon2) < 600.0:
            return True
        # Great Britain <-> Ireland
        ie_a = 51.3 <= lat1 <= 55.4 and -10.6 <= lon1 <= -5.4
        ie_b = 51.3 <= lat2 <= 55.4 and -10.6 <= lon2 <= -5.4
        if ie_a != ie_b and gb_a and gb_b:
            return True
        # Strait of Malacca (Sumatra <-> Malay Peninsula)
        if -1.0 < lat1 < 6.0 and -1.0 < lat2 < 6.0 and 97.5 < lon1 < 103.5 and 97.5 < lon2 < 103.5:
            # Diagonal separating Sumatra (west/south) from Malay Peninsula (east/north)
            s1 = (lon1 - 100.5) - (lat1 - 2.5) * -0.95
            s2 = (lon2 - 100.5) - (lat2 - 2.5) * -0.95
            if s1 * s2 < 0:
                return True
        # Sunda Strait (Sumatra <-> Java)
        if -7.0 < lat1 < -4.5 and -7.0 < lat2 < -4.5 and 104.0 < lon1 < 107.5 and 104.0 < lon2 < 107.5:
            if (lon1 < 105.75 < lon2) or (lon2 < 105.75 < lon1):
                return True
        # Korea Strait (Korea <-> Japan)
        if 32.5 < lat1 < 36.5 and 32.5 < lat2 < 36.5 and 127.0 < lon1 < 132.5 and 127.0 < lon2 < 132.5:
            if (lon1 < 129.6 < lon2) or (lon2 < 129.6 < lon1):
                return True
        # Gulf of Finland (Helsinki <-> Tallinn)
        if 59.0 < lat1 < 60.8 and 59.0 < lat2 < 60.8 and 23.0 < lon1 < 27.5 and 23.0 < lon2 < 27.5:
            if (lat1 < 59.8 < lat2) or (lat2 < 59.8 < lat1):
                return True
        # Taiwan Strait (mainland China <-> Taiwan)
        if 21.5 < lat1 < 26.0 and 21.5 < lat2 < 26.0 and 117.5 < lon1 < 122.5 and 117.5 < lon2 < 122.5:
            if (lon1 < 119.8 < lon2) or (lon2 < 119.8 < lon1):
                return True
        # Strait of Hormuz (Iran <-> Oman/UAE)
        if 24.5 < lat1 < 27.8 and 24.5 < lat2 < 27.8 and 54.0 < lon1 < 58.0 and 54.0 < lon2 < 58.0:
            if (lat1 < 26.4 < lat2) or (lat2 < 26.4 < lat1):
                return True
        # Cook Strait (NZ North <-> South Island)
        if -42.5 < lat1 < -40.5 and -42.5 < lat2 < -40.5 and 172.5 < lon1 < 176.0 and 172.5 < lon2 < 176.0:
            if (lat1 < -41.45 < lat2) or (lat2 < -41.45 < lat1):
                return True
        return False

    def is_overland_path(
        self,
        lat1: float,
        lon1: float,
        lat2: float,
        lon2: float,
        max_km: float = 1800.0,
        tol_deg: float = 0.72,
    ) -> bool:
        if self._crosses_darien_gap(lat1, lon1, lat2, lon2):
            return False
        if self._crosses_blocked_strait(lat1, lon1, lat2, lon2):
            return False
        d_km = haversine_km(lat1, lon1, lat2, lon2)
        if d_km > max_km:
            return False
        if d_km <= 120.0:
            return self.is_on_or_near_land(lat1, lon1, 0.85) and self.is_on_or_near_land(
                lat2, lon2, 0.85
            )
        n_samp = max(9, min(33, int(d_km / 90.0) + 2))
        for slat, slon in great_circle_samples(lat1, lon1, lat2, lon2, n=n_samp):
            if not self.is_on_or_near_land(slat, slon, tol_deg):
                return False
        return True

    def is_overland_polyline(
        self, pts: list[tuple[float, float]], max_seg_km: float = 2200.0
    ) -> bool:
        for i in range(len(pts) - 1):
            if not self.is_overland_path(
                pts[i][0], pts[i][1], pts[i + 1][0], pts[i + 1][1], max_km=max_seg_km
            ):
                return False
        return True


# Narrow real-world international maritime straits (< 55 km wide) that are open
# water in physical geography and in MWLD vector coastlines, carved cleanly onto
# the 0.5-deg raster routing grid so procedural A* never detours around entire
# continents when passing through them. Note Suez & Panama are intentionally NOT
# carved because submarine cables cross Egypt and Panama overland between coasts.
MARITIME_STRAIT_LANES: list[list[tuple[float, float]]] = [
    # Strait of Gibraltar
    [(36.05, -6.40), (35.95, -5.60), (36.05, -4.70)],
    # Bab-el-Mandeb (Red Sea <-> Gulf of Aden)
    [(13.80, 42.65), (12.60, 43.35), (11.95, 44.10)],
    # Strait of Hormuz
    [(25.60, 57.30), (26.45, 56.55), (26.35, 55.20)],
    # Strait of Malacca & Singapore Strait
    [(4.80, 99.40), (2.75, 101.00), (1.70, 102.50), (1.18, 103.65), (1.28, 104.55)],
    # Sunda Strait (Sumatra <-> Java)
    [(-5.40, 106.20), (-6.00, 105.75), (-6.65, 105.00)],
    # Bosphorus & Dardanelles (Aegean <-> Marmara <-> Black Sea)
    [(39.80, 25.80), (40.25, 26.60), (40.75, 28.00), (41.15, 29.10), (41.70, 29.50)],
    # Danish Straits / Kattegat / Skagerrak (North Sea <-> Baltic)
    [(57.80, 10.60), (56.60, 11.40), (55.70, 12.65), (54.90, 13.10)],
    # Strait of Dover (English Channel <-> North Sea)
    [(50.55, 0.70), (51.05, 1.45), (51.60, 2.00)],
    # Strait of Messina
    [(38.55, 15.65), (38.15, 15.62), (37.65, 15.65)],
    # Tsugaru Strait (Honshu <-> Hokkaido)
    [(41.40, 139.60), (41.50, 140.65), (41.55, 141.75)],
    # La Perouse / Soya Strait (Hokkaido <-> Sakhalin)
    [(45.75, 141.20), (45.75, 142.30), (45.75, 143.40)],
    # Qiongzhou Strait (Hainan <-> mainland China)
    [(20.15, 109.50), (20.15, 110.25), (20.15, 111.00)],
    # Cook Strait (NZ North <-> South Island)
    [(-40.80, 173.80), (-41.30, 174.45), (-41.75, 175.00)],
    # Torres Strait (Australia <-> New Guinea)
    [(-10.10, 141.40), (-10.20, 142.35), (-10.25, 143.35)],
    # Strait of Magellan / Beagle approach (southern tip of South America)
    [(-52.40, -67.80), (-52.85, -70.00), (-53.85, -71.30), (-53.20, -73.80)],
    # Kerch / Black Sea north approach stays naturally open; Sicily Channel
    [(37.65, 10.70), (37.30, 11.55), (36.80, 12.60)],
    # North Channel (Irish Sea <-> North Atlantic)
    [(54.40, -5.10), (55.05, -5.55), (55.65, -6.50)],
    # Gulf of Aqaba / Strait of Tiran & Gulf of Suez (stops strictly south of Suez Canal!)
    [(27.60, 34.45), (28.10, 34.55), (29.20, 34.90)],
    [(29.35, 32.70), (28.75, 32.95), (28.05, 33.40), (27.45, 34.05)],
    # Lombok Strait
    [(-7.90, 115.70), (-8.55, 115.75), (-9.25, 115.70)],
    # Palk / Gulf of Mannar stays outside via south of Sri Lanka naturally
    # Strait of Tartary (Sea of Japan <-> Sea of Okhotsk)
    [(50.50, 141.20), (52.10, 141.45), (53.60, 141.60)],
    # Yucatan Channel & Florida Straits
    [(21.55, -86.20), (21.75, -85.40)],
    [(24.15, -81.80), (24.55, -80.50), (25.55, -79.65)],
    # Strait of Belle Isle (Newfoundland <-> Labrador)
    [(51.00, -57.20), (51.55, -56.40), (52.10, -55.40)],
]


class OceanRouter:
    """Deterministic 0.5-deg spherical grid A* ocean router with LOS string-pulling."""

    STEP = 0.5
    LAT_MIN = -70.0
    N_ROWS = 304  # -70.0 to +82.0 deg
    N_COLS = 720  # -180.0 to +180.0 deg

    def __init__(self, land_mask: LandMask) -> None:
        self.land = land_mask
        self.land_grid = bytearray(self.N_ROWS * self.N_COLS)
        self.strait_grid = bytearray(self.N_ROWS * self.N_COLS)
        self._rasterize_land()
        self._carve_straits()
        self.coast = self._compute_coast_distance()
        self.cos_row = [
            math.cos(math.radians(self.LAT_MIN + (r + 0.5) * self.STEP))
            for r in range(self.N_ROWS)
        ]
        self.sin_row = [
            math.sin(math.radians(self.LAT_MIN + (r + 0.5) * self.STEP))
            for r in range(self.N_ROWS)
        ]
        self._cache: dict[tuple[int, int, int, int], list[tuple[float, float]]] = {}

    def _rasterize_land(self) -> None:
        step = self.STEP
        lat_min = self.LAT_MIN
        n_rows = self.N_ROWS
        n_cols = self.N_COLS
        lg = self.land_grid

        for ring in self.land.rings:
            n = len(ring)
            if any(abs(ring[i][1] - ring[(i + 1) % n][1]) > 180.0 for i in range(n)):
                continue
            row_xs: dict[int, list[float]] = {}
            for i in range(n):
                y1, x1 = ring[i]
                y2, x2 = ring[(i + 1) % n]
                if y1 == y2:
                    continue
                if y1 > y2:
                    y1, x1, y2, x2 = y2, x2, y1, x1
                r0 = max(0, int(math.ceil((y1 - lat_min) / step - 0.5)))
                r1 = min(n_rows - 1, int(math.floor((y2 - lat_min) / step - 0.5)))
                inv_dy = (x2 - x1) / (y2 - y1)
                for r in range(r0, r1 + 1):
                    lat = lat_min + (r + 0.5) * step
                    if y1 <= lat < y2:
                        row_xs.setdefault(r, []).append(x1 + (lat - y1) * inv_dy)
            for r, xs in row_xs.items():
                xs.sort()
                base = r * n_cols
                for i in range(0, len(xs) - 1, 2):
                    xa, xb = xs[i], xs[i + 1]
                    c0 = max(0, int(math.ceil((xa + 180.0) / step - 0.5)))
                    c1 = min(n_cols - 1, int(math.floor((xb + 180.0) / step - 0.5)))
                    for c in range(c0, c1 + 1):
                        lg[base + c] = 1

        # Antarctica south of -62.5 deg (handles antimeridian-wrapping Antarctica ring cleanly)
        ant_rows = int((-62.5 - lat_min) / step)
        for r in range(max(0, min(n_rows, ant_rows))):
            base = r * n_cols
            for c in range(n_cols):
                lg[base + c] = 1

    def _carve_straits(self) -> None:
        for lane in MARITIME_STRAIT_LANES:
            for i in range(len(lane) - 1):
                a, b = lane[i], lane[i + 1]
                d_km = haversine_km(a[0], a[1], b[0], b[1])
                steps = max(4, int(d_km / 18.0) + 1)
                for slat, slon in great_circle_samples(a[0], a[1], b[0], b[1], n=steps):
                    r, c = self.latlon_to_rc(slat, slon)
                    idx = r * self.N_COLS + c
                    self.land_grid[idx] = 0
                    self.strait_grid[idx] = 1

    def _compute_coast_distance(self) -> bytearray:
        """Multi-source BFS distance from land cells: 1=land, 2=adjacent ocean, 3..5=offshore, 0=deep ocean."""
        n_rows = self.N_ROWS
        n_cols = self.N_COLS
        coast = bytearray(n_rows * n_cols)
        q: deque[int] = deque()
        for idx, is_l in enumerate(self.land_grid):
            if is_l:
                coast[idx] = 1
                q.append(idx)
        while q:
            idx = q.popleft()
            d = coast[idx]
            if d >= 5:
                continue
            r, c = divmod(idx, n_cols)
            nd = d + 1
            for dr, dc in ((-1, 0), (1, 0), (0, -1), (0, 1)):
                nr = r + dr
                if 0 <= nr < n_rows:
                    nc = (c + dc) % n_cols
                    nidx = nr * n_cols + nc
                    if coast[nidx] == 0:
                        coast[nidx] = nd
                        q.append(nidx)
        return coast

    def latlon_to_rc(self, lat: float, lon: float) -> tuple[int, int]:
        r = max(0, min(self.N_ROWS - 1, int((lat - self.LAT_MIN) / self.STEP)))
        c = int(((lon + 180.0) % 360.0) / self.STEP) % self.N_COLS
        return r, c

    def rc_to_latlon(self, r: int, c: int) -> tuple[float, float]:
        lat = self.LAT_MIN + (r + 0.5) * self.STEP
        lon = wrap_lon(-180.0 + (c + 0.5) * self.STEP)
        return lat, lon

    def snap_to_ocean(
        self, lat: float, lon: float, hint: tuple[float, float] | None = None
    ) -> tuple[int, int]:
        if hint is not None:
            hr, hc = self.latlon_to_rc(hint[0], hint[1])
            if not self.land_grid[hr * self.N_COLS + hc]:
                return hr, hc
            lat0, lon0 = hint
        else:
            lat0, lon0 = lat, lon
        r0, c0 = self.latlon_to_rc(lat0, lon0)
        if not self.land_grid[r0 * self.N_COLS + c0]:
            return r0, c0
        best: tuple[int, int] | None = None
        best_d = 1e18
        for rad in range(1, 7):
            for dr in range(-rad, rad + 1):
                nr = r0 + dr
                if not (0 <= nr < self.N_ROWS):
                    continue
                for dc in range(-rad, rad + 1):
                    nc = (c0 + dc) % self.N_COLS
                    if not self.land_grid[nr * self.N_COLS + nc]:
                        clat, clon = self.rc_to_latlon(nr, nc)
                        d = haversine_km(lat0, lon0, clat, clon)
                        if d < best_d:
                            best_d = d
                            best = (nr, nc)
            if best is not None:
                return best
        raise ValueError(f"Could not snap coastal landing ({lat:.2f}, {lon:.2f}) to ocean cell")

    def _is_ocean_sample(self, lat: float, lon: float, require_offshore: bool = False) -> bool:
        r, c = self.latlon_to_rc(lat, lon)
        idx = r * self.N_COLS + c
        if self.strait_grid[idx]:
            return True
        if self.land_grid[idx]:
            return False
        if require_offshore and self.coast[idx] == 2:
            return False
        return not self.land.is_strictly_land(lat, lon)

    def ocean_line_of_sight(
        self,
        a: tuple[float, float],
        b: tuple[float, float],
        skip_ends: bool = False,
        require_offshore: bool = False,
        end_margin_km: float = 40.0,
    ) -> bool:
        d_km = haversine_km(a[0], a[1], b[0], b[1])
        if d_km < 18.0:
            return True
        n = max(5, int(d_km / 14.0) + 1)
        pts = great_circle_samples(a[0], a[1], b[0], b[1], n=n)
        for i, (slat, slon) in enumerate(pts):
            if skip_ends:
                if i == 0 or i == len(pts) - 1:
                    continue
                if (
                    haversine_km(slat, slon, a[0], a[1]) <= end_margin_km
                    or haversine_km(slat, slon, b[0], b[1]) <= end_margin_km
                ):
                    continue
            end_near = require_offshore and (i <= 3 or i >= len(pts) - 4)
            if not self._is_ocean_sample(
                slat, slon, require_offshore=(require_offshore and not end_near)
            ):
                return False
        return True

    def _astar_cells(
        self, sr: int, sc: int, tr: int, tc: int
    ) -> list[tuple[float, float]]:
        key = (sr, sc, tr, tc)
        if key in self._cache:
            return self._cache[key]
        rev_key = (tr, tc, sr, sc)
        if rev_key in self._cache:
            return list(reversed(self._cache[rev_key]))

        n_rows = self.N_ROWS
        n_cols = self.N_COLS
        lg = self.land_grid
        sg = self.strait_grid
        coast = self.coast
        cos_row = self.cos_row
        sin_row = self.sin_row
        step_rad = math.radians(self.STEP)
        lat_km = 111.195 * self.STEP
        sin_t = sin_row[tr]
        cos_t = cos_row[tr]

        def heur(r: int, c: int) -> float:
            dc = abs(c - tc)
            if dc > n_cols // 2:
                dc = n_cols - dc
            dot = sin_row[r] * sin_t + cos_row[r] * cos_t * math.cos(dc * step_rad)
            if dot >= 1.0:
                return 0.0
            if dot <= -1.0:
                return math.pi * EARTH_R_KM
            return EARTH_R_KM * math.acos(dot)

        start_i = sr * n_cols + sc
        goal_i = tr * n_cols + tc
        if start_i == goal_i:
            res = [self.rc_to_latlon(sr, sc)]
            self._cache[key] = res
            return res

        g: dict[int, float] = {start_i: 0.0}
        prev: dict[int, int] = {}
        pq: list[tuple[float, float, int]] = [(heur(sr, sc), 0.0, start_i)]
        nbrs = (
            (-1, 0),
            (1, 0),
            (0, -1),
            (0, 1),
            (-1, -1),
            (-1, 1),
            (1, -1),
            (1, 1),
        )
        found = False
        while pq:
            _, gd, cur = heapq.heappop(pq)
            if cur == goal_i:
                found = True
                break
            if gd > g.get(cur, 1e18):
                continue
            r, c = divmod(cur, n_cols)
            cr = cos_row[r]
            cur_strait = sg[cur]
            for dr, dc in nbrs:
                nr = r + dr
                if not (0 <= nr < n_rows):
                    continue
                nc = (c + dc) % n_cols
                nidx = nr * n_cols + nc
                if lg[nidx]:
                    continue
                if dr and dc and not (cur_strait or sg[nidx]):
                    if lg[r * n_cols + nc] or lg[nr * n_cols + c]:
                        continue
                dy = dr * lat_km
                dx = dc * lat_km * 0.5 * (cr + cos_row[nr])
                step_km = math.hypot(dx, dy)
                cd = coast[nidx]
                if sg[nidx]:
                    pen = 1.02
                elif cd == 2:
                    pen = 1.18
                elif cd == 3:
                    pen = 1.05
                elif cd == 4:
                    pen = 1.01
                else:
                    pen = 1.0
                ng = gd + step_km * pen
                if ng < g.get(nidx, 1e18):
                    g[nidx] = ng
                    prev[nidx] = cur
                    heapq.heappush(pq, (ng + heur(nr, nc), ng, nidx))

        if not found:
            s_ll = self.rc_to_latlon(sr, sc)
            t_ll = self.rc_to_latlon(tr, tc)
            raise RuntimeError(f"No ocean route found from {s_ll} to {t_ll}")

        path_cells: list[tuple[float, float]] = []
        cur = goal_i
        while True:
            r, c = divmod(cur, n_cols)
            path_cells.append(self.rc_to_latlon(r, c))
            if cur == start_i:
                break
            cur = prev[cur]
        path_cells.reverse()
        self._cache[key] = path_cells
        return path_cells

    def _string_pull(self, pts: list[tuple[float, float]]) -> list[tuple[float, float]]:
        if len(pts) <= 2:
            return list(pts)
        out: list[tuple[float, float]] = [pts[0]]
        i = 0
        n = len(pts)
        while i < n - 1:
            # Binary/farthest search for smooth ocean visibility
            best_j = i + 1
            for j in range(n - 1, i + 1, -1):
                is_end = i == 0 or j == n - 1
                if self.ocean_line_of_sight(
                    pts[i], pts[j], skip_ends=is_end, require_offshore=False
                ):
                    best_j = j
                    break
            out.append(pts[best_j])
            i = best_j
        return out

    @staticmethod
    def _densify_max_arc(
        pts: list[tuple[float, float]], max_deg: float = 9.0
    ) -> list[tuple[float, float]]:
        """Ensure smooth great-circle curvature on both 3D WebGL2 and 2D equirectangular views."""
        max_km = max_deg * 111.195
        out: list[tuple[float, float]] = [pts[0]]
        for i in range(len(pts) - 1):
            a, b = pts[i], pts[i + 1]
            d = haversine_km(a[0], a[1], b[0], b[1])
            if d > max_km:
                segs = max(2, int(math.ceil(d / max_km)))
                samp = great_circle_samples(a[0], a[1], b[0], b[1], n=segs + 1)
                out.extend(samp[1:])
            else:
                out.append(b)
        return out

    def route(
        self,
        a: tuple[float, float],
        b: tuple[float, float],
        hint_a: tuple[float, float] | None = None,
        hint_b: tuple[float, float] | None = None,
    ) -> list[tuple[float, float]]:
        """Return full [(lat, lon), ...] polyline from a to b routed over open ocean."""
        d_km = haversine_km(a[0], a[1], b[0], b[1])
        if d_km < 35.0:
            return [a, b]
        # Fast path: clear offshore great-circle line-of-sight
        if (
            hint_a is None
            and hint_b is None
            and self.ocean_line_of_sight(a, b, skip_ends=True, require_offshore=True)
        ):
            return self._densify_max_arc([a, b], max_deg=5.0)

        sa = self.snap_to_ocean(a[0], a[1], hint_a)
        sb = self.snap_to_ocean(b[0], b[1], hint_b)
        raw_cells = self._astar_cells(sa[0], sa[1], sb[0], sb[1])

        chain: list[tuple[float, float]] = [a]
        for pt in raw_cells:
            if haversine_km(chain[-1][0], chain[-1][1], pt[0], pt[1]) > 18.0:
                chain.append(pt)
        if haversine_km(chain[-1][0], chain[-1][1], b[0], b[1]) > 8.0:
            chain.append(b)
        else:
            chain[-1] = b

        smoothed = self._string_pull(chain)
        return self._densify_max_arc(smoothed, max_deg=5.0)


# ---------------------------------------------------------------------------
# Original Public-Geography Coastal Landing Hubs & Island Stations
# Tuple: (name, lat, lon) or (name, lat, lon, hint_sea_lat, hint_sea_lon)
# ---------------------------------------------------------------------------
LANDING_STATIONS: list[tuple] = [
    # North America - Atlantic, Arctic & Gulf
    ("St. John's, NL", 47.56, -52.71, 47.50, -52.10),
    ("Sydney, NS", 46.14, -60.19, 46.50, -59.80),
    ("Halifax, NS", 44.65, -63.58, 44.20, -63.20),
    ("Saint John, NB", 45.27, -66.06, 44.75, -66.10),
    ("Nuuk, GL", 64.18, -51.72, 64.00, -52.80),
    ("Qaqortoq, GL", 60.72, -46.04, 59.90, -46.50),
    ("Boston, MA", 42.36, -71.06, 42.30, -70.20),
    ("Long Island, NY", 40.76, -72.86, 40.30, -72.70),
    ("Manasquan, NJ", 40.12, -74.04, 40.00, -73.40),
    ("Virginia Beach, VA", 36.85, -75.98, 36.80, -75.20),
    ("Myrtle Beach, SC", 33.69, -78.89, 33.30, -78.40),
    ("Jacksonville, FL", 30.33, -81.40, 30.30, -80.80),
    ("Vero Beach, FL", 27.64, -80.36, 27.70, -79.80),
    ("Boca Raton, FL", 26.36, -80.07, 26.35, -79.60),
    ("Miami, FL", 25.76, -80.14, 25.70, -79.60),
    ("Key West, FL", 24.56, -81.78, 24.20, -81.80),
    ("Naples, FL", 26.14, -81.80, 26.00, -82.40),
    ("Tampa, FL", 27.95, -82.55, 27.60, -83.20),
    ("Panama City, FL", 30.16, -85.66, 29.70, -85.80),
    ("New Orleans, LA", 29.50, -89.80, 28.80, -89.70),
    ("Galveston, TX", 29.30, -94.80, 28.80, -94.60),
    ("Corpus Christi, TX", 27.80, -97.10, 27.60, -96.50),
    ("Brownsville, TX", 26.00, -97.16, 26.00, -96.50),
    ("Hamilton, BM", 32.30, -64.78),
    # North America - Pacific, Alaska & Hawaii
    ("Prudhoe Bay, AK", 70.30, -148.50, 71.10, -148.50),
    ("Nome, AK", 64.50, -165.41, 64.10, -165.60),
    ("Dutch Harbor, AK", 53.89, -166.54, 53.40, -166.50),
    ("Seward, AK", 60.10, -149.44, 59.40, -149.20),
    ("Juneau, AK", 58.30, -134.42, 57.50, -136.50),
    ("Ketchikan, AK", 55.34, -131.65, 54.80, -133.50),
    ("Prince Rupert, BC", 54.31, -130.32, 53.90, -131.40),
    ("Port Alberni, BC", 49.00, -125.60, 48.70, -126.20),
    ("Westport, WA", 46.89, -124.10, 46.90, -124.70),
    ("Tillamook, OR", 45.46, -123.96, 45.45, -124.60),
    ("Bandon, OR", 43.12, -124.42, 43.10, -125.10),
    ("Point Arena, CA", 38.91, -123.71, 38.85, -124.30),
    ("San Francisco, CA", 37.77, -122.48, 37.65, -123.20),
    ("Monterey, CA", 36.60, -121.90, 36.55, -122.60),
    ("Morro Bay, CA", 35.37, -120.85, 35.25, -121.50),
    ("Hermosa Beach, CA", 33.86, -118.40, 33.70, -119.00),
    ("San Diego, CA", 32.72, -117.22, 32.60, -117.80),
    ("Honolulu, HI", 21.31, -157.86),
    ("Kauai, HI", 21.97, -159.37),
    ("Maui, HI", 20.80, -156.33),
    ("Hilo, HI", 19.72, -155.08),
    # Mexico, Central America & Caribbean
    ("Tampico, MX", 22.26, -97.82, 22.30, -97.20),
    ("Veracruz, MX", 19.18, -96.13, 19.40, -95.40),
    ("Progreso, MX", 21.28, -89.66, 21.80, -89.65),
    ("Cancun, MX", 21.16, -86.82, 21.30, -86.20),
    ("Ensenada, MX", 31.87, -116.62, 31.70, -117.30),
    ("Cabo San Lucas, MX", 22.89, -109.91, 22.35, -110.20),
    ("Mazatlan, MX", 23.24, -106.41, 22.85, -106.90),
    ("Puerto Vallarta, MX", 20.65, -105.23, 20.40, -105.90),
    ("Acapulco, MX", 16.85, -99.89, 16.25, -100.10),
    ("Salina Cruz, MX", 16.17, -95.20, 15.55, -95.20),
    ("Belize City, BZ", 17.50, -88.19, 17.50, -87.40),
    ("Puerto Barrios, GT", 15.73, -88.60, 16.30, -88.00),
    ("Puerto Cortes, HN", 15.84, -87.95, 16.40, -87.60),
    ("Puerto Cabezas, NI", 14.03, -83.39, 14.00, -82.60),
    ("Puerto Limon, CR", 9.99, -83.03, 10.35, -82.40),
    ("Colon, PA", 9.36, -79.90, 9.85, -79.80),
    ("Panama City, PA", 8.95, -79.55, 8.20, -79.60),
    ("Quepos, CR", 9.43, -84.16, 8.85, -84.50),
    ("San Juan del Sur, NI", 11.25, -85.87, 10.75, -86.40),
    ("Acajutla, SV", 13.59, -89.83, 12.95, -90.00),
    ("Puerto San Jose, GT", 13.93, -90.82, 13.30, -91.00),
    ("Havana, CU", 23.14, -82.36, 23.60, -82.35),
    ("Santiago de Cuba, CU", 20.02, -75.83, 19.45, -75.85),
    ("Nassau, BS", 25.05, -77.35),
    ("Freeport, BS", 26.53, -78.70),
    ("Providenciales, TC", 21.78, -72.27),
    ("George Town, KY", 19.29, -81.37),
    ("Kingston, JM", 17.97, -76.79, 17.45, -76.80),
    ("Montego Bay, JM", 18.47, -77.92, 18.90, -77.95),
    ("Port-au-Prince, HT", 18.54, -72.34, 18.70, -73.20),
    ("Santo Domingo, DO", 18.47, -69.90, 17.95, -69.90),
    ("Puerto Plata, DO", 19.79, -70.69, 20.30, -70.70),
    ("San Juan, PR", 18.47, -66.11, 18.90, -66.10),
    ("St. Thomas, VI", 18.34, -64.93),
    ("St. Croix, VI", 17.75, -64.75),
    ("Philipsburg, SX", 18.02, -63.05),
    ("St. John's, AG", 17.12, -61.85),
    ("Pointe-a-Pitre, GP", 16.24, -61.53),
    ("Fort-de-France, MQ", 14.61, -61.07),
    ("Bridgetown, BB", 13.10, -59.61),
    ("St. George's, GD", 12.05, -61.75),
    ("Port of Spain, TT", 10.66, -61.51, 10.90, -61.90),
    ("Willemstad, CW", 12.11, -68.93),
    ("Oranjestad, AW", 12.52, -70.03),
    # South America
    ("Cartagena, CO", 10.39, -75.51, 10.75, -75.95),
    ("Barranquilla, CO", 10.99, -74.80, 11.45, -74.85),
    ("Santa Marta, CO", 11.24, -74.21, 11.75, -74.25),
    ("Buenaventura, CO", 3.88, -77.07, 3.70, -77.80),
    ("Punto Fijo, VE", 11.70, -70.20, 12.10, -70.40),
    ("La Guaira, VE", 10.60, -66.93, 11.15, -66.90),
    ("Puerto La Cruz, VE", 10.21, -64.63, 10.80, -64.60),
    ("Georgetown, GY", 6.81, -58.16, 7.35, -57.90),
    ("Paramaribo, SR", 5.85, -55.20, 6.45, -55.10),
    ("Cayenne, GF", 4.94, -52.33, 5.55, -52.10),
    ("Belem, BR", -1.45, -48.50, -0.20, -47.90),
    ("Sao Luis, BR", -2.53, -44.30, -1.80, -44.10),
    ("Fortaleza, BR", -3.73, -38.52, -3.20, -38.20),
    ("Natal, BR", -5.79, -35.20, -5.60, -34.60),
    ("Recife, BR", -8.05, -34.88, -8.05, -34.30),
    ("Salvador, BR", -12.97, -38.50, -13.20, -37.90),
    ("Vitoria, BR", -20.32, -40.30, -20.35, -39.60),
    ("Rio de Janeiro, BR", -22.91, -43.17, -23.45, -43.00),
    ("Santos, BR", -23.96, -46.33, -24.50, -46.10),
    ("Florianopolis, BR", -27.60, -48.55, -27.70, -47.80),
    ("Tramandai, BR", -29.99, -50.13, -30.25, -49.50),
    ("Punta del Este, UY", -34.95, -54.94, -35.40, -54.70),
    ("Montevideo, UY", -34.90, -56.16, -35.50, -56.00),
    ("Las Toninas, AR", -36.49, -56.70, -36.55, -56.00),
    ("Mar del Plata, AR", -38.00, -57.54, -38.30, -56.90),
    ("Puerto Madryn, AR", -42.77, -65.03, -43.00, -64.10),
    ("Rio Gallegos, AR", -51.62, -69.22, -51.75, -68.20),
    ("Ushuaia, AR", -54.80, -68.30, -55.40, -67.50),
    ("Stanley, FK", -51.69, -57.85),
    ("Punta Arenas, CL", -53.16, -70.91, -53.40, -70.40),
    ("Puerto Montt, CL", -41.47, -72.94, -41.80, -74.50),
    ("Talcahuano, CL", -36.72, -73.12, -36.65, -73.80),
    ("Valparaiso, CL", -33.05, -71.62, -33.00, -72.30),
    ("La Serena, CL", -29.90, -71.25, -29.90, -71.95),
    ("Antofagasta, CL", -23.65, -70.40, -23.65, -71.10),
    ("Iquique, CL", -20.22, -70.15, -20.25, -70.85),
    ("Arica, CL", -18.48, -70.31, -18.60, -71.00),
    ("Lurin, PE", -12.27, -76.87, -12.40, -77.55),
    ("Trujillo, PE", -8.11, -79.03, -8.35, -79.65),
    ("Talara, PE", -4.58, -81.27, -4.60, -81.90),
    ("Salinas, EC", -2.21, -80.96, -2.25, -81.60),
    ("Manta, EC", -0.95, -80.73, -0.90, -81.35),
    ("Esmeraldas, EC", 0.96, -79.65, 1.35, -80.10),
    ("Galapagos, EC", -0.74, -90.31),
    ("Easter Island, CL", -27.11, -109.36),
    # North Atlantic Islands & Europe
    ("Reykjavik, IS", 64.15, -21.94, 63.80, -22.90),
    ("Seydisfjordur, IS", 65.26, -14.00, 65.20, -12.90),
    ("Torshavn, FO", 62.01, -6.77),
    ("Shetland, GB", 60.15, -1.15),
    ("Aberdeen, GB", 57.15, -2.09, 57.20, -1.30),
    ("Newcastle, GB", 55.01, -1.43, 55.10, -0.70),
    ("Lowestoft, GB", 52.48, 1.75, 52.50, 2.35),
    ("Dover, GB", 51.13, 1.31, 51.05, 1.55),
    ("Brighton, GB", 50.82, -0.14, 50.45, -0.15),
    ("Bude, GB", 50.83, -4.55, 50.90, -5.20),
    ("Porthcurno, GB", 50.04, -5.65, 49.70, -5.90),
    ("Liverpool, GB", 53.41, -3.05, 53.55, -3.70),
    ("Belfast, GB", 54.60, -5.65, 54.70, -5.15),
    ("Dublin, IE", 53.35, -6.20, 53.35, -5.55),
    ("Cork, IE", 51.85, -8.30, 51.40, -8.30),
    ("Killala, IE", 54.21, -9.22, 54.60, -9.80),
    ("Lisbon, PT", 38.68, -9.32, 38.55, -9.95),
    ("Sines, PT", 37.95, -8.87, 37.90, -9.55),
    ("Porto, PT", 41.15, -8.68, 41.15, -9.35),
    ("Faro, PT", 37.02, -7.93, 36.60, -7.95),
    ("Madeira, PT", 32.65, -16.91),
    ("Azores, PT", 37.74, -25.67),
    ("Gran Canaria, ES", 28.12, -15.43),
    ("Tenerife, ES", 28.47, -16.25),
    ("Bilbao, ES", 43.38, -2.99, 43.75, -3.00),
    ("Vigo, ES", 42.24, -8.72, 42.25, -9.40),
    ("Cadiz, ES", 36.53, -6.29, 36.35, -6.80),
    ("Malaga, ES", 36.72, -4.42, 36.40, -4.35),
    ("Valencia, ES", 39.46, -0.32, 39.40, 0.30),
    ("Barcelona, ES", 41.38, 2.18, 41.10, 2.65),
    ("Palma, ES", 39.57, 2.65),
    ("Penmarch, FR", 47.80, -4.37, 47.55, -5.00),
    ("Lannion, FR", 48.78, -3.52, 49.15, -3.60),
    ("Dieppe, FR", 49.93, 1.08, 50.25, 0.90),
    ("Calais, FR", 50.96, 1.85, 51.10, 1.65),
    ("Bordeaux, FR", 45.00, -1.20, 45.05, -1.85),
    ("Marseille, FR", 43.29, 5.36, 42.90, 5.20),
    ("Nice, FR", 43.70, 7.26, 43.35, 7.45),
    ("Ajaccio, FR", 41.92, 8.74, 41.80, 8.20),
    ("Ostend, BE", 51.23, 2.91, 51.55, 2.65),
    ("Zandvoort, NL", 52.37, 4.53, 52.45, 3.95),
    ("Eemshaven, NL", 53.44, 6.83, 53.85, 6.65),
    ("Norden, DE", 53.60, 7.20, 54.00, 7.10),
    ("Rostock, DE", 54.18, 12.09, 54.60, 12.15),
    ("Blaabjerg, DK", 55.75, 8.20, 55.80, 7.50),
    ("Copenhagen, DK", 55.68, 12.59, 55.70, 12.70),
    ("Kristiansand, NO", 58.15, 8.00, 57.75, 8.15),
    ("Stavanger, NO", 58.97, 5.73, 58.95, 4.95),
    ("Bergen, NO", 60.39, 5.32, 60.40, 4.45),
    ("Trondheim, NO", 63.43, 10.39, 64.10, 9.20),
    ("Tromso, NO", 69.65, 18.96, 70.30, 18.20),
    ("Svalbard, NO", 78.22, 15.63, 78.10, 12.00),
    ("Gothenburg, SE", 57.71, 11.90, 57.60, 11.20),
    ("Malmo, SE", 55.60, 12.98, 55.30, 12.90),
    ("Gotland, SE", 57.64, 18.29),
    ("Stockholm, SE", 59.33, 18.25, 59.25, 19.35),
    ("Mariehamn, FI", 60.10, 19.93),
    ("Helsinki, FI", 60.17, 24.94, 59.85, 24.95),
    ("Tallinn, EE", 59.44, 24.75, 59.70, 24.70),
    ("Ventspils, LV", 57.39, 21.56, 57.45, 20.90),
    ("Riga, LV", 57.03, 24.03, 57.45, 23.60),
    ("Klaipeda, LT", 55.71, 21.13, 55.70, 20.40),
    ("Gdansk, PL", 54.40, 18.67, 54.85, 18.75),
    ("St. Petersburg, RU", 59.93, 30.20, 60.05, 28.60),
    ("Murmansk, RU", 68.97, 33.08, 69.65, 33.40),
    ("Genoa, IT", 44.41, 8.93, 44.05, 8.95),
    ("Civitavecchia, IT", 42.09, 11.79, 41.85, 11.20),
    ("Naples, IT", 40.84, 14.25, 40.45, 13.85),
    ("Palermo, IT", 38.12, 13.36, 38.50, 13.35),
    ("Mazara, IT", 37.65, 12.59, 37.35, 12.15),
    ("Catania, IT", 37.50, 15.09, 37.35, 15.70),
    ("Bari, IT", 41.12, 16.87, 41.45, 17.35),
    ("Venice, IT", 45.43, 12.38, 45.05, 12.90),
    ("Cagliari, IT", 39.22, 9.12, 38.75, 9.15),
    ("Valletta, MT", 35.90, 14.51),
    ("Split, HR", 43.51, 16.44, 43.10, 16.05),
    ("Dubrovnik, HR", 42.65, 18.09, 42.30, 17.70),
    ("Durres, AL", 41.32, 19.44, 41.25, 18.85),
    ("Corfu, GR", 39.62, 19.92, 39.40, 19.35),
    ("Athens, GR", 37.90, 23.75, 37.45, 23.85),
    ("Chania, GR", 35.51, 24.02, 35.85, 24.00),
    ("Thessaloniki, GR", 40.63, 22.94, 40.00, 23.25),
    ("Limassol, CY", 34.68, 33.04, 34.25, 33.05),
    ("Izmir, TR", 38.42, 27.14, 38.55, 26.20),
    ("Istanbul, TR", 41.01, 28.98, 41.55, 29.35),
    ("Antalya, TR", 36.88, 30.70, 36.35, 30.75),
    ("Trabzon, TR", 41.00, 39.72, 41.50, 39.70),
    ("Varna, BG", 43.21, 27.92, 43.20, 28.60),
    ("Constanta, RO", 44.17, 28.65, 44.15, 29.35),
    ("Odesa, UA", 46.48, 30.73, 46.00, 31.00),
    ("Novorossiysk, RU", 44.72, 37.77, 44.30, 37.35),
    ("Sochi, RU", 43.59, 39.72, 43.25, 39.20),
    ("Poti, GE", 42.15, 41.67, 42.15, 40.95),
    # Middle East & North Africa
    ("Tangier, MA", 35.77, -5.80, 35.95, -5.95),
    ("Casablanca, MA", 33.59, -7.62, 33.80, -8.25),
    ("Agadir, MA", 30.42, -9.60, 30.45, -10.30),
    ("Oran, DZ", 35.70, -0.64, 36.15, -0.65),
    ("Algiers, DZ", 36.77, 3.06, 37.20, 3.05),
    ("Annaba, DZ", 36.90, 7.77, 37.35, 7.80),
    ("Bizerte, TN", 37.27, 9.87, 37.65, 9.85),
    ("Tunis, TN", 36.81, 10.25, 37.10, 10.80),
    ("Tripoli, LY", 32.89, 13.19, 33.40, 13.20),
    ("Benghazi, LY", 32.12, 20.07, 32.55, 19.65),
    ("Alexandria, EG", 31.20, 29.92, 31.70, 29.85),
    ("Port Said, EG", 31.26, 32.30, 31.75, 32.30),
    ("Suez, EG", 29.93, 32.56, 28.95, 32.95),
    ("Zafarana, EG", 29.11, 32.65, 28.75, 33.10),
    ("Hurghada, EG", 27.26, 33.81, 27.25, 34.45),
    ("Aqaba, JO", 29.53, 35.00, 28.90, 34.80),
    ("Tel Aviv, IL", 32.09, 34.77, 32.15, 34.10),
    ("Beirut, LB", 33.89, 35.48, 33.95, 34.85),
    ("Duba, SA", 27.35, 35.69, 27.15, 35.10),
    ("Yanbu, SA", 24.09, 38.06, 23.85, 37.45),
    ("Jeddah, SA", 21.49, 39.17, 21.30, 38.55),
    ("Aden, YE", 12.79, 45.02, 12.30, 45.05),
    ("Salalah, OM", 17.01, 54.09, 16.45, 54.25),
    ("Muscat, OM", 23.61, 58.54, 24.15, 58.85),
    ("Barka, OM", 23.68, 57.89, 24.25, 58.05),
    ("Fujairah, AE", 25.13, 56.35, 25.15, 57.00),
    ("Dubai, AE", 25.25, 55.27, 25.70, 54.90),
    ("Abu Dhabi, AE", 24.47, 54.37, 25.05, 54.10),
    ("Doha, QA", 25.29, 51.55, 25.55, 52.10),
    ("Manama, BH", 26.23, 50.59, 26.55, 50.90),
    ("Dammam, SA", 26.43, 50.10, 26.80, 50.50),
    ("Kuwait City, KW", 29.38, 47.99, 29.15, 48.65),
    ("Basra, IQ", 29.97, 48.47, 29.60, 48.95),
    ("Bushehr, IR", 28.92, 50.82, 28.60, 50.20),
    ("Bandar Abbas, IR", 27.18, 56.27, 26.65, 56.25),
    ("Chabahar, IR", 25.29, 60.64, 24.75, 60.65),
    # Sub-Saharan Africa & Indian Ocean
    ("Nouakchott, MR", 18.08, -16.00, 18.05, -16.70),
    ("Praia, CV", 14.92, -23.51),
    ("Dakar, SN", 14.72, -17.47, 14.65, -18.15),
    ("Banjul, GM", 13.45, -16.58, 13.45, -17.30),
    ("Conakry, GN", 9.54, -13.68, 9.25, -14.35),
    ("Freetown, SL", 8.48, -13.23, 8.25, -13.90),
    ("Monrovia, LR", 6.31, -10.80, 5.95, -11.35),
    ("Abidjan, CI", 5.31, -4.01, 4.75, -4.00),
    ("Accra, GH", 5.55, -0.19, 5.00, -0.15),
    ("Lome, TG", 6.13, 1.22, 5.55, 1.25),
    ("Cotonou, BJ", 6.36, 2.43, 5.80, 2.45),
    ("Lagos, NG", 6.44, 3.42, 5.85, 3.45),
    ("Port Harcourt, NG", 4.44, 7.17, 3.90, 7.15),
    ("Douala, CM", 4.02, 9.65, 3.55, 8.95),
    ("Libreville, GA", 0.39, 9.45, 0.30, 8.75),
    ("Sao Tome, ST", 0.34, 6.73),
    ("Pointe-Noire, CG", -4.78, 11.86, -4.90, 11.15),
    ("Luanda, AO", -8.84, 13.23, -8.85, 12.50),
    ("Benguela, AO", -12.58, 13.40, -12.55, 12.70),
    ("Swakopmund, NA", -22.68, 14.53, -22.70, 13.80),
    ("Cape Town, ZA", -33.92, 18.42, -34.10, 17.65),
    ("Gqeberha, ZA", -33.96, 25.62, -34.45, 25.75),
    ("East London, ZA", -33.02, 27.91, -33.45, 28.30),
    ("Durban, ZA", -29.86, 31.04, -30.05, 31.70),
    ("Maputo, MZ", -25.97, 32.60, -26.05, 33.40),
    ("Beira, MZ", -19.84, 34.84, -20.20, 35.50),
    ("Nacala, MZ", -14.54, 40.68, -14.60, 41.35),
    ("Mahajanga, MG", -15.72, 46.32, -15.30, 45.75),
    ("Toamasina, MG", -18.15, 49.41, -18.20, 50.15),
    ("Moroni, KM", -11.70, 43.25),
    ("Victoria, SC", -4.62, 55.45),
    ("Port Louis, MU", -20.16, 57.50),
    ("Saint-Denis, RE", -20.88, 55.45),
    ("Dar es Salaam, TZ", -6.81, 39.29, -6.80, 40.00),
    ("Mombasa, KE", -4.05, 39.67, -4.15, 40.35),
    ("Mogadishu, SO", 2.04, 45.34, 1.70, 45.95),
    ("Bosaso, SO", 11.28, 49.18, 11.80, 49.20),
    ("Berbera, SO", 10.44, 45.01, 10.95, 45.00),
    ("Djibouti, DJ", 11.59, 43.15, 11.85, 43.85),
    ("Massawa, ER", 15.61, 39.45, 15.95, 40.15),
    ("Port Sudan, SD", 19.62, 37.22, 19.65, 37.95),
    ("Ascension, SH", -7.94, -14.36),
    ("St. Helena, SH", -15.93, -5.72),
    # South Asia
    ("Gwadar, PK", 25.12, 62.33, 24.55, 62.35),
    ("Karachi, PK", 24.82, 67.00, 24.25, 66.80),
    ("Mumbai, IN", 19.08, 72.83, 18.95, 72.10),
    ("Goa, IN", 15.49, 73.81, 15.35, 73.10),
    ("Kochi, IN", 9.96, 76.24, 9.80, 75.55),
    ("Tuticorin, IN", 8.80, 78.16, 8.55, 78.75),
    ("Chennai, IN", 13.08, 80.29, 13.05, 81.00),
    ("Visakhapatnam, IN", 17.69, 83.30, 17.35, 83.85),
    ("Digha, IN", 21.62, 87.52, 21.05, 87.75),
    ("Port Blair, IN", 11.62, 92.73),
    ("Colombo, LK", 6.93, 79.84, 6.80, 79.15),
    ("Matara, LK", 5.95, 80.55, 5.45, 80.60),
    ("Male, MV", 4.17, 73.51),
    ("Diego Garcia, IO", -7.31, 72.41),
    ("Kuakata, BD", 21.82, 90.12, 21.20, 90.15),
    ("Cox's Bazar, BD", 21.43, 91.97, 21.15, 91.30),
    ("Yangon, MM", 16.40, 96.15, 15.55, 95.80),
    # Southeast Asia
    ("Phuket, TH", 7.88, 98.30, 7.75, 97.60),
    ("Satun, TH", 6.62, 99.98, 6.45, 99.30),
    ("Songkhla, TH", 7.20, 100.60, 7.50, 101.25),
    ("Rayong, TH", 12.68, 101.28, 12.10, 101.15),
    ("Sihanoukville, KH", 10.61, 103.50, 10.25, 102.85),
    ("Vung Tau, VN", 10.35, 107.08, 9.85, 107.45),
    ("Quy Nhon, VN", 13.78, 109.23, 13.80, 109.90),
    ("Da Nang, VN", 16.07, 108.25, 16.30, 108.95),
    ("Hai Phong, VN", 20.84, 106.80, 20.40, 107.50),
    ("Penang, MY", 5.42, 100.30, 5.45, 99.65),
    ("Morib, MY", 2.75, 101.44, 2.65, 100.90),
    ("Kuantan, MY", 3.81, 103.35, 3.85, 104.05),
    ("Mersing, MY", 2.43, 103.84, 2.55, 104.45),
    ("Kuching, MY", 1.65, 110.35, 2.30, 110.20),
    ("Kota Kinabalu, MY", 5.98, 116.07, 6.35, 115.45),
    ("Brunei, BN", 4.94, 114.95, 5.45, 114.55),
    ("Singapore, SG", 1.29, 103.85, 1.25, 104.30),
    ("Batam, ID", 1.13, 104.05, 1.15, 104.60),
    ("Medan, ID", 3.78, 98.69, 4.15, 99.25),
    ("Padang, ID", -0.95, 100.35, -1.25, 99.65),
    ("Jakarta, ID", -6.12, 106.85, -5.55, 106.95),
    ("Surabaya, ID", -7.20, 112.75, -6.65, 113.05),
    ("Bali, ID", -8.72, 115.20, -9.25, 115.20),
    ("Balikpapan, ID", -1.27, 116.83, -1.50, 117.45),
    ("Makassar, ID", -5.14, 119.41, -5.20, 118.70),
    ("Manado, ID", 1.48, 124.84, 1.95, 124.55),
    ("Ambon, ID", -3.70, 128.17),
    ("Jayapura, ID", -2.53, 140.72, -2.00, 140.85),
    ("Kupang, ID", -10.17, 123.58, -10.35, 122.90),
    ("Dili, TL", -8.56, 125.57, -8.10, 125.55),
    ("Manila, PH", 14.50, 120.90, 14.40, 119.85),
    ("La Union, PH", 16.62, 120.31, 16.65, 119.60),
    ("Baler, PH", 15.76, 121.56, 15.80, 122.25),
    ("Cebu, PH", 10.31, 123.90, 10.25, 124.55),
    ("Davao, PH", 7.07, 125.61, 6.45, 126.20),
    ("Puerto Princesa, PH", 9.74, 118.74, 9.65, 119.35),
    # East Asia
    ("Sanya, CN", 18.25, 109.51, 17.75, 109.55),
    ("Hong Kong, HK", 22.24, 114.22, 21.75, 114.40),
    ("Shantou, CN", 23.35, 116.68, 22.85, 117.00),
    ("Xiamen, CN", 24.48, 118.12, 24.15, 118.65),
    ("Wenzhou, CN", 27.99, 120.85, 27.85, 121.55),
    ("Shanghai, CN", 31.23, 121.85, 31.15, 122.65),
    ("Qingdao, CN", 36.07, 120.38, 35.65, 120.95),
    ("Dalian, CN", 38.91, 121.62, 38.45, 121.95),
    ("Tianjin, CN", 39.00, 117.72, 38.75, 118.55),
    ("Kaohsiung, TW", 22.62, 120.27, 22.30, 119.70),
    ("Taipei, TW", 25.18, 121.44, 25.60, 121.55),
    ("Toucheng, TW", 24.86, 121.83, 24.85, 122.50),
    ("Incheon, KR", 37.46, 126.62, 37.25, 125.75),
    ("Busan, KR", 35.15, 129.12, 34.80, 129.45),
    ("Jeju, KR", 33.49, 126.53),
    ("Okinawa, JP", 26.21, 127.68),
    ("Fukuoka, JP", 33.62, 130.35, 34.05, 130.00),
    ("Miyazaki, JP", 31.91, 131.45, 31.85, 132.15),
    ("Shima, JP", 34.33, 136.83, 33.85, 137.00),
    ("Chikura, JP", 34.97, 139.96, 34.75, 140.65),
    ("Ibaraki, JP", 36.79, 140.75, 36.75, 141.40),
    ("Sendai, JP", 38.27, 141.05, 38.25, 141.75),
    ("Hakodate, JP", 41.77, 140.73, 41.55, 141.25),
    ("Ishikari, JP", 43.24, 141.35, 43.65, 140.90),
    ("Vladivostok, RU", 43.10, 131.90, 42.55, 132.15),
    ("Sakhalin, RU", 46.96, 142.74, 46.45, 143.60),
    ("Magadan, RU", 59.56, 150.80, 58.85, 150.80),
    ("Kamchatka, RU", 53.02, 158.65, 52.55, 159.45),
    # Oceania & Pacific Islands
    ("Darwin, AU", -12.46, 130.84, -11.95, 130.40),
    ("Port Hedland, AU", -20.31, 118.58, -19.75, 118.40),
    ("Perth, AU", -31.95, 115.75, -32.00, 115.05),
    ("Adelaide, AU", -34.93, 138.50, -35.65, 137.90),
    ("Melbourne, AU", -38.33, 144.32, -38.85, 144.40),
    ("Hobart, AU", -42.88, 147.33, -43.35, 147.90),
    ("Sydney, AU", -33.89, 151.28, -33.90, 151.95),
    ("Sunshine Coast, AU", -26.65, 153.10, -26.60, 153.80),
    ("Townsville, AU", -19.26, 146.82, -18.85, 147.55),
    ("Cairns, AU", -16.92, 145.78, -16.60, 146.45),
    ("Port Moresby, PG", -9.48, 147.15, -9.95, 146.80),
    ("Madang, PG", -5.22, 145.80, -4.75, 146.30),
    ("Honiara, SB", -9.43, 159.95),
    ("Port Vila, VU", -17.73, 168.32),
    ("Noumea, NC", -22.27, 166.44),
    ("Norfolk Island, NF", -29.04, 167.95),
    ("Suva, FJ", -18.14, 178.44),
    ("Nuku'alofa, TO", -21.14, -175.20),
    ("Apia, WS", -13.83, -171.76),
    ("Pago Pago, AS", -14.28, -170.70),
    ("Rarotonga, CK", -21.21, -159.78),
    ("Papeete, PF", -17.53, -149.57),
    ("Auckland, NZ", -36.85, 174.76, -36.45, 175.40),
    ("Tauranga, NZ", -37.68, 176.17, -37.25, 176.60),
    ("Wellington, NZ", -41.29, 174.78, -41.55, 175.35),
    ("Christchurch, NZ", -43.53, 172.73, -43.65, 173.50),
    ("Invercargill, NZ", -46.60, 168.35, -47.05, 167.80),
    ("Guam, GU", 13.44, 144.79),
    ("Saipan, MP", 15.19, 145.75),
    ("Koror, PW", 7.34, 134.48),
    ("Yap, FM", 9.51, 138.13),
    ("Chuuk, FM", 7.45, 151.85),
    ("Pohnpei, FM", 6.96, 158.21),
    ("Majuro, MH", 7.09, 171.38),
    ("Tarawa, KI", 1.33, 173.00),
    ("Nauru, NR", -0.53, 166.93),
    ("Funafuti, TV", -8.52, 179.20),
    ("Midway, US", 28.21, -177.38),
]

# ---------------------------------------------------------------------------
# Offshore Subsea Branching Units (NODE_BRANCH, stored with empty label)
# Provide realistic trunk-and-branch junctions and parallel corridor fan-out.
# ---------------------------------------------------------------------------
BRANCH_UNITS: list[tuple[str, float, float]] = [
    # North Atlantic
    ("BU_NATL_NW", 49.5, -44.0),
    ("BU_NATL_N1", 54.0, -33.0),
    ("BU_NATL_N2", 54.2, -17.0),
    ("BU_NATL_C1", 43.0, -54.0),
    ("BU_NATL_C2", 47.0, -35.0),
    ("BU_NATL_C3", 49.2, -14.0),
    ("BU_NATL_M1", 40.5, -58.0),
    ("BU_NATL_M2", 44.0, -38.0),
    ("BU_NATL_M3", 46.8, -16.0),
    ("BU_NATL_S1", 37.5, -56.0),
    ("BU_NATL_S2", 40.5, -36.0),
    ("BU_NATL_S3", 42.5, -18.0),
    ("BU_NATL_AZ_W", 36.2, -38.0),
    ("BU_NATL_AZ_E", 38.2, -16.5),
    ("BU_BISCAY", 46.2, -6.5),
    ("BU_WAPP", 49.6, -9.2),
    ("BU_CELTIC", 51.2, -6.5),
    ("BU_NORTHSEA_S", 52.3, 3.1),
    ("BU_NORTHSEA_C", 55.2, 4.2),
    ("BU_NORTHSEA_N", 58.8, 2.5),
    ("BU_NORW_SEA", 64.5, 4.5),
    ("BU_ICELAND_S", 62.5, -19.5),
    ("BU_BALTIC_C", 56.3, 18.8),
    ("BU_BALTIC_S", 55.0, 15.6),
    # Mid & South Atlantic
    ("BU_WATL_N", 34.0, -70.0),
    ("BU_WATL_S", 28.5, -69.5),
    ("BU_SATL_CAR", 20.5, -62.5),
    ("BU_SATL_EQ1", 10.5, -49.0),
    ("BU_SATL_EQ2", 3.5, -40.5),
    ("BU_SATL_BR_PT_1", 4.0, -32.5),
    ("BU_SATL_BR_PT_2", 18.5, -24.5),
    ("BU_SATL_BR_ES", 22.0, -21.0),
    ("BU_SATL_CROSS_1", -3.0, -22.0),
    ("BU_SATL_CROSS_2", -0.5, -8.0),
    ("BU_SATL_S_1", -15.5, -24.0),
    ("BU_SATL_S_2", -22.5, -5.0),
    ("BU_SATL_S_3", -29.0, 7.5),
    ("BU_WAFR_N", 24.0, -18.0),
    ("BU_WAFR_W", 12.0, -19.5),
    ("BU_WAFR_SW", 4.0, -12.0),
    ("BU_GUINEA_W", 3.5, -3.5),
    ("BU_GUINEA_E", 2.5, 5.2),
    ("BU_ANGOLA_W", -6.5, 9.5),
    ("BU_NAMIB_W", -18.5, 10.0),
    ("BU_CAPE_W", -31.5, 14.5),
    ("BU_CAPE_S", -36.2, 20.0),
    ("BU_BR_NE", -6.0, -32.8),
    ("BU_BR_E", -16.5, -36.5),
    ("BU_BR_SE", -26.0, -44.0),
    ("BU_ARG_E", -40.5, -59.0),
    ("BU_ARG_S", -48.5, -63.0),
    # Gulf of Mexico & Caribbean
    ("BU_GOM_W", 24.8, -94.0),
    ("BU_GOM_C", 25.5, -89.0),
    ("BU_GOM_E", 25.0, -84.8),
    ("BU_YUCATAN", 21.6, -85.5),
    ("BU_CAR_W", 16.8, -83.8),
    ("BU_CAR_SW", 12.2, -80.8),
    ("BU_CAR_C", 15.8, -74.5),
    ("BU_CAR_E", 15.5, -66.5),
    ("BU_CAR_SE", 12.8, -64.5),
    ("BU_WINDWARD", 19.8, -73.8),
    ("BU_MONA", 18.4, -67.8),
    ("BU_FL_STR", 24.4, -80.4),
    # Mediterranean & Black Sea
    ("BU_GIB_W", 36.1, -7.2),
    ("BU_GIB_E", 36.2, -3.2),
    ("BU_WMED_W", 38.2, 1.2),
    ("BU_WMED_C", 40.0, 5.5),
    ("BU_WMED_E", 38.6, 10.6),
    ("BU_TYRRH", 40.5, 12.2),
    ("BU_SICILY", 36.8, 12.8),
    ("BU_IONIAN", 36.4, 18.5),
    ("BU_ADRIATIC", 42.5, 15.8),
    ("BU_EMED_W", 34.8, 22.8),
    ("BU_EMED_C", 33.9, 28.0),
    ("BU_EMED_E", 33.4, 32.8),
    ("BU_BLACK_C", 43.2, 34.0),
    # Red Sea, Middle East & Indian Ocean
    ("BU_RED_N", 26.2, 35.2),
    ("BU_RED_C", 20.5, 38.4),
    ("BU_RED_S", 15.5, 41.6),
    ("BU_ADEN_W", 12.3, 45.2),
    ("BU_ADEN_E", 13.8, 50.8),
    ("BU_ARAB_W", 18.0, 59.5),
    ("BU_ARAB_N", 23.2, 63.5),
    ("BU_ARAB_C", 16.5, 66.5),
    ("BU_ARAB_S", 10.5, 69.0),
    ("BU_OMAN_G", 24.5, 59.0),
    ("BU_GULF_C", 26.5, 52.8),
    ("BU_GULF_N", 28.2, 49.8),
    ("BU_EAFR_N", 6.5, 50.5),
    ("BU_EAFR_C", -2.5, 43.5),
    ("BU_MOZ_N", -12.0, 42.8),
    ("BU_MOZ_S", -22.5, 38.0),
    ("BU_IND_W", -12.5, 57.0),
    ("BU_IND_SW", -26.5, 45.0),
    ("BU_IND_C", -13.0, 82.0),
    ("BU_IND_SE", -24.0, 99.0),
    ("BU_LANKA_S", 4.5, 80.5),
    ("BU_BOB_W", 11.5, 84.5),
    ("BU_BOB_N", 17.5, 89.0),
    ("BU_ANDAMAN", 9.0, 95.5),
    ("BU_MALACCA_N", 5.8, 97.8),
    ("BU_SUMATRA_W", -3.0, 97.5),
    ("BU_JAVA_S", -11.5, 108.5),
    # SE & East Asia
    ("BU_SCS_S", 3.8, 107.0),
    ("BU_SCS_C", 11.5, 112.5),
    ("BU_SCS_N", 18.5, 115.8),
    ("BU_LUZON", 20.6, 121.0),
    ("BU_GOT", 9.5, 102.0),
    ("BU_JAVA_E", -6.0, 115.5),
    ("BU_CELEBES", 3.2, 122.0),
    ("BU_BANDA", -5.5, 129.0),
    ("BU_ECS_S", 27.5, 124.5),
    ("BU_ECS_N", 32.0, 125.8),
    ("BU_YELLOW", 36.2, 123.5),
    ("BU_PHIL_W", 18.5, 129.0),
    ("BU_PHIL_C", 22.0, 136.5),
    ("BU_PHIL_N", 29.0, 138.0),
    ("BU_SOJ", 39.0, 134.5),
    ("BU_JP_E", 36.5, 146.5),
    # Pacific & Oceania
    ("BU_NPAC_W1", 43.0, 158.0),
    ("BU_NPAC_W2", 47.0, 174.0),
    ("BU_NPAC_E1", 49.0, -162.0),
    ("BU_NPAC_E2", 47.5, -142.0),
    ("BU_CPAC_W1", 34.5, 156.0),
    ("BU_CPAC_W2", 36.5, 174.0),
    ("BU_CPAC_E1", 37.5, -164.0),
    ("BU_CPAC_E2", 37.5, -142.0),
    ("BU_HI_W", 22.5, -169.0),
    ("BU_HI_E", 27.5, -140.0),
    ("BU_HI_NE", 31.5, -138.0),
    ("BU_HI_SW", 11.0, -172.0),
    ("BU_GUAM_E", 16.5, 160.0),
    ("BU_GUAM_S", 4.5, 148.0),
    ("BU_CORAL_N", -14.0, 154.0),
    ("BU_CORAL_S", -22.5, 158.5),
    ("BU_TASMAN_N", -31.5, 161.5),
    ("BU_TASMAN_C", -36.0, 163.0),
    ("BU_TASMAN_S", -42.5, 161.0),
    ("BU_AUS_SW", -36.5, 118.0),
    ("BU_AUS_S", -38.0, 132.0),
    ("BU_AUS_NW", -15.5, 121.5),
    ("BU_SPAC_W", -26.5, -172.0),
    ("BU_SPAC_C", -24.5, -148.0),
    ("BU_SPAC_E1", -28.0, -126.0),
    ("BU_SPAC_E2", -30.5, -90.0),
    ("BU_EPAC_N", 24.0, -122.0),
    ("BU_EPAC_C", 13.5, -104.0),
    ("BU_EPAC_S", 5.5, -86.0),
    ("BU_SAPAC_N", -6.0, -84.0),
    ("BU_SAPAC_C", -18.0, -76.5),
    ("BU_SAPAC_S", -34.0, -76.0),
    ("BU_HORN", -57.2, -68.5),
    ("BU_ALASKA_G", 55.5, -145.0),
]

# ---------------------------------------------------------------------------
# Original Cleanroom Named Submarine Cable Corridors
# Format: (corridor_name, [chain1, chain2, ...])
# Each chain is a sequence of node keys from LANDING_STATIONS or BRANCH_UNITS.
# ---------------------------------------------------------------------------
SUBSEA_SYSTEMS: list[tuple[str, list[list[str]]]] = [
    # --- North Atlantic (14 systems) ---
    ("Arctic Atlantic (CA-GL-IS)", [
        ["St. John's, NL", "Qaqortoq, GL", "Nuuk, GL"],
        ["Qaqortoq, GL", "Reykjavik, IS"],
    ]),
    ("Farice North Link (IS-FO-UK)", [
        ["Reykjavik, IS", "BU_ICELAND_S", "Seydisfjordur, IS", "Torshavn, FO", "Shetland, GB", "Aberdeen, GB"],
    ]),
    ("North Atlantic Polar (IS-IE-NO)", [
        ["Reykjavik, IS", "BU_ICELAND_S", "Killala, IE"],
        ["Torshavn, FO", "Bergen, NO"],
        ["Seydisfjordur, IS", "Tromso, NO"],
    ]),
    ("North Atlantic North (CA-IE-UK)", [
        ["Halifax, NS", "St. John's, NL", "BU_NATL_NW", "BU_NATL_N1", "BU_NATL_N2", "Killala, IE"],
        ["BU_NATL_N2", "Dublin, IE", "Liverpool, GB"],
    ]),
    ("North Atlantic Express A (US-IE)", [
        ["Boston, MA", "Halifax, NS", "BU_NATL_C1", "BU_NATL_C2", "BU_NATL_C3", "Cork, IE", "Bude, GB"],
    ]),
    ("North Atlantic Express B (NY-UK)", [
        ["Long Island, NY", "BU_NATL_C1", "BU_NATL_C2", "BU_NATL_C3", "BU_WAPP", "Porthcurno, GB", "Bude, GB"],
    ]),
    ("Trans-Atlantic Core (NY-FR)", [
        ["Long Island, NY", "BU_NATL_M1", "BU_NATL_M2", "BU_NATL_M3", "BU_WAPP", "Lannion, FR"],
        ["BU_NATL_M3", "Penmarch, FR"],
    ]),
    ("Trans-Atlantic Direct (NJ-UK-NL)", [
        ["Manasquan, NJ", "BU_NATL_M1", "BU_NATL_M2", "BU_NATL_C3", "Bude, GB"],
        ["Brighton, GB", "Dieppe, FR"],
        ["Lowestoft, GB", "BU_NORTHSEA_S", "Zandvoort, NL"],
    ]),
    ("Trans-Atlantic Central (NJ-DK)", [
        ["Manasquan, NJ", "BU_NATL_NW", "BU_NATL_N1", "Torshavn, FO", "BU_NORTHSEA_N", "Blaabjerg, DK"],
        ["BU_NATL_N1", "Stavanger, NO"],
    ]),
    ("Trans-Atlantic South (VA-ES)", [
        ["Virginia Beach, VA", "BU_NATL_S1", "BU_NATL_S2", "BU_NATL_S3", "BU_BISCAY", "Bilbao, ES"],
        ["BU_BISCAY", "Bordeaux, FR"],
    ]),
    ("Trans-Atlantic Iberia (VA-PT)", [
        ["Virginia Beach, VA", "BU_NATL_S1", "BU_NATL_AZ_W", "Azores, PT", "BU_NATL_AZ_E", "Lisbon, PT"],
        ["BU_NATL_AZ_E", "Sines, PT"],
    ]),
    ("Trans-Atlantic Biscay (VA-FR)", [
        ["Virginia Beach, VA", "BU_NATL_M1", "BU_NATL_S2", "BU_NATL_M3", "BU_BISCAY", "Penmarch, FR"],
    ]),
    ("Bermuda Atlantic Ring (US-BM-PT)", [
        ["Manasquan, NJ", "BU_WATL_N", "Hamilton, BM", "BU_NATL_AZ_W", "Azores, PT", "Madeira, PT", "Lisbon, PT"],
        ["Myrtle Beach, SC", "Hamilton, BM"],
    ]),
    ("Azores-Europe Trunk (PT-ES-UK)", [
        ["Azores, PT", "Vigo, ES", "BU_BISCAY", "Porthcurno, GB"],
        ["Madeira, PT", "Gran Canaria, ES", "Faro, PT", "Lisbon, PT"],
    ]),
    # --- Mid & South Atlantic (11 systems) ---
    ("Americas Atlantic Express (US-BR)", [
        ["Boca Raton, FL", "Hamilton, BM", "BU_SATL_CAR", "BU_SATL_EQ1", "BU_SATL_EQ2", "Fortaleza, BR"],
    ]),
    ("East Coast-South America (NY-BR-AR)", [
        ["Virginia Beach, VA", "BU_WATL_N", "BU_WATL_S", "San Juan, PR", "BU_SATL_EQ1", "Fortaleza, BR", "BU_BR_NE", "BU_BR_E", "Rio de Janeiro, BR", "Santos, BR", "BU_BR_SE", "Las Toninas, AR"],
    ]),
    ("Carolina-South America (SC-AR)", [
        ["Myrtle Beach, SC", "BU_WATL_S", "BU_SATL_CAR", "BU_SATL_EQ2", "BU_BR_NE", "Salvador, BR", "Rio de Janeiro, BR", "Punta del Este, UY", "Las Toninas, AR"],
    ]),
    ("South Atlantic Direct (BR-PT)", [
        ["Fortaleza, BR", "BU_SATL_BR_PT_1", "Praia, CV", "BU_SATL_BR_PT_2", "Madeira, PT", "Sines, PT"],
        ["Fortaleza, BR", "BU_SATL_BR_PT_1", "BU_SATL_BR_ES", "Tenerife, ES", "Cadiz, ES"],
    ]),
    ("South Atlantic Equatorial (BR-CM)", [
        ["Fortaleza, BR", "BU_SATL_CROSS_1", "BU_SATL_CROSS_2", "Sao Tome, ST", "Douala, CM"],
        ["BU_SATL_CROSS_2", "Lagos, NG"],
    ]),
    ("South Atlantic Express (BR-AO-ZA)", [
        ["Fortaleza, BR", "BU_SATL_CROSS_1", "BU_SATL_S_1", "Luanda, AO", "BU_NAMIB_W", "BU_CAPE_W", "Cape Town, ZA"],
        ["Rio de Janeiro, BR", "BU_SATL_S_1", "BU_SATL_S_2", "BU_SATL_S_3", "Cape Town, ZA"],
    ]),
    ("Mid-Atlantic Islands (BR-SH-ZA)", [
        ["Recife, BR", "Ascension, SH", "St. Helena, SH", "Cape Town, ZA"],
        ["Ascension, SH", "Abidjan, CI"],
    ]),
    ("Europe-West Africa Main (PT-ZA)", [
        ["Lisbon, PT", "Madeira, PT", "Gran Canaria, ES", "BU_WAFR_N", "Dakar, SN", "BU_WAFR_W", "BU_WAFR_SW", "BU_GUINEA_W", "Abidjan, CI", "Accra, GH", "Lagos, NG", "BU_GUINEA_E", "Pointe-Noire, CG", "BU_ANGOLA_W", "Luanda, AO", "BU_NAMIB_W", "Swakopmund, NA", "BU_CAPE_W", "Cape Town, ZA"],
    ]),
    ("West Africa Express (ES-NG-ZA)", [
        ["Cadiz, ES", "Tenerife, ES", "BU_WAFR_N", "Praia, CV", "BU_WAFR_W", "Freetown, SL", "BU_WAFR_SW", "Accra, GH", "BU_GUINEA_E", "Libreville, GA", "BU_ANGOLA_W", "Benguela, AO", "Swakopmund, NA", "Cape Town, ZA"],
    ]),
    ("West Africa Coastal Festoon", [
        ["Casablanca, MA", "Agadir, MA", "Gran Canaria, ES", "Nouakchott, MR", "Dakar, SN", "Banjul, GM", "Conakry, GN", "Freetown, SL", "Monrovia, LR", "Abidjan, CI", "Accra, GH", "Lome, TG", "Cotonou, BJ", "Lagos, NG", "Port Harcourt, NG", "Douala, CM", "Libreville, GA", "Sao Tome, ST", "Pointe-Noire, CG", "Luanda, AO"],
    ]),
    ("Cape Verde-Morocco Link", [
        ["Casablanca, MA", "Madeira, PT"],
        ["Agadir, MA", "Tenerife, ES", "Nouakchott, MR", "Praia, CV", "Dakar, SN"],
    ]),
    # --- Gulf of Mexico & Caribbean (12 systems) ---
    ("Gulf of Mexico West (TX-MX)", [
        ["Galveston, TX", "Corpus Christi, TX", "Brownsville, TX", "Tampico, MX", "Veracruz, MX", "BU_GOM_W", "Progreso, MX", "Cancun, MX"],
    ]),
    ("Gulf of Mexico Express (US-MX)", [
        ["New Orleans, LA", "BU_GOM_C", "Veracruz, MX"],
        ["Tampa, FL", "BU_GOM_E", "BU_YUCATAN", "Cancun, MX"],
        ["Galveston, TX", "BU_GOM_W", "BU_GOM_C", "Panama City, FL", "Tampa, FL", "Naples, FL", "Key West, FL"],
    ]),
    ("Florida-Bahamas Ring", [
        ["Boca Raton, FL", "Freeport, BS", "Nassau, BS", "Miami, FL"],
        ["Nassau, BS", "Providenciales, TC", "Puerto Plata, DO"],
    ]),
    ("Florida-Colombia Express (US-CO)", [
        ["Miami, FL", "BU_FL_STR", "BU_WINDWARD", "BU_CAR_C", "Barranquilla, CO", "Cartagena, CO"],
        ["Boca Raton, FL", "Jacksonville, FL"],
    ]),
    ("Florida-Panama Express (US-PA)", [
        ["Miami, FL", "Key West, FL", "BU_YUCATAN", "BU_CAR_W", "BU_CAR_SW", "Colon, PA"],
        ["Naples, FL", "George Town, KY", "BU_CAR_SW", "Colon, PA"],
    ]),
    ("Florida-Caribbean Core (US-PR-VE)", [
        ["Vero Beach, FL", "Jacksonville, FL", "BU_WATL_S", "San Juan, PR", "BU_CAR_E", "La Guaira, VE"],
        ["Miami, FL", "Puerto Plata, DO", "San Juan, PR", "St. Thomas, VI", "St. Croix, VI"],
    ]),
    ("Greater Antilles Ring", [
        ["Key West, FL", "Havana, CU", "George Town, KY", "Montego Bay, JM", "Kingston, JM", "Santiago de Cuba, CU", "Port-au-Prince, HT", "Santo Domingo, DO", "BU_MONA", "San Juan, PR"],
    ]),
    ("Caribbean Central Mesh", [
        ["Kingston, JM", "BU_CAR_C", "Santa Marta, CO"],
        ["Santo Domingo, DO", "BU_CAR_C", "Cartagena, CO"],
        ["San Juan, PR", "BU_MONA", "Willemstad, CW", "Oranjestad, AW", "Punto Fijo, VE"],
        ["Cancun, MX", "Havana, CU", "Montego Bay, JM", "Colon, PA"],
    ]),
    ("Lesser Antilles Arc", [
        ["San Juan, PR", "St. Thomas, VI", "Philipsburg, SX", "St. John's, AG", "Pointe-a-Pitre, GP", "Fort-de-France, MQ", "Bridgetown, BB", "St. George's, GD", "Port of Spain, TT"],
        ["St. Croix, VI", "BU_CAR_E", "BU_CAR_SE", "Port of Spain, TT"],
    ]),
    ("Southern Caribbean Trunk (CO-TT)", [
        ["Colon, PA", "Cartagena, CO", "Barranquilla, CO", "Santa Marta, CO", "Oranjestad, AW", "Willemstad, CW", "Punto Fijo, VE", "La Guaira, VE", "Puerto La Cruz, VE", "Port of Spain, TT"],
    ]),
    ("Central America Caribbean Trunk", [
        ["Cancun, MX", "Belize City, BZ", "Puerto Barrios, GT", "Puerto Cortes, HN", "BU_CAR_W", "Puerto Cabezas, NI", "Puerto Limon, CR", "Colon, PA"],
    ]),
    ("Guianas Atlantic Trunk (TT-BR)", [
        ["Port of Spain, TT", "Bridgetown, BB", "Georgetown, GY", "Paramaribo, SR", "Cayenne, GF", "Belem, BR", "Sao Luis, BR", "Fortaleza, BR"],
    ]),
    # --- Americas Coastal & Alaska (10 systems) ---
    ("Atlantic Canada Ring", [
        ["Saint John, NB", "Halifax, NS", "Sydney, NS", "St. John's, NL"],
        ["Boston, MA", "Saint John, NB"],
        ["Halifax, NS", "Long Island, NY"],
    ]),
    ("US East Coast Festoon", [
        ["Boston, MA", "Long Island, NY", "Manasquan, NJ", "Virginia Beach, VA", "Myrtle Beach, SC", "Jacksonville, FL", "Vero Beach, FL", "Boca Raton, FL", "Miami, FL", "Key West, FL"],
    ]),
    ("Brazil Coastal Trunk", [
        ["Belem, BR", "Fortaleza, BR", "Natal, BR", "Recife, BR", "Salvador, BR", "Vitoria, BR", "Rio de Janeiro, BR", "Santos, BR", "Florianopolis, BR", "Tramandai, BR", "Punta del Este, UY", "Montevideo, UY"],
    ]),
    ("South Atlantic Patagonia Trunk", [
        ["Montevideo, UY", "Las Toninas, AR", "Mar del Plata, AR", "BU_ARG_E", "Puerto Madryn, AR", "BU_ARG_S", "Rio Gallegos, AR", "Ushuaia, AR"],
        ["BU_ARG_S", "Stanley, FK", "Ushuaia, AR"],
    ]),
    ("Austral-Magellan Subsea Link", [
        ["Ushuaia, AR", "BU_HORN", "Punta Arenas, CL", "Puerto Montt, CL", "Talcahuano, CL", "Valparaiso, CL"],
        ["Rio Gallegos, AR", "Punta Arenas, CL"],
    ]),
    ("South America Pacific Trunk", [
        ["Panama City, PA", "Buenaventura, CO", "Esmeraldas, EC", "Manta, EC", "Salinas, EC", "Talara, PE", "Trujillo, PE", "Lurin, PE", "Arica, CL", "Iquique, CL", "Antofagasta, CL", "La Serena, CL", "Valparaiso, CL"],
    ]),
    ("South America Pacific Express", [
        ["Panama City, PA", "BU_EPAC_S", "Galapagos, EC", "Salinas, EC"],
        ["Panama City, PA", "BU_EPAC_S", "BU_SAPAC_N", "Lurin, PE", "BU_SAPAC_C", "Antofagasta, CL", "BU_SAPAC_S", "Valparaiso, CL"],
    ]),
    ("Central America Pacific Trunk", [
        ["Panama City, PA", "Quepos, CR", "San Juan del Sur, NI", "Acajutla, SV", "Puerto San Jose, GT", "Salina Cruz, MX", "Acapulco, MX"],
        ["Hermosa Beach, CA", "BU_EPAC_N", "BU_EPAC_C", "BU_EPAC_S", "Panama City, PA"],
    ]),
    ("Mexico Pacific Festoon", [
        ["San Diego, CA", "Ensenada, MX", "Cabo San Lucas, MX", "Mazatlan, MX", "Puerto Vallarta, MX", "Acapulco, MX", "Salina Cruz, MX"],
        ["Morro Bay, CA", "BU_EPAC_N", "Cabo San Lucas, MX", "Puerto Vallarta, MX"],
    ]),
    ("North America Pacific & Alaska", [
        ["San Diego, CA", "Hermosa Beach, CA", "Morro Bay, CA", "Monterey, CA", "San Francisco, CA", "Point Arena, CA", "Bandon, OR", "Tillamook, OR", "Westport, WA", "Port Alberni, BC"],
        ["Port Alberni, BC", "Prince Rupert, BC", "Ketchikan, AK", "Juneau, AK", "Seward, AK", "Dutch Harbor, AK", "Nome, AK", "Prudhoe Bay, AK"],
        ["Tillamook, OR", "BU_ALASKA_G", "Seward, AK"],
    ]),
    # --- Northern Europe, UK, North Sea & Baltic (12 systems) ---
    ("Irish Sea Express (UK-IE)", [
        ["Liverpool, GB", "Dublin, IE", "Belfast, GB"],
        ["Bude, GB", "BU_CELTIC", "Cork, IE"],
        ["Bude, GB", "BU_CELTIC", "Dublin, IE"],
        ["Porthcurno, GB", "Cork, IE"],
    ]),
    ("English Channel Ring (UK-FR)", [
        ["Porthcurno, GB", "Lannion, FR"],
        ["Brighton, GB", "Dieppe, FR"],
        ["Dover, GB", "Calais, FR"],
        ["Dover, GB", "Ostend, BE"],
    ]),
    ("North Sea South Mesh (UK-BE-NL)", [
        ["Lowestoft, GB", "Ostend, BE"],
        ["Lowestoft, GB", "BU_NORTHSEA_S", "Zandvoort, NL", "Eemshaven, NL"],
        ["Newcastle, GB", "BU_NORTHSEA_C", "Eemshaven, NL", "Norden, DE"],
    ]),
    ("North Sea Central (UK-DE-DK)", [
        ["Newcastle, GB", "BU_NORTHSEA_C", "Blaabjerg, DK"],
        ["Lowestoft, GB", "BU_NORTHSEA_S", "Norden, DE", "Blaabjerg, DK"],
        ["Aberdeen, GB", "BU_NORTHSEA_C", "Kristiansand, NO"],
    ]),
    ("North Sea North (UK-NO-FO)", [
        ["Aberdeen, GB", "Shetland, GB", "Torshavn, FO"],
        ["Aberdeen, GB", "BU_NORTHSEA_N", "Stavanger, NO"],
        ["Newcastle, GB", "BU_NORTHSEA_N", "Bergen, NO"],
    ]),
    ("Norwegian Arctic Trunk", [
        ["Kristiansand, NO", "Stavanger, NO", "Bergen, NO", "BU_NORW_SEA", "Trondheim, NO", "Tromso, NO", "Svalbard, NO"],
        ["Tromso, NO", "Murmansk, RU"],
    ]),
    ("Skagerrak-Kattegat Interconnect", [
        ["Blaabjerg, DK", "Kristiansand, NO", "Gothenburg, SE", "Copenhagen, DK", "Malmo, SE"],
        ["Norden, DE", "Gothenburg, SE"],
    ]),
    ("Baltic West Trunk (DE-DK-SE-PL)", [
        ["Copenhagen, DK", "Rostock, DE", "BU_BALTIC_S", "Gdansk, PL"],
        ["Malmo, SE", "BU_BALTIC_S", "Gotland, SE"],
        ["Rostock, DE", "Gotland, SE", "Stockholm, SE"],
    ]),
    ("Baltic East Trunk (SE-LT-LV-PL)", [
        ["Stockholm, SE", "Gotland, SE", "BU_BALTIC_C", "Ventspils, LV", "Riga, LV"],
        ["BU_BALTIC_C", "Klaipeda, LT", "Gdansk, PL"],
    ]),
    ("Baltic North & Finland Gulf", [
        ["Stockholm, SE", "Mariehamn, FI", "Helsinki, FI", "St. Petersburg, RU"],
        ["Helsinki, FI", "Tallinn, EE", "Ventspils, LV"],
        ["Stockholm, SE", "Tallinn, EE"],
        ["Rostock, DE", "BU_BALTIC_C", "Helsinki, FI"],
    ]),
    ("Bay of Biscay Trunk (UK-FR-ES)", [
        ["Porthcurno, GB", "Penmarch, FR", "Bordeaux, FR", "Bilbao, ES", "Vigo, ES", "Porto, PT", "Lisbon, PT"],
        ["Bude, GB", "BU_BISCAY", "Bilbao, ES"],
    ]),
    ("Iberia Atlantic Express (UK-PT-ES)", [
        ["Porthcurno, GB", "BU_WAPP", "BU_BISCAY", "Porto, PT", "Sines, PT", "Faro, PT", "Cadiz, ES", "Tangier, MA"],
    ]),
    # --- Mediterranean & Black Sea (12 systems) ---
    ("West Med Mainline (PT-FR-IT)", [
        ["Lisbon, PT", "BU_GIB_W", "BU_GIB_E", "BU_WMED_W", "BU_WMED_C", "Marseille, FR", "Nice, FR", "Genoa, IT"],
    ]),
    ("Iberia-Balearics-Italy Ring", [
        ["Cadiz, ES", "Malaga, ES", "Valencia, ES", "Palma, ES", "Barcelona, ES", "Marseille, FR"],
        ["Barcelona, ES", "BU_WMED_C", "Genoa, IT"],
        ["Palma, ES", "Cagliari, IT", "Civitavecchia, IT"],
    ]),
    ("France-North Africa Direct", [
        ["Marseille, FR", "Algiers, DZ"],
        ["Marseille, FR", "Ajaccio, FR", "Cagliari, IT", "Bizerte, TN"],
        ["Marseille, FR", "Annaba, DZ", "Bizerte, TN"],
        ["Valencia, ES", "Oran, DZ", "Algiers, DZ"],
    ]),
    ("Maghreb Coastal Trunk", [
        ["Tangier, MA", "Malaga, ES"],
        ["Tangier, MA", "Oran, DZ", "Algiers, DZ", "Annaba, DZ", "Bizerte, TN", "Tunis, TN", "Tripoli, LY", "Benghazi, LY", "Alexandria, EG", "Port Said, EG"],
    ]),
    ("Tyrrhenian-Sicily Mesh", [
        ["Genoa, IT", "Civitavecchia, IT", "BU_TYRRH", "Naples, IT", "Palermo, IT", "Mazara, IT", "Valletta, MT", "Catania, IT"],
        ["Ajaccio, FR", "Civitavecchia, IT"],
        ["Cagliari, IT", "Palermo, IT"],
        ["Tunis, TN", "Mazara, IT", "BU_SICILY", "Valletta, MT", "Tripoli, LY"],
    ]),
    ("Adriatic Subsea Trunk", [
        ["Venice, IT", "Split, HR", "BU_ADRIATIC", "Bari, IT", "Durres, AL", "Corfu, GR"],
        ["Split, HR", "Dubrovnik, HR", "Bari, IT"],
        ["Venice, IT", "Bari, IT", "Catania, IT"],
    ]),
    ("Med Trunk Express A (FR-IT-EG)", [
        ["Marseille, FR", "BU_WMED_E", "Palermo, IT", "BU_SICILY", "BU_IONIAN", "BU_EMED_W", "BU_EMED_C", "Alexandria, EG"],
        ["Catania, IT", "BU_IONIAN", "Chania, GR", "Alexandria, EG"],
    ]),
    ("Med Trunk Express B (ES-GR-EG)", [
        ["Barcelona, ES", "BU_WMED_E", "Mazara, IT", "Valletta, MT", "BU_IONIAN", "BU_EMED_W", "Chania, GR", "BU_EMED_C", "Port Said, EG"],
    ]),
    ("East Med Levantine Express", [
        ["Bari, IT", "Corfu, GR", "Athens, GR", "Chania, GR", "Limassol, CY", "Tel Aviv, IL", "Port Said, EG"],
        ["Catania, IT", "BU_EMED_W", "BU_EMED_E", "Tel Aviv, IL", "Beirut, LB", "Limassol, CY"],
        ["Benghazi, LY", "Chania, GR"],
    ]),
    ("Aegean-Anatolia Ring", [
        ["Athens, GR", "Thessaloniki, GR", "Izmir, TR", "Athens, GR"],
        ["Izmir, TR", "Istanbul, TR"],
        ["Izmir, TR", "Antalya, TR", "Limassol, CY", "Beirut, LB"],
    ]),
    ("Black Sea West Trunk", [
        ["Istanbul, TR", "Varna, BG", "Constanta, RO", "Odesa, UA"],
        ["Istanbul, TR", "BU_BLACK_C", "Odesa, UA"],
    ]),
    ("Black Sea East & Caucasus", [
        ["Istanbul, TR", "Trabzon, TR", "Poti, GE", "Sochi, RU", "Novorossiysk, RU"],
        ["Varna, BG", "BU_BLACK_C", "Poti, GE"],
        ["Constanta, RO", "BU_BLACK_C", "Novorossiysk, RU"],
    ]),
    # --- Red Sea, Middle East & Persian Gulf (9 systems) ---
    ("Red Sea Mainline A (EG-SA-DJ)", [
        ["Suez, EG", "BU_RED_N", "BU_RED_C", "Jeddah, SA", "BU_RED_S", "Djibouti, DJ"],
    ]),
    ("Red Sea Mainline B (EG-SD-DJ)", [
        ["Zafarana, EG", "Hurghada, EG", "BU_RED_N", "Yanbu, SA", "Port Sudan, SD", "Massawa, ER", "Djibouti, DJ"],
    ]),
    ("Red Sea North & Aqaba Spur", [
        ["Suez, EG", "Zafarana, EG", "Hurghada, EG", "Duba, SA", "Aqaba, JO"],
        ["Duba, SA", "Yanbu, SA", "Jeddah, SA", "Port Sudan, SD"],
    ]),
    ("Gulf of Aden Corridor", [
        ["Djibouti, DJ", "BU_ADEN_W", "Aden, YE", "Berbera, SO", "Bosaso, SO", "BU_ADEN_E", "Salalah, OM", "BU_ARAB_W", "Muscat, OM"],
    ]),
    ("Arabian Sea Express (OM-PK-IN)", [
        ["Fujairah, AE", "Muscat, OM", "BU_OMAN_G", "BU_ARAB_N", "Karachi, PK", "Mumbai, IN"],
        ["Barka, OM", "Chabahar, IR", "Gwadar, PK", "Karachi, PK"],
    ]),
    ("Gulf-India Direct (AE-IN)", [
        ["Fujairah, AE", "BU_OMAN_G", "BU_ARAB_C", "Mumbai, IN"],
        ["Salalah, OM", "BU_ARAB_W", "BU_ARAB_C", "Kochi, IN"],
    ]),
    ("Persian Gulf Main Ring", [
        ["Muscat, OM", "Barka, OM", "Fujairah, AE", "Dubai, AE", "Abu Dhabi, AE", "Doha, QA", "Manama, BH", "Dammam, SA", "BU_GULF_N", "Kuwait City, KW", "Basra, IQ"],
    ]),
    ("Persian Gulf Express Trunk", [
        ["Fujairah, AE", "BU_GULF_C", "Doha, QA", "BU_GULF_N", "Kuwait City, KW"],
        ["Dubai, AE", "Bandar Abbas, IR", "Muscat, OM"],
        ["Manama, BH", "Bushehr, IR", "Kuwait City, KW"],
    ]),
    ("Iran Coastal Gulf Link", [
        ["Basra, IQ", "Bushehr, IR", "Bandar Abbas, IR", "Chabahar, IR"],
    ]),
    # --- East Africa & Indian Ocean (10 systems) ---
    ("East Africa Mainline (DJ-ZA)", [
        ["Djibouti, DJ", "BU_ADEN_E", "BU_EAFR_N", "Mogadishu, SO", "BU_EAFR_C", "Mombasa, KE", "Dar es Salaam, TZ", "BU_MOZ_N", "Nacala, MZ", "Beira, MZ", "BU_MOZ_S", "Maputo, MZ", "Durban, ZA"],
    ]),
    ("East Africa Express (DJ-KE-ZA)", [
        ["Djibouti, DJ", "BU_ADEN_W", "Bosaso, SO", "BU_EAFR_N", "BU_EAFR_C", "Mombasa, KE", "BU_MOZ_N", "BU_MOZ_S", "Durban, ZA", "BU_CAPE_S", "Cape Town, ZA"],
    ]),
    ("South Africa Coastal Ring", [
        ["Cape Town, ZA", "BU_CAPE_S", "Gqeberha, ZA", "East London, ZA", "Durban, ZA", "Maputo, MZ"],
    ]),
    ("Mozambique-Madagascar Link", [
        ["Dar es Salaam, TZ", "Moroni, KM", "Mahajanga, MG", "Nacala, MZ"],
        ["Maputo, MZ", "Toamasina, MG", "Saint-Denis, RE", "Port Louis, MU"],
    ]),
    ("Indian Ocean Islands Trunk", [
        ["Mombasa, KE", "Victoria, SC", "BU_IND_W", "Port Louis, MU", "Saint-Denis, RE", "BU_IND_SW", "Durban, ZA"],
        ["Dar es Salaam, TZ", "Victoria, SC"],
        ["Djibouti, DJ", "Victoria, SC"],
    ]),
    ("Africa-India Express (MU-IN)", [
        ["Port Louis, MU", "BU_IND_W", "Diego Garcia, IO", "Male, MV", "Colombo, LK"],
        ["Port Louis, MU", "BU_ARAB_S", "Mumbai, IN"],
    ]),
    ("South Indian Direct (ZA-AU)", [
        ["Durban, ZA", "BU_IND_SW", "Port Louis, MU", "BU_IND_C", "BU_IND_SE", "Perth, AU"],
        ["Diego Garcia, IO", "BU_IND_C", "BU_JAVA_S", "Perth, AU"],
    ]),
    ("Europe-Asia Subsea A (EG-IN-SG)", [
        ["Suez, EG", "Jeddah, SA", "Djibouti, DJ", "BU_ADEN_E", "Salalah, OM", "BU_ARAB_W", "Fujairah, AE"],
        ["Salalah, OM", "BU_ARAB_C", "Mumbai, IN", "BU_LANKA_S", "BU_MALACCA_N", "Penang, MY", "Singapore, SG"],
    ]),
    ("Europe-Asia Subsea B (OM-LK-SG)", [
        ["Zafarana, EG", "BU_RED_C", "Djibouti, DJ", "BU_ADEN_E", "BU_ARAB_S", "Kochi, IN", "Colombo, LK", "Matara, LK", "BU_LANKA_S", "BU_ANDAMAN", "Satun, TH", "Singapore, SG"],
    ]),
    ("Oman-East Africa Link", [
        ["Salalah, OM", "BU_EAFR_N", "Mombasa, KE"],
        ["Muscat, OM", "BU_ARAB_S", "Victoria, SC"],
    ]),
    # --- South & Southeast Asia (12 systems) ---
    ("Arabian Sea India West", [
        ["Gwadar, PK", "Karachi, PK", "Mumbai, IN", "Goa, IN", "Kochi, IN", "Colombo, LK"],
    ]),
    ("India-Sri Lanka-Maldives Ring", [
        ["Kochi, IN", "Male, MV", "Colombo, LK", "Matara, LK", "Tuticorin, IN", "Chennai, IN"],
        ["Mumbai, IN", "Male, MV"],
    ]),
    ("Bay of Bengal West Trunk", [
        ["Colombo, LK", "Chennai, IN", "Visakhapatnam, IN", "Digha, IN", "Kuakata, BD", "Cox's Bazar, BD"],
    ]),
    ("Bay of Bengal East Trunk", [
        ["Cox's Bazar, BD", "BU_BOB_N", "Yangon, MM", "Phuket, TH", "Penang, MY", "Morib, MY", "Singapore, SG"],
        ["Kuakata, BD", "BU_BOB_N", "BU_ANDAMAN", "BU_MALACCA_N", "Singapore, SG"],
    ]),
    ("India-Singapore Direct (IN-SG)", [
        ["Chennai, IN", "BU_BOB_W", "Port Blair, IN", "BU_ANDAMAN", "BU_MALACCA_N", "Singapore, SG"],
        ["Chennai, IN", "BU_BOB_W", "BU_LANKA_S", "BU_SUMATRA_W", "Jakarta, ID"],
    ]),
    ("Gulf of Thailand Trunk", [
        ["Singapore, SG", "Mersing, MY", "Kuantan, MY", "Songkhla, TH", "BU_GOT", "Rayong, TH", "Sihanoukville, KH", "Vung Tau, VN"],
    ]),
    ("Malacca-Sumatra-Java West", [
        ["Penang, MY", "Medan, ID", "Morib, MY", "Singapore, SG", "Batam, ID", "Jakarta, ID"],
        ["Medan, ID", "Padang, ID", "BU_SUMATRA_W", "Jakarta, ID"],
    ]),
    ("Java-Australia Express (ID-AU)", [
        ["Singapore, SG", "Jakarta, ID", "Surabaya, ID", "Bali, ID", "Kupang, ID", "Dili, TL", "Darwin, AU"],
        ["Jakarta, ID", "BU_JAVA_S", "BU_AUS_NW", "Perth, AU"],
    ]),
    ("Indonesia Archipelago Core", [
        ["Batam, ID", "Jakarta, ID", "BU_JAVA_E", "Balikpapan, ID", "Makassar, ID", "Bali, ID"],
        ["Makassar, ID", "Manado, ID", "Ambon, ID", "BU_BANDA", "Jayapura, ID"],
        ["Ambon, ID", "Dili, TL"],
    ]),
    ("Borneo-South China Ring", [
        ["Singapore, SG", "Kuching, MY", "Brunei, BN", "Kota Kinabalu, MY", "Puerto Princesa, PH", "Manila, PH"],
        ["Mersing, MY", "Kuching, MY"],
        ["Kuantan, MY", "BU_SCS_S", "Brunei, BN"],
        ["Kota Kinabalu, MY", "BU_CELEBES", "Manado, ID"],
    ]),
    ("Philippines Inter-Island Ring", [
        ["Manila, PH", "Puerto Princesa, PH", "Cebu, PH", "Davao, PH", "Manado, ID"],
        ["La Union, PH", "Manila, PH", "Baler, PH", "Cebu, PH"],
    ]),
    ("South China Sea Express A", [
        ["Singapore, SG", "BU_SCS_S", "Vung Tau, VN", "Quy Nhon, VN", "Da Nang, VN", "Hai Phong, VN", "Sanya, CN", "Hong Kong, HK"],
    ]),
    ("South China Sea Express B", [
        ["Singapore, SG", "BU_SCS_S", "BU_SCS_C", "Manila, PH", "La Union, PH", "BU_SCS_N", "Hong Kong, HK"],
        ["BU_SCS_C", "Da Nang, VN", "BU_SCS_N", "Shantou, CN"],
        ["Kuantan, MY", "BU_SCS_C", "BU_SCS_N", "Hong Kong, HK"],
    ]),
    # --- East Asia (10 systems) ---
    ("China Coastal Trunk", [
        ["Sanya, CN", "Hong Kong, HK", "Shantou, CN", "Xiamen, CN", "Wenzhou, CN", "Shanghai, CN", "Qingdao, CN", "Dalian, CN", "Tianjin, CN"],
    ]),
    ("Asia-Pacific Core (SG-HK-JP)", [
        ["Hong Kong, HK", "BU_LUZON", "Kaohsiung, TW", "Toucheng, TW", "Okinawa, JP", "Shima, JP", "Chikura, JP"],
        ["Hong Kong, HK", "BU_SCS_N", "BU_LUZON", "BU_PHIL_W", "BU_PHIL_N", "Chikura, JP"],
    ]),
    ("Taiwan Strait & Luzon Ring", [
        ["Shantou, CN", "Kaohsiung, TW", "Taipei, TW", "Toucheng, TW"],
        ["Xiamen, CN", "Taipei, TW", "Wenzhou, CN"],
        ["La Union, PH", "BU_LUZON", "Kaohsiung, TW"],
    ]),
    ("East China Sea Express", [
        ["Shanghai, CN", "BU_ECS_N", "Jeju, KR", "Busan, KR", "Fukuoka, JP"],
        ["Taipei, TW", "BU_ECS_S", "Shanghai, CN"],
        ["BU_ECS_S", "Okinawa, JP", "Fukuoka, JP"],
    ]),
    ("Yellow Sea Link (CN-KR)", [
        ["Qingdao, CN", "BU_YELLOW", "Incheon, KR"],
        ["Dalian, CN", "BU_YELLOW", "Jeju, KR"],
        ["Shanghai, CN", "BU_YELLOW", "Incheon, KR"],
    ]),
    ("Japan Pacific Festoon", [
        ["Okinawa, JP", "Miyazaki, JP", "Shima, JP", "Chikura, JP", "Ibaraki, JP", "Sendai, JP", "Hakodate, JP", "Ishikari, JP"],
        ["Fukuoka, JP", "Miyazaki, JP"],
    ]),
    ("Sea of Japan Trunk (KR-JP-RU)", [
        ["Busan, KR", "BU_SOJ", "Vladivostok, RU", "Sakhalin, RU", "Ishikari, JP"],
        ["Busan, KR", "Fukuoka, JP", "BU_SOJ", "Hakodate, JP"],
    ]),
    ("Far East Okhotsk Trunk", [
        ["Sakhalin, RU", "Magadan, RU", "Kamchatka, RU"],
        ["Sakhalin, RU", "Kamchatka, RU"],
    ]),
    ("Guam-East Asia North", [
        ["Chikura, JP", "BU_PHIL_N", "BU_PHIL_C", "Guam, GU"],
        ["Okinawa, JP", "BU_PHIL_C", "Guam, GU"],
        ["Toucheng, TW", "BU_PHIL_W", "Guam, GU"],
    ]),
    ("Guam-Southeast Asia South", [
        ["Guam, GU", "Baler, PH"],
        ["Guam, GU", "Davao, PH", "BU_CELEBES", "Kota Kinabalu, MY", "Singapore, SG"],
        ["Guam, GU", "Koror, PW", "Manado, ID", "Jakarta, ID"],
    ]),
    # --- Trans-Pacific & Oceania (15 systems) ---
    ("Trans-Pacific North A (US-JP)", [
        ["Tillamook, OR", "BU_NPAC_E2", "BU_NPAC_E1", "BU_NPAC_W2", "BU_NPAC_W1", "BU_JP_E", "Ibaraki, JP", "Chikura, JP"],
    ]),
    ("Trans-Pacific North B (CA-JP)", [
        ["Port Alberni, BC", "Westport, WA", "BU_NPAC_E2", "BU_ALASKA_G", "Dutch Harbor, AK", "Kamchatka, RU", "Ishikari, JP"],
        ["Bandon, OR", "BU_NPAC_E2", "BU_NPAC_E1", "BU_NPAC_W2", "BU_NPAC_W1", "Sendai, JP"],
    ]),
    ("Trans-Pacific Central A (SF-JP)", [
        ["Point Arena, CA", "BU_CPAC_E2", "BU_CPAC_E1", "BU_CPAC_W2", "BU_CPAC_W1", "BU_JP_E", "Chikura, JP"],
        ["San Francisco, CA", "BU_CPAC_E2"],
    ]),
    ("Trans-Pacific Central B (LA-HI-GU-JP)", [
        ["Hermosa Beach, CA", "BU_HI_E", "Honolulu, HI", "BU_HI_W", "BU_GUAM_E", "Guam, GU", "Shima, JP"],
        ["Monterey, CA", "BU_HI_NE", "Honolulu, HI"],
    ]),
    ("Trans-Pacific Express (US-TW-KR)", [
        ["Bandon, OR", "BU_CPAC_E2", "BU_CPAC_E1", "Midway, US", "BU_CPAC_W1", "Shima, JP", "Busan, KR"],
        ["Midway, US", "BU_HI_W", "Kauai, HI", "Honolulu, HI", "Maui, HI", "Hilo, HI"],
    ]),
    ("Trans-Pacific South A (US-FJ-AU)", [
        ["Hermosa Beach, CA", "BU_HI_E", "Honolulu, HI", "BU_HI_SW", "Suva, FJ", "BU_CORAL_S", "Sydney, AU"],
        ["Suva, FJ", "Auckland, NZ"],
    ]),
    ("Trans-Pacific South B (US-NZ-AU)", [
        ["Morro Bay, CA", "BU_HI_NE", "Maui, HI", "Pago Pago, AS", "Apia, WS", "Auckland, NZ", "BU_TASMAN_C", "Sydney, AU"],
    ]),
    ("Trans-Pacific Polynesia (US-PF-NZ)", [
        ["San Diego, CA", "Papeete, PF", "Rarotonga, CK", "Auckland, NZ"],
        ["Honolulu, HI", "Papeete, PF", "Pago Pago, AS"],
    ]),
    ("South Pacific Direct (CL-PF-NZ-AU)", [
        ["Valparaiso, CL", "BU_SPAC_E2", "Easter Island, CL", "BU_SPAC_E1", "BU_SPAC_C", "Papeete, PF"],
        ["BU_SPAC_C", "BU_SPAC_W", "Auckland, NZ", "BU_TASMAN_N", "Sydney, AU"],
    ]),
    ("Micronesia-Pacific Arc", [
        ["Guam, GU", "Saipan, MP", "BU_GUAM_E", "Majuro, MH", "Tarawa, KI", "Funafuti, TV", "Suva, FJ"],
        ["Guam, GU", "Yap, FM", "Koror, PW"],
        ["Guam, GU", "Chuuk, FM", "Pohnpei, FM", "Majuro, MH", "Honolulu, HI"],
        ["Pohnpei, FM", "Nauru, NR", "Tarawa, KI"],
    ]),
    ("Melanesia-Coral Sea Ring", [
        ["Sydney, AU", "Sunshine Coast, AU", "BU_CORAL_N", "Port Moresby, PG", "Honiara, SB", "Port Vila, VU", "Noumea, NC", "Suva, FJ"],
        ["Cairns, AU", "Port Moresby, PG", "Madang, PG", "Jayapura, ID"],
        ["Sunshine Coast, AU", "BU_CORAL_S", "Noumea, NC", "Norfolk Island, NF", "Auckland, NZ"],
    ]),
    ("Guam-Australia Direct (GU-AU)", [
        ["Guam, GU", "BU_GUAM_S", "Madang, PG", "BU_CORAL_N", "Sunshine Coast, AU", "Sydney, AU"],
        ["BU_GUAM_S", "Honiara, SB"],
    ]),
    ("Polynesia South Link", [
        ["Suva, FJ", "Nuku'alofa, TO", "Apia, WS", "Pago Pago, AS", "Rarotonga, CK"],
        ["Nuku'alofa, TO", "BU_SPAC_W", "Auckland, NZ"],
    ]),
    ("Tasman Express (AU-NZ)", [
        ["Sydney, AU", "BU_TASMAN_N", "Auckland, NZ"],
        ["Sydney, AU", "BU_TASMAN_C", "Wellington, NZ"],
        ["Melbourne, AU", "BU_TASMAN_S", "Invercargill, NZ"],
        ["Hobart, AU", "BU_TASMAN_S", "Christchurch, NZ"],
    ]),
    ("Australia-NZ Coastal & Singapore", [
        ["Perth, AU", "Port Hedland, AU", "BU_AUS_NW", "Darwin, AU", "Cairns, AU", "Townsville, AU", "Sunshine Coast, AU", "Sydney, AU", "Melbourne, AU", "Hobart, AU"],
        ["Perth, AU", "BU_AUS_SW", "BU_AUS_S", "Adelaide, AU", "Melbourne, AU"],
        ["Perth, AU", "BU_IND_SE", "BU_JAVA_S", "Singapore, SG"],
        ["Darwin, AU", "BU_BANDA", "Makassar, ID", "Singapore, SG"],
        ["Auckland, NZ", "Tauranga, NZ", "Wellington, NZ", "Christchurch, NZ", "Invercargill, NZ"],
    ]),
]

# ---------------------------------------------------------------------------
# Original Public-Geography Terrestrial Metro / IXP PoPs
# ---------------------------------------------------------------------------
TERRESTRIAL_POPS: list[tuple[str, float, float]] = [
    # North America
    ("New York, NY", 40.71, -74.01),
    ("Newark, NJ", 40.74, -74.17),
    ("Ashburn, VA", 39.04, -77.49),
    ("Richmond, VA", 37.54, -77.44),
    ("Philadelphia, PA", 39.95, -75.17),
    ("Pittsburgh, PA", 40.44, -80.00),
    ("Buffalo, NY", 42.89, -78.88),
    ("Cleveland, OH", 41.50, -81.69),
    ("Columbus, OH", 39.96, -83.00),
    ("Indianapolis, IN", 39.77, -86.16),
    ("Nashville, TN", 36.16, -86.78),
    ("Memphis, TN", 35.15, -90.05),
    ("Raleigh, NC", 35.78, -78.64),
    ("Charlotte, NC", 35.23, -80.84),
    ("Atlanta, GA", 33.75, -84.39),
    ("Orlando, FL", 28.54, -81.38),
    ("Birmingham, AL", 33.52, -86.81),
    ("Houston, TX", 29.76, -95.37),
    ("Dallas, TX", 32.78, -96.80),
    ("Austin, TX", 30.27, -97.74),
    ("San Antonio, TX", 29.42, -98.49),
    ("McAllen, TX", 26.20, -98.23),
    ("Oklahoma City, OK", 35.47, -97.52),
    ("El Paso, TX", 31.76, -106.49),
    ("Albuquerque, NM", 35.08, -106.65),
    ("Chicago, IL", 41.88, -87.63),
    ("Detroit, MI", 42.33, -83.05),
    ("Minneapolis, MN", 44.98, -93.27),
    ("Omaha, NE", 41.26, -95.93),
    ("Kansas City, MO", 39.10, -94.58),
    ("St. Louis, MO", 38.63, -90.20),
    ("Denver, CO", 39.74, -104.99),
    ("Salt Lake City, UT", 40.76, -111.89),
    ("Boise, ID", 43.62, -116.20),
    ("Spokane, WA", 47.66, -117.43),
    ("Las Vegas, NV", 36.17, -115.14),
    ("Phoenix, AZ", 33.45, -112.07),
    ("Los Angeles, CA", 34.05, -118.24),
    ("Rancho Cucamonga, CA", 34.11, -117.59),
    ("Sacramento, CA", 38.58, -121.49),
    ("San Jose, CA", 37.34, -121.89),
    ("Portland, OR", 45.52, -122.68),
    ("Hillsboro, OR", 45.52, -122.99),
    ("Seattle, WA", 47.61, -122.33),
    ("Tukwila, WA", 47.47, -122.26),
    ("Vancouver, BC", 49.28, -123.12),
    ("Anchorage, AK", 61.22, -149.90),
    ("Fairbanks, AK", 64.84, -147.72),
    ("Calgary, AB", 51.04, -114.07),
    ("Edmonton, AB", 53.54, -113.49),
    ("Saskatoon, SK", 52.13, -106.67),
    ("Winnipeg, MB", 49.90, -97.14),
    ("Thunder Bay, ON", 48.38, -89.25),
    ("Toronto, ON", 43.65, -79.38),
    ("Ottawa, ON", 45.42, -75.70),
    ("Montreal, QC", 45.50, -73.57),
    ("Quebec City, QC", 46.81, -71.21),
    # Mexico & Central America
    ("Chihuahua, MX", 28.63, -106.09),
    ("Hermosillo, MX", 29.07, -110.96),
    ("Monterrey, MX", 25.69, -100.32),
    ("Guadalajara, MX", 20.66, -103.35),
    ("Queretaro, MX", 20.59, -100.39),
    ("Mexico City, MX", 19.43, -99.13),
    ("Puebla, MX", 19.04, -98.21),
    ("Merida, MX", 20.97, -89.62),
    ("Guatemala City, GT", 14.63, -90.51),
    ("San Salvador, SV", 13.70, -89.22),
    ("Tegucigalpa, HN", 14.07, -87.19),
    ("Managua, NI", 12.11, -86.24),
    ("San Jose, CR", 9.93, -84.09),
    # South America
    ("Medellin, CO", 6.24, -75.58),
    ("Bogota, CO", 4.71, -74.07),
    ("Cali, CO", 3.45, -76.53),
    ("Bucaramanga, CO", 7.12, -73.12),
    ("Caracas, VE", 10.48, -66.90),
    ("Valencia, VE", 10.16, -68.00),
    ("Maracaibo, VE", 10.64, -71.61),
    ("Quito, EC", -0.18, -78.47),
    ("Guayaquil, EC", -2.19, -79.89),
    ("Lima, PE", -12.05, -77.04),
    ("Arequipa, PE", -16.40, -71.54),
    ("Cusco, PE", -13.53, -71.97),
    ("La Paz, BO", -16.50, -68.15),
    ("Santa Cruz, BO", -17.78, -63.18),
    ("Santiago, CL", -33.45, -70.67),
    ("Concepcion, CL", -36.83, -73.05),
    ("Mendoza, AR", -32.89, -68.85),
    ("Cordoba, AR", -31.42, -64.18),
    ("Rosario, AR", -32.95, -60.64),
    ("Tucuman, AR", -26.81, -65.22),
    ("Buenos Aires, AR", -34.60, -58.38),
    ("Asuncion, PY", -25.26, -57.58),
    ("Manaus, BR", -3.12, -60.02),
    ("Brasilia, BR", -15.79, -47.88),
    ("Goiania, BR", -16.69, -49.26),
    ("Belo Horizonte, BR", -19.92, -43.94),
    ("Campinas, BR", -22.91, -47.06),
    ("Sao Paulo, BR", -23.55, -46.63),
    ("Curitiba, BR", -25.43, -49.27),
    ("Porto Alegre, BR", -30.03, -51.23),
    # Europe
    ("London, GB", 51.51, -0.13),
    ("Slough, GB", 51.51, -0.60),
    ("Bristol, GB", 51.45, -2.59),
    ("Birmingham, GB", 52.49, -1.90),
    ("Manchester, GB", 53.48, -2.24),
    ("Leeds, GB", 53.80, -1.55),
    ("Edinburgh, GB", 55.95, -3.19),
    ("Glasgow, GB", 55.86, -4.25),
    ("Amsterdam, NL", 52.37, 4.90),
    ("Rotterdam, NL", 51.92, 4.48),
    ("Brussels, BE", 50.85, 4.35),
    ("Antwerp, BE", 51.22, 4.40),
    ("Luxembourg, LU", 49.61, 6.13),
    ("Paris, FR", 48.86, 2.35),
    ("Lille, FR", 50.63, 3.06),
    ("Rennes, FR", 48.11, -1.68),
    ("Nantes, FR", 47.22, -1.55),
    ("Toulouse, FR", 43.60, 1.44),
    ("Lyon, FR", 45.76, 4.84),
    ("Strasbourg, FR", 48.57, 7.75),
    ("Madrid, ES", 40.42, -3.70),
    ("Seville, ES", 37.39, -5.98),
    ("Zaragoza, ES", 41.65, -0.89),
    ("Frankfurt, DE", 50.11, 8.68),
    ("Dusseldorf, DE", 51.23, 6.78),
    ("Hamburg, DE", 53.55, 9.99),
    ("Berlin, DE", 52.52, 13.40),
    ("Leipzig, DE", 51.34, 12.37),
    ("Stuttgart, DE", 48.78, 9.18),
    ("Nuremberg, DE", 49.45, 11.08),
    ("Munich, DE", 48.14, 11.58),
    ("Zurich, CH", 47.37, 8.54),
    ("Basel, CH", 47.56, 7.59),
    ("Geneva, CH", 46.20, 6.14),
    ("Milan, IT", 45.46, 9.19),
    ("Turin, IT", 45.07, 7.69),
    ("Bologna, IT", 44.49, 11.34),
    ("Florence, IT", 43.77, 11.25),
    ("Rome, IT", 41.90, 12.50),
    ("Oslo, NO", 59.91, 10.75),
    ("Tampere, FI", 61.50, 23.76),
    ("Oulu, FI", 65.01, 25.47),
    ("Vilnius, LT", 54.69, 25.28),
    ("Warsaw, PL", 52.23, 21.01),
    ("Poznan, PL", 52.41, 16.93),
    ("Wroclaw, PL", 51.11, 17.04),
    ("Krakow, PL", 50.06, 19.95),
    ("Prague, CZ", 50.08, 14.44),
    ("Vienna, AT", 48.21, 16.37),
    ("Bratislava, SK", 48.15, 17.11),
    ("Budapest, HU", 47.50, 19.04),
    ("Ljubljana, SI", 46.06, 14.51),
    ("Zagreb, HR", 45.81, 15.98),
    ("Belgrade, RS", 44.79, 20.45),
    ("Bucharest, RO", 44.43, 26.10),
    ("Sofia, BG", 42.70, 23.32),
    ("Skopje, MK", 42.00, 21.43),
    ("Chisinau, MD", 47.01, 28.86),
    ("Minsk, BY", 53.90, 27.56),
    ("Lviv, UA", 49.84, 24.03),
    ("Kyiv, UA", 50.45, 30.52),
    ("Dnipro, UA", 48.46, 35.05),
    ("Kharkiv, UA", 49.99, 36.23),
    ("Moscow, RU", 55.76, 37.62),
    ("Nizhny Novgorod, RU", 56.33, 44.00),
    ("Kazan, RU", 55.79, 49.12),
    ("Samara, RU", 53.20, 50.10),
    ("Rostov-on-Don, RU", 47.23, 39.70),
    ("Krasnodar, RU", 45.04, 38.98),
    ("Volgograd, RU", 48.71, 44.51),
    # Eurasia & Middle East
    ("Yekaterinburg, RU", 56.84, 60.60),
    ("Chelyabinsk, RU", 55.16, 61.40),
    ("Omsk, RU", 54.99, 73.37),
    ("Novosibirsk, RU", 55.01, 82.93),
    ("Krasnoyarsk, RU", 56.01, 92.87),
    ("Irkutsk, RU", 52.29, 104.30),
    ("Chita, RU", 52.05, 113.47),
    ("Ulaanbaatar, MN", 47.92, 106.91),
    ("Khabarovsk, RU", 48.48, 135.07),
    ("Astana, KZ", 51.17, 71.47),
    ("Almaty, KZ", 43.24, 76.89),
    ("Shymkent, KZ", 42.34, 69.59),
    ("Bishkek, KG", 42.87, 74.57),
    ("Tashkent, UZ", 41.30, 69.24),
    ("Ashgabat, TM", 37.96, 58.38),
    ("Baku, AZ", 40.41, 49.87),
    ("Tbilisi, GE", 41.72, 44.83),
    ("Yerevan, AM", 40.18, 44.51),
    ("Ankara, TR", 39.93, 32.86),
    ("Adana, TR", 37.00, 35.32),
    ("Tehran, IR", 35.69, 51.39),
    ("Tabriz, IR", 38.08, 46.29),
    ("Isfahan, IR", 32.65, 51.67),
    ("Mashhad, IR", 36.26, 59.62),
    ("Baghdad, IQ", 33.31, 44.37),
    ("Erbil, IQ", 36.19, 44.01),
    ("Amman, JO", 31.95, 35.93),
    ("Riyadh, SA", 24.71, 46.68),
    ("Medina, SA", 24.47, 39.61),
    # Africa
    ("Cairo, EG", 30.04, 31.24),
    ("Aswan, EG", 24.09, 32.90),
    ("Marrakech, MA", 31.63, -7.98),
    ("Khartoum, SD", 15.50, 32.56),
    ("Addis Ababa, ET", 9.03, 38.74),
    ("Nairobi, KE", -1.29, 36.82),
    ("Kampala, UG", 0.35, 32.58),
    ("Kigali, RW", -1.94, 30.06),
    ("Dodoma, TZ", -6.16, 35.75),
    ("Lilongwe, MW", -13.96, 33.77),
    ("Lusaka, ZM", -15.39, 28.32),
    ("Lubumbashi, CD", -11.67, 27.48),
    ("Harare, ZW", -17.83, 31.05),
    ("Gaborone, BW", -24.63, 25.92),
    ("Windhoek, NA", -22.56, 17.07),
    ("Johannesburg, ZA", -26.20, 28.05),
    ("Pretoria, ZA", -25.75, 28.19),
    ("Bloemfontein, ZA", -29.09, 26.16),
    ("Bamako, ML", 12.64, -8.00),
    ("Ouagadougou, BF", 12.37, -1.52),
    ("Kumasi, GH", 6.69, -1.62),
    ("Abuja, NG", 9.07, 7.40),
    ("Kano, NG", 12.00, 8.59),
    ("Yaounde, CM", 3.85, 11.50),
    ("Kinshasa, CD", -4.32, 15.31),
    ("Antananarivo, MG", -18.88, 47.51),
    # South, SE & East Asia
    ("Islamabad, PK", 33.68, 73.05),
    ("Lahore, PK", 31.52, 74.36),
    ("Multan, PK", 30.16, 71.52),
    ("Kabul, AF", 34.56, 69.21),
    ("New Delhi, IN", 28.61, 77.21),
    ("Jaipur, IN", 26.91, 75.79),
    ("Ahmedabad, IN", 23.02, 72.57),
    ("Pune, IN", 18.52, 73.86),
    ("Nagpur, IN", 21.15, 79.09),
    ("Lucknow, IN", 26.85, 80.95),
    ("Patna, IN", 25.59, 85.14),
    ("Kolkata, IN", 22.57, 88.36),
    ("Guwahati, IN", 26.14, 91.74),
    ("Hyderabad, IN", 17.39, 78.49),
    ("Bengaluru, IN", 12.97, 77.59),
    ("Coimbatore, IN", 11.02, 76.96),
    ("Kathmandu, NP", 27.72, 85.32),
    ("Dhaka, BD", 23.81, 90.41),
    ("Mandalay, MM", 21.96, 96.09),
    ("Chiang Mai, TH", 18.79, 98.99),
    ("Bangkok, TH", 13.76, 100.50),
    ("Vientiane, LA", 17.97, 102.63),
    ("Phnom Penh, KH", 11.56, 104.92),
    ("Ho Chi Minh City, VN", 10.82, 106.63),
    ("Hanoi, VN", 21.03, 105.85),
    ("Kuala Lumpur, MY", 3.14, 101.69),
    ("Johor Bahru, MY", 1.49, 103.74),
    ("Bandung, ID", -6.91, 107.61),
    ("Semarang, ID", -6.97, 110.42),
    ("Guangzhou, CN", 23.13, 113.26),
    ("Shenzhen, CN", 22.54, 114.06),
    ("Nanning, CN", 22.82, 108.37),
    ("Kunming, CN", 25.04, 102.83),
    ("Guiyang, CN", 26.65, 106.63),
    ("Chongqing, CN", 29.56, 106.55),
    ("Chengdu, CN", 30.57, 104.07),
    ("Changsha, CN", 28.23, 112.94),
    ("Wuhan, CN", 30.59, 114.31),
    ("Hangzhou, CN", 30.27, 120.15),
    ("Nanjing, CN", 32.06, 118.80),
    ("Hefei, CN", 31.82, 117.23),
    ("Zhengzhou, CN", 34.75, 113.62),
    ("Xi'an, CN", 34.34, 108.94),
    ("Lanzhou, CN", 36.06, 103.83),
    ("Urumqi, CN", 43.83, 87.62),
    ("Jinan, CN", 36.65, 117.12),
    ("Beijing, CN", 39.90, 116.41),
    ("Shenyang, CN", 41.80, 123.43),
    ("Harbin, CN", 45.80, 126.53),
    ("Taichung, TW", 24.15, 120.67),
    ("Seoul, KR", 37.57, 126.98),
    ("Daejeon, KR", 36.35, 127.38),
    ("Daegu, KR", 35.87, 128.60),
    ("Tokyo, JP", 35.68, 139.77),
    ("Nagoya, JP", 35.18, 136.91),
    ("Osaka, JP", 34.69, 135.50),
    ("Hiroshima, JP", 34.39, 132.46),
    ("Sapporo, JP", 43.06, 141.35),
    # Oceania
    ("Canberra, AU", -35.28, 149.13),
    ("Brisbane, AU", -27.47, 153.03),
    ("Alice Springs, AU", -23.70, 133.88),
    ("Hamilton, NZ", -37.79, 175.28),
]

# ---------------------------------------------------------------------------
# Curated Continental Terrestrial Backbone Corridors
# Endpoints resolve against TERRESTRIAL_POPS first, then LANDING_STATIONS.
# ---------------------------------------------------------------------------
TERRESTRIAL_TRUNKS: list[tuple[str, str, list[tuple[float, float]]]] = [
    # US & Canada
    ("New York, NY", "Newark, NJ", []),
    ("New York, NY", "Long Island, NY", []),
    ("Newark, NJ", "Manasquan, NJ", []),
    ("Newark, NJ", "Philadelphia, PA", []),
    ("Philadelphia, PA", "Ashburn, VA", []),
    ("Ashburn, VA", "Richmond, VA", []),
    ("Richmond, VA", "Virginia Beach, VA", []),
    ("Richmond, VA", "Raleigh, NC", []),
    ("Raleigh, NC", "Charlotte, NC", []),
    ("Raleigh, NC", "Myrtle Beach, SC", []),
    ("New York, NY", "Boston, MA", []),
    ("Boston, MA", "Saint John, NB", []),
    ("Saint John, NB", "Halifax, NS", []),
    ("Halifax, NS", "Sydney, NS", []),
    ("Boston, MA", "Montreal, QC", []),
    ("New York, NY", "Montreal, QC", []),
    ("Montreal, QC", "Quebec City, QC", []),
    ("Quebec City, QC", "Saint John, NB", []),
    ("Montreal, QC", "Ottawa, ON", []),
    ("Ottawa, ON", "Toronto, ON", []),
    ("New York, NY", "Buffalo, NY", []),
    ("Buffalo, NY", "Toronto, ON", []),
    ("Buffalo, NY", "Cleveland, OH", []),
    ("Toronto, ON", "Detroit, MI", []),
    ("Philadelphia, PA", "Pittsburgh, PA", []),
    ("Ashburn, VA", "Pittsburgh, PA", []),
    ("Pittsburgh, PA", "Cleveland, OH", []),
    ("Pittsburgh, PA", "Columbus, OH", []),
    ("Cleveland, OH", "Detroit, MI", []),
    ("Cleveland, OH", "Chicago, IL", []),
    ("Columbus, OH", "Indianapolis, IN", []),
    ("Indianapolis, IN", "Chicago, IL", []),
    ("Indianapolis, IN", "St. Louis, MO", []),
    ("Indianapolis, IN", "Nashville, TN", []),
    ("Nashville, TN", "Atlanta, GA", []),
    ("Nashville, TN", "Memphis, TN", []),
    ("Memphis, TN", "St. Louis, MO", []),
    ("Memphis, TN", "Dallas, TX", []),
    ("Memphis, TN", "New Orleans, LA", []),
    ("Charlotte, NC", "Atlanta, GA", []),
    ("Atlanta, GA", "Birmingham, AL", []),
    ("Birmingham, AL", "New Orleans, LA", []),
    ("Atlanta, GA", "Jacksonville, FL", []),
    ("Myrtle Beach, SC", "Jacksonville, FL", []),
    ("Jacksonville, FL", "Orlando, FL", []),
    ("Orlando, FL", "Tampa, FL", []),
    ("Orlando, FL", "Vero Beach, FL", []),
    ("Vero Beach, FL", "Boca Raton, FL", []),
    ("Boca Raton, FL", "Miami, FL", []),
    ("Tampa, FL", "Naples, FL", []),
    ("Naples, FL", "Miami, FL", []),
    ("Jacksonville, FL", "Panama City, FL", []),
    ("Panama City, FL", "New Orleans, LA", []),
    ("New Orleans, LA", "Houston, TX", []),
    ("Houston, TX", "Galveston, TX", []),
    ("Houston, TX", "Corpus Christi, TX", []),
    ("Corpus Christi, TX", "Brownsville, TX", []),
    ("Brownsville, TX", "McAllen, TX", []),
    ("Houston, TX", "Austin, TX", []),
    ("Houston, TX", "Dallas, TX", []),
    ("Dallas, TX", "Austin, TX", []),
    ("Austin, TX", "San Antonio, TX", []),
    ("San Antonio, TX", "McAllen, TX", []),
    ("San Antonio, TX", "El Paso, TX", []),
    ("Dallas, TX", "Oklahoma City, OK", []),
    ("Oklahoma City, OK", "Kansas City, MO", []),
    ("Oklahoma City, OK", "Albuquerque, NM", []),
    ("Dallas, TX", "El Paso, TX", []),
    ("El Paso, TX", "Albuquerque, NM", []),
    ("Albuquerque, NM", "Denver, CO", []),
    ("Albuquerque, NM", "Phoenix, AZ", []),
    ("El Paso, TX", "Phoenix, AZ", []),
    ("Chicago, IL", "Detroit, MI", []),
    ("Chicago, IL", "Minneapolis, MN", []),
    ("Chicago, IL", "Omaha, NE", []),
    ("Chicago, IL", "St. Louis, MO", []),
    ("St. Louis, MO", "Kansas City, MO", []),
    ("Kansas City, MO", "Omaha, NE", []),
    ("Omaha, NE", "Denver, CO", []),
    ("Kansas City, MO", "Denver, CO", []),
    ("Denver, CO", "Salt Lake City, UT", []),
    ("Salt Lake City, UT", "Las Vegas, NV", []),
    ("Las Vegas, NV", "Phoenix, AZ", []),
    ("Las Vegas, NV", "Rancho Cucamonga, CA", []),
    ("Phoenix, AZ", "San Diego, CA", []),
    ("Phoenix, AZ", "Rancho Cucamonga, CA", []),
    ("Los Angeles, CA", "Rancho Cucamonga, CA", []),
    ("Los Angeles, CA", "Hermosa Beach, CA", []),
    ("Los Angeles, CA", "San Diego, CA", []),
    ("Los Angeles, CA", "Morro Bay, CA", []),
    ("Los Angeles, CA", "San Jose, CA", []),
    ("Morro Bay, CA", "Monterey, CA", []),
    ("Monterey, CA", "San Jose, CA", []),
    ("San Jose, CA", "San Francisco, CA", []),
    ("San Francisco, CA", "Point Arena, CA", []),
    ("San Francisco, CA", "Sacramento, CA", []),
    ("Sacramento, CA", "Salt Lake City, UT", []),
    ("Sacramento, CA", "Portland, OR", []),
    ("Salt Lake City, UT", "Boise, ID", []),
    ("Boise, ID", "Portland, OR", []),
    ("Boise, ID", "Spokane, WA", []),
    ("Spokane, WA", "Seattle, WA", []),
    ("Portland, OR", "Hillsboro, OR", []),
    ("Hillsboro, OR", "Tillamook, OR", []),
    ("Hillsboro, OR", "Bandon, OR", []),
    ("Portland, OR", "Tukwila, WA", []),
    ("Tukwila, WA", "Seattle, WA", []),
    ("Tukwila, WA", "Westport, WA", []),
    ("Seattle, WA", "Vancouver, BC", []),
    ("Vancouver, BC", "Port Alberni, BC", []),
    ("Vancouver, BC", "Calgary, AB", []),
    ("Calgary, AB", "Edmonton, AB", []),
    ("Edmonton, AB", "Saskatoon, SK", []),
    ("Calgary, AB", "Saskatoon, SK", []),
    ("Saskatoon, SK", "Winnipeg, MB", []),
    ("Minneapolis, MN", "Winnipeg, MB", []),
    ("Winnipeg, MB", "Thunder Bay, ON", []),
    ("Thunder Bay, ON", "Toronto, ON", []),
    ("Thunder Bay, ON", "Ottawa, ON", []),
    ("Anchorage, AK", "Seward, AK", []),
    ("Anchorage, AK", "Fairbanks, AK", []),
    ("Fairbanks, AK", "Prudhoe Bay, AK", []),
    # Mexico & Central America (including Panama Isthmus bridge, NO Darien Gap crossing!)
    ("San Diego, CA", "Ensenada, MX", []),
    ("Phoenix, AZ", "Hermosillo, MX", []),
    ("Hermosillo, MX", "Chihuahua, MX", []),
    ("Hermosillo, MX", "Mazatlan, MX", []),
    ("El Paso, TX", "Chihuahua, MX", []),
    ("Chihuahua, MX", "Monterrey, MX", []),
    ("McAllen, TX", "Monterrey, MX", []),
    ("Brownsville, TX", "Tampico, MX", []),
    ("Monterrey, MX", "Tampico, MX", []),
    ("Monterrey, MX", "Queretaro, MX", []),
    ("Monterrey, MX", "Guadalajara, MX", []),
    ("Mazatlan, MX", "Guadalajara, MX", []),
    ("Puerto Vallarta, MX", "Guadalajara, MX", []),
    ("Guadalajara, MX", "Queretaro, MX", []),
    ("Queretaro, MX", "Mexico City, MX", []),
    ("Mexico City, MX", "Puebla, MX", []),
    ("Mexico City, MX", "Acapulco, MX", []),
    ("Puebla, MX", "Veracruz, MX", []),
    ("Puebla, MX", "Salina Cruz, MX", []),
    ("Tampico, MX", "Veracruz, MX", []),
    ("Veracruz, MX", "Merida, MX", [(18.30, -92.50)]),
    ("Merida, MX", "Progreso, MX", []),
    ("Merida, MX", "Cancun, MX", []),
    ("Cancun, MX", "Belize City, BZ", []),
    ("Belize City, BZ", "Guatemala City, GT", []),
    ("Veracruz, MX", "Salina Cruz, MX", []),
    ("Salina Cruz, MX", "Guatemala City, GT", [(15.20, -92.60)]),
    ("Guatemala City, GT", "Puerto San Jose, GT", []),
    ("Guatemala City, GT", "Puerto Barrios, GT", []),
    ("Guatemala City, GT", "San Salvador, SV", []),
    ("San Salvador, SV", "Acajutla, SV", []),
    ("San Salvador, SV", "Tegucigalpa, HN", []),
    ("Tegucigalpa, HN", "Puerto Cortes, HN", []),
    ("Tegucigalpa, HN", "Managua, NI", []),
    ("Managua, NI", "San Juan del Sur, NI", []),
    ("Managua, NI", "Puerto Cabezas, NI", []),
    ("Managua, NI", "San Jose, CR", []),
    ("San Jose, CR", "Puerto Limon, CR", []),
    ("San Jose, CR", "Quepos, CR", []),
    ("San Jose, CR", "Panama City, PA", [(8.55, -82.43)]),
    ("Colon, PA", "Panama City, PA", []),  # Critical Atlantic <-> Pacific isthmus fiber bridge!
    # South America (zero overland link to Panama across Darien Gap)
    ("Cartagena, CO", "Barranquilla, CO", []),
    ("Barranquilla, CO", "Santa Marta, CO", []),
    ("Santa Marta, CO", "Maracaibo, VE", []),
    ("Cartagena, CO", "Medellin, CO", []),
    ("Barranquilla, CO", "Bucaramanga, CO", []),
    ("Bucaramanga, CO", "Bogota, CO", []),
    ("Bucaramanga, CO", "Medellin, CO", []),
    ("Medellin, CO", "Bogota, CO", []),
    ("Medellin, CO", "Cali, CO", []),
    ("Bogota, CO", "Cali, CO", []),
    ("Cali, CO", "Buenaventura, CO", []),
    ("Maracaibo, VE", "Punto Fijo, VE", []),
    ("Maracaibo, VE", "Valencia, VE", []),
    ("Bucaramanga, CO", "Valencia, VE", [(7.90, -72.20)]),
    ("Valencia, VE", "Caracas, VE", []),
    ("Caracas, VE", "La Guaira, VE", []),
    ("Caracas, VE", "Puerto La Cruz, VE", []),
    ("Puerto La Cruz, VE", "Georgetown, GY", [(8.20, -62.50)]),
    ("Georgetown, GY", "Paramaribo, SR", []),
    ("Paramaribo, SR", "Cayenne, GF", []),
    ("Cayenne, GF", "Belem, BR", [(1.50, -50.80)]),
    ("Cali, CO", "Quito, EC", []),
    ("Quito, EC", "Esmeraldas, EC", []),
    ("Quito, EC", "Guayaquil, EC", []),
    ("Guayaquil, EC", "Manta, EC", []),
    ("Guayaquil, EC", "Salinas, EC", []),
    ("Guayaquil, EC", "Talara, PE", []),
    ("Talara, PE", "Trujillo, PE", []),
    ("Trujillo, PE", "Lima, PE", []),
    ("Lima, PE", "Lurin, PE", []),
    ("Lima, PE", "Cusco, PE", []),
    ("Lima, PE", "Arequipa, PE", []),
    ("Cusco, PE", "Arequipa, PE", []),
    ("Arequipa, PE", "Arica, CL", []),
    ("Arequipa, PE", "La Paz, BO", []),
    ("La Paz, BO", "Santa Cruz, BO", []),
    ("Santa Cruz, BO", "Asuncion, PY", []),
    ("Arica, CL", "Iquique, CL", []),
    ("Iquique, CL", "Antofagasta, CL", []),
    ("La Paz, BO", "Antofagasta, CL", []),
    ("Antofagasta, CL", "La Serena, CL", []),
    ("La Serena, CL", "Valparaiso, CL", []),
    ("Valparaiso, CL", "Santiago, CL", []),
    ("Santiago, CL", "Concepcion, CL", []),
    ("Concepcion, CL", "Talcahuano, CL", []),
    ("Concepcion, CL", "Puerto Montt, CL", []),
    ("Santiago, CL", "Mendoza, AR", []),
    ("Mendoza, AR", "Cordoba, AR", []),
    ("Cordoba, AR", "Tucuman, AR", []),
    ("Tucuman, AR", "Santa Cruz, BO", []),
    ("Cordoba, AR", "Rosario, AR", []),
    ("Rosario, AR", "Buenos Aires, AR", []),
    ("Buenos Aires, AR", "Las Toninas, AR", []),
    ("Las Toninas, AR", "Mar del Plata, AR", []),
    ("Mar del Plata, AR", "Puerto Madryn, AR", [(-39.50, -62.50)]),
    ("Puerto Madryn, AR", "Rio Gallegos, AR", [(-46.80, -67.80)]),
    ("Buenos Aires, AR", "Montevideo, UY", [(-33.50, -58.20)]),
    ("Montevideo, UY", "Punta del Este, UY", []),
    ("Rosario, AR", "Asuncion, PY", []),
    ("Asuncion, PY", "Curitiba, BR", []),
    ("Asuncion, PY", "Sao Paulo, BR", []),
    ("Punta del Este, UY", "Porto Alegre, BR", [(-32.20, -53.20)]),
    ("Porto Alegre, BR", "Tramandai, BR", []),
    ("Porto Alegre, BR", "Florianopolis, BR", []),
    ("Florianopolis, BR", "Curitiba, BR", []),
    ("Curitiba, BR", "Sao Paulo, BR", []),
    ("Sao Paulo, BR", "Santos, BR", []),
    ("Sao Paulo, BR", "Campinas, BR", []),
    ("Sao Paulo, BR", "Rio de Janeiro, BR", []),
    ("Rio de Janeiro, BR", "Vitoria, BR", []),
    ("Rio de Janeiro, BR", "Belo Horizonte, BR", []),
    ("Campinas, BR", "Belo Horizonte, BR", []),
    ("Belo Horizonte, BR", "Vitoria, BR", []),
    ("Belo Horizonte, BR", "Brasilia, BR", []),
    ("Brasilia, BR", "Goiania, BR", []),
    ("Goiania, BR", "Campinas, BR", []),
    ("Brasilia, BR", "Manaus, BR", [(-9.50, -54.50)]),
    ("Manaus, BR", "Belem, BR", [(-2.40, -54.70)]),
    ("Belem, BR", "Sao Luis, BR", []),
    ("Sao Luis, BR", "Fortaleza, BR", []),
    ("Brasilia, BR", "Fortaleza, BR", [(-9.50, -43.00)]),
    ("Brasilia, BR", "Salvador, BR", []),
    ("Vitoria, BR", "Salvador, BR", []),
    ("Salvador, BR", "Recife, BR", []),
    ("Recife, BR", "Natal, BR", []),
    ("Natal, BR", "Fortaleza, BR", []),
    # Europe (Great Britain & Ireland stay connected to continent via subsea cables!)
    ("London, GB", "Slough, GB", []),
    ("London, GB", "Dover, GB", []),
    ("London, GB", "Brighton, GB", []),
    ("London, GB", "Lowestoft, GB", []),
    ("Slough, GB", "Bristol, GB", []),
    ("Bristol, GB", "Bude, GB", []),
    ("Bude, GB", "Porthcurno, GB", []),
    ("Bristol, GB", "Birmingham, GB", []),
    ("London, GB", "Birmingham, GB", []),
    ("Birmingham, GB", "Manchester, GB", []),
    ("Manchester, GB", "Liverpool, GB", []),
    ("Manchester, GB", "Leeds, GB", []),
    ("Leeds, GB", "Newcastle, GB", []),
    ("Newcastle, GB", "Edinburgh, GB", []),
    ("Edinburgh, GB", "Glasgow, GB", []),
    ("Edinburgh, GB", "Aberdeen, GB", []),
    ("Dublin, IE", "Belfast, GB", []),
    ("Dublin, IE", "Cork, IE", []),
    ("Dublin, IE", "Killala, IE", []),
    # Continental Western & Southern Europe
    ("Amsterdam, NL", "Zandvoort, NL", []),
    ("Amsterdam, NL", "Eemshaven, NL", []),
    ("Amsterdam, NL", "Rotterdam, NL", []),
    ("Rotterdam, NL", "Antwerp, BE", []),
    ("Antwerp, BE", "Brussels, BE", []),
    ("Brussels, BE", "Ostend, BE", []),
    ("Ostend, BE", "Calais, FR", []),
    ("Calais, FR", "Lille, FR", []),
    ("Brussels, BE", "Lille, FR", []),
    ("Brussels, BE", "Luxembourg, LU", []),
    ("Lille, FR", "Paris, FR", []),
    ("Dieppe, FR", "Paris, FR", []),
    ("Paris, FR", "Rennes, FR", []),
    ("Rennes, FR", "Lannion, FR", []),
    ("Rennes, FR", "Penmarch, FR", []),
    ("Rennes, FR", "Nantes, FR", []),
    ("Nantes, FR", "Bordeaux, FR", []),
    ("Paris, FR", "Bordeaux, FR", []),
    ("Bordeaux, FR", "Toulouse, FR", []),
    ("Toulouse, FR", "Marseille, FR", []),
    ("Toulouse, FR", "Barcelona, ES", []),
    ("Bordeaux, FR", "Bilbao, ES", []),
    ("Paris, FR", "Lyon, FR", []),
    ("Paris, FR", "Strasbourg, FR", []),
    ("Paris, FR", "Luxembourg, LU", []),
    ("Luxembourg, LU", "Frankfurt, DE", []),
    ("Luxembourg, LU", "Strasbourg, FR", []),
    ("Lyon, FR", "Marseille, FR", []),
    ("Marseille, FR", "Nice, FR", []),
    ("Nice, FR", "Genoa, IT", []),
    ("Lyon, FR", "Geneva, CH", []),
    ("Lyon, FR", "Turin, IT", []),
    ("Bilbao, ES", "Zaragoza, ES", []),
    ("Bilbao, ES", "Madrid, ES", []),
    ("Bilbao, ES", "Vigo, ES", []),
    ("Vigo, ES", "Porto, PT", []),
    ("Porto, PT", "Lisbon, PT", []),
    ("Lisbon, PT", "Sines, PT", []),
    ("Sines, PT", "Faro, PT", []),
    ("Faro, PT", "Seville, ES", []),
    ("Seville, ES", "Cadiz, ES", []),
    ("Seville, ES", "Malaga, ES", []),
    ("Seville, ES", "Madrid, ES", []),
    ("Lisbon, PT", "Madrid, ES", []),
    ("Madrid, ES", "Valencia, ES", []),
    ("Madrid, ES", "Zaragoza, ES", []),
    ("Zaragoza, ES", "Barcelona, ES", []),
    ("Valencia, ES", "Barcelona, ES", []),
    ("Valencia, ES", "Malaga, ES", []),
    ("Barcelona, ES", "Marseille, FR", [(42.70, 2.89), (43.61, 3.88)]),
    # Central, Alpine, Nordic & Eastern Europe
    ("Amsterdam, NL", "Dusseldorf, DE", []),
    ("Dusseldorf, DE", "Frankfurt, DE", []),
    ("Eemshaven, NL", "Norden, DE", []),
    ("Norden, DE", "Hamburg, DE", []),
    ("Amsterdam, NL", "Hamburg, DE", []),
    ("Dusseldorf, DE", "Hamburg, DE", []),
    ("Hamburg, DE", "Blaabjerg, DK", []),
    ("Hamburg, DE", "Copenhagen, DK", [(55.30, 10.40)]),
    ("Hamburg, DE", "Rostock, DE", []),
    ("Hamburg, DE", "Berlin, DE", []),
    ("Rostock, DE", "Berlin, DE", []),
    ("Frankfurt, DE", "Berlin, DE", []),
    ("Frankfurt, DE", "Leipzig, DE", []),
    ("Leipzig, DE", "Berlin, DE", []),
    ("Frankfurt, DE", "Strasbourg, FR", []),
    ("Frankfurt, DE", "Stuttgart, DE", []),
    ("Frankfurt, DE", "Nuremberg, DE", []),
    ("Nuremberg, DE", "Leipzig, DE", []),
    ("Nuremberg, DE", "Munich, DE", []),
    ("Stuttgart, DE", "Munich, DE", []),
    ("Stuttgart, DE", "Zurich, CH", []),
    ("Strasbourg, FR", "Basel, CH", []),
    ("Basel, CH", "Zurich, CH", []),
    ("Basel, CH", "Geneva, CH", []),
    ("Zurich, CH", "Geneva, CH", []),
    ("Zurich, CH", "Milan, IT", []),
    ("Geneva, CH", "Turin, IT", []),
    ("Turin, IT", "Milan, IT", []),
    ("Turin, IT", "Genoa, IT", []),
    ("Genoa, IT", "Milan, IT", []),
    ("Milan, IT", "Venice, IT", []),
    ("Milan, IT", "Bologna, IT", []),
    ("Venice, IT", "Bologna, IT", []),
    ("Bologna, IT", "Florence, IT", []),
    ("Florence, IT", "Rome, IT", []),
    ("Rome, IT", "Civitavecchia, IT", []),
    ("Rome, IT", "Naples, IT", []),
    ("Naples, IT", "Bari, IT", []),
    ("Naples, IT", "Catania, IT", [(38.35, 15.85)]),
    ("Palermo, IT", "Catania, IT", []),
    ("Palermo, IT", "Mazara, IT", []),
    ("Copenhagen, DK", "Malmo, SE", []),
    ("Malmo, SE", "Gothenburg, SE", []),
    ("Gothenburg, SE", "Oslo, NO", []),
    ("Gothenburg, SE", "Stockholm, SE", []),
    ("Oslo, NO", "Kristiansand, NO", []),
    ("Oslo, NO", "Stavanger, NO", []),
    ("Oslo, NO", "Bergen, NO", []),
    ("Oslo, NO", "Trondheim, NO", []),
    ("Oslo, NO", "Stockholm, SE", []),
    ("Trondheim, NO", "Tromso, NO", [(66.80, 14.50)]),
    ("Stockholm, SE", "Oulu, FI", [(62.39, 17.31), (64.75, 20.95), (65.84, 24.15)]),
    ("Oulu, FI", "Tampere, FI", []),
    ("Oulu, FI", "Tromso, NO", []),
    ("Tampere, FI", "Helsinki, FI", []),
    ("Helsinki, FI", "St. Petersburg, RU", []),
    ("Tallinn, EE", "Riga, LV", []),
    ("Tallinn, EE", "St. Petersburg, RU", []),
    ("Riga, LV", "Ventspils, LV", []),
    ("Riga, LV", "Klaipeda, LT", []),
    ("Riga, LV", "Vilnius, LT", []),
    ("Vilnius, LT", "Warsaw, PL", []),
    ("Vilnius, LT", "Minsk, BY", []),
    ("Klaipeda, LT", "Gdansk, PL", []),
    ("Gdansk, PL", "Warsaw, PL", []),
    ("Gdansk, PL", "Poznan, PL", []),
    ("Berlin, DE", "Poznan, PL", []),
    ("Poznan, PL", "Warsaw, PL", []),
    ("Poznan, PL", "Wroclaw, PL", []),
    ("Wroclaw, PL", "Krakow, PL", []),
    ("Wroclaw, PL", "Prague, CZ", []),
    ("Krakow, PL", "Warsaw, PL", []),
    ("Krakow, PL", "Lviv, UA", []),
    ("Krakow, PL", "Bratislava, SK", []),
    ("Berlin, DE", "Prague, CZ", []),
    ("Leipzig, DE", "Prague, CZ", []),
    ("Prague, CZ", "Munich, DE", []),
    ("Prague, CZ", "Vienna, AT", []),
    ("Munich, DE", "Vienna, AT", []),
    ("Munich, DE", "Milan, IT", []),
    ("Munich, DE", "Ljubljana, SI", []),
    ("Venice, IT", "Ljubljana, SI", []),
    ("Ljubljana, SI", "Vienna, AT", []),
    ("Ljubljana, SI", "Zagreb, HR", []),
    ("Zagreb, HR", "Split, HR", []),
    ("Split, HR", "Dubrovnik, HR", []),
    ("Dubrovnik, HR", "Durres, AL", []),
    ("Durres, AL", "Skopje, MK", []),
    ("Durres, AL", "Corfu, GR", []),
    ("Zagreb, HR", "Budapest, HU", []),
    ("Zagreb, HR", "Belgrade, RS", []),
    ("Vienna, AT", "Bratislava, SK", []),
    ("Bratislava, SK", "Budapest, HU", []),
    ("Budapest, HU", "Belgrade, RS", []),
    ("Budapest, HU", "Bucharest, RO", []),
    ("Budapest, HU", "Lviv, UA", []),
    ("Belgrade, RS", "Skopje, MK", []),
    ("Belgrade, RS", "Sofia, BG", []),
    ("Belgrade, RS", "Bucharest, RO", []),
    ("Skopje, MK", "Thessaloniki, GR", []),
    ("Sofia, BG", "Thessaloniki, GR", []),
    ("Thessaloniki, GR", "Athens, GR", []),
    ("Thessaloniki, GR", "Istanbul, TR", []),
    ("Sofia, BG", "Varna, BG", []),
    ("Sofia, BG", "Istanbul, TR", []),
    ("Bucharest, RO", "Constanta, RO", []),
    ("Bucharest, RO", "Varna, BG", []),
    ("Bucharest, RO", "Sofia, BG", []),
    ("Bucharest, RO", "Chisinau, MD", []),
    ("Chisinau, MD", "Odesa, UA", []),
    ("Chisinau, MD", "Kyiv, UA", []),
    ("Warsaw, PL", "Minsk, BY", []),
    ("Warsaw, PL", "Lviv, UA", []),
    ("Lviv, UA", "Kyiv, UA", []),
    ("Kyiv, UA", "Odesa, UA", []),
    ("Kyiv, UA", "Dnipro, UA", []),
    ("Kyiv, UA", "Kharkiv, UA", []),
    ("Dnipro, UA", "Kharkiv, UA", []),
    ("Minsk, BY", "Moscow, RU", []),
    ("Kyiv, UA", "Moscow, RU", []),
    ("Kharkiv, UA", "Rostov-on-Don, RU", []),
    ("St. Petersburg, RU", "Murmansk, RU", [(64.50, 34.00)]),
    ("St. Petersburg, RU", "Moscow, RU", []),
    # Eurasia & Middle East
    ("Moscow, RU", "Nizhny Novgorod, RU", []),
    ("Nizhny Novgorod, RU", "Kazan, RU", []),
    ("Kazan, RU", "Samara, RU", []),
    ("Kazan, RU", "Yekaterinburg, RU", []),
    ("Samara, RU", "Chelyabinsk, RU", []),
    ("Samara, RU", "Volgograd, RU", []),
    ("Moscow, RU", "Volgograd, RU", []),
    ("Moscow, RU", "Rostov-on-Don, RU", []),
    ("Rostov-on-Don, RU", "Volgograd, RU", []),
    ("Rostov-on-Don, RU", "Krasnodar, RU", []),
    ("Krasnodar, RU", "Novorossiysk, RU", []),
    ("Krasnodar, RU", "Sochi, RU", []),
    ("Rostov-on-Don, RU", "Baku, AZ", [(43.00, 47.45)]),
    ("Yekaterinburg, RU", "Chelyabinsk, RU", []),
    ("Chelyabinsk, RU", "Astana, KZ", []),
    ("Yekaterinburg, RU", "Omsk, RU", []),
    ("Omsk, RU", "Astana, KZ", []),
    ("Omsk, RU", "Novosibirsk, RU", []),
    ("Novosibirsk, RU", "Krasnoyarsk, RU", []),
    ("Krasnoyarsk, RU", "Irkutsk, RU", []),
    ("Irkutsk, RU", "Ulaanbaatar, MN", []),
    ("Ulaanbaatar, MN", "Beijing, CN", []),
    ("Irkutsk, RU", "Chita, RU", []),
    ("Chita, RU", "Khabarovsk, RU", [(51.20, 126.80)]),
    ("Chita, RU", "Harbin, CN", []),
    ("Khabarovsk, RU", "Harbin, CN", []),
    ("Khabarovsk, RU", "Vladivostok, RU", []),
    ("Astana, KZ", "Almaty, KZ", []),
    ("Almaty, KZ", "Bishkek, KG", []),
    ("Bishkek, KG", "Shymkent, KZ", []),
    ("Shymkent, KZ", "Tashkent, UZ", []),
    ("Tashkent, UZ", "Ashgabat, TM", []),
    ("Tashkent, UZ", "Kabul, AF", []),
    ("Ashgabat, TM", "Mashhad, IR", []),
    ("Almaty, KZ", "Urumqi, CN", []),
    ("Istanbul, TR", "Izmir, TR", []),
    ("Istanbul, TR", "Ankara, TR", []),
    ("Izmir, TR", "Antalya, TR", []),
    ("Ankara, TR", "Antalya, TR", []),
    ("Ankara, TR", "Adana, TR", []),
    ("Ankara, TR", "Trabzon, TR", []),
    ("Trabzon, TR", "Poti, GE", []),
    ("Poti, GE", "Tbilisi, GE", []),
    ("Tbilisi, GE", "Yerevan, AM", []),
    ("Tbilisi, GE", "Baku, AZ", []),
    ("Baku, AZ", "Tabriz, IR", []),
    ("Yerevan, AM", "Tabriz, IR", []),
    ("Ankara, TR", "Tabriz, IR", [(39.70, 41.27)]),
    ("Tabriz, IR", "Tehran, IR", []),
    ("Tehran, IR", "Mashhad, IR", []),
    ("Tehran, IR", "Isfahan, IR", []),
    ("Isfahan, IR", "Bushehr, IR", []),
    ("Isfahan, IR", "Bandar Abbas, IR", []),
    ("Mashhad, IR", "Chabahar, IR", [(30.30, 59.80)]),
    ("Mashhad, IR", "Kabul, AF", []),
    ("Adana, TR", "Erbil, IQ", []),
    ("Erbil, IQ", "Baghdad, IQ", []),
    ("Baghdad, IQ", "Tehran, IR", []),
    ("Baghdad, IQ", "Basra, IQ", []),
    ("Basra, IQ", "Kuwait City, KW", []),
    ("Adana, TR", "Beirut, LB", [(35.50, 36.10)]),
    ("Beirut, LB", "Amman, JO", []),
    ("Tel Aviv, IL", "Amman, JO", []),
    ("Amman, JO", "Baghdad, IQ", []),
    ("Amman, JO", "Aqaba, JO", []),
    ("Amman, JO", "Riyadh, SA", [(28.40, 40.50)]),
    ("Aqaba, JO", "Duba, SA", []),
    ("Duba, SA", "Medina, SA", []),
    ("Medina, SA", "Yanbu, SA", []),
    ("Medina, SA", "Jeddah, SA", []),
    ("Medina, SA", "Riyadh, SA", []),
    ("Jeddah, SA", "Riyadh, SA", []),
    ("Riyadh, SA", "Dammam, SA", []),
    ("Dammam, SA", "Kuwait City, KW", []),
    ("Dammam, SA", "Doha, QA", []),
    ("Riyadh, SA", "Doha, QA", []),
    ("Doha, QA", "Abu Dhabi, AE", [(24.15, 51.60)]),
    ("Abu Dhabi, AE", "Dubai, AE", []),
    ("Dubai, AE", "Fujairah, AE", []),
    ("Fujairah, AE", "Barka, OM", []),
    ("Barka, OM", "Muscat, OM", []),
    ("Muscat, OM", "Salalah, OM", [(20.50, 56.50)]),
    ("Salalah, OM", "Aden, YE", [(15.20, 49.50)]),
    # Critical Egypt Med <-> Red Sea terrestrial bridge (Cairo/Suez/Alexandria/Port Said)
    ("Tel Aviv, IL", "Port Said, EG", [(31.13, 33.80)]),
    ("Alexandria, EG", "Port Said, EG", []),
    ("Alexandria, EG", "Cairo, EG", []),
    ("Port Said, EG", "Cairo, EG", []),
    ("Port Said, EG", "Suez, EG", []),
    ("Cairo, EG", "Suez, EG", []),
    ("Suez, EG", "Zafarana, EG", []),
    ("Zafarana, EG", "Hurghada, EG", []),
    # Africa
    ("Cairo, EG", "Aswan, EG", []),
    ("Aswan, EG", "Khartoum, SD", []),
    ("Khartoum, SD", "Port Sudan, SD", []),
    ("Khartoum, SD", "Massawa, ER", []),
    ("Khartoum, SD", "Addis Ababa, ET", []),
    ("Addis Ababa, ET", "Djibouti, DJ", []),
    ("Addis Ababa, ET", "Berbera, SO", []),
    ("Addis Ababa, ET", "Nairobi, KE", []),
    ("Nairobi, KE", "Kampala, UG", []),
    ("Kampala, UG", "Kigali, RW", []),
    ("Nairobi, KE", "Mombasa, KE", []),
    ("Mombasa, KE", "Dar es Salaam, TZ", []),
    ("Nairobi, KE", "Dodoma, TZ", []),
    ("Kigali, RW", "Dodoma, TZ", []),
    ("Dodoma, TZ", "Dar es Salaam, TZ", []),
    ("Dodoma, TZ", "Lilongwe, MW", []),
    ("Dar es Salaam, TZ", "Nacala, MZ", []),
    ("Lilongwe, MW", "Nacala, MZ", []),
    ("Lilongwe, MW", "Lusaka, ZM", []),
    ("Lilongwe, MW", "Beira, MZ", []),
    ("Lusaka, ZM", "Lubumbashi, CD", []),
    ("Lusaka, ZM", "Harare, ZW", []),
    ("Harare, ZW", "Beira, MZ", []),
    ("Harare, ZW", "Maputo, MZ", []),
    ("Harare, ZW", "Pretoria, ZA", []),
    ("Harare, ZW", "Gaborone, BW", []),
    ("Gaborone, BW", "Johannesburg, ZA", []),
    ("Gaborone, BW", "Windhoek, NA", []),
    ("Windhoek, NA", "Swakopmund, NA", []),
    ("Windhoek, NA", "Cape Town, ZA", [(-28.50, 18.00)]),
    ("Pretoria, ZA", "Johannesburg, ZA", []),
    ("Pretoria, ZA", "Maputo, MZ", []),
    ("Maputo, MZ", "Durban, ZA", []),
    ("Johannesburg, ZA", "Durban, ZA", []),
    ("Johannesburg, ZA", "Bloemfontein, ZA", []),
    ("Bloemfontein, ZA", "East London, ZA", []),
    ("Bloemfontein, ZA", "Gqeberha, ZA", []),
    ("Bloemfontein, ZA", "Cape Town, ZA", []),
    ("Gqeberha, ZA", "Cape Town, ZA", []),
    ("Tangier, MA", "Casablanca, MA", []),
    ("Casablanca, MA", "Marrakech, MA", []),
    ("Marrakech, MA", "Agadir, MA", []),
    ("Tangier, MA", "Oran, DZ", []),
    ("Oran, DZ", "Algiers, DZ", []),
    ("Algiers, DZ", "Annaba, DZ", []),
    ("Annaba, DZ", "Bizerte, TN", []),
    ("Bizerte, TN", "Tunis, TN", []),
    ("Tunis, TN", "Tripoli, LY", [(34.74, 10.76), (33.88, 10.10)]),
    ("Tripoli, LY", "Benghazi, LY", [(31.21, 16.59), (30.40, 19.55)]),
    ("Benghazi, LY", "Alexandria, EG", [(31.40, 25.20)]),
    ("Nouakchott, MR", "Dakar, SN", []),
    ("Dakar, SN", "Banjul, GM", []),
    ("Dakar, SN", "Bamako, ML", []),
    ("Bamako, ML", "Conakry, GN", []),
    ("Bamako, ML", "Ouagadougou, BF", []),
    ("Bamako, ML", "Abidjan, CI", []),
    ("Ouagadougou, BF", "Kumasi, GH", []),
    ("Ouagadougou, BF", "Lome, TG", []),
    ("Abidjan, CI", "Kumasi, GH", []),
    ("Kumasi, GH", "Accra, GH", []),
    ("Abidjan, CI", "Accra, GH", []),
    ("Accra, GH", "Lome, TG", []),
    ("Lome, TG", "Cotonou, BJ", []),
    ("Cotonou, BJ", "Lagos, NG", []),
    ("Lagos, NG", "Abuja, NG", []),
    ("Lagos, NG", "Port Harcourt, NG", []),
    ("Abuja, NG", "Kano, NG", []),
    ("Abuja, NG", "Port Harcourt, NG", []),
    ("Port Harcourt, NG", "Douala, CM", []),
    ("Douala, CM", "Yaounde, CM", []),
    ("Yaounde, CM", "Libreville, GA", []),
    ("Libreville, GA", "Pointe-Noire, CG", []),
    ("Pointe-Noire, CG", "Kinshasa, CD", []),
    ("Kinshasa, CD", "Luanda, AO", []),
    ("Luanda, AO", "Benguela, AO", []),
    ("Antananarivo, MG", "Mahajanga, MG", []),
    ("Antananarivo, MG", "Toamasina, MG", []),
    # South, SE & East Asia
    ("Gwadar, PK", "Karachi, PK", []),
    ("Karachi, PK", "Multan, PK", []),
    ("Multan, PK", "Lahore, PK", []),
    ("Lahore, PK", "Islamabad, PK", []),
    ("Islamabad, PK", "Kabul, AF", []),
    ("Lahore, PK", "New Delhi, IN", []),
    ("Karachi, PK", "Ahmedabad, IN", []),
    ("Ahmedabad, IN", "Jaipur, IN", []),
    ("Jaipur, IN", "New Delhi, IN", []),
    ("Ahmedabad, IN", "Mumbai, IN", []),
    ("Mumbai, IN", "Pune, IN", []),
    ("Pune, IN", "Goa, IN", []),
    ("Pune, IN", "Hyderabad, IN", []),
    ("Pune, IN", "Bengaluru, IN", []),
    ("Mumbai, IN", "Nagpur, IN", []),
    ("New Delhi, IN", "Nagpur, IN", []),
    ("New Delhi, IN", "Lucknow, IN", []),
    ("Lucknow, IN", "Patna, IN", []),
    ("Patna, IN", "Kathmandu, NP", []),
    ("Patna, IN", "Kolkata, IN", []),
    ("Nagpur, IN", "Hyderabad, IN", []),
    ("Nagpur, IN", "Kolkata, IN", []),
    ("Hyderabad, IN", "Visakhapatnam, IN", []),
    ("Hyderabad, IN", "Bengaluru, IN", []),
    ("Hyderabad, IN", "Chennai, IN", []),
    ("Bengaluru, IN", "Chennai, IN", []),
    ("Bengaluru, IN", "Coimbatore, IN", []),
    ("Coimbatore, IN", "Kochi, IN", []),
    ("Coimbatore, IN", "Tuticorin, IN", []),
    ("Chennai, IN", "Tuticorin, IN", []),
    ("Chennai, IN", "Visakhapatnam, IN", [(16.51, 80.65)]),
    ("Visakhapatnam, IN", "Digha, IN", []),
    ("Digha, IN", "Kolkata, IN", []),
    ("Kolkata, IN", "Guwahati, IN", []),
    ("Kolkata, IN", "Dhaka, BD", []),
    ("Dhaka, BD", "Kuakata, BD", []),
    ("Dhaka, BD", "Cox's Bazar, BD", []),
    ("Dhaka, BD", "Guwahati, IN", []),
    ("Guwahati, IN", "Mandalay, MM", []),
    ("Cox's Bazar, BD", "Yangon, MM", []),
    ("Mandalay, MM", "Yangon, MM", []),
    ("Mandalay, MM", "Kunming, CN", []),
    ("Mandalay, MM", "Chiang Mai, TH", []),
    ("Yangon, MM", "Bangkok, TH", []),
    ("Chiang Mai, TH", "Bangkok, TH", []),
    ("Chiang Mai, TH", "Vientiane, LA", []),
    ("Vientiane, LA", "Hanoi, VN", []),
    ("Vientiane, LA", "Kunming, CN", []),
    ("Bangkok, TH", "Rayong, TH", []),
    ("Bangkok, TH", "Phnom Penh, KH", []),
    ("Phnom Penh, KH", "Sihanoukville, KH", []),
    ("Phnom Penh, KH", "Ho Chi Minh City, VN", []),
    ("Ho Chi Minh City, VN", "Vung Tau, VN", []),
    ("Ho Chi Minh City, VN", "Quy Nhon, VN", []),
    ("Quy Nhon, VN", "Da Nang, VN", []),
    ("Da Nang, VN", "Hanoi, VN", [(18.68, 105.68)]),
    ("Hanoi, VN", "Hai Phong, VN", []),
    ("Hanoi, VN", "Nanning, CN", []),
    ("Bangkok, TH", "Phuket, TH", [(10.50, 99.18)]),
    ("Phuket, TH", "Satun, TH", []),
    ("Satun, TH", "Songkhla, TH", []),
    ("Satun, TH", "Penang, MY", []),
    ("Songkhla, TH", "Kuantan, MY", []),
    ("Penang, MY", "Kuala Lumpur, MY", []),
    ("Kuala Lumpur, MY", "Morib, MY", []),
    ("Kuala Lumpur, MY", "Kuantan, MY", []),
    ("Kuala Lumpur, MY", "Johor Bahru, MY", []),
    ("Kuantan, MY", "Mersing, MY", []),
    ("Mersing, MY", "Johor Bahru, MY", []),
    ("Johor Bahru, MY", "Singapore, SG", []),
    ("Jakarta, ID", "Bandung, ID", []),
    ("Bandung, ID", "Semarang, ID", []),
    ("Semarang, ID", "Surabaya, ID", []),
    ("Medan, ID", "Padang, ID", []),
    ("Colombo, LK", "Matara, LK", []),
    # China, Taiwan, Korea, Japan
    ("Urumqi, CN", "Lanzhou, CN", []),
    ("Lanzhou, CN", "Xi'an, CN", []),
    ("Lanzhou, CN", "Chengdu, CN", []),
    ("Kunming, CN", "Guiyang, CN", []),
    ("Kunming, CN", "Chengdu, CN", []),
    ("Kunming, CN", "Nanning, CN", []),
    ("Nanning, CN", "Guangzhou, CN", []),
    ("Guiyang, CN", "Chongqing, CN", []),
    ("Guiyang, CN", "Changsha, CN", []),
    ("Chengdu, CN", "Chongqing, CN", []),
    ("Chengdu, CN", "Xi'an, CN", []),
    ("Chongqing, CN", "Wuhan, CN", []),
    ("Guangzhou, CN", "Shenzhen, CN", []),
    ("Shenzhen, CN", "Hong Kong, HK", []),
    ("Shenzhen, CN", "Shantou, CN", []),
    ("Shantou, CN", "Xiamen, CN", []),
    ("Xiamen, CN", "Wenzhou, CN", []),
    ("Wenzhou, CN", "Hangzhou, CN", []),
    ("Guangzhou, CN", "Changsha, CN", []),
    ("Changsha, CN", "Wuhan, CN", []),
    ("Wuhan, CN", "Hefei, CN", []),
    ("Wuhan, CN", "Zhengzhou, CN", []),
    ("Hefei, CN", "Nanjing, CN", []),
    ("Nanjing, CN", "Shanghai, CN", []),
    ("Hangzhou, CN", "Shanghai, CN", []),
    ("Nanjing, CN", "Jinan, CN", []),
    ("Zhengzhou, CN", "Xi'an, CN", []),
    ("Zhengzhou, CN", "Jinan, CN", []),
    ("Zhengzhou, CN", "Beijing, CN", []),
    ("Jinan, CN", "Qingdao, CN", []),
    ("Jinan, CN", "Tianjin, CN", []),
    ("Tianjin, CN", "Beijing, CN", []),
    ("Beijing, CN", "Shenyang, CN", []),
    ("Shenyang, CN", "Dalian, CN", []),
    ("Shenyang, CN", "Harbin, CN", []),
    ("Shenyang, CN", "Seoul, KR", [(40.13, 124.39)]),
    ("Taipei, TW", "Toucheng, TW", []),
    ("Taipei, TW", "Taichung, TW", []),
    ("Taichung, TW", "Kaohsiung, TW", []),
    ("Incheon, KR", "Seoul, KR", []),
    ("Seoul, KR", "Daejeon, KR", []),
    ("Daejeon, KR", "Daegu, KR", []),
    ("Daegu, KR", "Busan, KR", []),
    ("Fukuoka, JP", "Hiroshima, JP", []),
    ("Hiroshima, JP", "Osaka, JP", []),
    ("Osaka, JP", "Shima, JP", []),
    ("Osaka, JP", "Nagoya, JP", []),
    ("Nagoya, JP", "Shima, JP", []),
    ("Nagoya, JP", "Tokyo, JP", []),
    ("Tokyo, JP", "Chikura, JP", []),
    ("Tokyo, JP", "Ibaraki, JP", []),
    ("Ibaraki, JP", "Sendai, JP", []),
    ("Sendai, JP", "Hakodate, JP", []),
    ("Hakodate, JP", "Sapporo, JP", []),
    ("Sapporo, JP", "Ishikari, JP", []),
    # Oceania
    ("Perth, AU", "Port Hedland, AU", [(-26.00, 117.00)]),
    ("Port Hedland, AU", "Darwin, AU", [(-17.96, 122.24), (-15.79, 128.74)]),
    ("Perth, AU", "Adelaide, AU", [(-30.75, 121.47), (-31.68, 128.88), (-32.13, 133.68)]),
    ("Adelaide, AU", "Alice Springs, AU", []),
    ("Alice Springs, AU", "Darwin, AU", []),
    ("Adelaide, AU", "Melbourne, AU", []),
    ("Melbourne, AU", "Canberra, AU", []),
    ("Canberra, AU", "Sydney, AU", []),
    ("Sydney, AU", "Brisbane, AU", []),
    ("Brisbane, AU", "Sunshine Coast, AU", []),
    ("Sunshine Coast, AU", "Townsville, AU", []),
    ("Townsville, AU", "Cairns, AU", []),
    ("Townsville, AU", "Alice Springs, AU", [(-20.73, 139.49)]),
    ("Auckland, NZ", "Hamilton, NZ", []),
    ("Hamilton, NZ", "Tauranga, NZ", []),
    ("Hamilton, NZ", "Wellington, NZ", []),
    ("Christchurch, NZ", "Invercargill, NZ", []),
]


class FiberGraphBuilder:
    def __init__(self, land_mask: LandMask, ocean_router: OceanRouter) -> None:
        self.land = land_mask
        self.ocean = ocean_router
        self.nodes: list[dict] = []  # {lat, lon, kind, name}
        self.sea_hints: dict[int, tuple[float, float]] = {}
        self.cable_names: list[str] = [""]
        self.name_to_idx: dict[str, int] = {"": 0}
        self.edges: list[dict] = []  # {u, v, kind, name_idx, dist_km, inter}
        self.landing_by_name: dict[str, int] = {}
        self.branch_by_key: dict[str, int] = {}
        self.pop_by_name: dict[str, int] = {}
        self._anti_nodes: dict[int, int] = {}  # rounded lat_e1 -> branch node idx

    def intern_name(self, name: str) -> int:
        clean = concise_name(name, max_bytes=60)
        if clean not in self.name_to_idx:
            self.name_to_idx[clean] = len(self.cable_names)
            self.cable_names.append(clean)
        return self.name_to_idx[clean]

    def add_node(self, lat: float, lon: float, kind: int, name: str = "") -> int:
        lat = max(-90.0, min(90.0, lat))
        lon = wrap_lon(lon)
        clean = concise_name(name, max_bytes=46) if name else ""
        idx = len(self.nodes)
        self.nodes.append({"lat": lat, "lon": lon, "kind": kind, "name": clean})
        return idx

    def add_edge(
        self, u: int, v: int, kind: int, name: str, inter: list[tuple[float, float]]
    ) -> None:
        if u == v:
            return
        nu = self.nodes[u]
        nv = self.nodes[v]
        full = [(nu["lat"], nu["lon"])] + inter + [(nv["lat"], nv["lon"])]
        d_km = max(1, min(65535, round(polyline_km(full))))
        n_idx = self.intern_name(name)
        self.edges.append(
            {
                "u": u,
                "v": v,
                "kind": kind,
                "name_idx": n_idx,
                "dist_km": d_km,
                "inter": inter,
            }
        )

    def _get_antimeridian_branch(self, lat: float) -> int:
        bucket = round(lat * 4.0)  # 0.25-deg snap for determinism
        if bucket not in self._anti_nodes:
            self._anti_nodes[bucket] = self.add_node(lat, 180.0, NODE_BRANCH, "")
        return self._anti_nodes[bucket]

    def _add_subsea_polyline_split_antimeridian(
        self, u: int, v: int, corridor_name: str, full_pts: list[tuple[float, float]]
    ) -> int:
        """Emit an undersea edge, splitting cleanly at +/-180 deg with a NODE_BRANCH."""
        if len(full_pts) < 2:
            return 0
        cur_u = u
        cur_inter: list[tuple[float, float]] = []
        emitted = 0
        for i in range(len(full_pts) - 1):
            a = full_pts[i]
            b = full_pts[i + 1]
            if i > 0:
                cur_inter.append(a)
            if abs(b[1] - a[1]) > 180.0:
                cross_lat = interpolate_antimeridian_lat(a[0], a[1], b[0], b[1])
                bnode = self._get_antimeridian_branch(cross_lat)
                self.add_edge(cur_u, bnode, EDGE_UNDERSEA, corridor_name, cur_inter)
                emitted += 1
                cur_u = bnode
                cur_inter = []
        self.add_edge(cur_u, v, EDGE_UNDERSEA, corridor_name, cur_inter)
        emitted += 1
        return emitted

    def build_submarine_network(self) -> None:
        for entry in LANDING_STATIONS:
            name, lat, lon = entry[0], float(entry[1]), float(entry[2])
            if name in self.landing_by_name:
                raise ValueError(f"Duplicate landing station: {name}")
            idx = self.add_node(lat, lon, NODE_LANDING, name)
            self.landing_by_name[name] = idx
            if len(entry) == 5:
                self.sea_hints[idx] = (float(entry[3]), float(entry[4]))

        for key, lat, lon in BRANCH_UNITS:
            if key in self.branch_by_key:
                raise ValueError(f"Duplicate branching unit: {key}")
            if self.land.is_strictly_land(lat, lon):
                raise ValueError(f"Branching unit {key} ({lat}, {lon}) lies inside MWLD land!")
            self.branch_by_key[key] = self.add_node(float(lat), float(lon), NODE_BRANCH, "")

        def resolve_subsea(key: str) -> int:
            if key in self.landing_by_name:
                return self.landing_by_name[key]
            if key in self.branch_by_key:
                return self.branch_by_key[key]
            raise KeyError(f"Unknown submarine node key: {key!r}")

        seen_system_legs: set[tuple[int, int, str]] = set()
        seen_pair_count: dict[tuple[int, int], int] = defaultdict(int)
        subsea_edges = 0
        detours: list[tuple[float, str, str, str, float, float]] = []

        for corridor_name, chains in SUBSEA_SYSTEMS:
            for chain in chains:
                for i in range(len(chain) - 1):
                    ka, kb = chain[i], chain[i + 1]
                    u = resolve_subsea(ka)
                    v = resolve_subsea(kb)
                    if u == v:
                        continue
                    pair = (min(u, v), max(u, v))
                    leg_key = (pair[0], pair[1], corridor_name)
                    if leg_key in seen_system_legs:
                        continue
                    seen_system_legs.add(leg_key)
                    # Cap duplicate overlapping segments across systems at 2 to stay compact
                    if seen_pair_count[pair] >= 2:
                        continue
                    seen_pair_count[pair] += 1

                    nu, nv = self.nodes[u], self.nodes[v]
                    full = self.ocean.route(
                        (nu["lat"], nu["lon"]),
                        (nv["lat"], nv["lon"]),
                        hint_a=self.sea_hints.get(u),
                        hint_b=self.sea_hints.get(v),
                    )
                    direct = haversine_km(nu["lat"], nu["lon"], nv["lat"], nv["lon"])
                    routed = polyline_km(full)
                    if direct > 300.0 and routed / direct > 2.8:
                        detours.append((routed / direct, corridor_name, ka, kb, direct, routed))

                    subsea_edges += self._add_subsea_polyline_split_antimeridian(
                        u, v, corridor_name, full
                    )

        if detours:
            detours.sort(reverse=True)
            print(f"Note: {len(detours)} high-curvature coastal/strait legs (ratio > 2.8):")
            for ratio, cname, ka, kb, direct, routed in detours[:12]:
                print(f"  {ratio:.2f}x  {ka} -> {kb} ({direct:.0f} -> {routed:.0f} km) [{cname}]")

        print(
            f"Built {len(LANDING_STATIONS)} landing hubs, {len(BRANCH_UNITS)} branching units, "
            f"{subsea_edges} undersea edges across {len(SUBSEA_SYSTEMS)} named corridors."
        )

    def build_terrestrial_network(self) -> set[tuple[int, int]]:
        existing_pairs: set[tuple[int, int]] = set()
        for name, lat, lon in TERRESTRIAL_POPS:
            if name in self.pop_by_name or name in self.landing_by_name:
                raise ValueError(f"Duplicate metro PoP name: {name}")
            if not self.land.is_on_or_near_land(lat, lon, 0.85):
                raise ValueError(f"Terrestrial PoP {name} ({lat}, {lon}) not on land!")
            self.pop_by_name[name] = self.add_node(lat, lon, NODE_POP, name)

        def resolve_land(name: str) -> int:
            if name in self.pop_by_name:
                return self.pop_by_name[name]
            if name in self.landing_by_name:
                return self.landing_by_name[name]
            raise KeyError(f"Unknown terrestrial node: {name!r}")

        added = 0
        skipped = 0
        for a, b, wps in TERRESTRIAL_TRUNKS:
            u = resolve_land(a)
            v = resolve_land(b)
            pair = (min(u, v), max(u, v))
            if pair in existing_pairs or u == v:
                continue
            nu, nv = self.nodes[u], self.nodes[v]
            poly = [(nu["lat"], nu["lon"])] + list(wps) + [(nv["lat"], nv["lon"])]
            if not self.land.is_overland_polyline(poly, max_seg_km=2400.0):
                skipped += 1
                print(f"  Warning: skipped non-overland trunk {a} <-> {b}")
                continue
            existing_pairs.add(pair)
            self.add_edge(u, v, EDGE_OVERLAND, "Terrestrial Backbone", list(wps))
            added += 1

        print(
            f"Added {len(TERRESTRIAL_POPS)} terrestrial metro PoPs and {added} curated trunks "
            f"(skipped {skipped})."
        )
        return existing_pairs

    def build_regional_overland_mesh(self, existing_pairs: set[tuple[int, int]]) -> None:
        """Add planar stretch-sparsified regional overland links between nearby continental hubs."""
        land_nodes = [
            i for i, n in enumerate(self.nodes) if n["kind"] in (NODE_POP, NODE_LANDING)
        ]
        adj: dict[int, list[tuple[int, float]]] = defaultdict(list)
        deg: dict[int, int] = defaultdict(int)
        for e in self.edges:
            if e["kind"] == EDGE_OVERLAND:
                adj[e["u"]].append((e["v"], float(e["dist_km"])))
                adj[e["v"]].append((e["u"], float(e["dist_km"])))
                deg[e["u"]] += 1
                deg[e["v"]] += 1

        def shortest_bounded(src: int, dst: int, limit_km: float) -> float:
            pq = [(0.0, src)]
            dist = {src: 0.0}
            while pq:
                d, cur = heapq.heappop(pq)
                if d > dist.get(cur, 1e18) or d > limit_km:
                    continue
                if cur == dst:
                    return d
                for nxt, w in adj[cur]:
                    nd = d + w
                    if nd <= limit_km and nd < dist.get(nxt, 1e18):
                        dist[nxt] = nd
                        heapq.heappush(pq, (nd, nxt))
            return 1e18

        # Candidate overland pairs between 40 and 780 km
        candidates: list[tuple[float, int, int]] = []
        n_len = len(land_nodes)
        for i in range(n_len):
            u = land_nodes[i]
            nu = self.nodes[u]
            for j in range(i + 1, n_len):
                v = land_nodes[j]
                if (u, v) in existing_pairs:
                    continue
                nv = self.nodes[v]
                if abs(nu["lat"] - nv["lat"]) > 7.5:
                    continue
                d_km = haversine_km(nu["lat"], nu["lon"], nv["lat"], nv["lon"])
                if 40.0 <= d_km <= 780.0:
                    candidates.append((d_km, u, v))
        candidates.sort()

        added = 0
        for d_km, u, v in candidates:
            if deg[u] >= 6 or deg[v] >= 6:
                continue
            nu, nv = self.nodes[u], self.nodes[v]
            if shortest_bounded(u, v, d_km * 1.28) <= d_km * 1.28:
                continue
            if not self.land.is_overland_path(
                nu["lat"], nu["lon"], nv["lat"], nv["lon"], max_km=780.0, tol_deg=0.55
            ):
                continue
            existing_pairs.add((u, v))
            label = (
                "Coastal Backhaul"
                if (nu["kind"] == NODE_LANDING and nv["kind"] == NODE_LANDING)
                else (
                    "Landing Backhaul"
                    if (nu["kind"] == NODE_LANDING or nv["kind"] == NODE_LANDING)
                    else "Regional Terrestrial Fiber"
                )
            )
            self.add_edge(u, v, EDGE_OVERLAND, label, [])
            adj[u].append((v, d_km))
            adj[v].append((u, d_km))
            deg[u] += 1
            deg[v] += 1
            added += 1

        print(f"Added {added} stretch-sparsified regional overland & backhaul links.")

    def stitch_landings_and_pops(self, existing_pairs: set[tuple[int, int]]) -> None:
        pop_indices = [i for i, n in enumerate(self.nodes) if n["kind"] == NODE_POP]
        landing_indices = [i for i, n in enumerate(self.nodes) if n["kind"] == NODE_LANDING]

        stitched = 0
        for ln in landing_indices:
            nl = self.nodes[ln]
            cands: list[tuple[float, int]] = []
            for pn in pop_indices:
                np = self.nodes[pn]
                if abs(nl["lat"] - np["lat"]) > 4.0:
                    continue
                d = haversine_km(nl["lat"], nl["lon"], np["lat"], np["lon"])
                if d <= 260.0 and self.land.is_overland_path(
                    nl["lat"], nl["lon"], np["lat"], np["lon"], max_km=260.0, tol_deg=0.65
                ):
                    cands.append((d, pn))
            cands.sort()
            keep_n = 2 if (cands and cands[0][0] <= 120.0) else 1
            for _, pn in cands[:keep_n]:
                pair = (min(ln, pn), max(ln, pn))
                if pair not in existing_pairs:
                    existing_pairs.add(pair)
                    self.add_edge(ln, pn, EDGE_OVERLAND, "Landing Backhaul", [])
                    stitched += 1

        # Also ensure every degree-0 PoP connects to its nearest overland neighbor
        deg = [0] * len(self.nodes)
        for e in self.edges:
            deg[e["u"]] += 1
            deg[e["v"]] += 1

        spurs = 0
        for pn in pop_indices:
            if deg[pn] > 0:
                continue
            np = self.nodes[pn]
            best = None
            best_d = 900.0
            for qn in pop_indices + landing_indices:
                if qn == pn or deg[qn] == 0:
                    continue
                nq = self.nodes[qn]
                d = haversine_km(np["lat"], np["lon"], nq["lat"], nq["lon"])
                if d < best_d and self.land.is_overland_path(
                    np["lat"], np["lon"], nq["lat"], nq["lon"], max_km=900.0
                ):
                    best_d = d
                    best = qn
            if best is not None:
                pair = (min(pn, best), max(pn, best))
                existing_pairs.add(pair)
                self.add_edge(pn, best, EDGE_OVERLAND, "Terrestrial Spur", [])
                deg[pn] += 1
                deg[best] += 1
                spurs += 1

        print(f"Stitched {stitched} landing-to-PoP backhauls and {spurs} isolated PoP spurs.")

    def prune_unused_nodes(self) -> None:
        deg = [0] * len(self.nodes)
        for e in self.edges:
            deg[e["u"]] += 1
            deg[e["v"]] += 1
        keep_map: dict[int, int] = {}
        new_nodes: list[dict] = []
        for idx, n in enumerate(self.nodes):
            if deg[idx] == 0:
                continue
            keep_map[idx] = len(new_nodes)
            new_nodes.append(n)
        if len(new_nodes) == len(self.nodes):
            return
        dropped = len(self.nodes) - len(new_nodes)
        self.nodes = new_nodes
        self.edges = [
            {**e, "u": keep_map[e["u"]], "v": keep_map[e["v"]]}
            for e in self.edges
            if e["u"] in keep_map and e["v"] in keep_map
        ]
        print(f"Pruned {dropped} unused degree-0 nodes.")

    def write_binary(self, out_path: Path) -> bytes:
        assert len(self.nodes) < 65536
        assert len(self.edges) < 65536
        assert len(self.cable_names) < 65536

        buf = bytearray()
        buf += struct.pack(
            "<4sHHHH",
            b"MWFB",
            1,
            len(self.nodes),
            len(self.edges),
            len(self.cable_names),
        )
        for name in self.cable_names:
            raw = name.encode("utf-8")[:64]
            buf += struct.pack("<B", len(raw))
            buf += raw

        def enc_coord(lat: float, lon: float) -> tuple[int, int]:
            lon_e2 = max(-18000, min(18000, round(wrap_lon(lon) * 100.0)))
            lat_e2 = max(-9000, min(9000, round(max(-90.0, min(90.0, lat)) * 100.0)))
            return lon_e2, lat_e2

        for n in self.nodes:
            lon_e2, lat_e2 = enc_coord(n["lat"], n["lon"])
            nraw = n["name"].encode("utf-8")[:48]
            buf += struct.pack("<hhBB", lon_e2, lat_e2, n["kind"], len(nraw))
            buf += nraw

        for e in self.edges:
            inter = e["inter"]
            buf += struct.pack(
                "<HHBHHH",
                e["u"],
                e["v"],
                e["kind"],
                e["name_idx"],
                e["dist_km"],
                len(inter),
            )
            for plat, plon in inter:
                lon_e2, lat_e2 = enc_coord(plat, plon)
                buf += struct.pack("<hh", lon_e2, lat_e2)

        data = bytes(buf)
        out_path.write_bytes(data)
        return data


def decode_and_verify(path: Path, land_mask: LandMask, ocean_router: OceanRouter) -> None:
    raw = path.read_bytes()
    gz_len = len(gzip.compress(raw, compresslevel=9, mtime=0))
    sha = hashlib.sha256(raw).hexdigest()
    assert len(raw) < MAX_RAW_BYTES, f"Asset too large: {len(raw)} bytes"
    assert gz_len <= MAX_GZ_BYTES, f"Gzipped asset too large: {gz_len} bytes (> {MAX_GZ_BYTES})"

    magic, ver, node_count, edge_count, name_count = struct.unpack_from("<4sHHHH", raw, 0)
    assert magic == b"MWFB" and ver == 1
    assert node_count >= 500, f"Expected >= 500 nodes, got {node_count}"
    assert edge_count >= 1200, f"Expected >= 1200 edges, got {edge_count}"
    assert name_count >= 100, f"Expected >= 100 cable names, got {name_count}"
    off = 12

    names: list[str] = []
    for _ in range(name_count):
        nlen = raw[off]
        off += 1
        names.append(raw[off : off + nlen].decode("utf-8"))
        off += nlen

    nodes: list[tuple[float, float, int, str]] = []
    kind_counts = [0, 0, 0]
    for _ in range(node_count):
        lon_e2, lat_e2, kind, nlen = struct.unpack_from("<hhBB", raw, off)
        off += 6
        assert -18000 <= lon_e2 <= 18000 and -9000 <= lat_e2 <= 9000
        assert kind in (NODE_LANDING, NODE_BRANCH, NODE_POP)
        kind_counts[kind] += 1
        nname = raw[off : off + nlen].decode("utf-8")
        off += nlen
        nodes.append((lat_e2 / 100.0, lon_e2 / 100.0, kind, nname))

    edges = []
    adj: dict[int, list[tuple[int, int, float]]] = defaultdict(list)
    subsea_cnt = overland_cnt = 0
    bad_overland = 0
    subsea_land_pts = 0
    total_inter = 0

    for ei in range(edge_count):
        u, v, kind, nidx, dist_km, pt_count = struct.unpack_from("<HHBHHH", raw, off)
        off += 11
        assert 0 <= u < node_count and 0 <= v < node_count and u != v
        assert kind in (EDGE_UNDERSEA, EDGE_OVERLAND)
        assert 0 <= nidx < name_count
        assert dist_km >= 1
        inter: list[tuple[float, float]] = []
        for _ in range(pt_count):
            lon_e2, lat_e2 = struct.unpack_from("<hh", raw, off)
            off += 4
            assert -18000 <= lon_e2 <= 18000 and -9000 <= lat_e2 <= 9000
            inter.append((lat_e2 / 100.0, lon_e2 / 100.0))
        total_inter += pt_count
        edges.append((u, v, kind, names[nidx], dist_km, inter))
        w = dist_km * (1.0 if kind == EDGE_UNDERSEA else 1.06)
        adj[u].append((v, ei, w))
        adj[v].append((u, ei, w))
        if kind == EDGE_UNDERSEA:
            subsea_cnt += 1
            for plat, plon in inter:
                r, c = ocean_router.latlon_to_rc(plat, plon)
                if not ocean_router.strait_grid[r * ocean_router.N_COLS + c]:
                    if land_mask.is_strictly_land(plat, plon):
                        subsea_land_pts += 1
        else:
            overland_cnt += 1
            poly = [(nodes[u][0], nodes[u][1])] + inter + [(nodes[v][0], nodes[v][1])]
            if not land_mask.is_overland_polyline(poly, max_seg_km=2400.0):
                bad_overland += 1

    assert off == len(raw), f"Trailing bytes: {len(raw) - off}"
    assert subsea_cnt >= 600, f"Expected >= 600 undersea edges, got {subsea_cnt}"
    assert overland_cnt >= 200, f"Expected >= 200 overland edges, got {overland_cnt}"
    assert bad_overland == 0, f"Found {bad_overland} overland edges crossing ocean or Darien Gap"
    assert subsea_land_pts == 0, f"Found {subsea_land_pts} interior subsea vertices inside land"

    # Connected component check
    visited: set[int] = set()
    best_comp = 0
    comp_count = 0
    for start in range(node_count):
        if start in visited:
            continue
        comp_count += 1
        q = deque([start])
        visited.add(start)
        sz = 0
        while q:
            cur = q.popleft()
            sz += 1
            for nxt, _, _ in adj[cur]:
                if nxt not in visited:
                    visited.add(nxt)
                    q.append(nxt)
        best_comp = max(best_comp, sz)
    gcc_pct = 100.0 * best_comp / max(1, node_count)
    print(
        f"\nMWFB v1 verified: {len(raw)} B ({len(raw)/1024:.1f} KiB) raw, "
        f"{gz_len} B ({gz_len/1024:.1f} KiB) gz, sha256={sha[:16]}...\n"
        f"  Nodes: {node_count} (landing={kind_counts[0]}, branch={kind_counts[1]}, pop={kind_counts[2]})\n"
        f"  Edges: {edge_count} (undersea={subsea_cnt}, overland={overland_cnt}), "
        f"inter_pts={total_inter}, names={name_count}\n"
        f"  Components: {comp_count}, GCC={best_comp}/{node_count} ({gcc_pct:.1f}%), "
        f"bad_overland={bad_overland}, subsea_land_pts={subsea_land_pts}"
    )
    assert gcc_pct >= 99.0, f"Giant component too small: {gcc_pct:.1f}%"

    def route_pair(src_lat: float, src_lon: float, dst_lat: float, dst_lon: float):
        def nearest_k(lat: float, lon: float, k: int = 6):
            cands = []
            for idx, (nlat, nlon, _, _) in enumerate(nodes):
                if abs(nlat - lat) > 1800.0 / 90.0:
                    continue
                d = haversine_km(lat, lon, nlat, nlon)
                if d <= 1800.0:
                    cands.append((d, idx))
            if not cands:
                cands = sorted(
                    (haversine_km(lat, lon, nlat, nlon), idx)
                    for idx, (nlat, nlon, _, _) in enumerate(nodes)
                )
            else:
                cands.sort()
            return cands[:k]

        dist = [1e18] * node_count
        prev_n = [-1] * node_count
        prev_e = [-1] * node_count
        pq: list[tuple[float, int]] = []
        for d_km, idx in nearest_k(src_lat, src_lon):
            w0 = d_km * 1.35
            if w0 < dist[idx]:
                dist[idx] = w0
                heapq.heappush(pq, (w0, idx))
        while pq:
            d, cur = heapq.heappop(pq)
            if d > dist[cur]:
                continue
            for nxt, ei, w in adj[cur]:
                nd = d + w
                if nd < dist[nxt]:
                    dist[nxt] = nd
                    prev_n[nxt] = cur
                    prev_e[nxt] = ei
                    heapq.heappush(pq, (nd, nxt))

        best_end = -1
        best_total = 1e18
        for d_km, idx in nearest_k(dst_lat, dst_lon):
            tot = dist[idx] + d_km * 1.35
            if tot < best_total:
                best_total = tot
                best_end = idx
        direct_km = haversine_km(src_lat, src_lon, dst_lat, dst_lon)
        assert best_end >= 0
        # Enforce globe.js FiberRouter fallback guard (never drop back to direct chord!)
        assert best_total <= max(4500.0, direct_km * 3.2), (
            f"Route cost {best_total:.0f} exceeds globe.js 3.2x guard (direct={direct_km:.0f})"
        )

        edge_seq: list[int] = []
        cur = best_end
        while prev_e[cur] != -1:
            edge_seq.append(prev_e[cur])
            cur = prev_n[cur]
        edge_seq.reverse()
        sub_km = sum(edges[ei][4] for ei in edge_seq if edges[ei][2] == EDGE_UNDERSEA)
        land_km = sum(edges[ei][4] for ei in edge_seq if edges[ei][2] == EDGE_OVERLAND)
        cables: list[str] = []
        for ei in edge_seq:
            if edges[ei][2] == EDGE_UNDERSEA:
                cname = edges[ei][3]
                if cname and cname not in cables:
                    cables.append(cname)
        return len(edge_seq), sub_km, land_km, cables

    test_routes = [
        ("Medellin, CO -> Amsterdam, NL", (6.24, -75.58), (52.37, 4.90), True),
        ("Medellin, CO -> Chicago, IL", (6.24, -75.58), (41.88, -87.63), True),
        ("Medellin, CO -> Tukwila, WA", (6.24, -75.58), (47.47, -122.26), True),
        ("Medellin, CO -> Saint John, NB", (6.24, -75.58), (45.27, -66.06), True),
        ("Medellin, CO -> Rancho Cucamonga, CA", (6.24, -75.58), (34.11, -117.59), True),
        ("Medellin, CO -> McAllen, TX", (6.24, -75.58), (26.20, -98.23), True),
        ("New York, NY -> Tokyo, JP", (40.71, -74.01), (35.68, 139.77), True),
        ("London, GB -> Sydney, AU", (51.51, -0.13), (-33.87, 151.21), True),
        ("New York, NY -> London, GB", (40.71, -74.01), (51.51, -0.13), True),
        ("Frankfurt, DE -> Singapore, SG", (50.11, 8.68), (1.35, 103.82), True),
        ("Sao Paulo, BR -> Lisbon, PT", (-23.55, -46.63), (38.72, -9.14), True),
        ("Cape Town, ZA -> London, GB", (-33.92, 18.42), (51.51, -0.13), True),
        ("Johannesburg, ZA -> Perth, AU", (-26.20, 28.05), (-31.95, 115.86), True),
        ("Los Angeles, CA -> Sydney, AU", (34.05, -118.24), (-33.87, 151.21), True),
        ("Tokyo, JP -> Auckland, NZ", (35.68, 139.77), (-36.85, 174.76), True),
        ("Santiago, CL -> Auckland, NZ", (-33.45, -70.67), (-36.85, 174.76), True),
    ]
    print("\nGlobal Fiber Route Verification:")
    print(f"{'Route':<38} {'Hops':>4} {'Subsea km':>10} {'Land km':>9}  Corridors")
    print("-" * 108)
    for label, src, dst, require_subsea in test_routes:
        hops, sub_km, land_km, cables = route_pair(src[0], src[1], dst[0], dst[1])
        if require_subsea:
            assert sub_km > 0 and len(cables) >= 1, f"Expected subsea corridors on {label}"
        cstr = ", ".join(cables[:3]) + (f" (+{len(cables)-3})" if len(cables) > 3 else "")
        print(f"{label:<38} {hops:>4} {sub_km:>10} {land_km:>9}  {cstr or '(Overland)'}")


def main() -> int:
    land_mask = LandMask(LAND_BIN)
    ocean_router = OceanRouter(land_mask)
    builder = FiberGraphBuilder(land_mask, ocean_router)
    builder.build_submarine_network()
    existing_pairs = builder.build_terrestrial_network()
    builder.build_regional_overland_mesh(existing_pairs)
    builder.stitch_landings_and_pops(existing_pairs)
    builder.prune_unused_nodes()
    builder.write_binary(OUT_BIN)
    decode_and_verify(OUT_BIN, land_mask, ocean_router)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
