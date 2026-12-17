"""A local Newznab source and a separate Prowlarr v1 consumer for the retry trial,
plus standalone isolated daemon exercises (--multi-provider, --quota-walk) with
observed direct requests and a silent predecessor recorder."""
import argparse
from contextlib import ExitStack, closing
from http.client import HTTPConnection, HTTPException
from http.server import BaseHTTPRequestHandler, HTTPServer, ThreadingHTTPServer
import json
import os
from pathlib import Path
import re
import secrets
import socket
import subprocess as sp
import sys
import tempfile
import threading
import time
from urllib.parse import parse_qs, urlencode, urlsplit
import xml.etree.ElementTree as ET

TITLE = 'Night.Ferry.S01E01.1080p.WEB-DL-GRP'
V1 = '/prowlarr/api/v1/'
HOST = '127.0.0.1'


def require(ok, reason):
    if not ok:
        raise RuntimeError(reason)


def _make_nzb(tag, size):
    return (
        '<?xml version="1.0"?><nzb xmlns="http://www.newzbin.com/DTD/2003/nzb">'
        f'<file poster="fixture@example.invalid" date="1600000000" subject="{tag}">'
        '<groups><group>alt.binaries.test</group></groups><segments>'
        f'<segment number="1" bytes="{size}">{tag}@fixture.invalid</segment>'
        '</segments></file></nzb>'
    ).encode()


class Feed(BaseHTTPRequestHandler):
    def log_message(self, *args):
        pass

    def do_GET(self):
        run = self.server
        url = urlsplit(self.path)
        args = parse_qs(url.query, keep_blank_values=True)
        if self.client_address[0] != HOST or self.headers.get('Host') != run.address:
            run.rejected = True
            self.send_error(403)
            return
        if (url.path == '/indexer' and args.get('t') in (['search'], ['tvsearch'])
                and args.get('apikey') == [run.key] and args.get('q') == ['Night Ferry']):
            run.searches += 1
            mime = 'application/rss+xml'
            items_fn = getattr(run, 'current_items', None)
            if items_fn is not None:
                chunks = []
                for item in items_fn():
                    chunks.append(
                        f'<item><title>{item["title"]}</title>'
                        f'<guid>{item["guid"]}</guid>'
                        f'<pubDate>{item["pub_date"]}</pubDate>'
                        f'<link>http://{run.address}/document?apikey={item["doc_token"]}</link>'
                        f'<size>{item["size"]}</size>'
                        '<category>5000</category></item>'
                    )
                data = ('<rss><channel>' + ''.join(chunks) + '</channel></rss>').encode()
            else:
                data = (f'<rss><channel><item><title>{TITLE}</title>'
                        f'<guid>private-{run.key}</guid>'
                        f'<link>http://{run.address}/document?apikey={run.document}</link>'
                        '<size>1800000000</size></item></channel></rss>').encode()
        elif url.path == '/document':
            doc_fn = getattr(run, 'document_for', None)
            tok = (args.get('apikey') or [None])[0]
            if doc_fn is not None and list(args.keys()) == ['apikey'] and tok is not None:
                payload = doc_fn(tok)
                if payload is None:
                    run.rejected = True
                    self.send_error(403)
                    return
                run.documents += 1
                mime, data = 'application/x-nzb', payload
            elif args == {'apikey': [run.document]}:
                run.documents += 1
                mime, data = 'application/x-nzb', run.nzb
            else:
                run.rejected = True
                self.send_error(403)
                return
        else:
            run.rejected = True
            self.send_error(403)
            return
        self.send_response(200)
        self.send_header('Content-Type', mime)
        self.send_header('Content-Length', str(len(data)))
        self.end_headers()
        self.wfile.write(data)


class Delivery(HTTPServer):
    def __init__(self, nzb, api):
        super().__init__(('127.0.0.1', 0), Feed)
        self.address = f'127.0.0.1:{self.server_port}'
        self.key, self.document = secrets.token_hex(20), secrets.token_hex(20)
        self.api, self.nzb = api, nzb
        self.documents = self.searches = 0
        self.rejected = False

    def configure(self, text):
        require(text.count('indexers=false') == 1, 'ambiguous module config')
        return text.replace('indexers=false', 'indexers=true') + f"""
[[indexers]]
id="night-feed"
name="Night feed"
kind="newznab"
url="http://{self.address}/indexer"
api_key="{self.key}"
enabled=true
categories=[5000]
burst=16
"""

    def call(self, path, data=None, expected=200):
        result = self.api(V1 + path, data, expected)
        require(not self.rejected, 'unexpected provider request')
        require(all(secret not in json.dumps(result) for secret in
                    (self.key, self.document, self.address, 'private-')),
                'private reference escaped provider')
        return result

    def submit(self, job):
        clients = self.call('downloadclient')
        require(len(clients) == 1 and clients[0]['name'] == 'fixture'
                and clients[0]['protocol'] == 'usenet', 'unexpected client projection')
        results = self.call('search?' + urlencode(dict(query='Night Ferry',
                            type='tvsearch', indexerIds='night-feed')))
        require(self.searches == 1 and len(results) == 1 and results[0]['title'] == TITLE,
                'expected one query and one result')
        chosen = results[0]
        self.provider = chosen['indexerId']
        guid = chosen['guid']
        require(re.fullmatch('[a-f0-9]{32}', guid)
                and chosen['downloadUrl'] == f'{V1}download/{self.provider}/{guid}',
                'unexpected opaque release identity')
        self.grab = dict(indexerId=self.provider, guid=guid, category='tv',
                         downloadClientId=clients[0]['id'], protocol='usenet')
        self.call('search', dict(self.grab, guid='0' * 32), expected=404)
        require(not self.documents, 'forged reference read the release')
        accepted = self.call('search', self.grab)
        require(accepted['accepted'] and accepted['receipt']['historyRecorded']
                and accepted['receipt']['jobId'] == job and accepted['receipt']['instanceId'] == 'fixture'
                and accepted['downloadClientId'] == self.grab['downloadClientId']
                and accepted['guid'] == guid and self.documents == 1, 'unconfirmed delivery')
        self.history = self.snapshot(job)
        print('PASS one authenticated Newznab search, forged GUID refused, delivery to selected numeric client ID')

    def snapshot(self, job):
        page = self.call('history?page=1&pageSize=10')
        require(page['totalRecords'] == len(page['records']) == 2, 'unexpected history count')
        grab, query = page['records']
        require(grab['eventType'] == 'releaseGrabbed' and grab['data']['grabTitle'] == TITLE
                and grab['downloadId'] == job and grab['successful']
                and query['eventType'] == 'indexerQuery' and query['data']['queryResults'] == '1'
                and query['successful'] and grab['indexerId'] == query['indexerId'] == self.provider
                and grab['id'] != query['id'], 'wrong search or grab history')
        require(self.call('history/since?' + urlencode({'date': query['date']})) == [query, grab],
                'unstable inclusive history')
        require(self.call(f'history/indexer?indexerId={self.provider}&eventType=1') == [grab]
                and self.call('history?downloadId=' + job)['records'] == [grab],
                'unstable provider or download filter')
        summary = self.call(f'indexerstats?protocols=usenet&indexers={self.provider}')
        require(len(summary['indexers']) == 1
                and summary['indexers'][0]['indexerId'] == self.provider
                and 'monarrId' not in summary['indexers'][0] and 'night-feed' not in json.dumps(summary)
                and summary['indexers'][0]['numberOfQueries'] == 1
                and summary['indexers'][0]['numberOfGrabs'] == 1
                and summary['indexers'][0]['numberOfFailedGrabs'] == 0
                and summary['userAgents'] == [dict(userAgent='', numberOfQueries=1, numberOfGrabs=1)]
                and summary['hosts'] == [dict(host='', numberOfQueries=1, numberOfGrabs=1)],
                'provider counts disagree with the history ledger')
        require(self.call('indexerstats?protocols=torrent') ==
                dict(indexers=[], userAgents=[], hosts=[]), 'unrelated protocol appeared in statistics')
        return page, summary

    def reopened(self, job):
        self.call('search', self.grab, expected=404)
        require(self.snapshot(job) == self.history and self.documents == self.searches == 1,
                'reopen changed history or refetched the release')
        print('PASS stable statistics, history and download identity across retry and restart, expired GUID refused')


class ProviderFeed(HTTPServer):
    def __init__(self, feed_id, name, generations, max_queries_per_hour=None, interactive_reserve=None):
        super().__init__((HOST, 0), Feed)
        self.feed_id = feed_id
        self.name = name
        self.address = f'{HOST}:{self.server_port}'
        self.key = secrets.token_hex(20)
        self.document = secrets.token_hex(20)
        self.nzb = b''
        self.generations = generations
        self.generation = 1
        self.max_queries_per_hour = max_queries_per_hour
        self.interactive_reserve = interactive_reserve
        self._docs = {
            item['doc_token']: item['nzb']
            for items in generations.values()
            for item in items
        }
        self.searches = 0
        self.documents = 0
        self.rejected = False

    def current_items(self):
        return self.generations[self.generation]

    def document_for(self, token):
        return self._docs.get(token)

    def indexer_toml(self):
        extra = ''
        if self.max_queries_per_hour is not None:
            extra += f'max_queries_per_hour={self.max_queries_per_hour}\n'
        if self.interactive_reserve is not None:
            extra += f'interactive_reserve={self.interactive_reserve}\n'
        return f"""
[[indexers]]
id="{self.feed_id}"
name="{self.name}"
kind="newznab"
url="http://{self.address}/indexer"
api_key="{self.key}"
enabled=true
categories=[5000]
burst=16
{extra}"""

    def secrets(self):
        return (self.key, self.document, self.address, 'private-', *self._docs.keys())


class MultiProvider:
    def __init__(self, raw_http, admin_token, torznab_key):
        self.raw_http = raw_http
        self.admin_token = admin_token
        self.torznab_key = torznab_key
        self.alpha = ProviderFeed('alpha-feed', 'Alpha feed', self._build_generations('Alpha', 1024))
        self.beta = ProviderFeed('beta-feed', 'Beta feed', self._build_generations('Beta', 2048))
        self.nzb_by_title = {
            item['title']: item['nzb']
            for feed in (self.alpha, self.beta)
            for items in feed.generations.values()
            for item in items
        }

    @staticmethod
    def _build_generations(label, base_size):
        alpha_offset = 1 if label == 'Alpha' else 0
        return {
            1: [
                {
                    'title': f'Night.Ferry.S01E01.{label}.Gen1.1080p.WEB-DL-GRP',
                    'guid': f'private-{label.lower()}-g1-1-{secrets.token_hex(6)}',
                    'pub_date': f'Sat, 12 Dec 2026 12:0{3 + alpha_offset}:00 +0000',
                    'doc_token': secrets.token_hex(16),
                    'size': base_size + 101,
                    'nzb': _make_nzb(f'{label.lower()}-g1-1', base_size + 101),
                },
                {
                    'title': f'Night.Ferry.S01E02.{label}.Gen1.1080p.WEB-DL-GRP',
                    'guid': f'private-{label.lower()}-g1-2-{secrets.token_hex(6)}',
                    'pub_date': f'Sat, 12 Dec 2026 12:0{1 + alpha_offset}:00 +0000',
                    'doc_token': secrets.token_hex(16),
                    'size': base_size + 102,
                    'nzb': _make_nzb(f'{label.lower()}-g1-2', base_size + 102),
                },
            ],
            2: [
                {
                    'title': f'Night.Ferry.S01E03.{label}.Gen2.1080p.WEB-DL-GRP',
                    'guid': f'private-{label.lower()}-g2-1-{secrets.token_hex(6)}',
                    'pub_date': f'Sat, 12 Dec 2026 13:0{3 + alpha_offset}:00 +0000',
                    'doc_token': secrets.token_hex(16),
                    'size': base_size + 201,
                    'nzb': _make_nzb(f'{label.lower()}-g2-1', base_size + 201),
                },
                {
                    'title': f'Night.Ferry.S01E04.{label}.Gen2.1080p.WEB-DL-GRP',
                    'guid': f'private-{label.lower()}-g2-2-{secrets.token_hex(6)}',
                    'pub_date': f'Sat, 12 Dec 2026 13:0{1 + alpha_offset}:00 +0000',
                    'doc_token': secrets.token_hex(16),
                    'size': base_size + 202,
                    'nzb': _make_nzb(f'{label.lower()}-g2-2', base_size + 202),
                },
            ],
        }

    def configure(self, text):
        require(text.count('indexers=false') == 1, 'ambiguous module config')
        return (
            text.replace('indexers=false', 'indexers=true')
            + self.alpha.indexer_toml()
            + self.beta.indexer_toml()
        )

    def _assert_no_secrets(self, text):
        guarded = (
            *self.alpha.secrets(),
            *self.beta.secrets(),
            self.admin_token,
            self.torznab_key,
        )
        require(all(secret not in text for secret in guarded), 'private credential or endpoint leaked')

    def prowlarr_get(self, path, expected=200, auth=True):
        headers = {'Authorization': 'Bearer ' + self.admin_token} if auth else {}
        status, resp_headers, body = self.raw_http('GET', V1 + path, headers)
        require(status == expected, f'unexpected Prowlarr HTTP {status} for {path.split("?")[0]}')
        require(not self.alpha.rejected and not self.beta.rejected, 'unexpected provider request')
        self._assert_no_secrets(body.decode('utf-8', errors='replace'))
        return resp_headers, body

    def torznab_get(self, path, headers=None, expected=200):
        status, resp_headers, body = self.raw_http('GET', path, headers or {})
        require(status == expected, f'unexpected Torznab HTTP {status} for {path.split("?")[0]}')
        require(not self.alpha.rejected and not self.beta.rejected, 'unexpected provider request')
        self._assert_no_secrets(body.decode('utf-8', errors='replace'))
        return resp_headers, body

    @staticmethod
    def _parse_torznab_items(xml_bytes):
        root = ET.fromstring(xml_bytes)
        items = []
        for item in root.findall('./channel/item'):
            title = item.findtext('title') or ''
            guid = item.findtext('guid') or ''
            enc = item.find('enclosure')
            enc_url = enc.attrib.get('url', '') if enc is not None else ''
            items.append((title, guid, enc_url))
        return items

    @staticmethod
    def _relative_url(url_str):
        parts = urlsplit(url_str)
        return parts.path + ('?' + parts.query if parts.query else '')

    def verify(self):
        # 1. Prowlarr aggregate & scoped /api/v1/search
        self.prowlarr_get('search?query=Night+Ferry', expected=401, auth=False)

        hdrs_a, body_a = self.prowlarr_get(
            'search?' + urlencode({'query': 'Night Ferry', 'type': 'tvsearch', 'indexerIds': 'alpha-feed'})
        )
        only_alpha = json.loads(body_a)
        require(len(only_alpha) == 2 and hdrs_a.get('x-total-count') == '2', 'single-provider search count mismatch')
        require(all(r['monarrIndexerId'] == 'alpha-feed' and 'Alpha.Gen1' in r['title'] for r in only_alpha),
                'foreign or wrong-generation item in single-provider search')
        alpha_id = only_alpha[0]['indexerId']

        hdrs_comma, body_comma = self.prowlarr_get(
            'search?' + urlencode({'query': 'Night Ferry', 'type': 'tvsearch', 'indexerIds': 'alpha-feed,beta-feed'})
        )
        both_comma = json.loads(body_comma)
        require(len(both_comma) == 4 and hdrs_comma.get('x-total-count') == '4', 'comma indexerIds search mismatch')
        beta_rows = [r for r in both_comma if r['monarrIndexerId'] == 'beta-feed']
        require(len(beta_rows) == 2, 'missing beta-feed items in comma indexerIds search')
        beta_id = beta_rows[0]['indexerId']
        require(alpha_id != beta_id, 'distinct providers collided on numeric indexerId')

        hdrs_rep, body_rep = self.prowlarr_get(
            'search?' + urlencode([('query', 'Night Ferry'), ('type', 'tvsearch'),
                                   ('indexerIds', str(alpha_id)), ('indexerIds', str(beta_id))])
        )
        both_rep = json.loads(body_rep)
        require(len(both_rep) == 4 and hdrs_rep.get('x-total-count') == '4', 'repeated numeric indexerIds search mismatch')

        hdrs_all, body_all = self.prowlarr_get(
            'search?' + urlencode({'query': 'Night Ferry', 'type': 'tvsearch'})
        )
        omitted = json.loads(body_all)
        require(len(omitted) == 4 and hdrs_all.get('x-total-count') == '4', 'omitted indexerIds aggregate search mismatch')
        require({r['monarrIndexerId'] for r in omitted} == {'alpha-feed', 'beta-feed'},
                'omitted indexerIds missed a configured provider')

        # Download actual attachment bytes via Prowlarr and verify cross-provider isolation.
        alpha_pick = next(r for r in omitted if r['monarrIndexerId'] == 'alpha-feed')
        beta_pick = next(r for r in omitted if r['monarrIndexerId'] == 'beta-feed')
        require(re.fullmatch(r'[a-f0-9]{32}', alpha_pick['guid'])
                and re.fullmatch(r'[a-f0-9]{32}', beta_pick['guid']), 'expected opaque 32-hex Prowlarr GUID')
        dl_a_hdrs, dl_a_bytes = self.prowlarr_get(f'download/{alpha_id}/{alpha_pick["guid"]}')
        dl_b_hdrs, dl_b_bytes = self.prowlarr_get(f'download/{beta_id}/{beta_pick["guid"]}')
        require(dl_a_hdrs.get('content-type', '').startswith('application/x-nzb')
                and dl_a_bytes == self.nzb_by_title[alpha_pick['title']], 'alpha Prowlarr attachment bytes mismatch')
        require(dl_b_hdrs.get('content-type', '').startswith('application/x-nzb')
                and dl_b_bytes == self.nzb_by_title[beta_pick['title']], 'beta Prowlarr attachment bytes mismatch')
        self.prowlarr_get(f'download/{beta_id}/{alpha_pick["guid"]}', expected=404)
        print('PASS Prowlarr aggregate /api/v1/search (single, multiple, omitted indexerIds) & scoped downloads')

        # 2. Authorized /torznab/all/api caps + search with overlapping walks + scoped attachment bytes
        self.torznab_get('/torznab/all/api?t=caps', expected=401)
        self.torznab_get('/torznab/all/api?t=caps', headers={'x-api-key': self.admin_token}, expected=401)

        _, caps_hdr_xml = self.torznab_get('/torznab/all/api?t=caps', headers={'x-api-key': self.torznab_key})
        caps_root = ET.fromstring(caps_hdr_xml)
        require(caps_root.tag == 'caps'
                and caps_root.find('./searching/tv-search') is not None
                and any(c.attrib.get('id') == '5000' for c in caps_root.findall('./categories/category')),
                'unexpected /torznab/all/api caps XML')
        self.torznab_get('/torznab/all/api?' + urlencode({'t': 'caps', 'apikey': self.torznab_key}))

        q_alpha_before = self.alpha.searches
        q_beta_before = self.beta.searches
        tn_headers = {'x-api-key': self.torznab_key}

        _, walk_a_p1_xml = self.torznab_get(
            '/torznab/all/api?' + urlencode({'t': 'search', 'q': 'Night Ferry', 'offset': 0, 'limit': 2, 'walkId': 'walkA'}),
            headers=tn_headers,
        )
        walk_a_p1 = self._parse_torznab_items(walk_a_p1_xml)
        require(len(walk_a_p1) == 2 and all('Gen1' in title for title, _, _ in walk_a_p1),
                'walkA page 1 did not return 2 Gen1 items')
        require(self.alpha.searches == q_alpha_before + 1 and self.beta.searches == q_beta_before + 1,
                'walkA page 1 did not query both providers once')

        # Advance both providers to Gen2 mid-walk, then start overlapping walkB.
        self.alpha.generation = 2
        self.beta.generation = 2

        _, walk_b_p1_xml = self.torznab_get(
            '/torznab/all/api?' + urlencode({'t': 'search', 'q': 'Night Ferry', 'offset': 0, 'limit': 2, 'walkId': 'walkB'}),
            headers=tn_headers,
        )
        walk_b_p1 = self._parse_torznab_items(walk_b_p1_xml)
        require(len(walk_b_p1) == 2 and all('Gen2' in title for title, _, _ in walk_b_p1),
                'walkB page 1 did not return 2 Gen2 items')
        require(self.alpha.searches == q_alpha_before + 2 and self.beta.searches == q_beta_before + 2,
                'walkB page 1 did not query both providers once')

        # Resume walkA page 2 -> must return remaining Gen1 items without re-querying providers.
        _, walk_a_p2_xml = self.torznab_get(
            '/torznab/all/api?' + urlencode({'t': 'search', 'q': 'Night Ferry', 'offset': 2, 'limit': 2, 'walkId': 'walkA'}),
            headers=tn_headers,
        )
        walk_a_p2 = self._parse_torznab_items(walk_a_p2_xml)
        require(len(walk_a_p2) == 2 and all('Gen1' in title for title, _, _ in walk_a_p2),
                'walkA page 2 leaked Gen2 items or missed Gen1 items')
        require({t for t, _, _ in walk_a_p1}.isdisjoint({t for t, _, _ in walk_a_p2})
                and len({t for t, _, _ in walk_a_p1 + walk_a_p2}) == 4,
                'walkA pages repeated or dropped releases')

        # Resume walkB page 2 -> must return remaining Gen2 items without re-querying providers.
        _, walk_b_p2_xml = self.torznab_get(
            '/torznab/all/api?' + urlencode({'t': 'search', 'q': 'Night Ferry', 'offset': 2, 'limit': 2, 'walkId': 'walkB'}),
            headers=tn_headers,
        )
        walk_b_p2 = self._parse_torznab_items(walk_b_p2_xml)
        require(len(walk_b_p2) == 2 and all('Gen2' in title for title, _, _ in walk_b_p2),
                'walkB page 2 leaked Gen1 items or missed Gen2 items')
        require({t for t, _, _ in walk_b_p1}.isdisjoint({t for t, _, _ in walk_b_p2})
                and len({t for t, _, _ in walk_b_p1 + walk_b_p2}) == 4,
                'walkB pages repeated or dropped releases')
        require(self.alpha.searches == q_alpha_before + 2 and self.beta.searches == q_beta_before + 2,
                'overlapping walk continuation triggered unexpected upstream queries')

        # Negative walk controls: invalid walkId -> 400, unknown walkId at offset > 0 -> 409.
        self.torznab_get(
            '/torznab/all/api?' + urlencode({'t': 'search', 'q': 'Night Ferry', 'offset': 0, 'limit': 2, 'walkId': 'bad walk!'}),
            headers=tn_headers, expected=400,
        )
        self.torznab_get(
            '/torznab/all/api?' + urlencode({'t': 'search', 'q': 'Night Ferry', 'offset': 2, 'limit': 2, 'walkId': 'missing-walk'}),
            headers=tn_headers, expected=409,
        )

        # Verify actual scoped attachment bytes from Torznab enclosures across both providers & generations.
        all_tn_items = walk_a_p1 + walk_a_p2 + walk_b_p1 + walk_b_p2
        alpha_enc_rel = None
        for title, guid, enc_url in all_tn_items:
            rel = self._relative_url(enc_url)
            expected_prefix = '/torznab/alpha-feed/download' if 'Alpha.' in title else '/torznab/beta-feed/download'
            require(rel.startswith(expected_prefix), f'unexpected Torznab enclosure scope for {title}')
            require(guid.startswith('alpha-feed:' if 'Alpha.' in title else 'beta-feed:'),
                    'Torznab item guid missing provider scope')
            if alpha_enc_rel is None and 'Alpha.' in title:
                alpha_enc_rel = rel
                self.torznab_get(rel, expected=401)
            dl_hdrs, dl_bytes = self.torznab_get(rel, headers=tn_headers)
            require(dl_hdrs.get('content-type', '').startswith('application/x-nzb')
                    and dl_bytes == self.nzb_by_title[title], f'Torznab attachment bytes mismatch for {title}')

        # Cross-provider Torznab download scope refusal.
        require(alpha_enc_rel is not None, 'missing alpha enclosure')
        forged_rel = alpha_enc_rel.replace('/torznab/alpha-feed/download', '/torznab/beta-feed/download', 1)
        self.torznab_get(forged_rel, headers=tn_headers, expected=404)
        print('PASS /torznab/all/api caps, overlapping walks (walkA/walkB), and scoped attachment bytes')

        # 3. Per-provider statistics and isolation
        _, stats_body = self.prowlarr_get('indexerstats?protocols=usenet')
        stats = json.loads(stats_body)
        require('alpha-feed' not in stats_body.decode('utf-8') and 'beta-feed' not in stats_body.decode('utf-8'),
                'internal provider ID leaked in indexerstats')
        by_id = {row['indexerId']: row for row in stats['indexers']}
        require(set(by_id.keys()) == {alpha_id, beta_id}, 'indexerstats missing or extra providers')
        require(by_id[alpha_id]['numberOfQueries'] == self.alpha.searches
                and by_id[beta_id]['numberOfQueries'] == self.beta.searches,
                'per-provider query stats disagree with upstream counts')
        require(all('monarrId' not in row and row['numberOfGrabs'] == 0 and row['numberOfFailedGrabs'] == 0
                    for row in stats['indexers']), 'unexpected grab or internal field in indexerstats')

        _, stats_alpha = self.prowlarr_get(f'indexerstats?indexers={alpha_id}')
        require([r['indexerId'] for r in json.loads(stats_alpha)['indexers']] == [alpha_id],
                'filtered alpha stats included foreign provider')
        _, stats_beta = self.prowlarr_get(f'indexerstats?indexers={beta_id}')
        require([r['indexerId'] for r in json.loads(stats_beta)['indexers']] == [beta_id],
                'filtered beta stats included foreign provider')
        _, stats_tor = self.prowlarr_get('indexerstats?protocols=torrent')
        require(json.loads(stats_tor) == {'indexers': [], 'userAgents': [], 'hosts': []},
                'unrelated protocol appeared in statistics')
        print('PASS per-provider indexerstats and zero foreign items/credentials')


class QuotaWalk:
    def __init__(self, raw_http, admin_token, torznab_key):
        self.raw_http = raw_http
        self.admin_token = admin_token
        self.torznab_key = torznab_key
        # Hourly quota of 2 covers one search plus one attachment fetch
        # (crates/monarr-indexers/src/download.rs charges quota on attachment too).
        self.feed = ProviderFeed(
            'quota-feed',
            'Quota feed',
            MultiProvider._build_generations('Quota', 3072),
            max_queries_per_hour=2,
            interactive_reserve=0,
        )
        self.one_quota_feed = ProviderFeed(
            'quota-one-feed',
            'Quota one feed',
            MultiProvider._build_generations('OneQuota', 4096),
            max_queries_per_hour=1,
            interactive_reserve=0,
        )
        self.nzb_by_title = {
            item['title']: item['nzb']
            for items in self.feed.generations.values()
            for item in items
        }

    def configure(self, text):
        require(text.count('indexers=false') == 1, 'ambiguous module config')
        return (
            text.replace('indexers=false', 'indexers=true')
            + self.feed.indexer_toml()
            + self.one_quota_feed.indexer_toml()
        )

    def _assert_no_secrets(self, text):
        guarded = (
            *self.feed.secrets(),
            *self.one_quota_feed.secrets(),
            self.admin_token,
            self.torznab_key,
        )
        require(all(secret not in text for secret in guarded), 'private credential or endpoint leaked')

    def prowlarr_get(self, path, expected=200, auth=True):
        headers = {'Authorization': 'Bearer ' + self.admin_token} if auth else {}
        status, resp_headers, body = self.raw_http('GET', V1 + path, headers)
        require(status == expected, f'unexpected Prowlarr HTTP {status} for {path.split("?")[0]}')
        require(not self.feed.rejected and not self.one_quota_feed.rejected, 'unexpected provider request')
        self._assert_no_secrets(body.decode('utf-8', errors='replace'))
        return resp_headers, body

    def torznab_get(self, path, headers=None, expected=200):
        status, resp_headers, body = self.raw_http('GET', path, headers or {})
        require(status == expected, f'unexpected Torznab HTTP {status} for {path.split("?")[0]}')
        require(not self.feed.rejected and not self.one_quota_feed.rejected, 'unexpected provider request')
        self._assert_no_secrets(body.decode('utf-8', errors='replace'))
        return resp_headers, body

    def verify(self):
        # 1. Prowlarr page 1 with shared walkId hits the provider once.
        hdrs_p1, body_p1 = self.prowlarr_get(
            'search?' + urlencode({
                'query': 'Night Ferry',
                'type': 'tvsearch',
                'indexerIds': 'quota-feed',
                'offset': 0,
                'limit': 1,
                'walkId': 'quota-walk-1',
            })
        )
        page1 = json.loads(body_p1)
        require(len(page1) == 1 and hdrs_p1.get('x-total-count') == '2',
                'quota walk page 1 count mismatch')
        first = page1[0]
        require(first['monarrIndexerId'] == 'quota-feed' and 'Quota.Gen1' in first['title'],
                'quota walk page 1 unexpected item')
        provider_id = first['indexerId']
        require(self.feed.searches == 1 and self.feed.documents == 0,
                'quota walk page 1 did not query provider once')

        # 2. Mutate provider to Gen2 mid-walk; page 2 with same walkId must stay on Gen1 with zero new calls.
        self.feed.generation = 2
        hdrs_p2, body_p2 = self.prowlarr_get(
            'search?' + urlencode({
                'query': 'Night Ferry',
                'type': 'tvsearch',
                'indexerIds': 'quota-feed',
                'offset': 1,
                'limit': 1,
                'walkId': 'quota-walk-1',
            })
        )
        page2 = json.loads(body_p2)
        require(len(page2) == 1 and hdrs_p2.get('x-total-count') == '2',
                'quota walk page 2 count mismatch')
        second = page2[0]
        require(second['monarrIndexerId'] == 'quota-feed' and 'Quota.Gen1' in second['title'],
                'quota walk page 2 leaked Gen2 item')
        require(second['title'] != first['title'], 'quota walk page 2 repeated page 1 release')
        require(second['indexerId'] == provider_id, 'quota walk page 2 provider ID mismatch')
        require(re.fullmatch(r'[a-f0-9]{32}', second['guid']) and second['guid'] != first['guid'],
                'unexpected second result opaque GUID')
        require(second['downloadUrl'] == f'{V1}download/{provider_id}/{second["guid"]}',
                'unexpected second result downloadUrl')
        require(self.feed.searches == 1, 'quota walk page 2 triggered unexpected upstream query')

        # 3. Grab (download) second original result to fixture and verify bytes/ID and stats.
        dl_hdrs, dl_bytes = self.prowlarr_get(f'download/{provider_id}/{second["guid"]}')
        require(dl_hdrs.get('content-type', '').startswith('application/x-nzb')
                and dl_bytes == self.nzb_by_title[second['title']],
                'second original result attachment bytes mismatch')
        require(self.feed.documents == 1 and self.feed.searches == 1,
                'unexpected upstream count after downloading second result')

        _, stats_body = self.prowlarr_get(f'indexerstats?protocols=usenet&indexers={provider_id}')
        require('quota-feed' not in stats_body.decode('utf-8'),
                'internal provider ID leaked in indexerstats')
        stats = json.loads(stats_body)
        require(len(stats['indexers']) == 1
                and stats['indexers'][0]['indexerId'] == provider_id
                and 'monarrId' not in stats['indexers'][0]
                and stats['indexers'][0]['numberOfQueries'] == 1
                and stats['indexers'][0]['numberOfGrabs'] == 0
                and stats['indexers'][0]['numberOfFailedQueries'] == 0
                and stats['indexers'][0]['numberOfFailedGrabs'] == 0,
                'quota walk indexerstats mismatch')

        # 4. One-quota denial probe: max_queries_per_hour=1 spends its quota on search, so attachment fetch gets 429.
        _, one_body = self.prowlarr_get(
            'search?' + urlencode({
                'query': 'Night Ferry',
                'type': 'tvsearch',
                'indexerIds': 'quota-one-feed',
                'offset': 0,
                'limit': 1,
                'walkId': 'quota-one-walk',
            })
        )
        one_page = json.loads(one_body)
        require(len(one_page) == 1 and one_page[0]['monarrIndexerId'] == 'quota-one-feed',
                'one-quota search count or provider mismatch')
        one_provider_id = one_page[0]['indexerId']
        require(self.one_quota_feed.searches == 1 and self.one_quota_feed.documents == 0,
                'one-quota search did not query provider once')
        self.prowlarr_get(f'download/{one_provider_id}/{one_page[0]["guid"]}', expected=429)
        require(self.one_quota_feed.searches == 1 and self.one_quota_feed.documents == 0,
                'one-quota attachment 429 denial triggered upstream document fetch')

        # 5. Fresh independent Torznab walks must fail closed on exhausted hourly quota with zero new calls.
        tn_headers = {'x-api-key': self.torznab_key}
        tn_all_hdrs, tn_all_body = self.torznab_get(
            '/torznab/all/api?' + urlencode({
                't': 'search',
                'q': 'Night Ferry',
                'offset': 0,
                'limit': 1,
                'walkId': 'quota-tn-walk',
            }),
            headers=tn_headers,
            expected=503,
        )
        tn_all_err = ET.fromstring(tn_all_body)
        require(tn_all_err.tag == 'error' and tn_all_hdrs.get('retry-after') == '60',
                'unexpected /torznab/all/api exhausted error response')

        tn_single_hdrs, tn_single_body = self.torznab_get(
            '/torznab/quota-feed/api?' + urlencode({
                't': 'search',
                'q': 'Night Ferry',
                'offset': 0,
                'limit': 1,
                'walkId': 'quota-tn-single',
            }),
            headers=tn_headers,
            expected=429,
        )
        tn_single_err = ET.fromstring(tn_single_body)
        require(tn_single_err.tag == 'error'
                and tn_single_err.attrib.get('code') == '429'
                and tn_single_hdrs.get('retry-after') == '60',
                'unexpected /torznab/quota-feed/api exhausted error response')
        require(self.feed.searches == 1 and self.feed.documents == 1
                and self.one_quota_feed.searches == 1 and self.one_quota_feed.documents == 0,
                'exhausted Torznab walk triggered new upstream calls')

        _, stats_after_body = self.prowlarr_get(f'indexerstats?protocols=usenet&indexers={provider_id}')
        require(json.loads(stats_after_body) == stats,
                'exhausted Torznab walk mutated indexerstats')
        print('PASS --quota-walk Prowlarr page1+2 walk, second-result download, one-quota 429 probe, indexerstats, and exhausted Torznab walk')


class SilentPredecessorRecorder:
    """Loopback HTTP server recording any unauthorized traffic to a retired predecessor."""

    def __init__(self, label):
        self.label = label
        self._lock = threading.Lock()
        self.hits = []
        outer = self

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def _record_and_reject(self):
                parsed = urlsplit(self.path)
                with outer._lock:
                    outer.hits.append((self.command, parsed.path))
                self.send_response(500)
                self.send_header('Content-Length', '0')
                self.end_headers()

            def do_GET(self):
                self._record_and_reject()

            def do_POST(self):
                self._record_and_reject()

            def do_PUT(self):
                self._record_and_reject()

            def do_DELETE(self):
                self._record_and_reject()

            def do_HEAD(self):
                self._record_and_reject()

            def do_OPTIONS(self):
                self._record_and_reject()

            def do_PATCH(self):
                self._record_and_reject()

        self._server = ThreadingHTTPServer((HOST, 0), Handler)
        self.port = self._server.server_address[1]
        self.url = f'http://{HOST}:{self.port}'
        self._thread = threading.Thread(target=self._server.serve_forever, daemon=True)
        self._thread.start()

    def hit_count(self):
        with self._lock:
            return len(self.hits)

    def assert_silent(self, stage):
        with self._lock:
            count = len(self.hits)
            recorded = list(self.hits)
        require(
            count == 0,
            f"expected 0 hits on silent predecessor recorder '{self.label}' ({stage}), "
            f'got {count}: {recorded}',
        )

    def close(self):
        self._server.shutdown()
        self._server.server_close()


class SilentPredecessorFleet:
    """Loopback silent predecessor recorders for retired managers and aggregators."""

    PREDECESSORS = ('prowlarr', 'jackett', 'nzbhydra2', 'sonarr', 'radarr')

    def __init__(self):
        self.recorders = {
            name: SilentPredecessorRecorder(name) for name in self.PREDECESSORS
        }

    def guarded_endpoints(self):
        return tuple(f'{HOST}:{rec.port}' for rec in self.recorders.values())

    def retired_arr_sync_toml(self):
        blocks = []
        guarded = []
        for kind, label, sync_library in (
            ('prowlarr', 'Retired Prowlarr', False),
            ('sonarr', 'Retired Sonarr', True),
            ('radarr', 'Retired Radarr', True),
        ):
            key = f'retired-{kind}-{secrets.token_hex(12)}'
            guarded.append(key)
            blocks.append(
                f'\n[[arr_sync]]\n'
                f'id="retired-{kind}"\n'
                f'name="{label}"\n'
                f'kind="{kind}"\n'
                f'url="{self.recorders[kind].url}"\n'
                f'api_key="{key}"\n'
                f'enabled=true\n'
                f'sync_indexers=true\n'
                f'sync_library={str(sync_library).lower()}\n'
            )
        return ''.join(blocks), tuple(guarded)

    def assert_all_silent(self, stage):
        for rec in self.recorders.values():
            rec.assert_silent(stage)

    def close(self):
        for rec in self.recorders.values():
            rec.close()


def _standalone_config(root, port, admin_token, torznab_key):
    return f"""[general]
data_dir="{root}/data"
db_path="{root}/data/app.db"
shutdown_timeout_secs=5
log_level="warn"
[modules]
indexers=false
bt_external=false
usenet=false
media_tv=false
media_movies=false
media_subtitles=false
media_feeds=false
crossseed=false
guardian=false
racer=false
transcode=false
integrity=false
collections=false
policy_sync=false
requests=false
retention=false
notifications=false
live_tv=false
horizon=false
mediaserver=false
plex=false
web=true
mcp=false
[web]
bind_addr="{HOST}:{port}"
auth_token="{admin_token}"
auth_bypass_local_lan=false
enable_torznab_proxy=true
torznab_api_key="{torznab_key}"
[storage]
download_roots=["{root}/downloads"]
media_roots=["{root}/media"]
staging_dir="{root}/staging"
"""


def _free_port():
    with socket.socket() as s:
        s.bind((HOST, 0))
        return s.getsockname()[1]


def _raw_http(port, method, path, headers=None, body=None):
    with closing(HTTPConnection(HOST, port, timeout=15)) as conn:
        conn.request(method, path, body, headers or {})
        resp = conn.getresponse()
        resp_headers = {k.lower(): v for k, v in resp.getheaders()}
        return resp.status, resp_headers, resp.read()


def _wait_livez(port, proc, timeout=25):
    until = time.monotonic() + timeout
    while time.monotonic() < until:
        require(proc.poll() is None, 'monarr exited before readiness')
        try:
            status, _, _ = _raw_http(port, 'GET', '/livez')
            if status == 200:
                return
        except (OSError, HTTPException):
            pass
        time.sleep(0.15)
    raise RuntimeError('timeout waiting for monarr /livez')


def _assert_no_leaks(raw_bytes, guarded_secrets):
    text = raw_bytes.decode('utf-8', errors='replace')
    for secret in guarded_secrets:
        if secret:
            require(secret not in text, 'private credential or endpoint leaked')


def _verify_retired_app_sync(raw_http, admin_token, fleet, guarded_secrets, stage, existing_ids=None):
    bearer_hdrs = {'Authorization': 'Bearer ' + admin_token, 'Content-Type': 'application/json'}
    code, _, body = raw_http('POST', '/api/v1/indexers/sync', bearer_hdrs)
    require(code == 200, f'unexpected /api/v1/indexers/sync HTTP {code} ({stage})')
    _assert_no_leaks(body, guarded_secrets)
    sync_rep = json.loads(body)
    require(
        sync_rep.get('sources') == [] and sync_rep.get('synced_count') == 0 and sync_rep.get('errors') == {},
        f'retired arr_sync produced unexpected sync report ({stage})',
    )
    fleet.assert_all_silent(f'{stage}_indexers_sync')

    if existing_ids is None:
        sonarr_key = f'app-sonarr-{secrets.token_hex(12)}'
        radarr_key = f'app-radarr-{secrets.token_hex(12)}'
        disabled_key = f'app-disabled-{secrets.token_hex(12)}'
        guarded_secrets.extend([sonarr_key, radarr_key, disabled_key])
        active_ids = []
        disabled_id = None
        for is_active, payload in (
            (
                True,
                {
                    'name': 'Retired Sonarr',
                    'implementation': 'Sonarr',
                    'configContract': 'SonarrSettings',
                    'enable': True,
                    'syncLevel': 'fullSync',
                    'tags': [],
                    'fields': [
                        {'name': 'baseUrl', 'value': fleet.recorders['sonarr'].url},
                        {'name': 'apiKey', 'value': sonarr_key},
                        {'name': 'prowlarrUrl', 'value': fleet.recorders['prowlarr'].url},
                        {'name': 'allowWrites', 'value': True},
                    ],
                },
            ),
            (
                True,
                {
                    'name': 'Retired Radarr',
                    'implementation': 'Radarr',
                    'configContract': 'RadarrSettings',
                    'enable': True,
                    'syncLevel': 'fullSync',
                    'tags': [],
                    'fields': [
                        {'name': 'baseUrl', 'value': fleet.recorders['radarr'].url},
                        {'name': 'apiKey', 'value': radarr_key},
                        {'name': 'prowlarrUrl', 'value': fleet.recorders['prowlarr'].url},
                        {'name': 'allowWrites', 'value': True},
                    ],
                },
            ),
            (
                False,
                {
                    'name': 'Disabled Sonarr',
                    'implementation': 'Sonarr',
                    'configContract': 'SonarrSettings',
                    'enable': False,
                    'syncLevel': 'disabled',
                    'tags': [],
                    'fields': [
                        {'name': 'baseUrl', 'value': fleet.recorders['sonarr'].url},
                        {'name': 'apiKey', 'value': disabled_key},
                        {'name': 'prowlarrUrl', 'value': fleet.recorders['prowlarr'].url},
                    ],
                },
            ),
        ):
            st, _, raw = raw_http('POST', V1 + 'applications', bearer_hdrs, json.dumps(payload))
            require(st == 201, f'expected 201 creating application, got {st}')
            _assert_no_leaks(raw, guarded_secrets)
            row = json.loads(raw)
            if is_active:
                active_ids.append(row['id'])
            else:
                disabled_id = row['id']
    else:
        active_ids, disabled_id = existing_ids

    st_dis, _, raw_dis = raw_http(
        'POST', f'{V1}applications/{disabled_id}/sync', bearer_hdrs, json.dumps({})
    )
    require(st_dis == 200, f'expected 200 for disabled app sync, got {st_dis}')
    _assert_no_leaks(raw_dis, guarded_secrets)
    dis_obj = json.loads(raw_dis)
    require(dis_obj.get('disabled') is True and dis_obj.get('writes') == 0, 'unexpected disabled app sync')

    for app_id in active_ids:
        st_get, _, raw_get = raw_http('GET', f'{V1}applications/{app_id}', bearer_hdrs)
        require(st_get == 200, f'expected 200 reading retired app {app_id}, got {st_get}')
        _assert_no_leaks(raw_get, guarded_secrets)
        rev = json.loads(raw_get)['revision']
        for req_body in ({}, {'dryRun': False, 'confirm': True, 'revision': rev}):
            st_sync, _, raw_sync = raw_http(
                'POST', f'{V1}applications/{app_id}/sync', bearer_hdrs, json.dumps(req_body)
            )
            require(st_sync == 403, f'expected 403 on retired app sync, got {st_sync}')
            _assert_no_leaks(raw_sync, guarded_secrets)
            err_msg = str(json.loads(raw_sync).get('error', ''))
            require('retired' in err_msg.lower(), f'expected retired error message ({stage})')

    fleet.assert_all_silent(f'{stage}_applications_sync')
    return active_ids, disabled_id


def _spawn_monarr(binary, cfg_path, port, root, log_path):
    with open(log_path, 'ab') as log_f:
        proc = sp.Popen(
            [str(binary), '-c', str(cfg_path), 'serve'],
            stdin=sp.DEVNULL,
            stdout=log_f,
            stderr=log_f,
            cwd=str(root),
        )
    _wait_livez(port, proc)
    return proc


def _stop_monarr(proc):
    if proc is None:
        return
    if proc.poll() is None:
        proc.terminate()
        try:
            proc.wait(timeout=15)
        except sp.TimeoutExpired:
            proc.kill()
            proc.wait()
    require(proc.returncode == 0, f'monarr exited with {proc.returncode}')


def _run_standalone(binary, multi_provider, quota_walk=False):
    os.umask(0o077)
    admin_token = secrets.token_hex(32)
    torznab_key = secrets.token_hex(24)
    port = _free_port()

    with tempfile.TemporaryDirectory(prefix='monarr-prowlarr-') as tmp:
        root = Path(tmp)
        for sub in ('data', 'downloads', 'media', 'staging'):
            d = root / sub
            d.mkdir(mode=0o700)
            os.chmod(d, 0o700)

        def raw_http(method, path, headers=None, body=None):
            return _raw_http(port, method, path, headers, body)

        base_cfg = _standalone_config(root, port, admin_token, torznab_key)

        with ExitStack() as stack:
            fleet = SilentPredecessorFleet()
            stack.callback(fleet.close)
            arr_sync_toml, retired_keys = fleet.retired_arr_sync_toml()
            guarded_secrets = [
                admin_token,
                torznab_key,
                str(root),
                *retired_keys,
                *fleet.guarded_endpoints(),
            ]

            if quota_walk:
                suite = QuotaWalk(raw_http, admin_token, torznab_key)
                stack.enter_context(suite.feed)
                stack.enter_context(suite.one_quota_feed)
                servers = (suite.feed, suite.one_quota_feed)
                cfg_text = suite.configure(base_cfg) + arr_sync_toml
                guarded_secrets.extend([*suite.feed.secrets(), *suite.one_quota_feed.secrets()])
            elif multi_provider:
                suite = MultiProvider(raw_http, admin_token, torznab_key)
                stack.enter_context(suite.alpha)
                stack.enter_context(suite.beta)
                servers = (suite.alpha, suite.beta)
                cfg_text = suite.configure(base_cfg) + arr_sync_toml
                guarded_secrets.extend([*suite.alpha.secrets(), *suite.beta.secrets()])
            else:
                single_nzb = _make_nzb('night-feed', 1024)

                def single_api(path, data=None, expected=200):
                    verb = 'GET' if data is None else 'POST'
                    hdrs = {'Authorization': 'Bearer ' + admin_token, 'Content-Type': 'application/json'}
                    code, _, raw_body = raw_http(verb, path, hdrs, None if data is None else json.dumps(data))
                    require(code == expected, f'unexpected HTTP {code} expected {expected}')
                    _assert_no_leaks(raw_body, guarded_secrets)
                    return json.loads(raw_body) if raw_body else None

                delivery = stack.enter_context(Delivery(single_nzb, single_api))
                servers = (delivery,)
                cfg_text = delivery.configure(base_cfg) + arr_sync_toml
                guarded_secrets.extend([delivery.key, delivery.document, delivery.address, 'private-'])

            cfg_path = root / 'monarr.toml'
            cfg_path.write_text(cfg_text)
            os.chmod(cfg_path, 0o600)

            for srv in servers:
                threading.Thread(target=srv.serve_forever, daemon=True).start()
                stack.callback(srv.shutdown)

            log_path = root / 'daemon.log'
            proc = _spawn_monarr(binary, cfg_path, port, root, log_path)
            try:
                fleet.assert_all_silent('boot_1_startup')
                if multi_provider or quota_walk:
                    suite.verify()
                    fleet.assert_all_silent('after_suite_verify')
                else:
                    results = delivery.call('search?' + urlencode(
                        {'query': 'Night Ferry', 'type': 'tvsearch', 'indexerIds': 'night-feed'}
                    ))
                    require(delivery.searches == 1 and len(results) == 1 and results[0]['title'] == TITLE,
                            'single-provider search mismatch')
                    provider = results[0]['indexerId']
                    guid = results[0]['guid']
                    code, dl_hdrs, dl_bytes = raw_http(
                        'GET', f'{V1}download/{provider}/{guid}',
                        {'Authorization': 'Bearer ' + admin_token},
                    )
                    require(code == 200 and dl_hdrs.get('content-type', '').startswith('application/x-nzb')
                            and dl_bytes == single_nzb and delivery.documents == 1,
                            'single-provider attachment mismatch')
                    stats = delivery.call(f'indexerstats?protocols=usenet&indexers={provider}')
                    require(len(stats['indexers']) == 1
                            and stats['indexers'][0]['numberOfQueries'] == 1,
                            'single-provider stats mismatch')
                    fleet.assert_all_silent('single_provider_delivery')
                    print('PASS standalone single-provider search, scoped download, and indexerstats')

                retired_app_ids = _verify_retired_app_sync(
                    raw_http, admin_token, fleet, guarded_secrets, stage='boot_1'
                )
            finally:
                _stop_monarr(proc)

            fleet.assert_all_silent('boot_1_stop')

            # Restart against the same config and SQLite database and re-verify silence.
            proc_restart = _spawn_monarr(binary, cfg_path, port, root, log_path)
            try:
                fleet.assert_all_silent('boot_2_restart')
                code_ix, _, raw_ix = raw_http(
                    'GET', V1 + 'indexer', {'Authorization': 'Bearer ' + admin_token}
                )
                require(code_ix == 200, f'expected 200 listing indexers after restart, got {code_ix}')
                active_addresses = {srv.address for srv in servers}
                indexer_list_secrets = [s for s in guarded_secrets if s not in active_addresses]
                _assert_no_leaks(raw_ix, indexer_list_secrets)
                _verify_retired_app_sync(
                    raw_http,
                    admin_token,
                    fleet,
                    guarded_secrets,
                    stage='boot_2_restart',
                    existing_ids=retired_app_ids,
                )
            finally:
                _stop_monarr(proc_restart)

            fleet.assert_all_silent('final_stop')
            _assert_no_leaks(log_path.read_bytes(), guarded_secrets)
            print('PASS silent predecessor recorder across boot, search, walk, download, app-sync, and restart')


def _run_self_test():
    """Offline stdlib self-test for SilentPredecessorFleet and config helpers."""
    fleet = SilentPredecessorFleet()
    try:
        fleet.assert_all_silent('initial')
        arr_toml, keys = fleet.retired_arr_sync_toml()
        require(arr_toml.count('[[arr_sync]]') == 3 and len(keys) == 3, 'unexpected arr_sync generation')

        st, _, _ = _raw_http(fleet.recorders['prowlarr'].port, 'GET', '/api/v1/indexer?apikey=leak')
        require(st == 500 and fleet.recorders['prowlarr'].hit_count() == 1, 'recorder missed hit')
        try:
            fleet.assert_all_silent('after_hit')
        except RuntimeError:
            pass
        else:
            raise AssertionError('expected assert_all_silent to fail after simulated predecessor hit')

        for name, rec in fleet.recorders.items():
            if name != 'prowlarr':
                rec.assert_silent('unprobed')

        with tempfile.TemporaryDirectory(prefix='monarr-deliv-selftest-') as tmp:
            cfg = _standalone_config(Path(tmp), 18080, 'tok', 'tz')
            require('[web]' in cfg and 'indexers=false' in cfg, 'invalid standalone config')
    finally:
        fleet.close()
    print('PASS prowlarr_delivery_self_test')


def main(argv=None):
    parser = argparse.ArgumentParser(description='Standalone isolated Prowlarr/Torznab delivery verification.')
    parser.add_argument('--binary', default=os.environ.get('MONARR_BIN', ''),
                        help='Absolute path to local monarr executable.')
    parser.add_argument('--multi-provider', action='store_true',
                        help='Run dedicated multi-provider aggregate search, Torznab walk, and stats checks.')
    parser.add_argument('--quota-walk', action='store_true',
                        help='Run dedicated hourly-quota walk, second-result download, stats, and exhausted Torznab checks.')
    parser.add_argument('--self-test', action='store_true',
                        help='Run offline stdlib unit checks without booting monarr.')
    args = parser.parse_args(argv)
    if args.multi_provider and args.quota_walk:
        raise SystemExit('--multi-provider and --quota-walk are mutually exclusive')
    if not __debug__ or sys.flags.optimize != 0:
        raise SystemExit('refusing to run with -O (assertions disabled)')
    if not hasattr(os, 'geteuid') or os.geteuid() == 0:
        raise SystemExit('refusing to run as root')
    if sys.platform not in ('darwin', 'linux'):
        raise SystemExit(f'unsupported platform: {sys.platform}')
    if args.self_test:
        _run_self_test()
        return
    binary = Path(args.binary)
    if not args.binary or not binary.is_absolute() or not binary.is_file() or not os.access(binary, os.X_OK):
        raise SystemExit('--binary (or MONARR_BIN) must be an existing executable absolute path')
    _run_standalone(binary, args.multi_provider, args.quota_walk)


if __name__ == '__main__':
    main()
