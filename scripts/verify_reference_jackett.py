"""Isolated macOS stdlib harness for verifying Jackett Torznab against synthetic providers."""
import argparse
import contextlib
from http.client import HTTPConnection
import hashlib
import io
import json
import os
import pwd
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
from urllib.parse import quote, urlencode, urlsplit
import xml.etree.ElementTree as ET

try:
    import reference_indexer_feed
except ImportError:
    from scripts import reference_indexer_feed

HOST = reference_indexer_feed.HOST
SANDBOX_EXEC = '/usr/bin/sandbox-exec'
SANDBOX_PROFILE = (
    '(version 1)'
    '(allow default)'
    '(deny file-write*)'
    '(allow file-write* (subpath (param "ROOT")) (literal "/dev/null"))'
    '(deny file-read*'
    ' (subpath (string-append (param "REALHOME") "/Library/Application Support/Jackett"))'
    ' (subpath (string-append (param "REALHOME") "/.config/Jackett"))'
    ' (subpath (string-append (param "REALHOME") "/Library/Application Support/cardigann/definitions"))'
    ' (subpath (string-append (param "REALHOME") "/.config/cardigann/definitions")))'
    '(deny network*)'
    '(allow network* (local ip "localhost:*"))'
    '(allow network-outbound (remote ip "localhost:*"))'
)
OMITTED_CLONE_DIRS = frozenset({'definitions', 'logs', 'indexers', 'cardigann'})
OMITTED_CLONE_FILES = frozenset({'serverconfig.json', 'log.txt'})
SEARCH_QUERY = 'Night Ferry'
RELEASE_SLOTS = ('r1', 'r2', 'r3', 'extra')
PROXY_ENV_KEYS = (
    'HTTP_PROXY',
    'HTTPS_PROXY',
    'ALL_PROXY',
    'NO_PROXY',
    'http_proxy',
    'https_proxy',
    'all_proxy',
    'no_proxy',
)


class PhaseError(RuntimeError):
    """Sanitized failure tied to a harness phase."""

    def __init__(self, phase, message):
        self.phase = phase
        self.message = _sanitize_message(message)
        super().__init__(f'{phase}: {self.message}')


def _sanitize_message(message):
    text = str(message)
    text = re.sub(r'https?://[^\s\'"<>]+', '<redacted-url>', text, flags=re.IGNORECASE)
    text = re.sub(r'(?i)(apikey=)[^&\s\'"]+', r'\1<redacted>', text)
    return text


def _emit_diag(phase, detail):
    print(_sanitize_message(f'DIAG {phase}: {detail}'))


def _validate_jackett_binary(jackett_bin):
    if not jackett_bin or not os.path.isabs(jackett_bin):
        raise PhaseError('preflight', '--jackett must be an absolute path')
    if not os.path.isfile(jackett_bin) or not os.access(jackett_bin, os.X_OK):
        raise PhaseError('preflight', '--jackett binary is missing or not executable')


def _require_macos_sandbox():
    if sys.platform != 'darwin':
        raise PhaseError('sandbox', 'macOS is required for sandbox-exec isolation')
    if not os.path.isfile(SANDBOX_EXEC) or not os.access(SANDBOX_EXEC, os.X_OK):
        raise PhaseError('sandbox', '/usr/bin/sandbox-exec is unavailable')


def _resolve_real_home():
    home = os.environ.get('HOME')
    if not home:
        home = pwd.getpwuid(os.getuid()).pw_dir
    return os.path.realpath(home)


def _build_clean_env(home_dir, xdg_config_dir, tmp_dir, xdg_data_dir=None, xdg_cache_dir=None):
    base_xdg = os.path.dirname(xdg_config_dir)
    env = {
        'HOME': home_dir,
        'CFFIXED_USER_HOME': home_dir,
        'XDG_CONFIG_HOME': xdg_config_dir,
        'XDG_DATA_HOME': xdg_data_dir or os.path.join(base_xdg, 'xdg_data'),
        'XDG_CACHE_HOME': xdg_cache_dir or os.path.join(base_xdg, 'xdg_cache'),
        'TMPDIR': tmp_dir,
        'PATH': os.environ.get('PATH', '/usr/bin:/bin:/usr/sbin:/sbin'),
    }
    for key, val in os.environ.items():
        if key.startswith('DOTNET_') and key not in PROXY_ENV_KEYS:
            env[key] = val
    env.setdefault('DOTNET_CLI_TELEMETRY_OPTOUT', '1')
    return env


def _pick_ephemeral_port():
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        sock.bind((HOST, 0))
        return sock.getsockname()[1]
    finally:
        sock.close()


def _render_cardigann_yaml(indexer_id, provider):
    return (
        f'id: {indexer_id}\n'
        f'name: {provider.name}\n'
        f'description: Synthetic Torznab provider {indexer_id}\n'
        'language: en-US\n'
        'type: public\n'
        'encoding: UTF-8\n'
        'links:\n'
        f'  - {provider.base}/\n'
        'caps:\n'
        '  categorymappings:\n'
        '    - id: "5040"\n'
        '      cat: TV/HD\n'
        '      desc: "TV/HD"\n'
        '  modes:\n'
        '    search: [q]\n'
        '    tv-search: [q, season, ep]\n'
        'settings: []\n'
        'search:\n'
        '  paths:\n'
        '    - path: /html\n'
        '      inputs:\n'
        f'        apikey: "{provider.key}"\n'
        '        q: "{{ .Keywords }}"\n'
        '  rows:\n'
        '    selector: tr.release\n'
        '  fields:\n'
        '    category:\n'
        '      text: "5040"\n'
        '    title:\n'
        '      selector: td.title\n'
        '    details:\n'
        '      selector: a.detail\n'
        '      attribute: href\n'
        '    download:\n'
        '      selector: a.download\n'
        '      attribute: href\n'
        '    size:\n'
        '      selector: td.size\n'
        '    seeders:\n'
        '      selector: td.seeders\n'
        '    leechers:\n'
        '      selector: td.leechers\n'
        '    date:\n'
        '      selector: td.date\n'
        '      filters:\n'
        '        - name: dateparse\n'
        '          args: "yyyy-MM-dd HH:mm:ss"\n'
    )


def _is_safe_isolated_path(path, tmp_root):
    real_root = os.path.realpath(tmp_root)
    real_path = os.path.realpath(path)
    return real_path == real_root or real_path.startswith(real_root + os.sep)


def _is_safe_isolated_file(path, tmp_root, expected_name='ServerConfig.json'):
    if os.path.basename(path) != expected_name:
        return False
    if os.path.islink(path) or not os.path.isfile(path):
        return False
    real_root = os.path.realpath(tmp_root)
    real_path = os.path.realpath(path)
    return real_path.startswith(real_root + os.sep)


def _validate_data_folder(data_folder, tmp_root):
    if not _is_safe_isolated_path(data_folder, tmp_root):
        raise PhaseError('config', 'refusing to use DataFolder outside isolated tempdir')
    real_data = os.path.realpath(data_folder)
    if (
        os.path.basename(real_data) != 'Jackett'
        or os.path.basename(os.path.dirname(real_data)) != 'xdg_config'
    ):
        raise PhaseError('config', 'DataFolder must point to xdg_config/Jackett')
    return real_data


def _extract_server_api_key(cfg):
    if not isinstance(cfg, dict):
        return None
    for key_name in ('APIKey', 'ApiKey'):
        candidate = cfg.get(key_name)
        if isinstance(candidate, str) and candidate.strip():
            return candidate.strip()
    return None


def _read_isolated_server_api_key(data_folder, tmp_root):
    cfg_path = os.path.join(data_folder, 'ServerConfig.json')
    if not _is_safe_isolated_file(cfg_path, tmp_root, 'ServerConfig.json'):
        return [], None
    try:
        with open(cfg_path, 'r', encoding='utf-8') as fh:
            cfg = json.load(fh)
        return ['xdg_config'], _extract_server_api_key(cfg)
    except (OSError, json.JSONDecodeError):
        return ['xdg_config'], None


def _write_jackett_setup(data_folder, providers_by_id, tmp_root):
    real_data = _validate_data_folder(data_folder, tmp_root)
    indexers_dir = os.path.join(real_data, 'Indexers')
    for directory in (real_data, indexers_dir):
        os.makedirs(directory, mode=0o700, exist_ok=True)
        os.chmod(directory, 0o700)

    for indexer_id, provider in providers_by_id.items():
        idx_path = os.path.join(indexers_dir, f'{indexer_id}.json')
        idx_cfg = [
            {
                'id': 'sitelink',
                'type': 'inputstring',
                'name': 'Site Link',
                'value': f'{provider.base}/',
            }
        ]
        with open(idx_path, 'w', encoding='utf-8') as fh:
            json.dump(idx_cfg, fh, indent=2)
        os.chmod(idx_path, 0o600)


def _should_omit_clone_file(filename):
    lower = filename.lower()
    return lower in OMITTED_CLONE_FILES or lower.endswith('.log')


def _clone_jackett_runtime(jackett_bin, clone_dir, providers_by_id, tmp_root):
    _validate_jackett_binary(jackett_bin)
    if not _is_safe_isolated_path(clone_dir, tmp_root):
        raise PhaseError('preflight', 'refusing to clone Jackett outside isolated tempdir')

    real_bin = os.path.realpath(jackett_bin)
    src_dir = os.path.dirname(real_bin)
    bin_name = os.path.basename(real_bin)

    os.makedirs(clone_dir, mode=0o700, exist_ok=True)
    os.chmod(clone_dir, 0o700)

    for root, dirs, files in os.walk(src_dir, topdown=True, followlinks=False):
        rel_root = os.path.relpath(root, src_dir)
        dst_root = clone_dir if rel_root == '.' else os.path.join(clone_dir, rel_root)
        dirs[:] = [
            d for d in dirs
            if not os.path.islink(os.path.join(root, d)) and d.lower() not in OMITTED_CLONE_DIRS
        ]
        for d in dirs:
            dst_sub = os.path.join(dst_root, d)
            os.makedirs(dst_sub, mode=0o700, exist_ok=True)
            os.chmod(dst_sub, 0o700)
        for fname in files:
            src_file = os.path.join(root, fname)
            if os.path.islink(src_file) or not os.path.isfile(src_file):
                continue
            if _should_omit_clone_file(fname):
                continue
            dst_file = os.path.join(dst_root, fname)
            shutil.copy2(src_file, dst_file)
            is_exec = os.access(src_file, os.X_OK)
            os.chmod(dst_file, 0o700 if is_exec else 0o600)

    cloned_bin = os.path.join(clone_dir, bin_name)
    if os.path.islink(cloned_bin) or not os.path.isfile(cloned_bin) or not os.access(cloned_bin, os.X_OK):
        raise PhaseError('preflight', 'cloned Jackett binary is missing or not executable')

    defs_dir = os.path.join(clone_dir, 'Definitions')
    os.makedirs(defs_dir, mode=0o700, exist_ok=True)
    os.chmod(defs_dir, 0o700)
    for indexer_id, provider in providers_by_id.items():
        def_path = os.path.join(defs_dir, f'{indexer_id}.yml')
        with open(def_path, 'w', encoding='utf-8') as fh:
            fh.write(_render_cardigann_yaml(indexer_id, provider))
        os.chmod(def_path, 0o600)

    return cloned_bin


def _build_jackett_cmd(cloned_jackett_bin, port, data_folder, tmp_root, real_home):
    if not real_home or not os.path.isabs(real_home):
        raise PhaseError('sandbox', 'real home must be an absolute path')
    canonical_root = os.path.realpath(tmp_root)
    canonical_real_home = os.path.realpath(real_home)
    canonical_data_folder = _validate_data_folder(data_folder, canonical_root)
    if os.path.islink(cloned_jackett_bin) or not _is_safe_isolated_path(cloned_jackett_bin, canonical_root):
        raise PhaseError('sandbox', 'cloned Jackett binary must reside inside isolated root')
    canonical_bin = os.path.realpath(cloned_jackett_bin)
    return [
        SANDBOX_EXEC,
        '-D',
        f'ROOT={canonical_root}',
        '-D',
        f'REALHOME={canonical_real_home}',
        '-p',
        SANDBOX_PROFILE,
        canonical_bin,
        '--ListenPrivate',
        '--NoRestart',
        '--NoUpdates',
        '--Port',
        str(port),
        '--DataFolder',
        canonical_data_folder,
    ]


def _launch_jackett(cloned_jackett_bin, port, data_folder, tmp_root, real_home, clean_env, log_path, work_dir):
    cmd = _build_jackett_cmd(cloned_jackett_bin, port, data_folder, tmp_root, real_home)
    with open(log_path, 'wb') as log_fh:
        return subprocess.Popen(
            cmd,
            cwd=work_dir,
            env=clean_env,
            stdin=subprocess.DEVNULL,
            stdout=log_fh,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )


def _terminate_process_group(proc, timeout=5.0):
    if proc is None:
        return
    pgid = proc.pid
    if proc.poll() is not None:
        return
    try:
        os.killpg(pgid, signal.SIGTERM)
    except ProcessLookupError:
        return
    try:
        proc.wait(timeout=timeout)
        return
    except subprocess.TimeoutExpired:
        pass
    try:
        os.killpg(pgid, signal.SIGKILL)
    except ProcessLookupError:
        return
    try:
        proc.wait(timeout=timeout)
    except subprocess.TimeoutExpired as exc:
        raise PhaseError('cleanup', 'process group failed to terminate within timeout') from exc


def _is_port_listening(port):
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    sock.settimeout(0.5)
    try:
        return sock.connect_ex((HOST, port)) == 0
    finally:
        sock.close()


def _wait_for_jackett_ready(port, data_folder, tmp_root, proc, timeout=30.0):
    deadline = time.monotonic() + timeout
    present_labels = []
    api_key = None
    listening = False
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            present_labels, api_key = _read_isolated_server_api_key(data_folder, tmp_root)
            listening = _is_port_listening(port)
            _emit_diag(
                'startup',
                f'server_config={",".join(present_labels) or "none"} '
                f'api_key={"yes" if api_key else "no"} '
                f'port={port} listening={"yes" if listening else "no"}',
            )
            raise PhaseError('startup', f'jackett exited early with status {proc.returncode}')
        present_labels, api_key = _read_isolated_server_api_key(data_folder, tmp_root)
        listening = _is_port_listening(port) if api_key else False
        if api_key and listening:
            _emit_diag(
                'startup',
                f'server_config={",".join(present_labels) or "none"} '
                f'api_key=yes port={port} listening=yes',
            )
            return api_key
        time.sleep(0.2)
    listening = _is_port_listening(port)
    _emit_diag(
        'startup',
        f'server_config={",".join(present_labels) or "none"} '
        f'api_key={"yes" if api_key else "no"} '
        f'port={port} listening={"yes" if listening else "no"}',
    )
    raise PhaseError('startup', 'jackett did not become ready before timeout')


def _http_get_loopback(port, path_and_query, timeout=15.0):
    conn = HTTPConnection(HOST, port, timeout=timeout)
    try:
        conn.request('GET', path_and_query)
        resp = conn.getresponse()
        return resp.status, {k.lower(): v for k, v in resp.getheaders()}, resp.read()
    finally:
        conn.close()


def _parse_torznab_items(xml_bytes):
    root = ET.fromstring(xml_bytes)
    items = []
    for item in root.findall('./channel/item'):
        title = item.findtext('title') or ''
        enclosure = item.find('enclosure')
        enc_url = enclosure.attrib.get('url', '') if enclosure is not None else ''
        enc_len = enclosure.attrib.get('length', '') if enclosure is not None else ''
        items.append((title, enc_url, enc_len))
    return items


def _parse_torznab_response_total(xml_bytes):
    root = ET.fromstring(xml_bytes)
    channel = root.find('./channel')
    if channel is None:
        return 'absent'
    for elem in channel:
        if elem.tag.rsplit('}', 1)[-1] == 'response':
            total_raw = elem.attrib.get('total')
            if total_raw is not None:
                total_str = total_raw.strip()
                if total_str.isdigit():
                    return total_str
    return 'absent'


def _build_stable_id_map(providers_by_id, expected_releases_by_id):
    stable_id_by_title = {}
    expected_stable_ids = set()
    for indexer_id, provider in providers_by_id.items():
        slot_by_rel_id = {}
        for slot in RELEASE_SLOTS:
            seed = f'{provider.protocol}:{provider.name}:{slot}'
            rel_id = hashlib.sha256(seed.encode('utf-8')).hexdigest()[:16]
            slot_by_rel_id[rel_id] = slot
        for rel in expected_releases_by_id.get(indexer_id, ()):
            rel_id = rel.get('id')
            slot = slot_by_rel_id.get(rel_id)
            if slot is None:
                raise PhaseError('aggregate_search', f'unknown release identity for {indexer_id}')
            stable_id = f'{indexer_id}:{slot}'
            title = rel.get('title')
            if not title or title in stable_id_by_title:
                raise PhaseError('aggregate_search', f'invalid or duplicate release title for {indexer_id}')
            if stable_id in expected_stable_ids:
                raise PhaseError('aggregate_search', f'duplicate stable identity for {indexer_id}')
            stable_id_by_title[title] = stable_id
            expected_stable_ids.add(stable_id)
    return stable_id_by_title, expected_stable_ids


def _map_aggregate_stable_ids(all_titles, stable_id_by_title, expected_stable_ids):
    observed_ids = []
    seen_ids = set()
    for title in all_titles:
        stable_id = stable_id_by_title.get(title)
        if stable_id is None:
            raise PhaseError('aggregate_search', 'unrecognized release identity in aggregate response')
        if stable_id in seen_ids:
            raise PhaseError('aggregate_search', 'duplicate release identity in aggregate response')
        seen_ids.add(stable_id)
        observed_ids.append(stable_id)
    if seen_ids != expected_stable_ids:
        raise PhaseError('aggregate_search', 'missing release identity in aggregate response')
    return observed_ids


def _format_observed_metrics(aggregate_count, aggregate_total, observed_ids, providers_by_id, scoped_counts):
    provider_parts = []
    for indexer_id, provider in providers_by_id.items():
        scope_val = scoped_counts[indexer_id] if indexer_id in scoped_counts else 'absent'
        provider_parts.append(
            f'{indexer_id}(scope={scope_val},searches={provider.searches},downloads={provider.downloads})'
        )
    return _sanitize_message(
        f'OBSERVED aggregate_count={aggregate_count} '
        f'aggregate_total={aggregate_total} '
        f'aggregate_order={",".join(observed_ids)} '
        f'providers={",".join(provider_parts)}'
    )


def _verify_enclosure_url(enclosure_url, expected_port):
    parsed = urlsplit(enclosure_url)
    if parsed.scheme != 'http':
        raise PhaseError('enclosure_download', 'enclosure URL scheme is not http')
    if parsed.hostname not in (HOST, 'localhost'):
        raise PhaseError('enclosure_download', 'enclosure URL host is non-loopback')
    if parsed.port != expected_port:
        raise PhaseError('enclosure_download', 'enclosure URL port mismatch')
    path = parsed.path or '/'
    return f'{path}?{parsed.query}' if parsed.query else path


def _format_observed_order(all_titles, title_meta):
    tokens = []
    for title in all_titles:
        entry = title_meta.get(title)
        tokens.append(entry['token'] if entry is not None else '<unknown>')
    return ','.join(tokens)


def _verify_aggregate_order(all_titles, expected_releases_by_id):
    """Ensure aggregate results match descending Gain (size) order with distinct fixture sizes."""
    entries = []
    title_meta = {}
    for indexer_id, releases in expected_releases_by_id.items():
        for slot_idx, rel in enumerate(releases):
            title = rel['title']
            size = rel['size']
            if title in title_meta:
                raise PhaseError('aggregate_search', 'duplicate titles in expected aggregate fixtures')
            entry = {
                'indexer_id': indexer_id,
                'slot': slot_idx,
                'title': title,
                'size': size,
                'token': f'{indexer_id}:{slot_idx}',
            }
            entries.append(entry)
            title_meta[title] = entry

    sizes = [e['size'] for e in entries]
    if len(set(sizes)) != len(sizes):
        _emit_diag(
            'aggregate_search',
            f'expected_count={len(entries)} unique_sizes={len(set(sizes))}',
        )
        raise PhaseError('aggregate_search', 'fixture sizes must be distinct for aggregate gain ordering')

    expected_entries = sorted(entries, key=lambda e: e['size'], reverse=True)
    expected_titles = [e['title'] for e in expected_entries]
    expected_order = ','.join(e['token'] for e in expected_entries)
    observed_order = _format_observed_order(all_titles, title_meta)
    expected_count = len(expected_titles)
    observed_count = len(all_titles)
    unique_count = len(set(all_titles))

    diag_detail = (
        f'expected_count={expected_count} observed_count={observed_count} '
        f'unique_count={unique_count} expected_order={expected_order} observed_order={observed_order}'
    )

    if observed_count != expected_count:
        _emit_diag('aggregate_search', diag_detail)
        raise PhaseError('aggregate_search', f'expected {expected_count} aggregate items, got {observed_count}')

    if unique_count != observed_count:
        _emit_diag('aggregate_search', diag_detail)
        raise PhaseError('aggregate_search', 'duplicate titles in aggregate response')

    if any(t not in title_meta for t in all_titles):
        _emit_diag('aggregate_search', diag_detail)
        raise PhaseError('aggregate_search', 'unexpected title in aggregate response')

    if all_titles != expected_titles:
        _emit_diag('aggregate_search', diag_detail)
        raise PhaseError('aggregate_search', 'aggregate gain order mismatch')

    return expected_order, observed_order, expected_count, observed_count, unique_count


def _verify_jackett_torznab(port, api_key, providers_by_id):
    expected_releases_by_id = {}
    payload_by_title = {}
    provider_by_title = {}
    scoped_counts = {}

    for indexer_id, provider in providers_by_id.items():
        active = provider._active_releases()
        expected_titles = [r['title'] for r in active]
        expected_releases_by_id[indexer_id] = active
        for r in active:
            payload_by_title[r['title']] = provider.payloads[r['id']]
            provider_by_title[r['title']] = provider

        query = urlencode({'t': 'search', 'apikey': api_key, 'q': SEARCH_QUERY})
        path = f'/api/v2.0/indexers/{quote(indexer_id, safe="")}/results/torznab/api?{query}'
        try:
            status, _, body = _http_get_loopback(port, path)
        except OSError as exc:
            raise PhaseError('scoped_search', f'request failed for {indexer_id}') from exc
        if status != 200:
            _emit_diag('registration', f'indexer={indexer_id} status=http_{status}')
            raise PhaseError('scoped_search', f'unexpected HTTP {status} for {indexer_id}')
        try:
            items = _parse_torznab_items(body)
        except ET.ParseError as exc:
            raise PhaseError('scoped_search', f'invalid Torznab XML for {indexer_id}') from exc

        scoped_counts[indexer_id] = len(items)
        actual_titles = [title for title, _, _ in items]
        if actual_titles != expected_titles:
            raise PhaseError('scoped_search', f'ordered title mismatch for {indexer_id}')
        if provider.searches < 1:
            raise PhaseError('scoped_search', f'provider search counter did not increment for {indexer_id}')

    _emit_diag('registration', f'registered={",".join(providers_by_id)}')

    all_query = urlencode({'t': 'search', 'apikey': api_key, 'q': SEARCH_QUERY})
    all_path = f'/api/v2.0/indexers/all/results/torznab/api?{all_query}'
    try:
        status, _, all_body = _http_get_loopback(port, all_path)
    except OSError as exc:
        raise PhaseError('aggregate_search', 'request failed for aggregate all') from exc
    if status != 200:
        raise PhaseError('aggregate_search', f'unexpected HTTP {status} for aggregate all')
    try:
        all_items = _parse_torznab_items(all_body)
        aggregate_total = _parse_torznab_response_total(all_body)
    except ET.ParseError as exc:
        raise PhaseError('aggregate_search', 'invalid Torznab XML for aggregate all') from exc

    all_titles = [title for title, _, _ in all_items]
    stable_id_by_title, expected_stable_ids = _build_stable_id_map(
        providers_by_id,
        expected_releases_by_id,
    )
    observed_ids = _map_aggregate_stable_ids(all_titles, stable_id_by_title, expected_stable_ids)
    expected_order, observed_order, expected_count, observed_count, unique_count = _verify_aggregate_order(
        all_titles,
        expected_releases_by_id,
    )
    _emit_diag(
        'aggregate_search',
        f'expected_count={expected_count} observed_count={observed_count} '
        f'unique_count={unique_count} expected_order={expected_order} observed_order={observed_order}',
    )

    expected_downloads = {id(p): p.downloads for p in providers_by_id.values()}
    for title, enc_url, _ in all_items:
        if title not in payload_by_title:
            raise PhaseError('enclosure_download', 'unexpected title in aggregate item')
        if not enc_url:
            raise PhaseError('enclosure_download', 'missing enclosure URL')
        dl_path = _verify_enclosure_url(enc_url, port)
        try:
            dl_status, _, dl_bytes = _http_get_loopback(port, dl_path)
        except OSError as exc:
            raise PhaseError('enclosure_download', 'enclosure request failed') from exc
        if dl_status != 200:
            raise PhaseError('enclosure_download', f'enclosure HTTP {dl_status}')
        if dl_bytes != payload_by_title[title]:
            raise PhaseError('enclosure_download', 'enclosure payload byte mismatch')
        prov = provider_by_title[title]
        expected_downloads[id(prov)] += 1

    for indexer_id, provider in providers_by_id.items():
        if provider.downloads != expected_downloads[id(provider)]:
            raise PhaseError('enclosure_download', f'download counter mismatch for {indexer_id}')

    observed_line = _format_observed_metrics(
        len(all_items),
        aggregate_total,
        observed_ids,
        providers_by_id,
        scoped_counts,
    )
    return len(all_items), observed_line


def run_harness(jackett_bin):
    _validate_jackett_binary(jackett_bin)
    _require_macos_sandbox()
    real_home = _resolve_real_home()

    with tempfile.TemporaryDirectory(prefix='monarr-jackett-') as tmp_root:
        os.chmod(tmp_root, 0o700)
        canonical_root = os.path.realpath(tmp_root)
        home_dir = os.path.join(canonical_root, 'home')
        xdg_config_dir = os.path.join(canonical_root, 'xdg_config')
        xdg_data_dir = os.path.join(canonical_root, 'xdg_data')
        xdg_cache_dir = os.path.join(canonical_root, 'xdg_cache')
        tmp_dir = os.path.join(canonical_root, 'tmp')
        work_dir = os.path.join(canonical_root, 'work')
        clone_dir = os.path.join(canonical_root, 'jackett_clone')
        for directory in (home_dir, xdg_config_dir, xdg_data_dir, xdg_cache_dir, tmp_dir, work_dir):
            os.mkdir(directory, 0o700)
            os.chmod(directory, 0o700)

        clean_env = _build_clean_env(
            home_dir,
            xdg_config_dir,
            tmp_dir,
            xdg_data_dir=xdg_data_dir,
            xdg_cache_dir=xdg_cache_dir,
        )
        data_folder = os.path.join(xdg_config_dir, 'Jackett')
        log_path = os.path.join(tmp_dir, 'jackett.log')
        port = _pick_ephemeral_port()

        with (
            reference_indexer_feed.Provider('north', 'torznab') as prov_north,
            reference_indexer_feed.Provider('south', 'torznab') as prov_south,
        ):
            providers_by_id = {'north': prov_north, 'south': prov_south}
            try:
                _write_jackett_setup(data_folder, providers_by_id, canonical_root)
                cloned_bin = _clone_jackett_runtime(jackett_bin, clone_dir, providers_by_id, canonical_root)
            except OSError as exc:
                raise PhaseError('config', 'failed to prepare isolated Jackett clone and configuration') from exc

            _emit_diag(
                'config',
                f'data_folder=xdg_config/Jackett defs={",".join(providers_by_id)} '
                f'indexers={",".join(providers_by_id)}',
            )

            proc = None
            try:
                try:
                    proc = _launch_jackett(
                        cloned_bin,
                        port,
                        data_folder,
                        canonical_root,
                        real_home,
                        clean_env,
                        log_path,
                        work_dir,
                    )
                except OSError as exc:
                    raise PhaseError('startup', 'failed to launch sandboxed Jackett') from exc

                api_key = _wait_for_jackett_ready(port, data_folder, canonical_root, proc)
                total_items, observed_line = _verify_jackett_torznab(port, api_key, providers_by_id)
            finally:
                _terminate_process_group(proc)

    print(observed_line)
    print(
        f'PASS verify_reference_jackett '
        f'(providers={len(providers_by_id)}, items={total_items}, sandbox=loopback-only)'
    )


def _require(ok, msg):
    if not ok:
        raise AssertionError(msg)


def _self_test():
    with (
        reference_indexer_feed.Provider('north', 'torznab') as prov_north,
        reference_indexer_feed.Provider('south', 'torznab') as prov_south,
    ):
        _require(prov_north.base.startswith('http://127.0.0.1:'), 'unexpected provider base')
        _require(prov_north.key != prov_south.key, 'provider keys collided')

        port_north = urlsplit(prov_north.base).port
        status, _, _ = _http_get_loopback(port_north, '/html')
        _require(status == 403, f'expected 403 for missing /html key, got {status}')

        status, _, _ = _http_get_loopback(port_north, f'/html?apikey={prov_south.key}&q=Night+Ferry')
        _require(status == 403, f'expected 403 for cross-provider /html key, got {status}')

        status, hdrs, html_bytes = _http_get_loopback(port_north, f'/html?apikey={prov_north.key}&q=Night+Ferry')
        _require(status == 200 and 'text/html' in hdrs.get('content-type', ''), 'valid /html failed')
        html_text = html_bytes.decode('utf-8')
        _require('<tr class="release">' in html_text, 'missing tr.release row')
        _require('<td class="title">' in html_text and '<td class="size">' in html_text, 'missing title/size cells')
        _require('<a class="detail" href=' in html_text and '<a class="download" href=' in html_text, 'missing links')
        _require(
            re.search(r'<td class="date">\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2}</td>', html_text) is not None,
            'missing yyyy-MM-dd HH:mm:ss date',
        )
        html_dates = re.findall(r'<td class="date">(\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2})</td>', html_text)
        _require(
            len(html_dates) == 3 and len(set(html_dates)) == 3,
            f'expected 3 distinct /html timestamps, got {html_dates}',
        )
        _require(prov_north.searches == 1, f'expected searches=1, got {prov_north.searches}')

        dl_match = re.search(r'class="download" href="([^"]+)"', html_text)
        _require(dl_match is not None, 'missing download href')
        dl_parsed = urlsplit(dl_match.group(1))
        dl_status, _, dl_bytes = _http_get_loopback(port_north, f'{dl_parsed.path}?{dl_parsed.query}')
        _require(dl_status == 200 and dl_bytes.startswith(b'd'), 'download payload failed')
        _require(prov_north.downloads == 1, f'expected downloads=1, got {prov_north.downloads}')

        with tempfile.TemporaryDirectory(prefix='monarr-jackett-test-') as tmp_root:
            os.chmod(tmp_root, 0o700)
            canonical_root = os.path.realpath(tmp_root)
            home_dir = os.path.join(canonical_root, 'home')
            xdg_dir = os.path.join(canonical_root, 'xdg_config')
            xdg_data_dir = os.path.join(canonical_root, 'xdg_data')
            xdg_cache_dir = os.path.join(canonical_root, 'xdg_cache')
            tmp_dir = os.path.join(canonical_root, 'tmp')
            clone_dir = os.path.join(canonical_root, 'jackett_clone')
            for d in (home_dir, xdg_dir, xdg_data_dir, xdg_cache_dir, tmp_dir):
                os.mkdir(d, 0o700)

            env = _build_clean_env(
                home_dir,
                xdg_dir,
                tmp_dir,
                xdg_data_dir=xdg_data_dir,
                xdg_cache_dir=xdg_cache_dir,
            )
            for pkey in PROXY_ENV_KEYS:
                _require(pkey not in env, f'proxy env leaked: {pkey}')
            for req_key in ('HOME', 'CFFIXED_USER_HOME', 'XDG_CONFIG_HOME', 'XDG_DATA_HOME', 'XDG_CACHE_HOME', 'TMPDIR'):
                _require(req_key in env, f'missing required env var: {req_key}')
                _require(_is_safe_isolated_path(env[req_key], canonical_root), f'env var outside root: {req_key}')
            _require(env['CFFIXED_USER_HOME'] == env['HOME'], 'CFFIXED_USER_HOME must match disposable HOME')

            providers = {'north': prov_north, 'south': prov_south}
            data_folder = os.path.join(xdg_dir, 'Jackett')
            _write_jackett_setup(data_folder, providers, canonical_root)
            for indexer_id in ('north', 'south'):
                idx_path = os.path.join(data_folder, 'Indexers', f'{indexer_id}.json')
                _require(os.path.isfile(idx_path), 'indexer config file not written')

            # Clone runtime without symlinks, prior config, logs, or upstream Definitions/
            with tempfile.TemporaryDirectory(prefix='monarr-jackett-src-') as src_root:
                src_bin = os.path.join(src_root, 'jackett')
                with open(src_bin, 'wb') as fh:
                    fh.write(b'#!/bin/sh\nexit 0\n')
                os.chmod(src_bin, 0o755)
                os.makedirs(os.path.join(src_root, 'sub'), exist_ok=True)
                with open(os.path.join(src_root, 'Jackett.Common.dll'), 'wb') as fh:
                    fh.write(b'dll')
                with open(os.path.join(src_root, 'sub', 'dep.dll'), 'wb') as fh:
                    fh.write(b'dep')
                os.makedirs(os.path.join(src_root, 'Definitions'), exist_ok=True)
                with open(os.path.join(src_root, 'Definitions', 'upstream.yml'), 'w', encoding='utf-8') as fh:
                    fh.write('id: upstream\n')
                os.makedirs(os.path.join(src_root, 'logs'), exist_ok=True)
                with open(os.path.join(src_root, 'logs', 'old.log'), 'w', encoding='utf-8') as fh:
                    fh.write('old\n')
                with open(os.path.join(src_root, 'log.txt'), 'w', encoding='utf-8') as fh:
                    fh.write('old\n')
                with open(os.path.join(src_root, 'ServerConfig.json'), 'w', encoding='utf-8') as fh:
                    fh.write('{"APIKey":"stale"}\n')
                os.symlink(os.path.join(src_root, 'Jackett.Common.dll'), os.path.join(src_root, 'bad_link'))

                cloned_bin = _clone_jackett_runtime(src_bin, clone_dir, providers, canonical_root)
                _require(cloned_bin == os.path.join(clone_dir, 'jackett'), 'unexpected cloned binary path')
                _require(not os.path.islink(cloned_bin) and os.access(cloned_bin, os.X_OK), 'cloned bin invalid')
                _require(os.path.isfile(os.path.join(clone_dir, 'Jackett.Common.dll')), 'missing copied dll')
                _require(os.path.isfile(os.path.join(clone_dir, 'sub', 'dep.dll')), 'missing copied subdir dll')
                _require(not os.path.exists(os.path.join(clone_dir, 'Definitions', 'upstream.yml')), 'upstream def leaked')
                _require(not os.path.exists(os.path.join(clone_dir, 'logs')), 'logs dir leaked')
                _require(not os.path.exists(os.path.join(clone_dir, 'log.txt')), 'log.txt leaked')
                _require(not os.path.exists(os.path.join(clone_dir, 'ServerConfig.json')), 'ServerConfig.json leaked')
                _require(not os.path.lexists(os.path.join(clone_dir, 'bad_link')), 'symlink copied into clone')
                _require(
                    sorted(os.listdir(os.path.join(clone_dir, 'Definitions'))) == ['north.yml', 'south.yml'],
                    'unexpected Definitions contents in clone',
                )

            sample_yaml = os.path.join(clone_dir, 'Definitions', 'north.yml')
            with open(sample_yaml, 'r', encoding='utf-8') as fh:
                yaml_text = fh.read()
            _require('id: north' in yaml_text and 'name: north' in yaml_text, 'unexpected cardigann id/name')
            _require('type: public' in yaml_text and 'settings: []' in yaml_text, 'unexpected cardigann header')
            _require('id: "5040"' in yaml_text and 'path: /html' in yaml_text, 'unexpected cardigann search/cat')
            _require('args: "yyyy-MM-dd HH:mm:ss"' in yaml_text, 'unexpected cardigann dateparse format')

            # Regression: sandbox-exec arguments, canonical paths, loopback-only, DataFolder, and REALHOME read denials
            real_home = _resolve_real_home()
            cmd = _build_jackett_cmd(cloned_bin, 9117, data_folder, canonical_root, real_home)
            _require(cmd[0] == SANDBOX_EXEC, 'sandbox-exec must be launcher')
            _require(cmd[1:3] == ['-D', f'ROOT={canonical_root}'], 'missing canonical ROOT param')
            _require(cmd[3:5] == ['-D', f'REALHOME={real_home}'], 'missing canonical REALHOME param')
            _require(cmd[5] == '-p', 'missing -p sandbox profile flag')
            profile_arg = cmd[6]
            _require('(deny file-write*)' in profile_arg, 'missing deny file-write*')
            _require(
                '(allow file-write* (subpath (param "ROOT")) (literal "/dev/null"))' in profile_arg,
                'missing ROOT file-write allow',
            )
            _require('(deny network*)' in profile_arg, 'missing deny network*')
            _require('(allow network* (local ip "localhost:*"))' in profile_arg, 'missing localhost bind allow')
            _require(
                '(allow network-outbound (remote ip "localhost:*"))' in profile_arg,
                'missing localhost outbound allow',
            )
            for restricted_sub in (
                '/Library/Application Support/Jackett',
                '/.config/Jackett',
                '/Library/Application Support/cardigann/definitions',
                '/.config/cardigann/definitions',
            ):
                _require(restricted_sub in profile_arg, f'missing REALHOME read restriction: {restricted_sub}')
            _require(cmd[7] == os.path.realpath(cloned_bin), 'must launch cloned binary')
            _require('--ListenPrivate' in cmd and '--NoRestart' in cmd and '--NoUpdates' in cmd, 'missing Jackett flags')
            df_idx = cmd.index('--DataFolder')
            _require(cmd[df_idx + 1] == os.path.realpath(data_folder), '--DataFolder must point to xdg_config/Jackett')

            # Regression: ServerConfig.json discovery in xdg_config/Jackett for APIKey and ApiKey
            xdg_cfg_file = os.path.join(data_folder, 'ServerConfig.json')
            with open(xdg_cfg_file, 'w', encoding='utf-8') as fh:
                json.dump({'APIKey': 'key-from-xdg-config'}, fh)
            labels, found_key = _read_isolated_server_api_key(data_folder, canonical_root)
            _require(labels == ['xdg_config'] and found_key == 'key-from-xdg-config', 'APIKey pickup failed')

            with open(xdg_cfg_file, 'w', encoding='utf-8') as fh:
                json.dump({'ApiKey': 'key-from-xdg-alt'}, fh)
            labels, found_key = _read_isolated_server_api_key(data_folder, canonical_root)
            _require(labels == ['xdg_config'] and found_key == 'key-from-xdg-alt', 'ApiKey pickup failed')

            # Regression: reject unsafe/external ServerConfig.json paths and invalid DataFolder locations
            with tempfile.TemporaryDirectory(prefix='monarr-jackett-outside-') as outside_root:
                outside_cfg = os.path.join(outside_root, 'ServerConfig.json')
                with open(outside_cfg, 'w', encoding='utf-8') as fh:
                    json.dump({'APIKey': 'outside-secret'}, fh)
                _require(not _is_safe_isolated_file(outside_cfg, canonical_root), 'external file was not rejected')
                wrong_name = os.path.join(data_folder, 'Other.json')
                with open(wrong_name, 'w', encoding='utf-8') as fh:
                    json.dump({'APIKey': 'wrong-name'}, fh)
                _require(not _is_safe_isolated_file(wrong_name, canonical_root), 'wrong filename was not rejected')
                try:
                    _write_jackett_setup(os.path.join(outside_root, 'xdg_config', 'Jackett'), providers, canonical_root)
                    raise AssertionError('external DataFolder was not rejected')
                except PhaseError as exc:
                    _require(exc.phase == 'config', 'unexpected phase for external DataFolder')
                try:
                    _write_jackett_setup(os.path.join(home_dir, 'Jackett'), providers, canonical_root)
                    raise AssertionError('non-xdg_config DataFolder was not rejected')
                except PhaseError as exc:
                    _require(exc.phase == 'config', 'unexpected phase for non-xdg_config DataFolder')

        sample_rss = (
            '<?xml version="1.0" encoding="UTF-8"?>'
            '<rss version="2.0"><channel>'
            '<item><title>T1</title>'
            '<enclosure url="http://127.0.0.1:9117/dl/1?apikey=secret" length="123" type="application/x-bittorrent"/>'
            '</item></channel></rss>'
        ).encode('utf-8')
        parsed_items = _parse_torznab_items(sample_rss)
        _require(len(parsed_items) == 1 and parsed_items[0][0] == 'T1', 'torznab XML parse failed')
        _require(
            _verify_enclosure_url(parsed_items[0][1], 9117) == '/dl/1?apikey=secret',
            'loopback enclosure URL check failed',
        )

        try:
            _verify_enclosure_url('http://example.com:9117/dl/1', 9117)
            raise AssertionError('non-loopback enclosure URL was not rejected')
        except PhaseError as exc:
            _require(exc.phase == 'enclosure_download', 'unexpected phase for non-loopback rejection')

        sanitized = _sanitize_message('failed http://127.0.0.1:9117/api?apikey=abc123&q=test')
        _require('abc123' not in sanitized and '127.0.0.1' not in sanitized, 'sanitization leaked token/URL')

        # Regression: strict aggregate Gain (descending size) order, distinct sizes, and mismatch diagnostics
        north_active = prov_north._active_releases()
        south_active = prov_south._active_releases()
        expected_releases = {'north': north_active, 'south': south_active}
        agg_entries = [
            ('north', idx, rel) for idx, rel in enumerate(north_active)
        ] + [
            ('south', idx, rel) for idx, rel in enumerate(south_active)
        ]
        agg_entries.sort(key=lambda item: item[2]['size'], reverse=True)
        agg_titles = [item[2]['title'] for item in agg_entries]
        expected_tokens = ','.join(f'{pid}:{slot}' for pid, slot, _ in agg_entries)

        exp_order, obs_order, exp_cnt, obs_cnt, uniq_cnt = _verify_aggregate_order(
            agg_titles,
            expected_releases,
        )
        _require(exp_order == expected_tokens and obs_order == expected_tokens, 'unexpected aggregate order tokens')
        _require(exp_cnt == 6 and obs_cnt == 6 and uniq_cnt == 6, 'unexpected aggregate counts')

        for pid, rels in expected_releases.items():
            subset_slots = [slot for prov_id, slot, _ in agg_entries if prov_id == pid]
            _require(subset_slots == [1, 0, 2], f'expected 1,0,2 Gain slot order for {pid}, got {subset_slots}')

        diag_buf = io.StringIO()
        wrong_titles = [r['title'] for r in north_active] + [r['title'] for r in south_active]
        try:
            with contextlib.redirect_stdout(diag_buf):
                _verify_aggregate_order(wrong_titles, expected_releases)
            raise AssertionError('aggregate gain order mismatch was not rejected')
        except PhaseError as exc:
            _require(exc.phase == 'aggregate_search', 'unexpected phase for aggregate order drift')
            diag_out = diag_buf.getvalue()
            _require(
                f'DIAG aggregate_search: expected_count=6 observed_count=6 unique_count=6 '
                f'expected_order={expected_tokens} '
                f'observed_order=north:0,north:1,north:2,south:0,south:1,south:2' in diag_out,
                f'missing sanitized aggregate order diagnostic: {diag_out}',
            )

        dup_buf = io.StringIO()
        try:
            with contextlib.redirect_stdout(dup_buf):
                _verify_aggregate_order([agg_titles[0]] * len(agg_titles), expected_releases)
            raise AssertionError('duplicate aggregate titles were not rejected')
        except PhaseError as exc:
            _require(exc.phase == 'aggregate_search', 'unexpected phase for duplicate aggregate titles')
            _require('unique_count=1' in dup_buf.getvalue(), f'missing unique_count diagnostic: {dup_buf.getvalue()}')

        count_buf = io.StringIO()
        try:
            with contextlib.redirect_stdout(count_buf):
                _verify_aggregate_order(agg_titles[:-1], expected_releases)
            raise AssertionError('short aggregate count was not rejected')
        except PhaseError as exc:
            _require(exc.phase == 'aggregate_search', 'unexpected phase for aggregate count mismatch')
            _require(
                'expected_count=6 observed_count=5' in count_buf.getvalue(),
                f'missing count mismatch diagnostic: {count_buf.getvalue()}',
            )

        tie_buf = io.StringIO()
        try:
            with contextlib.redirect_stdout(tie_buf):
                _verify_aggregate_order(
                    ['t0', 't1'],
                    {
                        'north': [{'title': 't0', 'size': 1024}],
                        'south': [{'title': 't1', 'size': 1024}],
                    },
                )
            raise AssertionError('non-distinct fixture sizes were not rejected')
        except PhaseError as exc:
            _require(exc.phase == 'aggregate_search', 'unexpected phase for non-distinct fixture sizes')
            _require('unique_sizes=1' in tie_buf.getvalue(), f'missing distinct sizes diagnostic: {tie_buf.getvalue()}')

        # Regression: stable OBSERVED metrics, XML total parsing, and fail-closed identity checks
        _require(_parse_torznab_response_total(sample_rss) == 'absent', 'expected absent total without response tag')
        total_rss = (
            '<?xml version="1.0" encoding="UTF-8"?>'
            '<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel>'
            '<torznab:response offset="0" total="6"/>'
            '<item><title>T1</title></item>'
            '</channel></rss>'
        ).encode('utf-8')
        _require(_parse_torznab_response_total(total_rss) == '6', 'expected parsed total=6')

        providers_map = {'north': prov_north, 'south': prov_south}
        stable_map, expected_sids = _build_stable_id_map(providers_map, expected_releases)
        observed_sids = _map_aggregate_stable_ids(agg_titles, stable_map, expected_sids)
        _require(len(observed_sids) == 6 and set(observed_sids) == expected_sids, 'unexpected mapped stable IDs')
        reversed_sids = _map_aggregate_stable_ids(list(reversed(agg_titles)), stable_map, expected_sids)
        _require(reversed_sids == list(reversed(observed_sids)), 'stable ID mapping should preserve actual order')

        try:
            _build_stable_id_map({'north': prov_north}, {'north': [{'id': 'unknown-id', 'title': 'X'}]})
            raise AssertionError('unknown release id was not rejected')
        except PhaseError as exc:
            _require(exc.phase == 'aggregate_search', 'unexpected phase for unknown release id')

        for bad_titles in (
            agg_titles[:-1] + ['Unknown.Release'],
            [agg_titles[0]] + agg_titles[:-1],
            agg_titles[:-1],
        ):
            try:
                _map_aggregate_stable_ids(bad_titles, stable_map, expected_sids)
                raise AssertionError('invalid aggregate identity set was not rejected')
            except PhaseError as exc:
                _require(exc.phase == 'aggregate_search', 'unexpected phase for invalid aggregate identity')

        obs_line = _format_observed_metrics(
            6,
            'absent',
            observed_sids,
            providers_map,
            {'north': 3, 'south': 3},
        )
        _require(
            obs_line.startswith('OBSERVED aggregate_count=6 aggregate_total=absent aggregate_order='),
            f'unexpected OBSERVED prefix: {obs_line}',
        )
        _require(
            f'providers=north(scope=3,searches={prov_north.searches},downloads={prov_north.downloads}),'
            f'south(scope=3,searches={prov_south.searches},downloads={prov_south.downloads})' in obs_line,
            f'missing provider counters in OBSERVED: {obs_line}',
        )
        for title in agg_titles:
            _require(title not in obs_line, 'OBSERVED leaked synthetic release title')

    print('PASS verify_reference_jackett self-test (html, cardigann, env, clone, sandbox, xml, loopback, sanitize)')


def main(argv=None):
    parser = argparse.ArgumentParser(
        description='Isolated macOS Jackett Torznab verification harness.'
    )
    parser.add_argument('--jackett', help='Absolute path to Jackett binary.')
    parser.add_argument('--self-test', action='store_true', help='Run built-in self-test.')
    args = parser.parse_args(argv)

    try:
        if args.self_test:
            _self_test()
            return 0
        if not args.jackett:
            raise PhaseError('preflight', '--jackett <absolute binary> is required')
        run_harness(args.jackett)
        return 0
    except PhaseError as exc:
        print(f'FAIL {exc.phase}: {exc.message}', file=sys.stderr)
        return 1
    except Exception as exc:
        print(f'FAIL unexpected: {_sanitize_message(exc)}', file=sys.stderr)
        return 1


if __name__ == '__main__':
    sys.exit(main())
