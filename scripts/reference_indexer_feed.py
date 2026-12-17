"""Loopback-only deterministic synthetic Newznab/Torznab provider fixture."""
import argparse
from datetime import datetime, timedelta, timezone
from email.utils import format_datetime, parsedate_to_datetime
import hashlib
from http.client import HTTPConnection
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from html.parser import HTMLParser
import re
import secrets
import threading
from urllib.parse import parse_qs, urlencode, urlsplit
import xml.etree.ElementTree as ET
from xml.sax.saxutils import escape, quoteattr

HOST = '127.0.0.1'
NEWZNAB_NS = 'http://www.newznab.com/DTD/2010/feeds/attributes/'
TORZNAB_NS = 'http://torznab.com/schemas/2015/feed'
BASE_TIME = datetime(2026, 12, 12, 12, 0, 0, tzinfo=timezone.utc)


def _bencode(value):
    if isinstance(value, int):
        return f'i{value}e'.encode('ascii')
    if isinstance(value, bytes):
        return f'{len(value)}:'.encode('ascii') + value
    if isinstance(value, str):
        raw = value.encode('utf-8')
        return f'{len(raw)}:'.encode('ascii') + raw
    if isinstance(value, list):
        return b'l' + b''.join(_bencode(item) for item in value) + b'e'
    if isinstance(value, dict):
        items = sorted(
            ((k.encode('utf-8') if isinstance(k, str) else k, v) for k, v in value.items()),
            key=lambda kv: kv[0],
        )
        return b'd' + b''.join(_bencode(k) + _bencode(v) for k, v in items) + b'e'
    raise TypeError(f'unsupported bencode type: {type(value).__name__}')


def _make_nzb(title, rel_id, size):
    return (
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<!DOCTYPE nzb PUBLIC "-//newzBin//DTD NZB 1.1//EN" '
        '"http://www.newzbin.com/DTD/2003/nzb-1.1.dtd">\n'
        '<nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">'
        f'<file poster="fixture@example.invalid" date="1765540800" subject={quoteattr(title)}>'
        '<groups><group>alt.binaries.test</group></groups>'
        f'<segments><segment number="1" bytes="{size}">{escape(rel_id)}@fixture.invalid</segment>'
        '</segments></file></nzb>'
    ).encode('utf-8')


def _make_torrent(title, seed_key, size):
    piece_len = size
    pieces = hashlib.sha1(seed_key.encode('utf-8')).digest()
    info = {
        b'length': size,
        b'name': f'{title}.mkv'.encode('utf-8'),
        b'piece length': piece_len,
        b'pieces': pieces,
    }
    torrent = {
        b'created by': b'monarr-synthetic-fixture',
        b'creation date': 1765540800,
        b'info': info,
    }
    return _bencode(torrent), hashlib.sha1(_bencode(info)).hexdigest()


class _Handler(BaseHTTPRequestHandler):
    def log_message(self, format, *args):
        pass

    def _send_bytes(self, status, content_type, body):
        self.send_response(status)
        self.send_header('Content-Type', content_type)
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def _send_error_text(self, status, message):
        self._send_bytes(status, 'text/plain; charset=utf-8', message.encode('utf-8'))

    def _valid_host(self):
        host = (self.headers.get('Host') or '').strip()
        return host in (f'{HOST}:{self.server.server_port}', HOST)

    def _extract_apikey(self, query_params):
        for k, vals in query_params.items():
            if k.lower() == 'apikey':
                return vals[0] if vals else ''
        hdr = self.headers.get('X-Api-Key')
        if hdr is not None:
            return hdr
        return None

    def do_GET(self):
        if self.client_address[0] != HOST or not self._valid_host():
            self._send_error_text(403, 'forbidden')
            return

        provider = self.server.provider
        url = urlsplit(self.path)
        path = url.path
        raw_params = parse_qs(url.query, keep_blank_values=True)
        params = {k.lower(): v for k, v in raw_params.items()}
        token = self._extract_apikey(raw_params)

        if path in ('/api', '/api/'):
            t_val = (params.get('t') or [''])[0].lower()
            if t_val == 'caps':
                if token is not None and not secrets.compare_digest(token, provider.key):
                    self._send_error_text(401, 'unauthorized')
                    return
                self._send_bytes(200, 'application/xml; charset=utf-8', provider._render_caps())
                return

            if t_val in ('search', 'tvsearch'):
                if token is None or not secrets.compare_digest(token, provider.key):
                    self._send_error_text(401, 'unauthorized')
                    return
                body = provider._render_search(params)
                self._send_bytes(200, 'application/rss+xml; charset=utf-8', body)
                return

            self._send_error_text(400, 'unsupported api function')
            return

        if path.startswith('/download/'):
            if token is None or not secrets.compare_digest(token, provider.key):
                self._send_error_text(401, 'unauthorized')
                return
            rel_id = path[len('/download/'):]
            if not rel_id or '/' in rel_id or rel_id not in provider.payloads:
                self._send_error_text(404, 'not found')
                return
            provider.downloads += 1
            mime = 'application/x-nzb' if provider.protocol == 'newznab' else 'application/x-bittorrent'
            self._send_bytes(200, mime, provider.payloads[rel_id])
            return

        if path in ('/html', '/html/') and provider.protocol == 'torznab':
            if token is None or not secrets.compare_digest(token, provider.key):
                self._send_error_text(403, 'forbidden')
                return
            body = provider._render_html(params)
            self._send_bytes(200, 'text/html; charset=utf-8', body)
            return

        self._send_error_text(404, 'not found')


class _Server(ThreadingHTTPServer):
    allow_reuse_address = True
    daemon_threads = True

    def __init__(self, provider):
        self.provider = provider
        super().__init__((HOST, 0), _Handler)


class Provider:
    """Loopback-only deterministic synthetic Newznab/Torznab HTTP provider."""

    def __init__(self, name, protocol='newznab'):
        if not isinstance(name, str) or not name.strip():
            raise ValueError('name must be a non-empty string')
        if protocol not in ('newznab', 'torznab'):
            raise ValueError("protocol must be 'newznab' or 'torznab'")
        self.name = name
        self.protocol = protocol
        self.key = secrets.token_hex(16)
        self.base = None
        self.payloads = {}
        self.searches = 0
        self.downloads = 0
        self.generation = 0
        self._server = None
        self._thread = None
        self._releases = self._build_releases()

    def _build_releases(self):
        tag = re.sub(r'[^A-Za-z0-9]+', '', self.name).upper() or 'PROV'
        digest_prefix = hashlib.sha256(f'{self.protocol}:{self.name}'.encode('utf-8')).hexdigest()[:6]
        distinct_tag = f'{tag}{digest_prefix[:3].upper()}'
        size_bias = int(digest_prefix, 16) % 10000
        specs = [
            ('r1', f'Night.Ferry.S01E01.1080p.{distinct_tag}.WEB-DL-GRP', 1048576 + size_bias, False),
            ('r2', f'Night.Ferry.S01E01.1080p.{distinct_tag}.REPACK.WEB-DL-GRP', 1048576 + 1024 + size_bias, False),
            ('r3', f'Night.Ferry.S01E01.1080p.{distinct_tag}.HDTV.x264-GRP', 1048576 - 1024 + size_bias, False),
            ('extra', f'Night.Ferry.S01E01.1080p.{distinct_tag}.PROPER.WEB-DL-GRP', 1048576 + 2048 + size_bias, True),
        ]
        releases = []
        for idx, (slot, title, size, is_extra) in enumerate(specs):
            seed = f'{self.protocol}:{self.name}:{slot}'
            rel_id = hashlib.sha256(seed.encode('utf-8')).hexdigest()[:16]
            guid = hashlib.sha256(f'guid:{seed}'.encode('utf-8')).hexdigest()[:24]
            pub_date = format_datetime(BASE_TIME - timedelta(minutes=idx * 5))
            if self.protocol == 'newznab':
                payload = _make_nzb(title, rel_id, size)
                infohash = None
            else:
                payload, infohash = _make_torrent(title, seed, size)
            self.payloads[rel_id] = payload
            releases.append({
                'id': rel_id,
                'guid': guid,
                'title': title,
                'size': size,
                'pub_date': pub_date,
                'infohash': infohash,
                'extra': is_extra,
            })
        return releases

    def __enter__(self):
        if self._server is not None:
            raise RuntimeError('provider server already started')
        self._server = _Server(self)
        self.base = f'http://{HOST}:{self._server.server_port}'
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()
        return self

    def __exit__(self, exc_type, exc_val, exc_tb):
        srv, th = self._server, self._thread
        self._server = None
        self._thread = None
        if srv is not None:
            srv.shutdown()
            srv.server_close()
        if th is not None:
            th.join(timeout=5)
        return False

    def _active_releases(self):
        if self.generation:
            return list(self._releases)
        return [r for r in self._releases if not r['extra']]

    @staticmethod
    def _matches_query(release, params):
        q = (params.get('q') or [''])[0].strip()
        haystack = release['title'].lower().replace('.', ' ')
        if q:
            tokens = [tok for tok in re.split(r'\s+', q.lower().replace('.', ' ')) if tok]
            if not all(tok in haystack for tok in tokens):
                return False

        season = (params.get('season') or [''])[0].strip()
        if season:
            try:
                if f's{int(season):02d}' not in release['title'].lower():
                    return False
            except ValueError:
                return False

        ep = (params.get('ep') or [''])[0].strip()
        if ep:
            try:
                if f'e{int(ep):02d}' not in release['title'].lower():
                    return False
            except ValueError:
                return False

        cat_raw = (params.get('cat') or [''])[0].strip()
        if cat_raw:
            cats = {c.strip() for c in cat_raw.split(',') if c.strip()}
            if cats and not (cats & {'5000', '5040'}):
                return False

        return True

    @staticmethod
    def _parse_int(params, key, default, minimum, maximum):
        raw = (params.get(key) or [''])[0].strip()
        if not raw:
            return default
        try:
            val = int(raw)
        except ValueError:
            return default
        return max(minimum, min(maximum, val))

    def _render_caps(self):
        return (
            '<?xml version="1.0" encoding="UTF-8"?>\n'
            '<caps>'
            f'<server version="1.0" title={quoteattr(self.name)} '
            f'strapline={quoteattr(f"Synthetic {self.protocol} fixture")} '
            f'url={quoteattr(f"{self.base}/api")}/>'
            '<limits max="100" default="50"/>'
            '<registration available="no" open="no"/>'
            '<searching>'
            '<search available="yes" supportedParams="q"/>'
            '<tv-search available="yes" supportedParams="q,season,ep"/>'
            '<movie-search available="no" supportedParams="q"/>'
            '<music-search available="no" supportedParams="q"/>'
            '<audio-search available="no" supportedParams="q"/>'
            '<book-search available="no" supportedParams="q"/>'
            '</searching>'
            '<categories>'
            '<category id="5000" name="TV">'
            '<subcat id="5040" name="TV/HD"/>'
            '</category>'
            '</categories>'
            '</caps>'
        ).encode('utf-8')

    def _render_search(self, params):
        self.searches += 1
        matched = [r for r in self._active_releases() if self._matches_query(r, params)]
        total = len(matched)
        offset = self._parse_int(params, 'offset', 0, 0, 10000)
        limit = self._parse_int(params, 'limit', 50, 0, 100)
        page = matched[offset:offset + limit]

        if self.protocol == 'newznab':
            ns_prefix = 'newznab'
            ns_uri = NEWZNAB_NS
            enc_type = 'application/x-nzb'
        else:
            ns_prefix = 'torznab'
            ns_uri = TORZNAB_NS
            enc_type = 'application/x-bittorrent'

        items_xml = []
        for r in page:
            enc_url = f'{self.base}/download/{r["id"]}?apikey={self.key}'
            attrs = [
                f'<{ns_prefix}:attr name="category" value="5000"/>',
                f'<{ns_prefix}:attr name="category" value="5040"/>',
                f'<{ns_prefix}:attr name="size" value="{r["size"]}"/>',
            ]
            if self.protocol == 'newznab':
                attrs.append(f'<{ns_prefix}:attr name="guid" value={quoteattr(r["guid"])}/>')
            else:
                attrs.append(f'<{ns_prefix}:attr name="seeders" value="10"/>')
                attrs.append(f'<{ns_prefix}:attr name="peers" value="12"/>')
                attrs.append(f'<{ns_prefix}:attr name="infohash" value={quoteattr(r["infohash"])}/>')

            items_xml.append(
                '<item>'
                f'<title>{escape(r["title"])}</title>'
                f'<guid isPermaLink="false">{escape(r["guid"])}</guid>'
                f'<link>{escape(enc_url)}</link>'
                f'<pubDate>{escape(r["pub_date"])}</pubDate>'
                '<category>5000</category>'
                '<category>5040</category>'
                f'<size>{r["size"]}</size>'
                f'<description>{escape(r["title"])}</description>'
                f'<enclosure url={quoteattr(enc_url)} length="{r["size"]}" type="{enc_type}"/>'
                + ''.join(attrs)
                + '</item>'
            )

        return (
            '<?xml version="1.0" encoding="UTF-8"?>\n'
            f'<rss version="2.0" xmlns:atom="http://www.w3.org/2005/Atom" xmlns:{ns_prefix}="{ns_uri}">'
            '<channel>'
            f'<title>{escape(self.name)}</title>'
            f'<description>Synthetic {escape(self.protocol)} feed</description>'
            f'<link>{escape(self.base)}/api</link>'
            f'<{ns_prefix}:response offset="{offset}" total="{total}"/>'
            + ''.join(items_xml)
            + '</channel></rss>'
        ).encode('utf-8')

    def _render_html(self, params):
        self.searches += 1
        matched = [r for r in self._active_releases() if self._matches_query(r, params)]
        rows_html = []
        for r in matched:
            date_str = parsedate_to_datetime(r['pub_date']).astimezone(timezone.utc).strftime('%Y-%m-%d %H:%M:%S')
            detail_url = f'{self.base}/details/{r["id"]}'
            dl_url = f'{self.base}/download/{r["id"]}?apikey={self.key}'
            rows_html.append(
                '<tr class="release">'
                f'<td class="title">{escape(r["title"])}</td>'
                f'<td class="size">{r["size"]}</td>'
                '<td class="seeders">10</td>'
                '<td class="leechers">2</td>'
                f'<td class="date">{escape(date_str)}</td>'
                '<td class="links">'
                f'<a class="detail" href={quoteattr(detail_url)}>Details</a> '
                f'<a class="download" href={quoteattr(dl_url)}>Download</a>'
                '</td>'
                '</tr>'
            )

        return (
            '<!DOCTYPE html>'
            '<html><head><meta charset="utf-8">'
            f'<title>{escape(self.name)}</title>'
            '</head><body>'
            '<table><tbody>'
            + ''.join(rows_html)
            + '</tbody></table></body></html>'
        ).encode('utf-8')


def _http_get(base_url, path, host_override=None):
    parsed = urlsplit(base_url)
    conn = HTTPConnection(parsed.hostname, parsed.port, timeout=5)
    try:
        headers = {'Host': host_override} if host_override is not None else {}
        conn.request('GET', path, headers=headers)
        resp = conn.getresponse()
        return resp.status, {k.lower(): v for k, v in resp.getheaders()}, resp.read()
    finally:
        conn.close()


def _require(ok, msg):
    if not ok:
        raise AssertionError(msg)


class _HtmlReleaseParser(HTMLParser):
    def __init__(self):
        super().__init__()
        self.in_table = False
        self.in_tbody = False
        self.current_row = None
        self.current_td_key = None
        self.current_td_buf = []
        self.rows = []

    def handle_starttag(self, tag, attrs):
        attr_map = dict(attrs)
        classes = set((attr_map.get('class') or '').split())
        if tag == 'table':
            self.in_table = True
        elif tag == 'tbody' and self.in_table:
            self.in_tbody = True
        elif tag == 'tr' and self.in_table and self.in_tbody and 'release' in classes:
            self.current_row = {'tds': {}, 'detail_href': None, 'download_href': None}
        elif tag == 'td' and self.current_row is not None:
            for key in ('title', 'size', 'seeders', 'leechers', 'date'):
                if key in classes:
                    self.current_td_key = key
                    self.current_td_buf = []
                    break
            else:
                self.current_td_key = None
        elif tag == 'a' and self.current_row is not None:
            if 'detail' in classes:
                self.current_row['detail_href'] = attr_map.get('href')
            if 'download' in classes:
                self.current_row['download_href'] = attr_map.get('href')

    def handle_data(self, data):
        if self.current_row is not None and self.current_td_key is not None:
            self.current_td_buf.append(data)

    def handle_endtag(self, tag):
        if tag == 'td' and self.current_row is not None and self.current_td_key is not None:
            self.current_row['tds'][self.current_td_key] = ''.join(self.current_td_buf).strip()
            self.current_td_key = None
            self.current_td_buf = []
        elif tag == 'tr' and self.current_row is not None:
            self.rows.append(self.current_row)
            self.current_row = None
        elif tag == 'tbody':
            self.in_tbody = False
        elif tag == 'table':
            self.in_table = False


def _parse_html_releases(html_bytes):
    parser = _HtmlReleaseParser()
    parser.feed(html_bytes.decode('utf-8'))
    parser.close()
    return parser.rows


def _self_test():
    with Provider('alpha', 'newznab') as nzb, Provider('beta', 'torznab') as tor:
        for prov in (nzb, tor):
            origin = urlsplit(prov.base)
            _require(origin.scheme == 'http' and origin.hostname == HOST and origin.port is not None,
                     f'unexpected origin: {prov.base}')
            _require(origin.path == '' and origin.query == '' and origin.fragment == '',
                     f'base must be plain origin: {prov.base}')
        _require(nzb.key != tor.key and len(nzb.key) >= 16, 'keys must be distinct')

        # Loopback Host enforcement & bad token refusal
        st, _, _ = _http_get(nzb.base, '/api?t=caps', host_override='example.com')
        _require(st == 403, f'expected 403 for non-loopback Host, got {st}')
        st, _, _ = _http_get(nzb.base, '/api?t=caps&apikey=wrong')
        _require(st == 401, f'expected 401 for bad caps token, got {st}')
        st, _, _ = _http_get(nzb.base, '/api?t=search&q=Night+Ferry')
        _require(st == 401, f'expected 401 for missing search token, got {st}')
        st, _, _ = _http_get(nzb.base, f'/api?t=tvsearch&apikey={tor.key}&q=Night+Ferry')
        _require(st == 401, f'expected 401 for cross-provider token, got {st}')

        # Caps for both protocols (including case variant)
        for prov, t_param in ((nzb, 'caps'), (tor, 'CAPS')):
            st, _, body = _http_get(prov.base, f'/api?t={t_param}&apikey={prov.key}')
            _require(st == 200, f'caps failed: {st}')
            root = ET.fromstring(body)
            _require(root.tag == 'caps', 'expected caps root')
            _require(root.find('./searching/tv-search') is not None, 'missing tv-search')
            _require(root.find('./categories/category[@id="5000"]/subcat[@id="5040"]') is not None,
                     'missing 5000/5040 categories')

        # Totals, offset pages, case variants, XML namespaces, stable GUIDs, RFC dates
        ns_map = {'nz': NEWZNAB_NS, 'tz': TORZNAB_NS}
        st, _, p1_xml = _http_get(
            nzb.base,
            '/api?' + urlencode({'t': 'TVSearch', 'apikey': nzb.key, 'q': 'Night Ferry', 'offset': 0, 'limit': 2}),
        )
        _require(st == 200, f'tvsearch page 1 failed: {st}')
        p1_root = ET.fromstring(p1_xml)
        resp1 = p1_root.find('./channel/nz:response', ns_map)
        _require(resp1 is not None and resp1.attrib == {'offset': '0', 'total': '3'}, 'unexpected page 1 total/offset')
        p1_items = p1_root.findall('./channel/item')
        _require(len(p1_items) == 2, 'expected 2 items on page 1')

        st, _, p2_xml = _http_get(
            nzb.base,
            '/api?' + urlencode({'t': 'search', 'apikey': nzb.key, 'q': 'Night Ferry', 'offset': 2, 'limit': 2}),
        )
        _require(st == 200, f'search page 2 failed: {st}')
        p2_root = ET.fromstring(p2_xml)
        resp2 = p2_root.find('./channel/nz:response', ns_map)
        _require(resp2 is not None and resp2.attrib == {'offset': '2', 'total': '3'}, 'unexpected page 2 total/offset')
        p2_items = p2_root.findall('./channel/item')
        _require(len(p2_items) == 1, 'expected 1 item on page 2')

        # Toggle generation -> extra release appears
        nzb.generation = 1
        st, _, p2_gen_xml = _http_get(
            nzb.base,
            '/api?' + urlencode({'t': 'Search', 'apikey': nzb.key, 'q': 'Night Ferry', 'offset': 2, 'limit': 2}),
        )
        _require(st == 200, f'generation search failed: {st}')
        p2_gen_root = ET.fromstring(p2_gen_xml)
        resp_gen = p2_gen_root.find('./channel/nz:response', ns_map)
        _require(resp_gen is not None and resp_gen.attrib == {'offset': '2', 'total': '4'},
                 'generation did not toggle total=4')
        _require(len(p2_gen_root.findall('./channel/item')) == 2, 'expected 2 items on page 2 at generation=1')

        # Torznab search, distinct names, stable GUID, RFC dates, enclosures, and attachment mismatch/auth
        st, _, tor_xml = _http_get(
            tor.base,
            '/api?' + urlencode({'t': 'tvsearch', 'apikey': tor.key, 'q': 'Night Ferry', 'season': 1, 'ep': 1}),
        )
        _require(st == 200, f'torznab search failed: {st}')
        tor_root = ET.fromstring(tor_xml)
        tor_resp = tor_root.find('./channel/tz:response', ns_map)
        _require(tor_resp is not None and tor_resp.attrib == {'offset': '0', 'total': '3'}, 'torznab total mismatch')
        tor_items = tor_root.findall('./channel/item')
        _require(len(tor_items) == 3, 'expected 3 torznab items')

        nzb_titles = {it.findtext('title') for it in p1_items + p2_items}
        tor_titles = {it.findtext('title') for it in tor_items}
        _require(nzb_titles.isdisjoint(tor_titles), 'provider titles collided')
        for it in p1_items + tor_items:
            _require('Night.Ferry.S01E01.1080p' in (it.findtext('title') or ''), 'unexpected release title')
            parsed_dt = parsedate_to_datetime(it.findtext('pubDate') or '')
            _require(parsed_dt.tzinfo is not None, 'pubDate missing timezone')

        # Enclosure download & attachment mismatch / authorization
        nzb_enc = urlsplit(p1_items[0].find('enclosure').attrib['url'])
        tor_enc = urlsplit(tor_items[0].find('enclosure').attrib['url'])
        nzb_dl_path = f'{nzb_enc.path}?{nzb_enc.query}'
        tor_dl_path = f'{tor_enc.path}?{tor_enc.query}'

        # Bad auth on download
        st, _, _ = _http_get(nzb.base, nzb_enc.path)
        _require(st == 401, f'expected 401 for missing download token, got {st}')
        st, _, _ = _http_get(nzb.base, f'{nzb_enc.path}?apikey={tor.key}')
        _require(st == 401, f'expected 401 for foreign download token, got {st}')
        # Attachment mismatch (valid key for tor, but nzb attachment id)
        st, _, _ = _http_get(tor.base, f'{nzb_enc.path}?apikey={tor.key}')
        _require(st == 404, f'expected 404 for attachment mismatch, got {st}')

        # Valid downloads
        st, hdrs, nzb_bytes = _http_get(nzb.base, nzb_dl_path)
        _require(st == 200 and hdrs.get('content-type') == 'application/x-nzb', 'newznab download failed')
        _require(ET.fromstring(nzb_bytes).tag.endswith('nzb'), 'invalid nzb XML')
        _require(nzb.downloads == 1 and nzb.searches == 3, 'unexpected newznab counters')

        st, hdrs, tor_bytes = _http_get(tor.base, tor_dl_path)
        _require(st == 200 and hdrs.get('content-type') == 'application/x-bittorrent', 'torznab download failed')
        _require(tor_bytes.startswith(b'd') and b'announce' not in tor_bytes, 'invalid or tracker-bearing torrent')
        _require(tor.downloads == 1 and tor.searches == 1, 'unexpected torznab counters')

        # Torznab-only /html endpoint (auth, selectors via plain text, scoped totals, matched bytes)
        st, _, _ = _http_get(nzb.base, f'/html?apikey={nzb.key}&q=Night+Ferry')
        _require(st == 404, f'expected 404 for newznab /html, got {st}')
        st, _, _ = _http_get(tor.base, '/html?q=Night+Ferry')
        _require(st == 403, f'expected 403 for missing /html token, got {st}')
        st, _, _ = _http_get(tor.base, f'/html?apikey={nzb.key}&q=Night+Ferry')
        _require(st == 403, f'expected 403 for wrong /html token, got {st}')

        st, hdrs, html_bytes = _http_get(
            tor.base,
            '/html?' + urlencode({'apikey': tor.key, 'q': 'Night Ferry'}),
        )
        _require(st == 200 and (hdrs.get('content-type') or '').startswith('text/html'), 'torznab /html failed')
        _require(tor.searches == 2, f'expected tor.searches == 2 after /html, got {tor.searches}')
        rows = _parse_html_releases(html_bytes)
        _require(len(rows) == 3, f'expected 3 /html rows, got {len(rows)}')
        row_dates = [datetime.strptime(row['tds']['date'], '%Y-%m-%d %H:%M:%S') for row in rows]
        _require(
            len(set(row_dates)) == len(row_dates)
            and row_dates == sorted(row_dates, reverse=True)
            and row_dates[0] - row_dates[1] == timedelta(minutes=5),
            f'expected descending 5-minute spaced UTC timestamps in /html: {row_dates}',
        )
        for row in rows:
            tds = row['tds']
            _require('Night.Ferry.S01E01.1080p' in tds.get('title', ''), f'unexpected td.title: {tds}')
            _require(int(tds.get('size', '')) > 0, f'expected integer td.size: {tds}')
            _require(int(tds.get('seeders', '')) >= 0, f'expected integer td.seeders: {tds}')
            _require(int(tds.get('leechers', '')) >= 0, f'expected integer td.leechers: {tds}')
            _require(re.fullmatch(r'\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}', tds.get('date', '')) is not None,
                     f'expected yyyy-MM-dd HH:mm:ss td.date: {tds}')
            _require((row['detail_href'] or '').startswith(f'{tor.base}/details/'),
                     f'unexpected a.detail href: {row["detail_href"]}')
            _require((row['download_href'] or '').startswith(f'{tor.base}/download/')
                     and f'apikey={tor.key}' in (row['download_href'] or ''),
                     f'unexpected a.download href: {row["download_href"]}')

        # Scoped query & generation totals on /html
        st, _, filtered_html = _http_get(
            tor.base,
            '/html?' + urlencode({'apikey': tor.key, 'q': 'REPACK'}),
        )
        _require(st == 200 and len(_parse_html_releases(filtered_html)) == 1, 'expected 1 scoped /html row for REPACK')
        tor.generation = 1
        st, _, gen_html = _http_get(
            tor.base,
            '/html?' + urlencode({'apikey': tor.key, 'q': 'Night Ferry'}),
        )
        _require(st == 200 and len(_parse_html_releases(gen_html)) == 4, 'expected 4 /html rows at generation=1')

        # Matched download bytes from /html a.download link
        html_dl = urlsplit(rows[0]['download_href'])
        st, hdrs, html_tor_bytes = _http_get(tor.base, f'{html_dl.path}?{html_dl.query}')
        _require(st == 200 and hdrs.get('content-type') == 'application/x-bittorrent',
                 'torznab /html download failed')
        _require(html_tor_bytes == tor_bytes, 'torznab /html download bytes mismatch')

    print('PASS reference_indexer_feed self-test (newznab, torznab, auth, attachment mismatch, totals, offset pages, html)')


def main(argv=None):
    parser = argparse.ArgumentParser(description='Synthetic Newznab/Torznab loopback provider fixture.')
    parser.add_argument('--self-test', action='store_true', help='Run built-in self-test.')
    args = parser.parse_args(argv)
    if args.self_test:
        _self_test()


if __name__ == '__main__':
    main()
