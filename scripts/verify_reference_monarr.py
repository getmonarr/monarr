"""Replay reference Newznab/Torznab providers in isolated Monarr and compare XML/consumer results."""
import argparse
from contextlib import ExitStack
from datetime import timezone
from email.utils import parsedate_to_datetime
from http.client import HTTPException
import json
import os
from pathlib import Path
import re
import secrets
import subprocess as sp
import sys
import tempfile
from urllib.parse import urlencode, urlsplit
import xml.etree.ElementTree as ET

_SCRIPTS_DIR = str(Path(__file__).resolve().parent)
if _SCRIPTS_DIR not in sys.path:
    sys.path.insert(0, _SCRIPTS_DIR)

import reference_indexer_feed as rif  # noqa: E402
import verify_prowlarr_delivery as vpd  # noqa: E402

V1 = vpd.V1
require = vpd.require


def _isolated_env(home_dir, tmp_dir=None):
    resolved_tmp = tmp_dir if tmp_dir is not None else home_dir / 'tmp'
    return {
        'HOME': str(home_dir),
        'TMPDIR': str(resolved_tmp),
        'PATH': os.environ.get('PATH') or '/usr/bin:/bin',
        'XDG_CONFIG_HOME': str(home_dir / '.config'),
        'XDG_DATA_HOME': str(home_dir / '.local' / 'share'),
        'XDG_CACHE_HOME': str(home_dir / '.cache'),
        'NO_PROXY': '127.0.0.1,localhost',
        'no_proxy': '127.0.0.1,localhost',
    }


def _sanitize_text(text, secrets_iter=()):
    sanitized = str(text)
    for secret in secrets_iter:
        if secret:
            sanitized = sanitized.replace(secret, '[REDACTED]')
    sanitized = re.sub(
        r'(?i)([?&](?:apikey|api_key|token|passkey|password|secret|authkey)=)[^&\s"\']+',
        r'\1[REDACTED]',
        sanitized,
    )
    return sanitized


_PUBLIC_NAMES = {
    'north': 'Aurora',
    'south': 'Delta',
}


def _configure_monarr(base_cfg, providers, protocol):
    require(base_cfg.count('indexers=false') == 1, 'ambiguous module config')
    blocks = []
    for prov in providers:
        public_name = _PUBLIC_NAMES.get(prov.name, f'{prov.name}-public')
        blocks.append(f"""
[[indexers]]
id="{prov.name}"
name="{public_name}"
kind="{protocol}"
url="{prov.base}/api"
api_key="{prov.key}"
enabled=true
categories=[5000, 5040]
burst=16
""")
    return base_cfg.replace('indexers=false', 'indexers=true') + ''.join(blocks)


def _slot_for_title(title):
    if '.REPACK.' in title:
        return 'r2'
    if '.HDTV.' in title:
        return 'r3'
    if '.PROPER.' in title:
        return 'extra'
    return 'r1'


def _slot_map_for(providers):
    mapping = {}
    for prov in providers:
        for rel in prov._releases:
            mapping[rel['title']] = f'{prov.name}:{_slot_for_title(rel["title"])}'
    return mapping


def _slots_of(titles, slot_map):
    return [slot_map[t] for t in titles]


def _parse_rss_entries(xml_bytes):
    root = ET.fromstring(xml_bytes)
    entries = []
    for item in root.findall('./channel/item'):
        title = item.findtext('title') or ''
        guid = item.findtext('guid') or ''
        enc = item.find('enclosure')
        enc_url = enc.attrib.get('url', '') if enc is not None else ''
        pub_raw = (item.findtext('pubDate') or '').strip()
        require(bool(pub_raw), f'missing pubDate for RSS item {title}')
        pub_dt = parsedate_to_datetime(pub_raw)
        if pub_dt.tzinfo is None:
            pub_dt = pub_dt.replace(tzinfo=timezone.utc)
        entries.append((title, guid, enc_url, pub_dt))
    return entries


def _parse_rss_items(xml_bytes):
    return [(t, g, u) for t, g, u, _ in _parse_rss_entries(xml_bytes)]


def _parse_torznab_response_attrs(xml_bytes, label):
    root = ET.fromstring(xml_bytes)
    resp = root.find('./channel/tz:response', {'tz': rif.TORZNAB_NS})
    require(resp is not None, f'{label}: missing torznab:response element')
    raw_offset = resp.attrib.get('offset')
    raw_total = resp.attrib.get('total')
    require(
        raw_offset is not None and raw_offset.isdigit(),
        f'{label}: invalid torznab:response offset {raw_offset!r}',
    )
    require(
        raw_total is not None and raw_total.isdigit(),
        f'{label}: invalid torznab:response total {raw_total!r}',
    )
    return int(raw_offset), int(raw_total)


def _assert_torznab_response(xml_bytes, expected_offset, expected_total, label):
    offset, total = _parse_torznab_response_attrs(xml_bytes, label)
    require(
        offset == expected_offset and total == expected_total,
        f'{label}: torznab:response mismatch (got offset={offset} total={total}, '
        f'expected offset={expected_offset} total={expected_total})',
    )
    return offset, total


def _assert_torznab_entries(entries, expected_titles, expected_scopes, slot_map, label):
    require(len(entries) == len(expected_titles), f'{label}: count mismatch ({len(entries)} != {len(expected_titles)})')
    titles = [t for t, _, _, _ in entries]
    require(
        len(set(titles)) == len(expected_titles) and set(titles) == set(expected_titles),
        f'{label}: items missing or duplicated',
    )
    guids = [g for _, g, _, _ in entries]
    require(len(set(guids)) == len(expected_titles), f'{label}: duplicate Torznab guid')
    seen_scopes = set()
    for title, guid, enc_url, _ in entries:
        require(':' in guid, f'{label}: unscoped Torznab guid')
        idx_id, rel_id = guid.split(':', 1)
        require(idx_id in expected_scopes and bool(rel_id), f'{label}: unexpected guid scope {idx_id}')
        expected_provider = slot_map[title].split(':', 1)[0]
        require(idx_id == expected_provider, f'{label}: guid scope {idx_id} != provider {expected_provider}')
        require(_relative_url(enc_url).startswith(f'/torznab/{idx_id}/download'),
                f'{label}: enclosure scope mismatch for {idx_id}')
        seen_scopes.add(idx_id)
    require(seen_scopes == set(expected_scopes), f'{label}: missing expected provider scope')
    for (prev_t, prev_g, _, prev_dt), (curr_t, curr_g, _, curr_dt) in zip(entries, entries[1:]):
        prev_idx, prev_id = prev_g.split(':', 1)
        curr_idx, curr_id = curr_g.split(':', 1)
        ordered = (prev_dt > curr_dt) or (prev_dt == curr_dt and (prev_idx, prev_id) < (curr_idx, curr_id))
        require(
            ordered,
            f'{label}: torznab comparator violated ({prev_idx}:{prev_t} before {curr_idx}:{curr_t})',
        )


def _assert_prowlarr_rows(rows, expected_titles, expected_scopes, id_by_provider, expected_proto, slot_map, label,
                          name_by_provider=None):
    require(len(rows) == len(expected_titles), f'{label}: count mismatch ({len(rows)} != {len(expected_titles)})')
    titles = [r['title'] for r in rows]
    require(
        len(set(titles)) == len(expected_titles) and set(titles) == set(expected_titles),
        f'{label}: items missing or duplicated',
    )
    guids = [r.get('guid', '') for r in rows]
    require(all(re.fullmatch(r'[a-f0-9]{32}', g) for g in guids), f'{label}: expected 32-hex opaque Prowlarr GUID')
    require(len(set(guids)) == len(expected_titles), f'{label}: duplicate Prowlarr guid')
    seen_scopes = set()
    keys = []
    for row in rows:
        mid = row.get('monarrIndexerId')
        expected_provider = slot_map[row['title']].split(':', 1)[0]
        require(mid in expected_scopes and mid == expected_provider,
                f'{label}: unexpected monarrIndexerId {mid}')
        if id_by_provider is not None:
            require(row.get('indexerId') == id_by_provider[mid], f'{label}: numeric indexerId mismatch for {mid}')
        if name_by_provider is not None:
            require(row.get('indexer') == name_by_provider[mid], f'{label}: display name mismatch for {mid}')
        require(row.get('protocol') == expected_proto, f'{label}: protocol mismatch for {mid}')
        require(row.get('downloadUrl') == f'{V1}download/{row["indexerId"]}/{row["guid"]}',
                f'{label}: unexpected Prowlarr downloadUrl')
        group_id = row.get('groupId')
        require(isinstance(group_id, str) and bool(group_id), f'{label}: missing groupId')
        seen_scopes.add(mid)
        keys.append((group_id, mid))
    require(seen_scopes == set(expected_scopes), f'{label}: missing expected provider scope')
    require(keys == sorted(keys), f'{label}: prowlarr comparator violated')


def _assert_indexer_stats(stats_txt, expected_by_id, forbidden_ids):
    for fid in forbidden_ids:
        require(fid not in stats_txt, 'internal provider ID leaked in stats')
    stats = json.loads(stats_txt)
    by_id = {row['indexerId']: row for row in stats['indexers']}
    require(set(by_id.keys()) == set(expected_by_id.keys()), 'indexerstats provider set mismatch')
    for idx_id, (public_name, expected_queries) in expected_by_id.items():
        row = by_id[idx_id]
        require('monarrId' not in row, 'internal monarrId field leaked in stats')
        require(row.get('indexerName') == public_name, f'indexerstats public name mismatch for {idx_id}')
        require(row.get('numberOfQueries') == expected_queries,
                'indexerstats query counts disagree with upstream counters')


def _verify_helpers():
    env = _isolated_env(Path('/tmp/monarr-h'), Path('/tmp/monarr-t'))
    require(
        set(env.keys()) == {
            'HOME',
            'TMPDIR',
            'PATH',
            'XDG_CONFIG_HOME',
            'XDG_DATA_HOME',
            'XDG_CACHE_HOME',
            'NO_PROXY',
            'no_proxy',
        },
        '_isolated_env leaked unexpected environment keys',
    )
    require(
        _sanitize_text('http://127.0.0.1:9999/api?apikey=topsecret&q=test', ('topsecret',))
        == 'http://127.0.0.1:9999/api?apikey=[REDACTED]&q=test',
        '_sanitize_text failed to redact secret',
    )
    t_early = parsedate_to_datetime('Sat, 12 Dec 2026 11:55:00 +0000')
    t_late = parsedate_to_datetime('Sat, 12 Dec 2026 12:00:00 +0000')
    slot_map = {'N1': 'north:r1', 'S1': 'south:r1', 'N2': 'north:r2'}
    good_tn = [
        ('N1', 'north:aa', '/torznab/north/download?token=1', t_late),
        ('S1', 'south:aa', '/torznab/south/download?token=2', t_late),
        ('N2', 'north:bb', '/torznab/north/download?token=3', t_early),
    ]
    _assert_torznab_entries(good_tn, ['N1', 'S1', 'N2'], ('north', 'south'), slot_map, 'selftest-tn-ok')
    bad_tn = [good_tn[1], good_tn[0], good_tn[2]]
    try:
        _assert_torznab_entries(bad_tn, ['N1', 'S1', 'N2'], ('north', 'south'), slot_map, 'selftest-tn-bad')
    except RuntimeError:
        pass
    else:
        raise AssertionError('torznab comparator accepted out-of-order providers')
    good_pw = [
        {'title': 'N1', 'guid': 'a' * 32, 'groupId': 'g1', 'indexerId': 1, 'monarrIndexerId': 'north',
         'indexer': 'Aurora', 'protocol': 'usenet', 'downloadUrl': f'{V1}download/1/{"a" * 32}'},
        {'title': 'S1', 'guid': 'b' * 32, 'groupId': 'g2', 'indexerId': 2, 'monarrIndexerId': 'south',
         'indexer': 'Delta', 'protocol': 'usenet', 'downloadUrl': f'{V1}download/2/{"b" * 32}'},
    ]
    _assert_prowlarr_rows(good_pw, ['N1', 'S1'], ('north', 'south'), {'north': 1, 'south': 2},
                          'usenet', slot_map, 'selftest-pw-ok', name_by_provider=_PUBLIC_NAMES)
    bad_pw = [good_pw[1], good_pw[0]]
    try:
        _assert_prowlarr_rows(bad_pw, ['N1', 'S1'], ('north', 'south'), {'north': 1, 'south': 2},
                              'usenet', slot_map, 'selftest-pw-bad', name_by_provider=_PUBLIC_NAMES)
    except RuntimeError:
        pass
    else:
        raise AssertionError('prowlarr comparator accepted out-of-order groupId')

    class _FakeProv:
        def __init__(self, name, base, key):
            self.name = name
            self.base = base
            self.key = key

    cfg_sample = _configure_monarr(
        '[modules]\nindexers=false\n',
        (_FakeProv('north', 'http://127.0.0.1:1', 'k1'), _FakeProv('south', 'http://127.0.0.1:2', 'k2')),
        'newznab',
    )
    require('id="north"\nname="Aurora"' in cfg_sample and 'id="south"\nname="Delta"' in cfg_sample,
            '_configure_monarr did not separate internal id and public name')

    expected_stats = {1: ('Aurora', 3), 2: ('Delta', 4)}
    good_stats = json.dumps({
        'indexers': [
            {'indexerId': 1, 'indexerName': 'Aurora', 'numberOfQueries': 3},
            {'indexerId': 2, 'indexerName': 'Delta', 'numberOfQueries': 4},
        ],
        'userAgents': [],
        'hosts': [],
    })
    _assert_indexer_stats(good_stats, expected_stats, ('north', 'south'))
    for bad_stats in (
        json.dumps({'indexers': [
            {'indexerId': 1, 'indexerName': 'north', 'numberOfQueries': 3},
            {'indexerId': 2, 'indexerName': 'Delta', 'numberOfQueries': 4},
        ]}),
        json.dumps({'indexers': [
            {'indexerId': 1, 'monarrId': 'x', 'indexerName': 'Aurora', 'numberOfQueries': 3},
            {'indexerId': 2, 'indexerName': 'Delta', 'numberOfQueries': 4},
        ]}),
        json.dumps({'indexers': [
            {'indexerId': 1, 'indexerName': 'WrongName', 'numberOfQueries': 3},
            {'indexerId': 2, 'indexerName': 'Delta', 'numberOfQueries': 4},
        ]}),
    ):
        try:
            _assert_indexer_stats(bad_stats, expected_stats, ('north', 'south'))
        except RuntimeError:
            pass
        else:
            raise AssertionError('indexerstats check accepted leaked internal id or wrong public name')

    good_resp_xml = (
        f'<rss xmlns:torznab="{rif.TORZNAB_NS}"><channel>'
        '<torznab:response offset="3" total="6"/>'
        '</channel></rss>'
    ).encode('utf-8')
    require(_assert_torznab_response(good_resp_xml, 3, 6, 'selftest-resp-ok') == (3, 6),
            'torznab:response selftest failed')
    for bad_resp_xml in (
        b'<rss><channel/></rss>',
        f'<rss xmlns:torznab="{rif.TORZNAB_NS}"><channel><torznab:response offset="3" total="3"/></channel></rss>'.encode('utf-8'),
        f'<rss xmlns:torznab="{rif.TORZNAB_NS}"><channel><torznab:response offset="0" total="6"/></channel></rss>'.encode('utf-8'),
    ):
        try:
            _assert_torznab_response(bad_resp_xml, 3, 6, 'selftest-resp-bad')
        except RuntimeError:
            pass
        else:
            raise AssertionError('torznab:response check accepted missing or mismatched offset/total')


def _relative_url(url_str):
    parts = urlsplit(url_str)
    return parts.path + ('?' + parts.query if parts.query else '')


def _fetch_upstream_snapshot(provider, expected_total):
    ns_key = 'nz' if provider.protocol == 'newznab' else 'tz'
    ns_uri = rif.NEWZNAB_NS if provider.protocol == 'newznab' else rif.TORZNAB_NS
    st, _, xml_bytes = rif._http_get(
        provider.base,
        '/api?' + urlencode({'t': 'search', 'apikey': provider.key, 'q': 'Night Ferry', 'limit': 50}),
    )
    require(st == 200, f'upstream search failed for {provider.name}: {st}')
    root = ET.fromstring(xml_bytes)
    resp = root.find(f'./channel/{ns_key}:response', {ns_key: ns_uri})
    require(
        resp is not None and resp.attrib.get('total') == str(expected_total),
        f'unexpected upstream total for {provider.name}',
    )
    items = _parse_rss_items(xml_bytes)
    require(len(items) == expected_total, f'unexpected upstream item count for {provider.name}')
    payloads = {}
    titles = []
    for title, _, enc_url in items:
        dl_st, _, dl_bytes = rif._http_get(provider.base, _relative_url(enc_url))
        require(dl_st == 200, f'upstream download failed for {provider.name}')
        payloads[title] = dl_bytes
        titles.append(title)
    return titles, payloads


class _Harness:
    def __init__(self, port, north, south, admin_token, torznab_key, protocol):
        self.port = port
        self.north = north
        self.south = south
        self.admin_token = admin_token
        self.torznab_key = torznab_key
        self.protocol = protocol
        self.expected_proto = 'usenet' if protocol == 'newznab' else 'torrent'
        self.expected_mime = 'application/x-nzb' if protocol == 'newznab' else 'application/x-bittorrent'
        self.slot_map = _slot_map_for((north, south))
        self._secrets = (
            north.key,
            south.key,
            north.base,
            south.base,
            urlsplit(north.base).netloc,
            urlsplit(south.base).netloc,
            admin_token,
            torznab_key,
        )

    def _assert_no_secrets(self, text):
        require(all(s not in text for s in self._secrets), 'sensitive token or endpoint leaked')

    def sanitize(self, text):
        return _sanitize_text(text, self._secrets)

    def prowlarr_get(self, path, expected=200, auth=True):
        headers = {'Authorization': 'Bearer ' + self.admin_token} if auth else {}
        status, resp_headers, body = vpd._raw_http(self.port, 'GET', V1 + path, headers)
        body_text = body.decode('utf-8', errors='replace')
        self._assert_no_secrets(body_text)
        safe_path = self.sanitize(path.split('?')[0])
        snippet = self.sanitize(body_text.strip().replace('\n', ' ')[:200])
        require(status == expected, f'unexpected Prowlarr HTTP {status} for {safe_path}: {snippet}')
        return resp_headers, body

    def torznab_get(self, path, headers=None, expected=200):
        status, resp_headers, body = vpd._raw_http(self.port, 'GET', path, headers or {})
        body_text = body.decode('utf-8', errors='replace')
        self._assert_no_secrets(body_text)
        safe_path = self.sanitize(path.split('?')[0])
        snippet = self.sanitize(body_text.strip().replace('\n', ' ')[:200])
        require(status == expected, f'unexpected Torznab HTTP {status} for {safe_path}: {snippet}')
        return resp_headers, body


def _run_verification(binary, protocol):
    os.umask(0o077)
    admin_token = secrets.token_hex(32)
    torznab_key = secrets.token_hex(24)
    port = vpd._free_port()

    with tempfile.TemporaryDirectory(prefix='monarr-ref-') as tmp:
        root = Path(tmp)
        for sub in ('data', 'downloads', 'media', 'staging', 'home', 'tmp'):
            d = root / sub
            d.mkdir(mode=0o700)
            os.chmod(d, 0o700)

        with ExitStack() as stack:
            north = stack.enter_context(rif.Provider('north', protocol))
            south = stack.enter_context(rif.Provider('south', protocol))

            # Capture exact upstream XML titles & payload bytes at gen=0 and gen=1, then reset counters.
            north_g0, north_p0 = _fetch_upstream_snapshot(north, 3)
            south_g0, south_p0 = _fetch_upstream_snapshot(south, 3)
            north.generation = 1
            south.generation = 1
            north_g1, north_p1 = _fetch_upstream_snapshot(north, 4)
            south_g1, south_p1 = _fetch_upstream_snapshot(south, 4)
            north.generation = 0
            south.generation = 0
            north.searches = 0
            south.searches = 0
            north.downloads = 0
            south.downloads = 0

            payload_by_title = {**north_p0, **south_p0, **north_p1, **south_p1}
            base_cfg = vpd._standalone_config(root, port, admin_token, torznab_key)
            cfg_text = _configure_monarr(base_cfg, (north, south), protocol)
            cfg_path = root / 'monarr.toml'
            cfg_path.write_text(cfg_text)
            os.chmod(cfg_path, 0o600)

            log_path = root / 'daemon.log'
            with open(log_path, 'wb') as log_f:
                proc = sp.Popen(
                    [str(binary), '-c', str(cfg_path), 'serve'],
                    stdin=sp.DEVNULL,
                    stdout=log_f,
                    stderr=log_f,
                    cwd=str(root),
                    env=_isolated_env(root / 'home', root / 'tmp'),
                )
                h = _Harness(port, north, south, admin_token, torznab_key, protocol)
                try:
                    vpd._wait_livez(port, proc)

                    # 1. Prowlarr-compatible per-indexer and aggregate search
                    h.prowlarr_get('search?query=Night+Ferry', expected=401, auth=False)
                    h.prowlarr_get('search?' + urlencode({'query': 'Night Ferry', 'indexerIds': 'unknown-provider'}), expected=400)

                    hdrs_n, body_n = h.prowlarr_get(
                        'search?' + urlencode({'query': 'Night Ferry', 'type': 'tvsearch', 'indexerIds': 'north'})
                    )
                    rows_n = json.loads(body_n)
                    require(hdrs_n.get('x-total-count') == '3', 'prowlarr north total mismatch')
                    _assert_prowlarr_rows(rows_n, north_g0, ('north',), None, h.expected_proto, h.slot_map, 'prowlarr north',
                                          name_by_provider=_PUBLIC_NAMES)
                    north_id = rows_n[0]['indexerId']

                    hdrs_s, body_s = h.prowlarr_get(
                        'search?' + urlencode({'query': 'Night Ferry', 'type': 'tvsearch', 'indexerIds': 'south'})
                    )
                    rows_s = json.loads(body_s)
                    require(hdrs_s.get('x-total-count') == '3', 'prowlarr south total mismatch')
                    _assert_prowlarr_rows(rows_s, south_g0, ('south',), None, h.expected_proto, h.slot_map, 'prowlarr south',
                                          name_by_provider=_PUBLIC_NAMES)
                    south_id = rows_s[0]['indexerId']
                    require(north_id != south_id, 'distinct providers collided on numeric indexerId')
                    id_by_provider = {'north': north_id, 'south': south_id}

                    hdrs_all, body_all = h.prowlarr_get(
                        'search?' + urlencode({'query': 'Night Ferry', 'type': 'tvsearch'})
                    )
                    rows_all = json.loads(body_all)
                    titles_all = [r['title'] for r in rows_all]
                    require(hdrs_all.get('x-total-count') == '6', 'prowlarr aggregate total mismatch')
                    _assert_prowlarr_rows(
                        rows_all, north_g0 + south_g0, ('north', 'south'), id_by_provider,
                        h.expected_proto, h.slot_map, 'prowlarr aggregate gen=0',
                        name_by_provider=_PUBLIC_NAMES,
                    )

                    hdrs_comma, body_comma = h.prowlarr_get(
                        'search?' + urlencode({'query': 'Night Ferry', 'type': 'tvsearch', 'indexerIds': 'north,south'})
                    )
                    rows_comma = json.loads(body_comma)
                    require(hdrs_comma.get('x-total-count') == '6', 'prowlarr comma total mismatch')
                    _assert_prowlarr_rows(
                        rows_comma, north_g0 + south_g0, ('north', 'south'), id_by_provider,
                        h.expected_proto, h.slot_map, 'prowlarr comma gen=0',
                        name_by_provider=_PUBLIC_NAMES,
                    )
                    require([r['title'] for r in rows_comma] == titles_all, 'comma indexerIds order mismatch')

                    # Attachment bytes via Prowlarr + cross-provider refusal
                    pick_n, pick_s = rows_n[0], rows_s[0]
                    dl_nh, dl_nb = h.prowlarr_get(f'download/{north_id}/{pick_n["guid"]}')
                    dl_sh, dl_sb = h.prowlarr_get(f'download/{south_id}/{pick_s["guid"]}')
                    require(dl_nh.get('content-type', '').startswith(h.expected_mime)
                            and dl_nb == payload_by_title[pick_n['title']], 'prowlarr north attachment bytes mismatch')
                    require(dl_sh.get('content-type', '').startswith(h.expected_mime)
                            and dl_sb == payload_by_title[pick_s['title']], 'prowlarr south attachment bytes mismatch')
                    h.prowlarr_get(f'download/{south_id}/{pick_n["guid"]}', expected=404)

                    # 2. Torznab caps, per-ID, aggregate, wrong scope, and attachments
                    tn_hdrs = {'x-api-key': torznab_key}
                    h.torznab_get('/torznab/all/api?t=caps', expected=401)
                    h.torznab_get('/torznab/all/api?t=caps', headers={'x-api-key': admin_token}, expected=401)
                    for scope_id in ('all', 'north', 'south'):
                        _, caps_xml = h.torznab_get(f'/torznab/{scope_id}/api?t=caps', headers=tn_hdrs)
                        require(ET.fromstring(caps_xml).tag == 'caps', f'invalid caps XML for {scope_id}')

                    h.torznab_get('/torznab/unknown-provider/api?' + urlencode({'t': 'search', 'q': 'Night Ferry'}),
                                  headers=tn_hdrs, expected=404)

                    _, tn_n_xml = h.torznab_get('/torznab/north/api?' + urlencode({'t': 'search', 'q': 'Night Ferry'}),
                                                headers=tn_hdrs)
                    _, tn_n_total = _assert_torznab_response(tn_n_xml, 0, 3, 'torznab north')
                    tn_n_items = _parse_rss_entries(tn_n_xml)
                    _assert_torznab_entries(tn_n_items, north_g0, ('north',), h.slot_map, 'torznab north')
                    require([t for t, _, _, _ in tn_n_items] == north_g0, 'torznab north mismatch')
                    north_g0_guids = [g for _, g, _, _ in tn_n_items]

                    _, tn_s_xml = h.torznab_get('/torznab/south/api?' + urlencode({'t': 'search', 'q': 'Night Ferry'}),
                                                headers=tn_hdrs)
                    _, tn_s_total = _assert_torznab_response(tn_s_xml, 0, 3, 'torznab south')
                    tn_s_items = _parse_rss_entries(tn_s_xml)
                    _assert_torznab_entries(tn_s_items, south_g0, ('south',), h.slot_map, 'torznab south')
                    require([t for t, _, _, _ in tn_s_items] == south_g0, 'torznab south mismatch')
                    south_g0_guids = [g for _, g, _, _ in tn_s_items]

                    _, tn_all_xml = h.torznab_get('/torznab/all/api?' + urlencode({'t': 'search', 'q': 'Night Ferry'}),
                                                  headers=tn_hdrs)
                    _, tn_all_total = _assert_torznab_response(tn_all_xml, 0, 6, 'torznab/all gen=0')
                    tn_all_items = _parse_rss_entries(tn_all_xml)
                    _assert_torznab_entries(
                        tn_all_items, north_g0 + south_g0, ('north', 'south'), h.slot_map, 'torznab/all gen=0',
                    )
                    tn_all_titles = [t for t, _, _, _ in tn_all_items]
                    tn_all_guids = [g for _, g, _, _ in tn_all_items]
                    require([g for g in tn_all_guids if g.startswith('north:')] == north_g0_guids,
                            'torznab/all gen=0 north ordered IDs mismatch')
                    require([g for g in tn_all_guids if g.startswith('south:')] == south_g0_guids,
                            'torznab/all gen=0 south ordered IDs mismatch')

                    # Attachment bytes via Torznab + auth + cross-provider refusal
                    n_rel = _relative_url(tn_n_items[0][2])
                    s_rel = _relative_url(tn_s_items[0][2])
                    h.torznab_get(n_rel, expected=401)
                    dl_tn_nh, dl_tn_nb = h.torznab_get(n_rel, headers=tn_hdrs)
                    dl_tn_sh, dl_tn_sb = h.torznab_get(s_rel, headers=tn_hdrs)
                    require(dl_tn_nh.get('content-type', '').startswith(h.expected_mime)
                            and dl_tn_nb == payload_by_title[tn_n_items[0][0]], 'torznab north attachment mismatch')
                    require(dl_tn_sh.get('content-type', '').startswith(h.expected_mime)
                            and dl_tn_sb == payload_by_title[tn_s_items[0][0]], 'torznab south attachment mismatch')
                    h.torznab_get(n_rel.replace('/torznab/north/download', '/torznab/south/download', 1),
                                  headers=tn_hdrs, expected=404)

                    # 3. Overlapping walks after .generation=1 mutation
                    q_n_before, q_s_before = north.searches, south.searches
                    _, wa1_xml = h.torznab_get(
                        '/torznab/all/api?' + urlencode({'t': 'search', 'q': 'Night Ferry', 'offset': 0, 'limit': 3, 'walkId': 'walkA'}),
                        headers=tn_hdrs,
                    )
                    wa1_off, wa1_total = _assert_torznab_response(wa1_xml, 0, 6, 'torznab walkA page 1')
                    wa1 = _parse_rss_entries(wa1_xml)
                    require(len(wa1) == 3 and north.searches == q_n_before + 1 and south.searches == q_s_before + 1,
                            'walkA page 1 count/query mismatch')

                    north.generation = 1
                    south.generation = 1

                    _, wb1_xml = h.torznab_get(
                        '/torznab/all/api?' + urlencode({'t': 'search', 'q': 'Night Ferry', 'offset': 0, 'limit': 4, 'walkId': 'walkB'}),
                        headers=tn_hdrs,
                    )
                    wb1_off, wb1_total = _assert_torznab_response(wb1_xml, 0, 8, 'torznab walkB page 1')
                    wb1 = _parse_rss_entries(wb1_xml)
                    require(len(wb1) == 4 and north.searches == q_n_before + 2 and south.searches == q_s_before + 2,
                            'walkB page 1 count/query mismatch')

                    _, wa2_xml = h.torznab_get(
                        '/torznab/all/api?' + urlencode({'t': 'search', 'q': 'Night Ferry', 'offset': 3, 'limit': 3, 'walkId': 'walkA'}),
                        headers=tn_hdrs,
                    )
                    wa2_off, wa2_total = _assert_torznab_response(wa2_xml, 3, 6, 'torznab walkA page 2')
                    require(north.searches == q_n_before + 2 and south.searches == q_s_before + 2,
                            'walkA continuation triggered unexpected provider queries')
                    wa2 = _parse_rss_entries(wa2_xml)
                    wa_items = wa1 + wa2
                    _assert_torznab_entries(
                        wa_items, north_g0 + south_g0, ('north', 'south'), h.slot_map, 'torznab walkA gen=0',
                    )
                    wa_titles = [t for t, _, _, _ in wa_items]
                    wa_guids = [g for _, g, _, _ in wa_items]
                    require(wa_titles == tn_all_titles, 'walkA gen=0 order/content drifted from torznab/all gen=0')
                    require(wa_guids == tn_all_guids, 'walkA gen=0 ordered IDs drifted from torznab/all gen=0')

                    _, wb2_xml = h.torznab_get(
                        '/torznab/all/api?' + urlencode({'t': 'search', 'q': 'Night Ferry', 'offset': 4, 'limit': 4, 'walkId': 'walkB'}),
                        headers=tn_hdrs,
                    )
                    wb2_off, wb2_total = _assert_torznab_response(wb2_xml, 4, 8, 'torznab walkB page 2')
                    wb2 = _parse_rss_entries(wb2_xml)
                    wb_items = wb1 + wb2
                    _assert_torznab_entries(
                        wb_items, north_g1 + south_g1, ('north', 'south'), h.slot_map, 'torznab walkB gen=1',
                    )
                    wb_titles = [t for t, _, _, _ in wb_items]
                    wb_guids = [g for _, g, _, _ in wb_items]
                    require(north.searches == q_n_before + 2 and south.searches == q_s_before + 2,
                            'walk continuation triggered unexpected provider queries')

                    # Torznab unpaged replay at gen=1 must match walkB order & content
                    _, tn_g1_xml = h.torznab_get(
                        '/torznab/all/api?' + urlencode({'t': 'search', 'q': 'Night Ferry'}),
                        headers=tn_hdrs,
                    )
                    _, tn_g1_total = _assert_torznab_response(tn_g1_xml, 0, 8, 'torznab/all gen=1')
                    tn_g1_items = _parse_rss_entries(tn_g1_xml)
                    _assert_torznab_entries(
                        tn_g1_items, north_g1 + south_g1, ('north', 'south'), h.slot_map, 'torznab/all gen=1',
                    )
                    require([t for t, _, _, _ in tn_g1_items] == wb_titles,
                            'torznab/all gen=1 order diverged from walkB')
                    require([g for _, g, _, _ in tn_g1_items] == wb_guids,
                            'torznab/all gen=1 ordered IDs diverged from walkB')
                    require(set(wa_guids).issubset(set(wb_guids)) and len(set(wb_guids) - set(wa_guids)) == 2,
                            'gen=1 ordered IDs did not add exactly 2 extra releases over gen=0')
                    require(north.searches == q_n_before + 3 and south.searches == q_s_before + 3,
                            'torznab gen=1 unpaged query count mismatch')

                    # Verify extra attachment bytes via Torznab
                    for title, _, enc_url, _ in wb_items:
                        if _slot_for_title(title) == 'extra':
                            _, extra_bytes = h.torznab_get(_relative_url(enc_url), headers=tn_hdrs)
                            require(extra_bytes == payload_by_title[title], 'extra slot attachment bytes mismatch')

                    # Negative walk controls (malformed, missing, and cross-scope)
                    h.torznab_get('/torznab/all/api?' + urlencode({'t': 'search', 'q': 'Night Ferry', 'offset': 0, 'limit': 3, 'walkId': 'bad walk!'}),
                                  headers=tn_hdrs, expected=400)
                    h.torznab_get('/torznab/all/api?' + urlencode({'t': 'search', 'q': 'Night Ferry', 'offset': 3, 'limit': 3, 'walkId': 'missing-walk'}),
                                  headers=tn_hdrs, expected=409)
                    h.torznab_get('/torznab/north/api?' + urlencode({'t': 'search', 'q': 'Night Ferry', 'offset': 3, 'limit': 3, 'walkId': 'walkA'}),
                                  headers=tn_hdrs, expected=409)
                    require(north.searches == q_n_before + 3 and south.searches == q_s_before + 3,
                            'negative walk controls triggered unexpected provider queries')

                    # Prowlarr paged walk at gen=1
                    pw1_hdrs, pw1_body = h.prowlarr_get(
                        'search?' + urlencode({'query': 'Night Ferry', 'type': 'tvsearch', 'offset': 0, 'limit': 4, 'walkId': 'pWalk1'})
                    )
                    pw2_hdrs, pw2_body = h.prowlarr_get(
                        'search?' + urlencode({'query': 'Night Ferry', 'type': 'tvsearch', 'offset': 4, 'limit': 4, 'walkId': 'pWalk1'})
                    )
                    pw_rows = json.loads(pw1_body) + json.loads(pw2_body)
                    pw_titles = [r['title'] for r in pw_rows]
                    require(pw1_hdrs.get('x-total-count') == '8' and pw2_hdrs.get('x-total-count') == '8',
                            'prowlarr gen=1 walk total mismatch')
                    _assert_prowlarr_rows(
                        pw_rows, north_g1 + south_g1, ('north', 'south'), id_by_provider,
                        h.expected_proto, h.slot_map, 'prowlarr gen=1 walk',
                        name_by_provider=_PUBLIC_NAMES,
                    )
                    require(north.searches == q_n_before + 4 and south.searches == q_s_before + 4,
                            'prowlarr walk query count mismatch')

                    # Prowlarr unpaged replay at gen=1 must match pWalk1 order & content
                    pw_g1_hdrs, pw_g1_body = h.prowlarr_get(
                        'search?' + urlencode({'query': 'Night Ferry', 'type': 'tvsearch'})
                    )
                    pw_g1_rows = json.loads(pw_g1_body)
                    require(pw_g1_hdrs.get('x-total-count') == '8', 'prowlarr gen=1 unpaged total mismatch')
                    _assert_prowlarr_rows(
                        pw_g1_rows, north_g1 + south_g1, ('north', 'south'), id_by_provider,
                        h.expected_proto, h.slot_map, 'prowlarr gen=1 unpaged',
                        name_by_provider=_PUBLIC_NAMES,
                    )
                    require([r['title'] for r in pw_g1_rows] == pw_titles,
                            'prowlarr gen=1 unpaged order diverged from pWalk1')
                    require(north.searches == q_n_before + 5 and south.searches == q_s_before + 5,
                            'prowlarr gen=1 unpaged query count mismatch')

                    # 4. Provider usage & indexerstats
                    _, stats_body = h.prowlarr_get(f'indexerstats?protocols={h.expected_proto}')
                    stats_txt = stats_body.decode('utf-8')
                    _assert_indexer_stats(
                        stats_txt,
                        {
                            north_id: (_PUBLIC_NAMES['north'], north.searches),
                            south_id: (_PUBLIC_NAMES['south'], south.searches),
                        },
                        ('north', 'south'),
                    )
                    other_proto = 'torrent' if h.expected_proto == 'usenet' else 'usenet'
                    _, other_stats = h.prowlarr_get(f'indexerstats?protocols={other_proto}')
                    require(json.loads(other_stats) == {'indexers': [], 'userAgents': [], 'hosts': []},
                            'unrelated protocol appeared in indexerstats')

                    pw_g0_slots = _slots_of(titles_all, h.slot_map)
                    tn_g0_slots = _slots_of(tn_all_titles, h.slot_map)
                    pw_g1_slots = _slots_of(pw_titles, h.slot_map)
                    tn_g1_slots = _slots_of(wb_titles, h.slot_map)
                    g0_diffs = [
                        f'{idx}:{pw_s}!={tn_s}'
                        for idx, (pw_s, tn_s) in enumerate(zip(pw_g0_slots, tn_g0_slots))
                        if pw_s != tn_s
                    ]
                    g1_diffs = [
                        f'{idx}:{pw_s}!={tn_s}'
                        for idx, (pw_s, tn_s) in enumerate(zip(pw_g1_slots, tn_g1_slots))
                        if pw_s != tn_s
                    ]
                    print(f'PASS reference_monarr protocol={protocol} north_searches={north.searches} south_searches={south.searches} north_downloads={north.downloads} south_downloads={south.downloads}')
                    print(f'SLOTS prowlarr gen0 count={len(pw_g0_slots)} order={",".join(pw_g0_slots)}')
                    print(f'SLOTS torznab  gen0 count={len(tn_g0_slots)} order={",".join(tn_g0_slots)}')
                    print(f'SLOTS prowlarr gen1 count={len(pw_g1_slots)} order={",".join(pw_g1_slots)}')
                    print(f'SLOTS torznab  gen1 count={len(tn_g1_slots)} order={",".join(tn_g1_slots)}')
                    print(f'ORDER_DIFF gen0 count={len(g0_diffs)} diffs={",".join(g0_diffs) or "none"}')
                    print(f'ORDER_DIFF gen1 count={len(g1_diffs)} diffs={",".join(g1_diffs) or "none"}')
                    print(
                        f'XML_TOTALS north={tn_n_total} south={tn_s_total} '
                        f'all_gen0={tn_all_total} walkA_p1={wa1_total}@{wa1_off} walkA_p2={wa2_total}@{wa2_off} '
                        f'walkB_p1={wb1_total}@{wb1_off} walkB_p2={wb2_total}@{wb2_off} all_gen1={tn_g1_total}'
                    )
                except Exception as exc:
                    raise RuntimeError(h.sanitize(exc)) from None
                finally:
                    if proc.poll() is None:
                        proc.terminate()
                        try:
                            proc.wait(timeout=15)
                        except sp.TimeoutExpired:
                            proc.kill()
                            proc.wait()
                    if proc.returncode != 0:
                        tail = ''
                        if log_path.is_file():
                            tail_lines = log_path.read_text(errors='replace').splitlines()[-10:]
                            tail = ' | log_tail=' + h.sanitize(' // '.join(tail_lines))
                        require(False, f'monarr exited with {proc.returncode}{tail}')


def main(argv=None):
    parser = argparse.ArgumentParser(description='Replay reference Newznab/Torznab providers in isolated Monarr.')
    parser.add_argument('--binary', default=os.environ.get('MONARR_BIN', ''),
                        help='Absolute path to local monarr executable.')
    parser.add_argument('--protocol', choices=('newznab', 'torznab'), required=True,
                        help='Reference provider protocol to replay.')
    args = parser.parse_args(argv)
    if not __debug__ or sys.flags.optimize != 0:
        raise SystemExit('refusing to run with -O (assertions disabled)')
    if not hasattr(os, 'geteuid') or os.geteuid() == 0:
        raise SystemExit('refusing to run as root')
    if sys.platform not in ('darwin', 'linux'):
        raise SystemExit(f'unsupported platform: {sys.platform}')
    binary = Path(args.binary)
    if not args.binary or not binary.is_absolute() or not binary.is_file() or not os.access(binary, os.X_OK):
        raise SystemExit('--binary (or MONARR_BIN) must be an existing executable absolute path')
    _verify_helpers()
    _run_verification(binary, args.protocol)


if __name__ == '__main__':
    main()
