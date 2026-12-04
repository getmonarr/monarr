#!/usr/bin/env python3
"""
Build the offline global undersea + overland fiber-optic topology asset:
  crates/monarr-web/src/ui/world_fiber.bin (MWFB v1)

Sources:
  - TeleGeography Submarine Cable Map API v3 (CC BY-NC-SA 3.0)
  - OpenFiberMap / OFDS public terrestrial fiber GeoJSON (CC-BY-4.0)
  - Internet Topology Zoo GraphML archive
  - Curated continental terrestrial backbone corridors + MWLD land-mask validation
"""

from __future__ import annotations

import heapq
import io
import json
import math
import struct
import sys
import tarfile
import urllib.request
import xml.etree.ElementTree as ET
from collections import defaultdict, deque
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
LAND_BIN = ROOT / "crates/monarr-web/src/ui/world_land.bin"
OUT_BIN = ROOT / "crates/monarr-web/src/ui/world_fiber.bin"

TELEGEO_CABLES_URL = "https://www.submarinecablemap.com/api/v3/cable/cable-geo.json"
TELEGEO_LANDINGS_URL = "https://www.submarinecablemap.com/api/v3/landing-point/landing-point-geo.json"
OPENFIBERMAP_URLS = [
    "https://raw.githubusercontent.com/jastman/OpenFiberMap/main/public/data/spans-global.geojson",
    "https://raw.githubusercontent.com/jastman/OpenFiberMap/main/public/data/fiber-americas.geojson",
    "https://raw.githubusercontent.com/jastman/OpenFiberMap/main/public/data/fiber-africa.geojson",
]
TOPOLOGY_ZOO_TAR_URL = "https://raw.githubusercontent.com/mroughan/InternetTopologyZoo/main/graphml.tar.gz"

NODE_LANDING = 0
NODE_BRANCH = 1
NODE_POP = 2

EDGE_UNDERSEA = 0
EDGE_OVERLAND = 1

EARTH_R_KM = 6371.0


def fetch_bytes(url: str, timeout: int = 30) -> bytes:
    req = urllib.request.Request(url, headers={"User-Agent": "Monarr-FiberAtlasBuilder/1.0"})
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        return resp.read()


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
    return ((lon + 180.0) % 360.0) - 180.0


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


def great_circle_samples(lat1: float, lon1: float, lat2: float, lon2: float, n: int = 9) -> list[tuple[float, float]]:
    v1 = latlon_to_vec(lat1, lon1)
    v2 = latlon_to_vec(lat2, lon2)
    dot = max(-1.0, min(1.0, v1[0] * v2[0] + v1[1] * v2[1] + v1[2] * v2[2]))
    theta = math.acos(dot)
    if theta < 1e-6:
        return [(lat1, lon1), (lat2, lon2)]
    sin_t = math.sin(theta)
    out = []
    for i in range(n):
        t = i / (n - 1)
        w1 = math.sin((1.0 - t) * theta) / sin_t
        w2 = math.sin(t * theta) / sin_t
        x = v1[0] * w1 + v2[0] * w2
        y = v1[1] * w1 + v2[1] * w2
        z = v1[2] * w1 + v2[2] * w2
        out.append(vec_to_latlon(x, y, z))
    return out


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
                lon < (xj - xi) * (lat - yi) / ((yj - yi) if abs(yj - yi) > 1e-12 else 1e-12) + xi
            ):
                inside = not inside
            j = i
        return inside

    @staticmethod
    def _point_seg_dist_deg(lat: float, lon: float, a: tuple[float, float], b: tuple[float, float]) -> float:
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

    def is_on_or_near_land(self, lat: float, lon: float, tol_deg: float = 0.75) -> bool:
        lon = wrap_lon(lon)
        cell = (math.floor(lat), math.floor(lon))
        cand_rings = set()
        for di in (-1, 0, 1):
            for dj in (-1, 0, 1):
                for ridx in self.grid.get((cell[0] + di, cell[1] + dj), ()):
                    cand_rings.add(ridx)
        for ridx in cand_rings:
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

    def is_overland_path(self, lat1: float, lon1: float, lat2: float, lon2: float, max_km: float = 1800.0) -> bool:
        # No overland road/fiber corridor crosses the Darien Gap between Panama and Colombia.
        if (
            (lat1 > 4.0 and lat2 > 4.0 and lat1 < 12.0 and lat2 < 12.0)
            and ((lon1 <= -77.5 and lon2 > -77.5) or (lon2 <= -77.5 and lon1 > -77.5))
        ):
            return False
        d_km = haversine_km(lat1, lon1, lat2, lon2)
        if d_km > max_km:
            return False
        if d_km <= 160.0:
            return self.is_on_or_near_land(lat1, lon1, 0.85) and self.is_on_or_near_land(lat2, lon2, 0.85)
        samples = great_circle_samples(lat1, lon1, lat2, lon2, n=9)
        for slat, slon in samples:
            if not self.is_on_or_near_land(slat, slon, 0.75):
                return False
        return True


def douglas_peucker_unwrapped(pts: list[tuple[float, float]], tol_deg: float) -> list[tuple[float, float]]:
    """Simplify a polyline (lat, lon) while keeping endpoints fixed and avoiding antimeridian jumps."""
    if len(pts) <= 2:
        return list(pts)

    # Unwrap longitudes continuously relative to first vertex
    unwrapped: list[tuple[float, float]] = [pts[0]]
    prev_lon = pts[0][1]
    for lat, lon in pts[1:]:
        dl = ((lon - prev_lon + 540.0) % 360.0) - 180.0
        cur_lon = prev_lon + dl
        unwrapped.append((lat, cur_lon))
        prev_lon = cur_lon

    def perp_dist(p: tuple[float, float], a: tuple[float, float], b: tuple[float, float]) -> float:
        ax, ay = a[1], a[0]
        bx, by = b[1], b[0]
        px, py = p[1], p[0]
        dx = bx - ax
        dy = by - ay
        l2 = dx * dx + dy * dy
        if l2 < 1e-12:
            return math.hypot(px - ax, py - ay)
        t = max(0.0, min(1.0, ((px - ax) * dx + (py - ay) * dy) / l2))
        return math.hypot(px - (ax + t * dx), py - (ay + t * dy))

    keep = [False] * len(unwrapped)
    keep[0] = True
    keep[-1] = True
    stack = [(0, len(unwrapped) - 1)]
    while stack:
        s, e = stack.pop()
        if e - s <= 1:
            continue
        best_i = -1
        best_d = -1.0
        for i in range(s + 1, e):
            d = perp_dist(unwrapped[i], unwrapped[s], unwrapped[e])
            if d > best_d:
                best_d = d
                best_i = i
        if best_d > tol_deg and best_i != -1:
            keep[best_i] = True
            stack.append((s, best_i))
            stack.append((best_i, e))

    return [(pts[i][0], wrap_lon(pts[i][1])) for i in range(len(pts)) if keep[i]]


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


# Curated major global terrestrial IXP / metro hubs: (name, lat, lon)
CURATED_POPS: list[tuple[str, float, float]] = [
    # North America
    ("New York, NY", 40.71, -74.01),
    ("Newark, NJ", 40.74, -74.17),
    ("Ashburn, VA", 39.04, -77.49),
    ("Boston, MA", 42.36, -71.06),
    ("Philadelphia, PA", 39.95, -75.17),
    ("Atlanta, GA", 33.75, -84.39),
    ("Charlotte, NC", 35.23, -80.84),
    ("Miami, FL", 25.76, -80.19),
    ("Jacksonville, FL", 30.33, -81.66),
    ("Tampa, FL", 27.95, -82.46),
    ("New Orleans, LA", 29.95, -90.07),
    ("Houston, TX", 29.76, -95.37),
    ("Dallas, TX", 32.78, -96.80),
    ("Austin, TX", 30.27, -97.74),
    ("San Antonio, TX", 29.42, -98.49),
    ("McAllen, TX", 26.20, -98.23),
    ("El Paso, TX", 31.76, -106.49),
    ("Chicago, IL", 41.88, -87.63),
    ("Detroit, MI", 42.33, -83.05),
    ("Minneapolis, MN", 44.98, -93.27),
    ("Kansas City, MO", 39.10, -94.58),
    ("St. Louis, MO", 38.63, -90.20),
    ("Denver, CO", 39.74, -104.99),
    ("Salt Lake City, UT", 40.76, -111.89),
    ("Phoenix, AZ", 33.45, -112.07),
    ("Los Angeles, CA", 34.05, -118.24),
    ("Rancho Cucamonga, CA", 34.11, -117.59),
    ("San Diego, CA", 32.72, -117.16),
    ("San Jose, CA", 37.34, -121.89),
    ("San Francisco, CA", 37.77, -122.42),
    ("Portland, OR", 45.52, -122.68),
    ("Seattle, WA", 47.61, -122.33),
    ("Tukwila, WA", 47.47, -122.26),
    ("Vancouver, BC", 49.28, -123.12),
    ("Calgary, AB", 51.04, -114.07),
    ("Winnipeg, MB", 49.90, -97.14),
    ("Toronto, ON", 43.65, -79.38),
    ("Ottawa, ON", 45.42, -75.70),
    ("Montreal, QC", 45.50, -73.57),
    ("Quebec City, QC", 46.81, -71.21),
    ("Saint John, NB", 45.27, -66.06),
    ("Halifax, NS", 44.65, -63.58),
    # Mexico & Central America
    ("Monterrey, MX", 25.69, -100.32),
    ("Guadalajara, MX", 20.66, -103.35),
    ("Mexico City, MX", 19.43, -99.13),
    ("Veracruz, MX", 19.17, -96.13),
    ("Cancun, MX", 21.16, -86.85),
    ("Guatemala City, GT", 14.63, -90.51),
    ("San Jose, CR", 9.93, -84.09),
    ("Panama City, PA", 8.98, -79.52),
    # South America
    ("Cartagena, CO", 10.39, -75.48),
    ("Barranquilla, CO", 10.96, -74.78),
    ("Medellin, CO", 6.24, -75.58),
    ("Bogota, CO", 4.71, -74.07),
    ("Cali, CO", 3.45, -76.53),
    ("Caracas, VE", 10.48, -66.90),
    ("Quito, EC", -0.18, -78.47),
    ("Guayaquil, EC", -2.19, -79.89),
    ("Lima, PE", -12.05, -77.04),
    ("La Paz, BO", -16.50, -68.15),
    ("Santiago, CL", -33.45, -70.67),
    ("Mendoza, AR", -32.89, -68.85),
    ("Cordoba, AR", -31.42, -64.18),
    ("Buenos Aires, AR", -34.60, -58.38),
    ("Montevideo, UY", -34.90, -56.16),
    ("Asuncion, PY", -25.26, -57.58),
    ("Fortaleza, BR", -3.73, -38.52),
    ("Recife, BR", -8.05, -34.88),
    ("Salvador, BR", -12.97, -38.50),
    ("Brasilia, BR", -15.79, -47.88),
    ("Belo Horizonte, BR", -19.92, -43.94),
    ("Rio de Janeiro, BR", -22.91, -43.17),
    ("Sao Paulo, BR", -23.55, -46.63),
    ("Curitiba, BR", -25.43, -49.27),
    ("Porto Alegre, BR", -30.03, -51.23),
    # Europe
    ("London, GB", 51.51, -0.13),
    ("Manchester, GB", 53.48, -2.24),
    ("Edinburgh, GB", 55.95, -3.19),
    ("Dublin, IE", 53.35, -6.26),
    ("Amsterdam, NL", 52.37, 4.90),
    ("Brussels, BE", 50.85, 4.35),
    ("Paris, FR", 48.86, 2.35),
    ("Lyon, FR", 45.76, 4.84),
    ("Marseille, FR", 43.30, 5.37),
    ("Bordeaux, FR", 44.84, -0.58),
    ("Madrid, ES", 40.42, -3.70),
    ("Barcelona, ES", 41.39, 2.17),
    ("Bilbao, ES", 43.26, -2.93),
    ("Lisbon, PT", 38.72, -9.14),
    ("Frankfurt, DE", 50.11, 8.68),
    ("Munich, DE", 48.14, 11.58),
    ("Berlin, DE", 52.52, 13.40),
    ("Hamburg, DE", 53.55, 9.99),
    ("Zurich, CH", 47.37, 8.54),
    ("Geneva, CH", 46.20, 6.14),
    ("Milan, IT", 45.46, 9.19),
    ("Rome, IT", 41.90, 12.50),
    ("Palermo, IT", 38.12, 13.36),
    ("Copenhagen, DK", 55.68, 12.57),
    ("Oslo, NO", 59.91, 10.75),
    ("Stockholm, SE", 59.33, 18.07),
    ("Helsinki, FI", 60.17, 24.94),
    ("Tallinn, EE", 59.44, 24.75),
    ("Riga, LV", 56.95, 24.11),
    ("Vilnius, LT", 54.69, 25.28),
    ("Warsaw, PL", 52.23, 21.01),
    ("Prague, CZ", 50.08, 14.44),
    ("Vienna, AT", 48.21, 16.37),
    ("Budapest, HU", 47.50, 19.04),
    ("Bucharest, RO", 44.43, 26.10),
    ("Sofia, BG", 42.70, 23.32),
    ("Athens, GR", 37.98, 23.73),
    ("Istanbul, TR", 41.01, 28.98),
    ("Ankara, TR", 39.93, 32.86),
    ("Kyiv, UA", 50.45, 30.52),
    ("Moscow, RU", 55.76, 37.62),
    ("St. Petersburg, RU", 59.93, 30.36),
    # Eurasia / Middle East
    ("Yekaterinburg, RU", 56.84, 60.60),
    ("Novosibirsk, RU", 55.01, 82.93),
    ("Irkutsk, RU", 52.29, 104.30),
    ("Khabarovsk, RU", 48.48, 135.07),
    ("Vladivostok, RU", 43.12, 131.89),
    ("Almaty, KZ", 43.24, 76.89),
    ("Astana, KZ", 51.17, 71.47),
    ("Tashkent, UZ", 41.30, 69.24),
    ("Baku, AZ", 40.41, 49.87),
    ("Tbilisi, GE", 41.72, 44.83),
    ("Beirut, LB", 33.89, 35.50),
    ("Tel Aviv, IL", 32.09, 34.78),
    ("Amman, JO", 31.95, 35.93),
    ("Riyadh, SA", 24.71, 46.68),
    ("Jeddah, SA", 21.49, 39.19),
    ("Dubai, AE", 25.20, 55.27),
    ("Fujairah, AE", 25.13, 56.33),
    ("Doha, QA", 25.29, 51.53),
    ("Muscat, OM", 23.59, 58.38),
    # Africa
    ("Cairo, EG", 30.04, 31.24),
    ("Alexandria, EG", 31.20, 29.92),
    ("Suez, EG", 29.97, 32.55),
    ("Casablanca, MA", 33.57, -7.59),
    ("Algiers, DZ", 36.75, 3.06),
    ("Tunis, TN", 36.81, 10.18),
    ("Dakar, SN", 14.72, -17.47),
    ("Abidjan, CI", 5.36, -4.01),
    ("Accra, GH", 5.60, -0.19),
    ("Lagos, NG", 6.52, 3.38),
    ("Abuja, NG", 9.07, 7.40),
    ("Douala, CM", 4.05, 9.77),
    ("Luanda, AO", -8.84, 13.23),
    ("Cape Town, ZA", -33.92, 18.42),
    ("Johannesburg, ZA", -26.20, 28.05),
    ("Durban, ZA", -29.86, 31.02),
    ("Maputo, MZ", -25.97, 32.57),
    ("Harare, ZW", -17.83, 31.05),
    ("Lusaka, ZM", -15.39, 28.32),
    ("Dar es Salaam, TZ", -6.79, 39.21),
    ("Mombasa, KE", -4.04, 39.67),
    ("Nairobi, KE", -1.29, 36.82),
    ("Kampala, UG", 0.35, 32.58),
    ("Addis Ababa, ET", 9.03, 38.74),
    ("Djibouti, DJ", 11.59, 43.15),
    ("Khartoum, SD", 15.50, 32.56),
    # South, East & SE Asia
    ("Karachi, PK", 24.86, 67.00),
    ("Lahore, PK", 31.52, 74.36),
    ("Mumbai, IN", 19.08, 72.88),
    ("New Delhi, IN", 28.61, 77.21),
    ("Hyderabad, IN", 17.39, 78.49),
    ("Bengaluru, IN", 12.97, 77.59),
    ("Chennai, IN", 13.08, 80.27),
    ("Kolkata, IN", 22.57, 88.36),
    ("Dhaka, BD", 23.81, 90.41),
    ("Yangon, MM", 16.84, 96.17),
    ("Bangkok, TH", 13.76, 100.50),
    ("Kuala Lumpur, MY", 3.14, 101.69),
    ("Singapore, SG", 1.35, 103.82),
    ("Jakarta, ID", -6.21, 106.85),
    ("Surabaya, ID", -7.25, 112.75),
    ("Ho Chi Minh City, VN", 10.82, 106.63),
    ("Hanoi, VN", 21.03, 105.85),
    ("Manila, PH", 14.60, 120.98),
    ("Hong Kong, HK", 22.32, 114.17),
    ("Guangzhou, CN", 23.13, 113.26),
    ("Taipei, TW", 25.03, 121.57),
    ("Shanghai, CN", 31.23, 121.47),
    ("Wuhan, CN", 30.59, 114.31),
    ("Chengdu, CN", 30.57, 104.07),
    ("Xi'an, CN", 34.34, 108.94),
    ("Beijing, CN", 39.90, 116.41),
    ("Shenyang, CN", 41.80, 123.43),
    ("Urumqi, CN", 43.83, 87.62),
    ("Seoul, KR", 37.57, 126.98),
    ("Busan, KR", 35.18, 129.08),
    ("Tokyo, JP", 35.68, 139.77),
    ("Osaka, JP", 34.69, 135.50),
    ("Fukuoka, JP", 33.59, 130.40),
    ("Sapporo, JP", 43.06, 141.35),
    # Oceania
    ("Perth, AU", -31.95, 115.86),
    ("Adelaide, AU", -34.93, 138.60),
    ("Melbourne, AU", -37.81, 144.96),
    ("Sydney, AU", -33.87, 151.21),
    ("Brisbane, AU", -27.47, 153.03),
    ("Darwin, AU", -12.46, 130.84),
    ("Auckland, NZ", -36.85, 174.76),
    ("Wellington, NZ", -41.29, 174.78),
]

# Curated terrestrial trunk corridors: (city_a, city_b, optional_waypoints_latlon)
CURATED_TRUNKS: list[tuple[str, str, list[tuple[float, float]]]] = [
    # US / Canada
    ("New York, NY", "Newark, NJ", []),
    ("Newark, NJ", "Philadelphia, PA", []),
    ("Philadelphia, PA", "Ashburn, VA", []),
    ("New York, NY", "Boston, MA", []),
    ("Boston, MA", "Saint John, NB", []),
    ("Saint John, NB", "Halifax, NS", []),
    ("Boston, MA", "Montreal, QC", []),
    ("New York, NY", "Montreal, QC", []),
    ("Montreal, QC", "Quebec City, QC", []),
    ("Montreal, QC", "Ottawa, ON", []),
    ("Ottawa, ON", "Toronto, ON", []),
    ("Toronto, ON", "Detroit, MI", []),
    ("New York, NY", "Toronto, ON", []),
    ("Ashburn, VA", "Charlotte, NC", []),
    ("Charlotte, NC", "Atlanta, GA", []),
    ("Atlanta, GA", "Jacksonville, FL", []),
    ("Jacksonville, FL", "Tampa, FL", []),
    ("Jacksonville, FL", "Miami, FL", []),
    ("Tampa, FL", "Miami, FL", []),
    ("Atlanta, GA", "New Orleans, LA", []),
    ("New Orleans, LA", "Houston, TX", []),
    ("Atlanta, GA", "Dallas, TX", []),
    ("Chicago, IL", "Detroit, MI", []),
    ("Chicago, IL", "Toronto, ON", []),
    ("Chicago, IL", "Ashburn, VA", []),
    ("Chicago, IL", "St. Louis, MO", []),
    ("St. Louis, MO", "Kansas City, MO", []),
    ("St. Louis, MO", "Atlanta, GA", []),
    ("St. Louis, MO", "Dallas, TX", []),
    ("Dallas, TX", "Austin, TX", []),
    ("Austin, TX", "San Antonio, TX", []),
    ("Austin, TX", "Houston, TX", []),
    ("Houston, TX", "Dallas, TX", []),
    ("San Antonio, TX", "McAllen, TX", []),
    ("Houston, TX", "McAllen, TX", []),
    ("San Antonio, TX", "El Paso, TX", []),
    ("Dallas, TX", "El Paso, TX", []),
    ("El Paso, TX", "Phoenix, AZ", []),
    ("Phoenix, AZ", "San Diego, CA", []),
    ("Phoenix, AZ", "Los Angeles, CA", []),
    ("Los Angeles, CA", "Rancho Cucamonga, CA", []),
    ("Rancho Cucamonga, CA", "Phoenix, AZ", []),
    ("Los Angeles, CA", "San Diego, CA", []),
    ("Los Angeles, CA", "San Jose, CA", []),
    ("San Jose, CA", "San Francisco, CA", []),
    ("San Francisco, CA", "Salt Lake City, UT", []),
    ("San Jose, CA", "Portland, OR", []),
    ("Portland, OR", "Tukwila, WA", []),
    ("Tukwila, WA", "Seattle, WA", []),
    ("Seattle, WA", "Vancouver, BC", []),
    ("Chicago, IL", "Minneapolis, MN", []),
    ("Kansas City, MO", "Denver, CO", []),
    ("Denver, CO", "Salt Lake City, UT", []),
    ("Salt Lake City, UT", "Tukwila, WA", []),
    ("Minneapolis, MN", "Winnipeg, MB", []),
    ("Winnipeg, MB", "Toronto, ON", [(48.38, -89.25)]),
    ("Winnipeg, MB", "Calgary, AB", []),
    ("Calgary, AB", "Vancouver, BC", []),
    # Mexico & Central America (following land isthmus)
    ("McAllen, TX", "Monterrey, MX", []),
    ("El Paso, TX", "Monterrey, MX", [(28.63, -106.09)]),
    ("Monterrey, MX", "Mexico City, MX", []),
    ("Monterrey, MX", "Guadalajara, MX", []),
    ("Guadalajara, MX", "Mexico City, MX", []),
    ("Mexico City, MX", "Veracruz, MX", []),
    ("Veracruz, MX", "Cancun, MX", [(18.50, -90.50)]),
    ("Veracruz, MX", "Guatemala City, GT", [(16.75, -93.12)]),
    ("Guatemala City, GT", "San Jose, CR", [(13.70, -89.21), (12.11, -86.24)]),
    ("San Jose, CR", "Panama City, PA", [(8.55, -82.43)]),
    # South America (no overland link across the Darien Gap; Colombia <-> North America uses subsea cables)
    ("Cartagena, CO", "Barranquilla, CO", []),
    ("Barranquilla, CO", "Medellin, CO", []),
    ("Cartagena, CO", "Medellin, CO", []),
    ("Medellin, CO", "Bogota, CO", []),
    ("Medellin, CO", "Cali, CO", []),
    ("Bogota, CO", "Cali, CO", []),
    ("Bogota, CO", "Caracas, VE", [(7.89, -72.50)]),
    ("Cali, CO", "Quito, EC", []),
    ("Quito, EC", "Guayaquil, EC", []),
    ("Guayaquil, EC", "Lima, PE", [(-5.19, -80.63), (-8.11, -79.03)]),
    ("Lima, PE", "La Paz, BO", [(-16.40, -71.54)]),
    ("Lima, PE", "Santiago, CL", [(-18.48, -70.31), (-23.65, -70.40)]),
    ("La Paz, BO", "Santiago, CL", [(-23.65, -70.40)]),
    ("Santiago, CL", "Mendoza, AR", []),
    ("Mendoza, AR", "Cordoba, AR", []),
    ("Cordoba, AR", "Buenos Aires, AR", []),
    ("Buenos Aires, AR", "Montevideo, UY", []),
    ("Cordoba, AR", "Asuncion, PY", []),
    ("Asuncion, PY", "Sao Paulo, BR", []),
    ("Buenos Aires, AR", "Porto Alegre, BR", []),
    ("Porto Alegre, BR", "Curitiba, BR", []),
    ("Curitiba, BR", "Sao Paulo, BR", []),
    ("Sao Paulo, BR", "Rio de Janeiro, BR", []),
    ("Sao Paulo, BR", "Belo Horizonte, BR", []),
    ("Belo Horizonte, BR", "Brasilia, BR", []),
    ("Rio de Janeiro, BR", "Salvador, BR", []),
    ("Brasilia, BR", "Salvador, BR", []),
    ("Salvador, BR", "Recife, BR", []),
    ("Recife, BR", "Fortaleza, BR", []),
    ("Brasilia, BR", "Fortaleza, BR", []),
    # Europe
    ("London, GB", "Manchester, GB", []),
    ("Manchester, GB", "Edinburgh, GB", []),
    ("London, GB", "Paris, FR", [(51.05, 1.45)]),
    ("London, GB", "Amsterdam, NL", [(52.05, 2.50)]),
    ("London, GB", "Brussels, BE", [(51.10, 1.80)]),
    ("Amsterdam, NL", "Brussels, BE", []),
    ("Brussels, BE", "Paris, FR", []),
    ("Amsterdam, NL", "Frankfurt, DE", []),
    ("Amsterdam, NL", "Hamburg, DE", []),
    ("Brussels, BE", "Frankfurt, DE", []),
    ("Paris, FR", "Frankfurt, DE", []),
    ("Paris, FR", "Lyon, FR", []),
    ("Lyon, FR", "Marseille, FR", []),
    ("Lyon, FR", "Geneva, CH", []),
    ("Paris, FR", "Bordeaux, FR", []),
    ("Bordeaux, FR", "Bilbao, ES", []),
    ("Bilbao, ES", "Madrid, ES", []),
    ("Marseille, FR", "Barcelona, ES", []),
    ("Madrid, ES", "Barcelona, ES", []),
    ("Madrid, ES", "Lisbon, PT", []),
    ("Geneva, CH", "Zurich, CH", []),
    ("Frankfurt, DE", "Zurich, CH", []),
    ("Zurich, CH", "Milan, IT", []),
    ("Lyon, FR", "Milan, IT", []),
    ("Marseille, FR", "Milan, IT", []),
    ("Milan, IT", "Rome, IT", []),
    ("Rome, IT", "Palermo, IT", [(38.20, 15.65)]),
    ("Frankfurt, DE", "Munich, DE", []),
    ("Frankfurt, DE", "Berlin, DE", []),
    ("Hamburg, DE", "Berlin, DE", []),
    ("Hamburg, DE", "Copenhagen, DK", []),
    ("Copenhagen, DK", "Oslo, NO", []),
    ("Copenhagen, DK", "Stockholm, SE", []),
    ("Oslo, NO", "Stockholm, SE", []),
    ("Stockholm, SE", "Helsinki, FI", [(60.15, 21.50)]),
    ("Helsinki, FI", "Tallinn, EE", []),
    ("Tallinn, EE", "Riga, LV", []),
    ("Riga, LV", "Vilnius, LT", []),
    ("Vilnius, LT", "Warsaw, PL", []),
    ("Berlin, DE", "Warsaw, PL", []),
    ("Berlin, DE", "Prague, CZ", []),
    ("Munich, DE", "Vienna, AT", []),
    ("Prague, CZ", "Vienna, AT", []),
    ("Prague, CZ", "Warsaw, PL", []),
    ("Vienna, AT", "Budapest, HU", []),
    ("Vienna, AT", "Milan, IT", []),
    ("Budapest, HU", "Bucharest, RO", []),
    ("Bucharest, RO", "Sofia, BG", []),
    ("Sofia, BG", "Athens, GR", []),
    ("Sofia, BG", "Istanbul, TR", []),
    ("Warsaw, PL", "Kyiv, UA", []),
    ("Bucharest, RO", "Kyiv, UA", []),
    ("Kyiv, UA", "Moscow, RU", []),
    ("Helsinki, FI", "St. Petersburg, RU", []),
    ("St. Petersburg, RU", "Moscow, RU", []),
    # Eurasia / Middle East
    ("Istanbul, TR", "Ankara, TR", []),
    ("Ankara, TR", "Tbilisi, GE", [(40.99, 39.72)]),
    ("Tbilisi, GE", "Baku, AZ", []),
    ("Moscow, RU", "Baku, AZ", [(47.23, 39.70), (43.00, 47.45)]),
    ("Moscow, RU", "Yekaterinburg, RU", [(55.79, 49.12)]),
    ("Yekaterinburg, RU", "Astana, KZ", []),
    ("Yekaterinburg, RU", "Novosibirsk, RU", []),
    ("Astana, KZ", "Almaty, KZ", []),
    ("Almaty, KZ", "Tashkent, UZ", []),
    ("Novosibirsk, RU", "Irkutsk, RU", []),
    ("Irkutsk, RU", "Beijing, CN", [(47.92, 106.91)]),
    ("Irkutsk, RU", "Khabarovsk, RU", [(52.05, 113.47)]),
    ("Khabarovsk, RU", "Vladivostok, RU", []),
    ("Ankara, TR", "Amman, JO", [(36.89, 36.17)]),
    ("Beirut, LB", "Amman, JO", []),
    ("Tel Aviv, IL", "Amman, JO", []),
    ("Tel Aviv, IL", "Cairo, EG", [(31.13, 33.80)]),
    ("Amman, JO", "Riyadh, SA", []),
    ("Riyadh, SA", "Jeddah, SA", []),
    ("Riyadh, SA", "Doha, QA", []),
    ("Doha, QA", "Dubai, AE", [(24.15, 51.60), (24.47, 54.37)]),
    ("Dubai, AE", "Fujairah, AE", []),
    ("Dubai, AE", "Muscat, OM", []),
    ("Cairo, EG", "Alexandria, EG", []),
    ("Cairo, EG", "Suez, EG", []),
    # Africa
    ("Cairo, EG", "Khartoum, SD", [(24.09, 32.90)]),
    ("Khartoum, SD", "Addis Ababa, ET", []),
    ("Addis Ababa, ET", "Djibouti, DJ", []),
    ("Addis Ababa, ET", "Nairobi, KE", []),
    ("Nairobi, KE", "Kampala, UG", []),
    ("Nairobi, KE", "Mombasa, KE", []),
    ("Mombasa, KE", "Dar es Salaam, TZ", []),
    ("Dar es Salaam, TZ", "Lusaka, ZM", []),
    ("Lusaka, ZM", "Harare, ZW", []),
    ("Harare, ZW", "Johannesburg, ZA", []),
    ("Harare, ZW", "Maputo, MZ", []),
    ("Maputo, MZ", "Durban, ZA", []),
    ("Johannesburg, ZA", "Durban, ZA", []),
    ("Johannesburg, ZA", "Cape Town, ZA", []),
    ("Casablanca, MA", "Algiers, DZ", []),
    ("Algiers, DZ", "Tunis, TN", []),
    ("Dakar, SN", "Abidjan, CI", [(12.64, -8.00)]),
    ("Abidjan, CI", "Accra, GH", []),
    ("Accra, GH", "Lagos, NG", []),
    ("Lagos, NG", "Abuja, NG", []),
    ("Lagos, NG", "Douala, CM", []),
    ("Douala, CM", "Luanda, AO", [(-4.32, 15.31)]),
    # South / East / SE Asia
    ("Almaty, KZ", "Urumqi, CN", []),
    ("Urumqi, CN", "Xi'an, CN", [(36.06, 103.83)]),
    ("Karachi, PK", "Lahore, PK", [(27.71, 68.85)]),
    ("Lahore, PK", "New Delhi, IN", []),
    ("Karachi, PK", "Mumbai, IN", [(23.02, 72.57)]),
    ("Mumbai, IN", "New Delhi, IN", [(24.58, 73.71)]),
    ("Mumbai, IN", "Hyderabad, IN", []),
    ("Mumbai, IN", "Bengaluru, IN", []),
    ("Hyderabad, IN", "Bengaluru, IN", []),
    ("Bengaluru, IN", "Chennai, IN", []),
    ("Hyderabad, IN", "Chennai, IN", []),
    ("New Delhi, IN", "Kolkata, IN", [(26.85, 80.95)]),
    ("Chennai, IN", "Kolkata, IN", [(17.69, 83.22)]),
    ("Kolkata, IN", "Dhaka, BD", []),
    ("Dhaka, BD", "Yangon, MM", [(22.36, 91.78)]),
    ("Yangon, MM", "Bangkok, TH", []),
    ("Bangkok, TH", "Kuala Lumpur, MY", [(7.01, 100.47)]),
    ("Kuala Lumpur, MY", "Singapore, SG", []),
    ("Bangkok, TH", "Ho Chi Minh City, VN", []),
    ("Ho Chi Minh City, VN", "Hanoi, VN", [(16.05, 108.20)]),
    ("Hanoi, VN", "Guangzhou, CN", []),
    ("Guangzhou, CN", "Hong Kong, HK", []),
    ("Guangzhou, CN", "Wuhan, CN", []),
    ("Wuhan, CN", "Chengdu, CN", []),
    ("Chengdu, CN", "Xi'an, CN", []),
    ("Xi'an, CN", "Beijing, CN", []),
    ("Wuhan, CN", "Shanghai, CN", []),
    ("Shanghai, CN", "Beijing, CN", []),
    ("Beijing, CN", "Shenyang, CN", []),
    ("Shenyang, CN", "Seoul, KR", [(40.13, 124.39)]),
    ("Seoul, KR", "Busan, KR", []),
    ("Tokyo, JP", "Osaka, JP", []),
    ("Osaka, JP", "Fukuoka, JP", []),
    ("Tokyo, JP", "Sapporo, JP", [(38.27, 140.87)]),
    ("Jakarta, ID", "Surabaya, ID", []),
    # Oceania
    ("Perth, AU", "Adelaide, AU", [(-32.00, 128.00)]),
    ("Adelaide, AU", "Melbourne, AU", []),
    ("Melbourne, AU", "Sydney, AU", []),
    ("Sydney, AU", "Brisbane, AU", []),
    ("Brisbane, AU", "Darwin, AU", [(-19.26, 146.82), (-16.92, 138.00)]),
    ("Adelaide, AU", "Darwin, AU", [(-23.70, 133.88)]),
    ("Auckland, NZ", "Wellington, NZ", []),
]


class FiberGraphBuilder:
    def __init__(self, land_mask: LandMask) -> None:
        self.land = land_mask
        self.nodes: list[dict] = []  # {lat, lon, kind, name}
        self.cable_names: list[str] = [""]
        self.name_to_idx: dict[str, int] = {"": 0}
        self.edges: list[dict] = []  # {u, v, kind, name_idx, dist_km, inter}
        self.pop_by_name: dict[str, int] = {}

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

    def find_nearest_node(self, lat: float, lon: float, max_km: float, kind_filter: set[int] | None = None) -> int | None:
        best_idx = None
        best_d = max_km
        for idx, n in enumerate(self.nodes):
            if kind_filter is not None and n["kind"] not in kind_filter:
                continue
            if abs(n["lat"] - lat) > max_km / 90.0:
                continue
            d = haversine_km(lat, lon, n["lat"], n["lon"])
            if d < best_d:
                best_d = d
                best_idx = idx
        return best_idx

    def add_edge(self, u: int, v: int, kind: int, name: str, inter: list[tuple[float, float]]) -> None:
        if u == v:
            return
        nu = self.nodes[u]
        nv = self.nodes[v]
        full = [(nu["lat"], nu["lon"])] + inter + [(nv["lat"], nv["lon"])]
        d_km = max(1, min(65535, round(polyline_km(full))))
        n_idx = self.intern_name(name)
        self.edges.append({
            "u": u,
            "v": v,
            "kind": kind,
            "name_idx": n_idx,
            "dist_km": d_km,
            "inter": inter,
        })

    def load_submarine_cables(self) -> None:
        print("Fetching TeleGeography submarine cables & landing points...")
        cables_json = json.loads(fetch_bytes(TELEGEO_CABLES_URL).decode("utf-8"))
        landings_json = json.loads(fetch_bytes(TELEGEO_LANDINGS_URL).decode("utf-8"))

        # Cluster landing points within 28 km into landing_station nodes
        landing_nodes: list[int] = []
        for feat in landings_json.get("features", []):
            coords = feat.get("geometry", {}).get("coordinates", [])
            if len(coords) < 2:
                continue
            lon, lat = float(coords[0]), float(coords[1])
            raw_name = str(feat.get("properties", {}).get("name") or "")
            existing = self.find_nearest_node(lat, lon, 28.0, {NODE_LANDING})
            if existing is not None:
                if not self.nodes[existing]["name"] and raw_name:
                    self.nodes[existing]["name"] = concise_name(raw_name, 46)
                continue
            idx = self.add_node(lat, lon, NODE_LANDING, raw_name)
            landing_nodes.append(idx)

        print(f"Clustered {len(landings_json.get('features', []))} landing points into {len(landing_nodes)} landing stations.")

        raw_subsea_edges = 0
        branch_nodes = 0
        for feat in cables_json.get("features", []):
            props = feat.get("properties", {})
            cable_name = str(props.get("name") or props.get("id") or "Submarine Cable")
            geom = feat.get("geometry", {})
            if geom.get("type") != "MultiLineString":
                continue

            # Clean segments into [(lat, lon), ...]
            segs: list[list[tuple[float, float]]] = []
            for raw_line in geom.get("coordinates", []):
                cleaned: list[tuple[float, float]] = []
                for pt in raw_line:
                    if len(pt) < 2:
                        continue
                    lat, lon = float(pt[1]), wrap_lon(float(pt[0]))
                    if not cleaned or abs(cleaned[-1][0] - lat) > 1e-4 or abs(cleaned[-1][1] - lon) > 1e-4:
                        cleaned.append((lat, lon))
                if len(cleaned) >= 2:
                    segs.append(cleaned)
            if not segs:
                continue

            # Step A: Antimeridian stitching inside the same cable
            # Key: (seg_idx, end_pos: 0 or -1) -> node_idx
            bound_end: dict[tuple[int, int], int] = {}
            anti_cands = []
            for si, seg in enumerate(segs):
                for ep in (0, -1):
                    lat, lon = seg[ep]
                    if abs(lon) > 179.4:
                        anti_cands.append((si, ep, lat, lon))
            used_anti = set()
            for i in range(len(anti_cands)):
                if i in used_anti:
                    continue
                si1, ep1, lat1, lon1 = anti_cands[i]
                best_j = None
                best_dlat = 0.65
                for j in range(i + 1, len(anti_cands)):
                    if j in used_anti:
                        continue
                    si2, ep2, lat2, lon2 = anti_cands[j]
                    if lon1 * lon2 < 0 and abs(lat1 - lat2) < best_dlat:
                        best_dlat = abs(lat1 - lat2)
                        best_j = j
                if best_j is not None:
                    si2, ep2, lat2, lon2 = anti_cands[best_j]
                    used_anti.add(i)
                    used_anti.add(best_j)
                    bnode = self.add_node((lat1 + lat2) * 0.5, 180.0, NODE_BRANCH, "")
                    branch_nodes += 1
                    bound_end[(si1, ep1)] = bnode
                    bound_end[(si2, ep2)] = bnode

            # Step B: Branching-unit splitting for non-landing internal endpoints
            # Track splits to perform on interior vertices of segments: seg_idx -> list of (vert_idx, node_idx)
            pending_splits: dict[int, list[tuple[int, int]]] = defaultdict(list)
            for si, seg in enumerate(segs):
                for ep in (0, -1):
                    if (si, ep) in bound_end:
                        continue
                    lat, lon = seg[ep]
                    if self.find_nearest_node(lat, lon, 60.0, {NODE_LANDING}) is not None:
                        continue
                    # Search other segments of same cable for nearest vertex within 35 km
                    best_dist = 35.0
                    best_match = None  # (other_si, vert_idx)
                    for oj, oseg in enumerate(segs):
                        if oj == si:
                            continue
                        for vi, (olat, olon) in enumerate(oseg):
                            d = haversine_km(lat, lon, olat, olon)
                            if d < best_dist:
                                best_dist = d
                                best_match = (oj, vi)
                    if best_match is not None:
                        oj, vi = best_match
                        oseg = segs[oj]
                        if vi == 0 or vi == len(oseg) - 1:
                            o_ep = 0 if vi == 0 else -1
                            if (oj, o_ep) in bound_end:
                                bound_end[(si, ep)] = bound_end[(oj, o_ep)]
                            else:
                                bnode = self.add_node(oseg[vi][0], oseg[vi][1], NODE_BRANCH, "")
                                branch_nodes += 1
                                bound_end[(si, ep)] = bnode
                                bound_end[(oj, o_ep)] = bnode
                        else:
                            # Reuse existing split node if same vertex already split
                            existing_b = None
                            for sv, bn in pending_splits[oj]:
                                if sv == vi:
                                    existing_b = bn
                                    break
                            if existing_b is None:
                                existing_b = self.add_node(oseg[vi][0], oseg[vi][1], NODE_BRANCH, "")
                                branch_nodes += 1
                                pending_splits[oj].append((vi, existing_b))
                            bound_end[(si, ep)] = existing_b

            # Step C: Resolve all remaining endpoints to landing stations and split segments at branching units
            def resolve_endpoint(si: int, ep: int, pt: tuple[float, float]) -> int:
                if (si, ep) in bound_end:
                    return bound_end[(si, ep)]
                ln = self.find_nearest_node(pt[0], pt[1], 65.0, {NODE_LANDING})
                if ln is not None:
                    return ln
                return self.add_node(pt[0], pt[1], NODE_LANDING, "")

            for si, seg in enumerate(segs):
                u_start = resolve_endpoint(si, 0, seg[0])
                v_end = resolve_endpoint(si, -1, seg[-1])
                splits = sorted(set(pending_splits.get(si, [])), key=lambda x: x[0])
                cuts = [(0, u_start)] + splits + [(len(seg) - 1, v_end)]
                for ci in range(len(cuts) - 1):
                    idx0, u_node = cuts[ci]
                    idx1, v_node = cuts[ci + 1]
                    if idx1 <= idx0 or u_node == v_node:
                        continue
                    sub_pts = seg[idx0 : idx1 + 1]
                    simp = douglas_peucker_unwrapped(sub_pts, tol_deg=0.08)
                    inter = simp[1:-1] if len(simp) > 2 else []
                    self.add_edge(u_node, v_node, EDGE_UNDERSEA, cable_name, inter)
                    raw_subsea_edges += 1

        # Step D: Coastal landing interconnects (nearest 2 neighbors within 200 km overland)
        landing_indices = [i for i, n in enumerate(self.nodes) if n["kind"] == NODE_LANDING]
        seen_coastal = set()
        coastal_count = 0
        for u in landing_indices:
            nu = self.nodes[u]
            cands = []
            for v in landing_indices:
                if u == v:
                    continue
                nv = self.nodes[v]
                if abs(nu["lat"] - nv["lat"]) > 2.2:
                    continue
                d = haversine_km(nu["lat"], nu["lon"], nv["lat"], nv["lon"])
                if d <= 200.0 and self.land.is_overland_path(nu["lat"], nu["lon"], nv["lat"], nv["lon"]):
                    cands.append((d, v))
            cands.sort()
            for _, v in cands[:2]:
                pair = (min(u, v), max(u, v))
                if pair not in seen_coastal:
                    seen_coastal.add(pair)
                    self.add_edge(u, v, EDGE_OVERLAND, "Coastal Backhaul", [])
                    coastal_count += 1

        print(f"Added {raw_subsea_edges} submarine edges ({branch_nodes} branching units) + {coastal_count} coastal backhauls.")

    def load_curated_terrestrial(self) -> set[tuple[int, int]]:
        existing_pairs: set[tuple[int, int]] = set()
        for name, lat, lon in CURATED_POPS:
            idx = self.add_node(lat, lon, NODE_POP, name)
            self.pop_by_name[name] = idx

        added = 0
        for a, b, wps in CURATED_TRUNKS:
            u = self.pop_by_name[a]
            v = self.pop_by_name[b]
            pair = (min(u, v), max(u, v))
            if pair in existing_pairs:
                continue
            existing_pairs.add(pair)
            self.add_edge(u, v, EDGE_OVERLAND, "Terrestrial Backbone", list(wps))
            added += 1
        print(f"Added {len(CURATED_POPS)} curated PoPs and {added} curated terrestrial trunks.")
        return existing_pairs

    def load_openfibermap(self, existing_pairs: set[tuple[int, int]]) -> int:
        added = 0
        for url in OPENFIBERMAP_URLS:
            try:
                data = json.loads(fetch_bytes(url, timeout=20).decode("utf-8"))
            except Exception as exc:
                print(f"Warning: skipping OpenFiberMap source {url}: {exc}", file=sys.stderr)
                continue
            for feat in data.get("features", []):
                geom = feat.get("geometry") or {}
                gtype = geom.get("type")
                props = feat.get("properties") or {}
                if props.get("burial_type") == "subsea":
                    continue
                op = str(props.get("operator") or props.get("name") or "Terrestrial Fiber")
                lines = []
                if gtype == "LineString":
                    lines = [geom.get("coordinates", [])]
                elif gtype == "MultiLineString":
                    lines = geom.get("coordinates", [])
                for raw_line in lines:
                    pts = [(float(p[1]), wrap_lon(float(p[0]))) for p in raw_line if len(p) >= 2]
                    if len(pts) < 2:
                        continue
                    lat1, lon1 = pts[0]
                    lat2, lon2 = pts[-1]
                    if haversine_km(lat1, lon1, lat2, lon2) < 25.0:
                        continue
                    if not self.land.is_overland_path(lat1, lon1, lat2, lon2, max_km=2200.0):
                        continue
                    u = self.find_nearest_node(lat1, lon1, 80.0, {NODE_POP})
                    if u is None:
                        u = self.add_node(lat1, lon1, NODE_POP, "")
                    v = self.find_nearest_node(lat2, lon2, 80.0, {NODE_POP})
                    if v is None:
                        v = self.add_node(lat2, lon2, NODE_POP, "")
                    if u == v:
                        continue
                    pair = (min(u, v), max(u, v))
                    if pair in existing_pairs:
                        continue
                    existing_pairs.add(pair)
                    simp = douglas_peucker_unwrapped(pts, tol_deg=0.12)
                    inter = simp[1:-1] if len(simp) > 2 else []
                    self.add_edge(u, v, EDGE_OVERLAND, op, inter)
                    added += 1
        print(f"Added {added} OpenFiberMap terrestrial spans.")
        return added

    def load_topology_zoo(self, existing_pairs: set[tuple[int, int]]) -> int:
        print("Fetching Internet Topology Zoo archive...")
        try:
            tar_bytes = fetch_bytes(TOPOLOGY_ZOO_TAR_URL, timeout=45)
        except Exception as exc:
            print(f"Warning: failed fetching Topology Zoo archive: {exc}", file=sys.stderr)
            return 0

        pair_stats: dict[tuple[int, int], list] = {}  # (u, v) -> [carrier_count, dist_km]
        parsed_graphs = 0

        with tarfile.open(fileobj=io.BytesIO(tar_bytes), mode="r:gz") as tf:
            for member in tf.getmembers():
                if not member.isfile() or not member.name.endswith(".graphml"):
                    continue
                fobj = tf.extractfile(member)
                if fobj is None:
                    continue
                try:
                    root = ET.fromstring(fobj.read())
                except Exception:
                    continue
                parsed_graphs += 1

                ns = "{http://graphml.graphdrawing.org/xmlns}"
                key_lat = None
                key_lon = None
                key_label = None
                for k in root.findall(f"{ns}key"):
                    if k.attrib.get("for") != "node":
                        continue
                    aname = (k.attrib.get("attr.name") or "").lower()
                    if aname == "latitude":
                        key_lat = k.attrib.get("id")
                    elif aname == "longitude":
                        key_lon = k.attrib.get("id")
                    elif aname == "label":
                        key_label = k.attrib.get("id")
                if not key_lat or not key_lon:
                    continue

                graph = root.find(f"{ns}graph")
                if graph is None:
                    continue

                local_to_global: dict[str, int] = {}
                for node_el in graph.findall(f"{ns}node"):
                    nid = node_el.attrib.get("id")
                    if not nid:
                        continue
                    lat = lon = None
                    lbl = ""
                    for d_el in node_el.findall(f"{ns}data"):
                        dk = d_el.attrib.get("key")
                        txt = (d_el.text or "").strip()
                        if not txt:
                            continue
                        if dk == key_lat:
                            try:
                                lat = float(txt)
                            except ValueError:
                                pass
                        elif dk == key_lon:
                            try:
                                lon = float(txt)
                            except ValueError:
                                pass
                        elif dk == key_label:
                            lbl = txt
                    if lat is None or lon is None or not (-85.0 <= lat <= 85.0 and -180.0 <= lon <= 180.0):
                        continue
                    if not self.land.is_on_or_near_land(lat, lon, 0.85):
                        continue
                    g_idx = self.find_nearest_node(lat, lon, 85.0, {NODE_POP})
                    if g_idx is None:
                        g_idx = self.add_node(lat, lon, NODE_POP, lbl)
                    local_to_global[nid] = g_idx

                seen_in_graph = set()
                for edge_el in graph.findall(f"{ns}edge"):
                    src = edge_el.attrib.get("source")
                    dst = edge_el.attrib.get("target")
                    u = local_to_global.get(src)
                    v = local_to_global.get(dst)
                    if u is None or v is None or u == v:
                        continue
                    pair = (min(u, v), max(u, v))
                    if pair in seen_in_graph or pair in existing_pairs:
                        continue
                    seen_in_graph.add(pair)
                    nu, nv = self.nodes[u], self.nodes[v]
                    d_km = haversine_km(nu["lat"], nu["lon"], nv["lat"], nv["lon"])
                    if not (35.0 <= d_km <= 1400.0):
                        continue
                    if pair in pair_stats:
                        pair_stats[pair][0] += 1
                    else:
                        if self.land.is_overland_path(nu["lat"], nu["lon"], nv["lat"], nv["lon"], max_km=1400.0):
                            pair_stats[pair] = [1, d_km]

        # Build current overland adjacency for anti-hairball planar sparsification
        adj: dict[int, list[tuple[int, float]]] = defaultdict(list)
        deg: dict[int, int] = defaultdict(int)
        for e in self.edges:
            if e["kind"] == EDGE_OVERLAND:
                adj[e["u"]].append((e["v"], float(e["dist_km"])))
                adj[e["v"]].append((e["u"], float(e["dist_km"])))
                deg[e["u"]] += 1
                deg[e["v"]] += 1

        def shortest_overland_bounded(src: int, dst: int, limit_km: float) -> float:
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

        candidates = sorted(pair_stats.items(), key=lambda kv: (-kv[1][0], kv[1][1]))
        added = 0
        for (u, v), (_cnt, d_km) in candidates:
            if deg[u] >= 6 or deg[v] >= 6:
                continue
            cur_sp = shortest_overland_bounded(u, v, d_km * 1.22)
            if cur_sp <= d_km * 1.22:
                continue
            existing_pairs.add((u, v))
            self.add_edge(u, v, EDGE_OVERLAND, "Regional Terrestrial Fiber", [])
            adj[u].append((v, d_km))
            adj[v].append((u, d_km))
            deg[u] += 1
            deg[v] += 1
            added += 1

        print(f"Parsed {parsed_graphs} Topology Zoo graphs; added {added} sparsified overland links (from {len(candidates)} land-valid candidates).")
        return added

    def stitch_landings_and_pops(self, existing_pairs: set[tuple[int, int]]) -> None:
        pop_indices = [i for i, n in enumerate(self.nodes) if n["kind"] == NODE_POP]
        landing_indices = [i for i, n in enumerate(self.nodes) if n["kind"] == NODE_LANDING]

        stitched = 0
        for ln in landing_indices:
            nl = self.nodes[ln]
            cands = []
            for pn in pop_indices:
                np = self.nodes[pn]
                if abs(nl["lat"] - np["lat"]) > 6.5:
                    continue
                d = haversine_km(nl["lat"], nl["lon"], np["lat"], np["lon"])
                if d <= 300.0 and self.land.is_overland_path(nl["lat"], nl["lon"], np["lat"], np["lon"], max_km=300.0):
                    cands.append((d, pn))
            cands.sort()
            keep_n = 2 if (cands and cands[0][0] <= 150.0) else 1
            for _, pn in cands[:keep_n]:
                pair = (min(ln, pn), max(ln, pn))
                if pair not in existing_pairs:
                    existing_pairs.add(pair)
                    self.add_edge(ln, pn, EDGE_OVERLAND, "Landing Backhaul", [])
                    stitched += 1

        # Ensure any isolated terrestrial PoP connects to its nearest overland neighbor within 700 km
        adj = defaultdict(set)
        for e in self.edges:
            adj[e["u"]].add(e["v"])
            adj[e["v"]].add(e["u"])

        pop_fixed = 0
        for pn in pop_indices:
            if len(adj[pn]) > 0:
                continue
            np = self.nodes[pn]
            best = None
            best_d = 700.0
            for qn in pop_indices:
                if qn == pn or len(adj[qn]) == 0:
                    continue
                nq = self.nodes[qn]
                d = haversine_km(np["lat"], np["lon"], nq["lat"], nq["lon"])
                if d < best_d and self.land.is_overland_path(np["lat"], np["lon"], nq["lat"], nq["lon"], max_km=700.0):
                    best_d = d
                    best = qn
            if best is not None:
                pair = (min(pn, best), max(pn, best))
                if pair not in existing_pairs:
                    existing_pairs.add(pair)
                    self.add_edge(pn, best, EDGE_OVERLAND, "Terrestrial Spur", [])
                    adj[pn].add(best)
                    adj[best].add(pn)
                    pop_fixed += 1

        print(f"Stitched {stitched} landing-to-PoP backhauls and {pop_fixed} isolated PoP spurs.")

    def prune_orphan_pops(self) -> None:
        """Drop any degree-0 PoP nodes created by Topology Zoo if all their edges were filtered out."""
        deg = [0] * len(self.nodes)
        for e in self.edges:
            deg[e["u"]] += 1
            deg[e["v"]] += 1
        keep_map: dict[int, int] = {}
        new_nodes = []
        for idx, n in enumerate(self.nodes):
            if n["kind"] == NODE_POP and deg[idx] == 0:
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
        print(f"Pruned {dropped} degree-0 PoP nodes.")

    def write_binary(self, out_path: Path) -> bytes:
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

        out_path.write_bytes(bytes(buf))
        return bytes(buf)


def decode_and_verify(path: Path, land_mask: LandMask) -> None:
    raw = path.read_bytes()
    assert len(raw) < 350 * 1024, f"Asset too large: {len(raw)} bytes"
    magic, ver, node_count, edge_count, name_count = struct.unpack_from("<4sHHHH", raw, 0)
    assert magic == b"MWFB" and ver == 1
    off = 12

    names = []
    for _ in range(name_count):
        nlen = raw[off]
        off += 1
        names.append(raw[off : off + nlen].decode("utf-8"))
        off += nlen

    nodes = []
    for _ in range(node_count):
        lon_e2, lat_e2, kind, nlen = struct.unpack_from("<hhBB", raw, off)
        off += 6
        nname = raw[off : off + nlen].decode("utf-8")
        off += nlen
        nodes.append((lat_e2 / 100.0, lon_e2 / 100.0, kind, nname))

    edges = []
    adj = defaultdict(list)
    subsea_cnt = overland_cnt = 0
    bad_overland = 0
    for ei in range(edge_count):
        u, v, kind, nidx, dist_km, pt_count = struct.unpack_from("<HHBHHH", raw, off)
        off += 11
        inter = []
        for _ in range(pt_count):
            lon_e2, lat_e2 = struct.unpack_from("<hh", raw, off)
            off += 4
            inter.append((lat_e2 / 100.0, lon_e2 / 100.0))
        edges.append((u, v, kind, names[nidx], dist_km, inter))
        w = dist_km * (1.0 if kind == EDGE_UNDERSEA else 1.06)
        adj[u].append((v, ei, w))
        adj[v].append((u, ei, w))
        if kind == EDGE_UNDERSEA:
            subsea_cnt += 1
        else:
            overland_cnt += 1
            if dist_km > 250 and not inter:
                if not land_mask.is_overland_path(nodes[u][0], nodes[u][1], nodes[v][0], nodes[v][1], max_km=2200.0):
                    bad_overland += 1

    assert off == len(raw), f"Trailing bytes: {len(raw) - off}"
    assert bad_overland == 0, f"Found {bad_overland} straight overland edges >250km crossing ocean"

    # Giant connected component
    visited = set()
    best_comp = 0
    for start in range(node_count):
        if start in visited:
            continue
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
    print(f"\nMWFB v1 verified: {len(raw)/1024:.1f} KB, {node_count} nodes, {edge_count} edges ({subsea_cnt} undersea, {overland_cnt} overland), {name_count} names, GCC={best_comp}/{node_count} ({gcc_pct:.1f}%)")
    assert gcc_pct >= 94.0, f"Giant component too small: {gcc_pct:.1f}%"

    def route_pair(src_lat: float, src_lon: float, dst_lat: float, dst_lon: float):
        def nearest_k(lat: float, lon: float, k: int = 6):
            cands = []
            for idx, (nlat, nlon, _, _) in enumerate(nodes):
                d = haversine_km(lat, lon, nlat, nlon)
                if d <= 1800.0:
                    cands.append((d, idx))
            if not cands:
                cands = sorted((haversine_km(lat, lon, nlat, nlon), idx) for idx, (nlat, nlon, _, _) in enumerate(nodes))
            else:
                cands.sort()
            return cands[:k]

        dist = [1e18] * node_count
        prev_n = [-1] * node_count
        prev_e = [-1] * node_count
        pq = []
        for d_km, idx in nearest_k(src_lat, src_lon):
            w0 = d_km * 1.35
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
        assert best_end >= 0

        edge_seq = []
        cur = best_end
        while prev_e[cur] != -1:
            edge_seq.append(prev_e[cur])
            cur = prev_n[cur]
        edge_seq.reverse()
        sub_km = sum(edges[ei][4] for ei in edge_seq if edges[ei][2] == EDGE_UNDERSEA)
        land_km = sum(edges[ei][4] for ei in edge_seq if edges[ei][2] == EDGE_OVERLAND)
        cables = []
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
    ]
    print("\nGlobal Fiber Route Verification:")
    print(f"{'Route':<38} {'Hops':>4} {'Subsea km':>10} {'Land km':>9}  Submarine Cables")
    print("-" * 105)
    for label, src, dst, require_subsea in test_routes:
        hops, sub_km, land_km, cables = route_pair(src[0], src[1], dst[0], dst[1])
        if require_subsea:
            assert sub_km > 0 and len(cables) >= 1, f"Expected subsea cables on {label}"
        cstr = ", ".join(cables[:4]) + (f" (+{len(cables)-4})" if len(cables) > 4 else "")
        print(f"{label:<38} {hops:>4} {sub_km:>10} {land_km:>9}  {cstr or '(Overland)'}")


def main() -> int:
    land_mask = LandMask(LAND_BIN)
    builder = FiberGraphBuilder(land_mask)
    builder.load_submarine_cables()
    existing_pairs = builder.load_curated_terrestrial()
    builder.load_openfibermap(existing_pairs)
    builder.load_topology_zoo(existing_pairs)
    builder.stitch_landings_and_pops(existing_pairs)
    builder.prune_orphan_pops()
    builder.write_binary(OUT_BIN)
    decode_and_verify(OUT_BIN, land_mask)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
