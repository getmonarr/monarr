"""Offline loopback-only reference harness for NZBHydra2 against synthetic Newznab providers."""
import argparse
import hashlib
from http.client import HTTPConnection
import os
from pathlib import Path
import re
import secrets
import signal
import socket
import subprocess
import sys
import tempfile
import time
from urllib.parse import urlencode, urlsplit
import xml.etree.ElementTree as ET
import zipfile

try:
    from scripts.reference_indexer_feed import NEWZNAB_NS, Provider
except ImportError:
    _SCRIPT_DIR = str(Path(__file__).resolve().parent)
    if _SCRIPT_DIR not in sys.path:
        sys.path.insert(0, _SCRIPT_DIR)
    from reference_indexer_feed import NEWZNAB_NS, Provider

LOOPBACK_HOST = '127.0.0.1'
SANDBOX_EXEC = '/usr/bin/sandbox-exec'
SANDBOX_PROFILE = (
    '(version 1)'
    '(allow default)'
    '(deny file-write*)'
    '(allow file-write* (subpath (param "ROOT")) (literal "/dev/null"))'
    '(deny network*)'
    '(allow network* (local ip "localhost:*"))'
    '(allow network-outbound (remote ip "localhost:*"))'
)
BASE_CONFIG_ENTRY = 'BOOT-INF/classes/config/baseConfig.yml'
MANIFEST_ENTRY = 'META-INF/MANIFEST.MF'
STARTUP_TIMEOUT_SECONDS = 60.0
HTTP_TIMEOUT_SECONDS = 10.0
POLL_INTERVAL_SECONDS = 0.5
MAX_DIAGNOSTIC_LOG_BYTES = 256 * 1024
MAX_DIAGNOSTIC_EXCEPTIONS = 6

_STARTUP_MARKERS = (
    ('spring_boot_started', 'Started NzbHydra2'),
    ('spring_app_failed', 'Application run failed'),
    ('spring_context_error', 'Error creating bean'),
    ('port_in_use', 'already in use'),
    ('bind_failed', 'Failed to bind'),
    ('unsupported_class_version', 'UnsupportedClassVersionError'),
    ('main_class_missing', 'Could not find or load main class'),
    ('class_not_found', 'ClassNotFoundException'),
    ('no_class_def_found', 'NoClassDefFoundError'),
    ('out_of_memory', 'OutOfMemoryError'),
    ('yaml_parse_error', 'YAMLException'),
    ('config_bind_error', 'Failed to bind properties'),
    ('access_denied', 'AccessDeniedException'),
    ('permission_denied', 'Permission denied'),
    ('db_error', 'JdbcSQL'),
    ('flyway_error', 'FlywayException'),
    ('tomcat_started', 'Tomcat started on port'),
    ('jetty_started', 'Started Server@'),
    ('invalid_startup_options', 'Invalid startup options detected'),
)

_JAVA_EXC_ALLOWLIST_RE = re.compile(
    r'(?<![:/\w.=?&-])'
    r'((?:(?:java|javax|jakarta|org\.springframework|org\.nzbhydra|org\.yaml|'
    r'com\.fasterxml|org\.hibernate|org\.h2|org\.apache|org\.eclipse|'
    r'io\.netty|ch\.qos|sun|com\.sun|net)\.(?:[a-z_][a-z0-9_]*\.)*)?'
    r'[A-Z][A-Za-z0-9]{1,80}(?:Exception|Error|Throwable))'
    r'(?![A-Za-z0-9_./=?&-]|:(?!\s|$))'
)
_STRICT_JAVA_IDENT_RE = re.compile(r'^[A-Za-z0-9_.]+$')
_SAFE_VERSION_RE = re.compile(r'^[0-9]+(?:\.[0-9]+){0,3}(?:-[A-Za-z0-9._-]+)?$')
_SAFE_DIAG_VALUE_RE = re.compile(r'^[A-Za-z0-9_.,-]+$')
_RELEASE_SLOTS = ('r1', 'r2', 'r3', 'extra')
_SAFE_STABLE_ID_RE = re.compile(r'^[A-Za-z0-9_-]+:[A-Za-z0-9_-]+$')


class HarnessError(Exception):
    """Sanitized harness failure carrying phase, optional HTTP status, and diagnostics."""

    def __init__(self, phase, http_status=None, diagnostics=None):
        self.phase = phase
        self.http_status = http_status
        self.diagnostics = dict(diagnostics) if diagnostics else {}
        super().__init__(phase)


def _validate_executable_abs(path_str, label):
    if not path_str or not os.path.isabs(path_str):
        raise HarnessError(f'cli_{label}_not_absolute')
    if not os.path.isfile(path_str) or not os.access(path_str, os.X_OK):
        raise HarnessError(f'cli_{label}_not_executable')


def _validate_file_abs(path_str, label):
    if not path_str or not os.path.isabs(path_str):
        raise HarnessError(f'cli_{label}_not_absolute')
    if not os.path.isfile(path_str) or not os.access(path_str, os.R_OK):
        raise HarnessError(f'cli_{label}_not_readable')


def _require_macos_sandbox():
    if sys.platform != 'darwin':
        raise HarnessError('sandbox_unsupported_os')
    if not os.path.isfile(SANDBOX_EXEC) or not os.access(SANDBOX_EXEC, os.X_OK):
        raise HarnessError('sandbox_exec_missing')


def _allocate_loopback_port():
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    try:
        sock.bind((LOOPBACK_HOST, 0))
        return sock.getsockname()[1]
    finally:
        sock.close()


def _yaml_quote(value):
    escaped = str(value).replace('\\', '\\\\').replace('"', '\\"')
    return f'"{escaped}"'


def _format_indexer_block(indexer_id, provider):
    lines = [
        f'  - id: {_yaml_quote(indexer_id)}',
        f'    name: {_yaml_quote(provider.name)}',
        f'    host: {_yaml_quote(provider.base)}',
        f'    apiKey: {_yaml_quote(provider.key)}',
        '    apiPath: "/api"',
        '    backend: "NEWZNAB"',
        '    searchModuleType: "NEWZNAB"',
        '    configComplete: true',
        '    state: "ENABLED"',
    ]
    return lines


def patch_base_config_yaml(raw_yaml, hydra_port, hydra_api_key, providers):
    """Patch bundled baseConfig.yml text with synthetic loopback settings."""
    main_overrides = {
        'host': _yaml_quote(LOOPBACK_HOST),
        'port': str(int(hydra_port)),
        'apiKey': _yaml_quote(hydra_api_key),
        'checkOpenPort': 'false',
        'updateCheckEnabled': 'false',
    }
    patched_main_keys = set()
    main_indent = '  '
    section = None
    skip_section_body = False
    saw_main = False
    saw_indexers = False
    out_lines = []

    top_key_re = re.compile(r'^([A-Za-z0-9_-]+):(?:\s*(.*))?$')
    sub_key_re = re.compile(r'^(\s+)([A-Za-z0-9_-]+):(.*)$')

    def flush_missing_main():
        for key, val in main_overrides.items():
            if key not in patched_main_keys:
                out_lines.append(f'{main_indent}{key}: {val}')
                patched_main_keys.add(key)

    for line in raw_yaml.splitlines():
        if line and not line[0].isspace() and not line.startswith('#'):
            top_match = top_key_re.match(line)
            if top_match:
                if section == 'main':
                    flush_missing_main()
                section = top_match.group(1)
                skip_section_body = False
                if section == 'main':
                    saw_main = True
                    out_lines.append('main:')
                    continue
                if section == 'indexers':
                    saw_indexers = True
                    skip_section_body = True
                    out_lines.append('indexers:')
                    for idx_id, prov in providers:
                        out_lines.extend(_format_indexer_block(idx_id, prov))
                    continue

        if skip_section_body:
            continue

        if section == 'main' and line and line[0].isspace() and not line.lstrip().startswith('#'):
            sub_match = sub_key_re.match(line)
            if sub_match:
                indent, key, _ = sub_match.groups()
                if key in main_overrides:
                    main_indent = indent
                    out_lines.append(f'{indent}{key}: {main_overrides[key]}')
                    patched_main_keys.add(key)
                    continue

        out_lines.append(line)

    if section == 'main':
        flush_missing_main()

    if not saw_main or not saw_indexers:
        raise HarnessError('config_invalid_base')

    patched = '\n'.join(out_lines) + '\n'
    _verify_explicit_loopback_host(patched)
    return patched


def _verify_explicit_loopback_host(patched_yaml):
    """Ensure main.host is explicitly configured to loopback in patched YAML."""
    in_main = False
    expected_host = f'host: {_yaml_quote(LOOPBACK_HOST)}'
    for line in patched_yaml.splitlines():
        if line and not line[0].isspace() and not line.startswith('#'):
            in_main = line.startswith('main:')
            continue
        if in_main and line.strip() == expected_host:
            return
    raise HarnessError('config_non_loopback_host')


def _read_jar_version(jar_path):
    """Read and sanitize the jar Implementation-Version from manifest if present."""
    try:
        with zipfile.ZipFile(jar_path, 'r') as zf:
            manifest = zf.read(MANIFEST_ENTRY).decode('utf-8', errors='replace')
    except (OSError, KeyError, zipfile.BadZipFile):
        return 'unknown'

    for line in manifest.splitlines():
        if ':' not in line:
            continue
        key, value = line.split(':', 1)
        if key.strip() in ('Implementation-Version', 'Specification-Version'):
            candidate = value.strip()
            if _SAFE_VERSION_RE.fullmatch(candidate):
                return candidate
    return 'unknown'


def _read_bounded_log_text(log_path, max_bytes=MAX_DIAGNOSTIC_LOG_BYTES):
    """Read at most max_bytes from a private child log file without retaining raw lines."""
    if not log_path or not os.path.isfile(log_path):
        return ''
    try:
        size = os.path.getsize(log_path)
        with open(log_path, 'rb') as fh:
            if size <= max_bytes:
                raw = fh.read(max_bytes)
            else:
                half = max_bytes // 2
                head = fh.read(half)
                fh.seek(-half, os.SEEK_END)
                tail = fh.read(half)
                raw = head + b'\n' + tail
        return raw.decode('utf-8', errors='replace')
    except OSError:
        return ''


def extract_sanitized_log_diagnostics(log_text):
    """Extract only hardcoded startup marker names and allowlisted Java exception identifiers."""
    markers = []
    lower_text = log_text.lower()
    for name, needle in _STARTUP_MARKERS:
        if needle.lower() in lower_text:
            markers.append(name)

    exceptions = []
    seen = set()
    for match in _JAVA_EXC_ALLOWLIST_RE.finditer(log_text):
        ident = match.group(1)
        if ident not in seen and _STRICT_JAVA_IDENT_RE.fullmatch(ident):
            seen.add(ident)
            exceptions.append(ident)
            if len(exceptions) >= MAX_DIAGNOSTIC_EXCEPTIONS:
                break

    return markers, exceptions


def _is_loopback_port_listening(port):
    """Return True if loopback TCP port accepts a connection."""
    sock = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    sock.settimeout(0.2)
    try:
        sock.connect((LOOPBACK_HOST, int(port)))
        return True
    except OSError:
        return False
    finally:
        sock.close()


def _collect_failure_diagnostics(proc, log_path, yml_path, hydra_port, jar_version, ready):
    """Build sanitized failure diagnostics without exposing raw log lines, URLs, or keys."""
    exit_code = proc.poll() if proc is not None else None
    service_alive = proc is not None and exit_code is None
    yml_ok = bool(yml_path and os.path.isfile(yml_path) and os.path.getsize(yml_path) > 0)
    port_open = _is_loopback_port_listening(hydra_port)
    log_text = _read_bounded_log_text(log_path)
    markers, exceptions = extract_sanitized_log_diagnostics(log_text)

    diag = {
        'jar_version': jar_version or 'unknown',
        'yml': yml_ok,
        'readiness': bool(ready),
        'service': service_alive,
        'port': port_open,
        'markers': ','.join(markers) if markers else 'none',
        'exceptions': ','.join(exceptions) if exceptions else 'none',
    }
    if exit_code is not None:
        diag['exit_code'] = int(exit_code)
    return diag


def _format_diagnostics(diagnostics):
    """Format sanitized diagnostic key=value pairs for stderr reporting."""
    if not diagnostics:
        return ''
    ordered_keys = (
        'exit_code',
        'jar_version',
        'yml',
        'readiness',
        'service',
        'port',
        'markers',
        'exceptions',
    )
    parts = []
    for key in ordered_keys:
        if key not in diagnostics:
            continue
        val = diagnostics[key]
        if isinstance(val, bool):
            rendered = 'true' if val else 'false'
        elif isinstance(val, int):
            rendered = str(val)
        else:
            text = str(val)
            rendered = text if _SAFE_DIAG_VALUE_RE.fullmatch(text) else 'sanitized'
        parts.append(f'{key}={rendered}')
    return (' ' + ' '.join(parts)) if parts else ''


def build_hydra_command(java_path, jar_path, data_dir, home_dir, tmp_dir, hydra_port, root_dir=None):
    """Build sandboxed Java 21 command with private home, IPv4 stack, and loopback flags."""
    sandbox_root = os.path.realpath(
        root_dir if root_dir is not None else os.path.commonpath([data_dir, home_dir, tmp_dir])
    )
    resolved_data = os.path.realpath(data_dir)
    resolved_home = os.path.realpath(home_dir)
    resolved_tmp = os.path.realpath(tmp_dir)
    return [
        SANDBOX_EXEC,
        '-D',
        f'ROOT={sandbox_root}',
        '-p',
        SANDBOX_PROFILE,
        java_path,
        f'-Djava.io.tmpdir={resolved_tmp}',
        f'-Duser.home={resolved_home}',
        '-Djava.net.preferIPv4Stack=true',
        '-jar',
        jar_path,
        '--datafolder',
        resolved_data,
        '--nobrowser',
        f'--host={LOOPBACK_HOST}',
        f'--port={int(hydra_port)}',
        'directstart',
    ]


def _load_and_patch_config(jar_path, hydra_port, hydra_api_key, providers):
    try:
        with zipfile.ZipFile(jar_path, 'r') as zf:
            raw_bytes = zf.read(BASE_CONFIG_ENTRY)
    except (OSError, KeyError, zipfile.BadZipFile) as exc:
        raise HarnessError('config_read_jar') from exc

    raw_yaml = raw_bytes.decode('utf-8')
    return patch_base_config_yaml(raw_yaml, hydra_port, hydra_api_key, providers)


def _loopback_http_get(port, path, timeout=HTTP_TIMEOUT_SECONDS):
    conn = HTTPConnection(LOOPBACK_HOST, port, timeout=timeout)
    try:
        conn.request('GET', path)
        resp = conn.getresponse()
        body = resp.read()
        return resp.status, {k.lower(): v for k, v in resp.getheaders()}, body
    finally:
        conn.close()


def _wait_for_hydra_ready(proc, hydra_port, hydra_api_key):
    deadline = time.monotonic() + STARTUP_TIMEOUT_SECONDS
    caps_path = '/api?' + urlencode({'t': 'caps', 'apikey': hydra_api_key})
    last_status = None
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            raise HarnessError('startup_exited_early')
        try:
            status, _, body = _loopback_http_get(hydra_port, caps_path, timeout=2.0)
            last_status = status
            if status == 200:
                root = ET.fromstring(body)
                if root.tag == 'caps':
                    return
        except (OSError, ET.ParseError):
            pass
        time.sleep(POLL_INTERVAL_SECONDS)
    raise HarnessError('startup_timeout', http_status=last_status)


def _terminate_process_group(proc):
    if proc is None or proc.poll() is not None:
        return
    try:
        os.killpg(proc.pid, signal.SIGTERM)
    except ProcessLookupError:
        return
    try:
        proc.wait(timeout=5.0)
        return
    except subprocess.TimeoutExpired:
        pass
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except ProcessLookupError:
        return
    try:
        proc.wait(timeout=5.0)
    except subprocess.TimeoutExpired:
        pass


def _parse_search_response(xml_bytes, phase):
    try:
        root = ET.fromstring(xml_bytes)
    except ET.ParseError as exc:
        raise HarnessError(f'{phase}_invalid_xml') from exc

    ns = {'nz': NEWZNAB_NS}
    resp_el = root.find('./channel/nz:response', ns)
    if resp_el is None:
        raise HarnessError(f'{phase}_missing_response_meta')
    try:
        total = int(resp_el.attrib.get('total', '-1'))
    except ValueError as exc:
        raise HarnessError(f'{phase}_invalid_total') from exc

    items = root.findall('./channel/item')
    return total, items


def _validate_loopback_enclosure(enc_url, expected_port):
    parsed = urlsplit(enc_url)
    if parsed.scheme != 'http':
        raise HarnessError('download_non_http_enclosure')
    if parsed.hostname not in (LOOPBACK_HOST, 'localhost'):
        raise HarnessError('download_non_loopback_enclosure')
    if parsed.port != expected_port:
        raise HarnessError('download_unexpected_port')
    if not parsed.path:
        raise HarnessError('download_empty_path')
    return f'{parsed.path}?{parsed.query}' if parsed.query else parsed.path


def _build_expected_release_map(providers):
    """Map each active provider release title to its provider ID, release ID, and expected bytes."""
    expected = {}
    seen_payloads = set()
    for provider_id, provider in providers:
        for rel in provider._active_releases():
            title = rel['title']
            payload = provider.payloads[rel['id']]
            if title in expected:
                raise HarnessError('search_duplicate_expected_title')
            if not payload or payload in seen_payloads:
                raise HarnessError('search_duplicate_expected_payload')
            seen_payloads.add(payload)
            expected[title] = (provider_id, rel['id'], payload)
    return expected


def _extract_and_validate_search_items(items, expected_by_title, hydra_port):
    """Validate provider-scoped result identity, distinct IDs/URLs, and loopback enclosure URLs."""
    seen_titles = set()
    seen_guids = set()
    seen_urls = set()
    seen_paths = set()
    plan = []

    for it in items:
        title = (it.findtext('title') or '').strip()
        if title in seen_titles:
            raise HarnessError('search_duplicate_title')
        seen_titles.add(title)
        if title not in expected_by_title:
            raise HarnessError('search_unexpected_title')

        guid = (it.findtext('guid') or '').strip()
        if not guid:
            raise HarnessError('search_missing_guid')
        if guid in seen_guids:
            raise HarnessError('search_duplicate_guid')
        seen_guids.add(guid)

        enc_el = it.find('enclosure')
        if enc_el is None or 'url' not in enc_el.attrib:
            raise HarnessError('download_missing_enclosure')
        enc_url = enc_el.attrib['url']
        dl_path = _validate_loopback_enclosure(enc_url, hydra_port)
        if enc_url in seen_urls or dl_path in seen_paths:
            raise HarnessError('download_duplicate_enclosure_url')
        seen_urls.add(enc_url)
        seen_paths.add(dl_path)

        provider_id, rel_id, expected_bytes = expected_by_title[title]
        plan.append((title, provider_id, rel_id, expected_bytes, dl_path))

    if seen_titles != set(expected_by_title):
        raise HarnessError('search_missing_provider_titles')

    return plan


def _verify_aggregate_downloads(plan, fetch_fn, providers):
    """Fetch every aggregate attachment link and verify each expected byte sequence exactly once."""
    seen_payloads = set()
    total_bytes = 0
    expected_counts = {provider_id: 0 for provider_id, _ in providers}

    for _, provider_id, _, expected_bytes, dl_path in plan:
        try:
            dl_status, _, dl_bytes = fetch_fn(dl_path)
        except OSError as exc:
            raise HarnessError('download_request_failed') from exc
        if dl_status != 200:
            raise HarnessError('download_http_error', http_status=dl_status)
        if not dl_bytes or dl_bytes != expected_bytes:
            raise HarnessError('download_bytes_mismatch')
        if dl_bytes in seen_payloads:
            raise HarnessError('download_duplicate_payload')
        seen_payloads.add(dl_bytes)
        total_bytes += len(dl_bytes)
        expected_counts[provider_id] += 1

    if len(seen_payloads) != len(plan):
        raise HarnessError('download_missing_expected_payload')

    for provider_id, provider in providers:
        if provider.downloads != expected_counts[provider_id]:
            raise HarnessError('download_proxy_counter_mismatch')

    return total_bytes, len(seen_payloads)


def _resolve_release_slot(provider, rel_id):
    """Map a provider's hashed release ID back to its deterministic slot ('r1', 'r2', etc.)."""
    for slot in _RELEASE_SLOTS:
        seed = f'{provider.protocol}:{provider.name}:{slot}'
        candidate = hashlib.sha256(seed.encode('utf-8')).hexdigest()[:16]
        if candidate == rel_id:
            return slot
    raise HarnessError('search_unknown_release_slot')


def _build_stable_id_map(providers):
    """Map each expected release title to a sanitized stable '<provider>:<slot>' identifier."""
    stable_by_title = {}
    seen_stable_ids = set()
    for provider_id, provider in providers:
        for rel in provider._active_releases():
            title = rel['title']
            slot = _resolve_release_slot(provider, rel['id'])
            stable_id = f'{provider_id}:{slot}'
            if not _SAFE_STABLE_ID_RE.fullmatch(stable_id):
                raise HarnessError('search_invalid_stable_id')
            if title in stable_by_title:
                raise HarnessError('search_duplicate_expected_title')
            if stable_id in seen_stable_ids:
                raise HarnessError('search_duplicate_stable_id')
            seen_stable_ids.add(stable_id)
            stable_by_title[title] = stable_id
    return stable_by_title


def _extract_observed_ids(items, stable_by_title, require_all=True):
    """Map parsed XML items to stable '<provider>:<slot>' IDs in actual returned order."""
    observed_ids = []
    seen_ids = set()
    for it in items:
        title = (it.findtext('title') or '').strip()
        if title not in stable_by_title:
            raise HarnessError('search_unexpected_title')
        stable_id = stable_by_title[title]
        if stable_id in seen_ids:
            raise HarnessError('search_duplicate_stable_id')
        seen_ids.add(stable_id)
        observed_ids.append(stable_id)
    if require_all and seen_ids != set(stable_by_title.values()):
        raise HarnessError('search_missing_stable_ids')
    return observed_ids


def _format_observed_metrics(
    observed_ids,
    reported_total,
    providers,
    scoped_count=None,
    scoped_reported_total=None,
):
    """Format compact deterministic OBSERVED metrics without titles or remote data."""
    for stable_id in observed_ids:
        if not _SAFE_STABLE_ID_RE.fullmatch(stable_id):
            raise HarnessError('search_invalid_stable_id')
    total_str = str(int(reported_total)) if reported_total is not None else 'absent'
    searches_str = ','.join(f'{pid}:{int(prov.searches)}' for pid, prov in providers)
    downloads_str = ','.join(f'{pid}:{int(prov.downloads)}' for pid, prov in providers)
    parts = [
        f'aggregate_count={len(observed_ids)}',
        f'reported_total={total_str}',
        f'order={",".join(observed_ids) if observed_ids else "none"}',
        f'upstream_searches={searches_str}',
        f'upstream_downloads={downloads_str}',
    ]
    if scoped_count is not None:
        parts.append(f'scoped_count={int(scoped_count)}')
    if scoped_reported_total is not None or scoped_count is not None:
        scoped_total_str = str(int(scoped_reported_total)) if scoped_reported_total is not None else 'absent'
        parts.append(f'scoped_reported_total={scoped_total_str}')
    return 'OBSERVED verify_reference_hydra ' + ' '.join(parts)


def run_harness(java_path, jar_path):
    """Run the sandboxed NZBHydra2 reference verification harness."""
    _validate_executable_abs(java_path, 'java')
    _validate_file_abs(jar_path, 'jar')
    _require_macos_sandbox()

    hydra_api_key = secrets.token_hex(16)
    hydra_port = _allocate_loopback_port()

    with tempfile.TemporaryDirectory(prefix='monarr-hydra-ref-') as base_tmp_raw:
        os.chmod(base_tmp_raw, 0o700)
        base_tmp = os.path.realpath(base_tmp_raw)
        data_dir = os.path.join(base_tmp, 'data')
        home_dir = os.path.join(base_tmp, 'home')
        tmp_dir = os.path.join(base_tmp, 'tmp')
        for d in (data_dir, home_dir, tmp_dir):
            os.makedirs(d, mode=0o700, exist_ok=True)
            os.chmod(d, 0o700)

        clean_env = {
            'HOME': home_dir,
            'TMPDIR': tmp_dir,
            'PATH': '/usr/bin:/bin',
        }
        jar_version = _read_jar_version(jar_path)
        log_path = os.path.join(tmp_dir, 'hydra-child.log')

        with Provider('north', 'newznab') as prov_north, Provider('south', 'newznab') as prov_south:
            providers = [('north', prov_north), ('south', prov_south)]
            patched_yml = _load_and_patch_config(jar_path, hydra_port, hydra_api_key, providers)
            yml_path = os.path.join(data_dir, 'nzbhydra.yml')
            with open(yml_path, 'w', encoding='utf-8') as fh:
                fh.write(patched_yml)
            os.chmod(yml_path, 0o600)

            cmd = build_hydra_command(
                java_path,
                jar_path,
                data_dir,
                home_dir,
                tmp_dir,
                hydra_port,
                root_dir=base_tmp,
            )

            proc = None
            log_fh = None
            ready = False
            try:
                log_fd = os.open(log_path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
                log_fh = os.fdopen(log_fd, 'wb')
                proc = subprocess.Popen(
                    cmd,
                    cwd=data_dir,
                    env=clean_env,
                    stdin=subprocess.DEVNULL,
                    stdout=log_fh,
                    stderr=subprocess.STDOUT,
                    shell=False,
                    start_new_session=True,
                )
                log_fh.close()
                log_fh = None

                _wait_for_hydra_ready(proc, hydra_port, hydra_api_key)
                ready = True

                # Primary search across both synthetic providers
                search_path = '/api?' + urlencode({
                    't': 'search',
                    'apikey': hydra_api_key,
                    'q': 'Night Ferry',
                })
                try:
                    status, _, search_body = _loopback_http_get(hydra_port, search_path)
                except OSError as exc:
                    raise HarnessError('search_request_failed') from exc
                if status != 200:
                    raise HarnessError('search_http_error', http_status=status)

                total, items = _parse_search_response(search_body, 'search')
                expected_by_title = _build_expected_release_map(providers)
                stable_by_title = _build_stable_id_map(providers)
                expected_total = len(expected_by_title)
                if total != expected_total or len(items) != expected_total:
                    raise HarnessError('search_total_mismatch')

                download_plan = _extract_and_validate_search_items(items, expected_by_title, hydra_port)
                observed_ids = _extract_observed_ids(items, stable_by_title, require_all=True)

                providers_matched = int(prov_north.searches > 0) + int(prov_south.searches > 0)
                if providers_matched != 2:
                    raise HarnessError('search_providers_not_matched')

                # Scoped query validation
                scoped_path = '/api?' + urlencode({
                    't': 'search',
                    'apikey': hydra_api_key,
                    'q': 'Night Ferry REPACK',
                })
                try:
                    sc_status, _, sc_body = _loopback_http_get(hydra_port, scoped_path)
                except OSError as exc:
                    raise HarnessError('scoped_search_request_failed') from exc
                if sc_status != 200:
                    raise HarnessError('scoped_search_http_error', http_status=sc_status)

                scoped_total, scoped_items = _parse_search_response(sc_body, 'scoped_search')
                if scoped_total != 2 or len(scoped_items) != 2:
                    raise HarnessError('scoped_search_total_mismatch')
                if not all('REPACK' in (it.findtext('title') or '') for it in scoped_items):
                    raise HarnessError('scoped_search_title_mismatch')
                _extract_observed_ids(scoped_items, stable_by_title, require_all=False)

                # All six aggregate attachment downloads via Hydra proxy
                total_dl_bytes, download_matched = _verify_aggregate_downloads(
                    download_plan,
                    lambda dl_path: _loopback_http_get(hydra_port, dl_path),
                    providers,
                )
                observed_line = _format_observed_metrics(
                    observed_ids,
                    total,
                    providers,
                    scoped_count=len(scoped_items),
                    scoped_reported_total=scoped_total,
                )

                return {
                    'http_status': 200,
                    'search_total': total,
                    'scoped_total': scoped_total,
                    'providers_matched': providers_matched,
                    'download_bytes': total_dl_bytes,
                    'download_matched': download_matched,
                    'observed': observed_line,
                }
            except HarnessError as exc:
                if not exc.diagnostics:
                    exc.diagnostics = _collect_failure_diagnostics(
                        proc, log_path, yml_path, hydra_port, jar_version, ready,
                    )
                raise
            finally:
                _terminate_process_group(proc)
                if log_fh is not None:
                    try:
                        log_fh.close()
                    except OSError:
                        pass
                try:
                    os.unlink(log_path)
                except OSError:
                    pass


def _require(ok, msg):
    if not ok:
        raise AssertionError(msg)


def _self_test():
    # 1. Verify YAML patching on synthetic baseConfig.yml
    sample_base = (
        'main:\n'
        '  apiKey: null\n'
        '  host: "0.0.0.0"\n'
        '  port: 5076\n'
        '  checkOpenPort: true\n'
        '  updateCheckEnabled: true\n'
        'indexers: []\n'
        'searching:\n'
        '  timeout: 20\n'
    )
    with Provider('north', 'newznab') as prov_north, Provider('south', 'newznab') as prov_south:
        patched = patch_base_config_yaml(
            sample_base,
            54321,
            'synthetic-key-1234',
            [('north', prov_north), ('south', prov_south)],
        )
        _require('host: "127.0.0.1"' in patched, 'host not patched')
        _require('port: 54321' in patched, 'port not patched')
        _require('apiKey: "synthetic-key-1234"' in patched, 'apiKey not patched')
        _require('checkOpenPort: false' in patched, 'checkOpenPort not patched')
        _require('updateCheckEnabled: false' in patched, 'updateCheckEnabled not patched')
        _require('indexers: []' not in patched, 'indexers list not replaced')
        _require('backend: "NEWZNAB"' in patched and 'searchModuleType: "NEWZNAB"' in patched, 'backend/module missing')
        _require('configComplete: true' in patched and 'state: "ENABLED"' in patched, 'configComplete/state missing')
        _require('searching:\n  timeout: 20' in patched, 'trailing section corrupted')
        _verify_explicit_loopback_host(patched)

        # 1b. Verify explicit loopback host patching when host is omitted in baseConfig.yml
        sample_missing_host = (
            'main:\n'
            '  port: 5076\n'
            'indexers: []\n'
        )
        patched_missing = patch_base_config_yaml(
            sample_missing_host,
            54321,
            'synthetic-key-1234',
            [('north', prov_north), ('south', prov_south)],
        )
        _verify_explicit_loopback_host(patched_missing)

        # 2. Verify CLI path validation fails closed on relative paths
        try:
            _validate_executable_abs('java', 'java')
            raise AssertionError('relative java path should fail')
        except HarnessError as exc:
            _require(exc.phase == 'cli_java_not_absolute', 'unexpected phase for relative java')

        try:
            _validate_file_abs('nzbhydra2.jar', 'jar')
            raise AssertionError('relative jar path should fail')
        except HarnessError as exc:
            _require(exc.phase == 'cli_jar_not_absolute', 'unexpected phase for relative jar')

        # 3. Verify loopback enclosure guard rejects non-loopback or wrong port
        _require(
            _validate_loopback_enclosure('http://127.0.0.1:54321/getnzb/user/1?apikey=abc', 54321)
            == '/getnzb/user/1?apikey=abc',
            'valid loopback enclosure rejected',
        )
        try:
            _validate_loopback_enclosure('https://example.invalid:54321/getnzb/1', 54321)
            raise AssertionError('non-loopback enclosure should fail')
        except HarnessError as exc:
            _require(exc.phase == 'download_non_http_enclosure', 'unexpected phase for non-http enclosure')

        # 4. Verify Java command flags, sandbox profile, and sanitized log diagnostics without leaking raw lines/URLs/keys
        cmd = build_hydra_command('/usr/bin/java', '/opt/hydra.jar', '/tmp/d', '/tmp/h', '/tmp/t', 54321)
        expected_root = os.path.realpath('/tmp')
        expected_data = os.path.realpath('/tmp/d')
        expected_home = os.path.realpath('/tmp/h')
        expected_tmp = os.path.realpath('/tmp/t')
        _require('-D' in cmd and f'ROOT={expected_root}' in cmd, 'missing sandbox ROOT param')
        _require('(deny file-write*)' in SANDBOX_PROFILE, 'missing sandbox file-write deny')
        _require(
            '(allow file-write* (subpath (param "ROOT")) (literal "/dev/null"))' in SANDBOX_PROFILE,
            'missing sandbox file-write allow for ROOT and /dev/null',
        )
        _require('(deny network*)' in SANDBOX_PROFILE, 'missing sandbox network deny')
        _require(f'-Djava.io.tmpdir={expected_tmp}' in cmd, 'missing realpath -Djava.io.tmpdir')
        _require(f'-Duser.home={expected_home}' in cmd, 'missing private -Duser.home')
        _require('-Djava.net.preferIPv4Stack=true' in cmd, 'missing IPv4 stack flag')
        _require('--datafolder' in cmd and expected_data in cmd, 'missing --datafolder')
        _require(f'--host={LOOPBACK_HOST}' in cmd, 'missing --host loopback flag')
        _require('--port=54321' in cmd, 'missing --port flag')
        _require('directstart' in cmd, 'missing directstart argument')
        _require(
            cmd.index('directstart') > cmd.index(f'--host={LOOPBACK_HOST}')
            and cmd.index('directstart') > cmd.index('--port=54321'),
            'directstart must follow --host and --port',
        )
        _require(f'--main.host={LOOPBACK_HOST}' not in cmd, 'deprecated --main.host flag present')
        _require('--main.port=54321' not in cmd, 'deprecated --main.port flag present')

        sample_log = (
            '2026-12-13 ERROR Application run failed\n'
            'Invalid startup options detected: main.host is not a recognized option\n'
            'java.net.BindException: Address already in use\n'
            'Caused by: org.springframework.beans.factory.BeanCreationException: '
            'url=https://secret.example.invalid/api?apikey=LeakSecretException\n'
            'apiKey=AnotherLeakException\n'
        )
        markers, exceptions = extract_sanitized_log_diagnostics(sample_log)
        _require('spring_app_failed' in markers, 'missing spring_app_failed marker')
        _require('invalid_startup_options' in markers, 'missing invalid_startup_options marker')
        _require('port_in_use' in markers, 'missing port_in_use marker')
        _require('java.net.BindException' in exceptions, 'missing BindException')
        _require(
            'org.springframework.beans.factory.BeanCreationException' in exceptions,
            'missing BeanCreationException',
        )
        _require(
            all('Leak' not in exc_name and 'secret' not in exc_name for exc_name in exceptions),
            'raw URL or key leaked into exception diagnostics',
        )
        _, colon_exceptions = extract_sanitized_log_diagnostics(
            'FakeSchemeException://secret.example.invalid/path\n'
            'FakeKeyException:secret_value\n'
            'java.io.IOException:'
        )
        _require(colon_exceptions == ['java.io.IOException'], 'colon allowlist regression failed')
        formatted = _format_diagnostics({
            'exit_code': 1,
            'jar_version': '9.4.0',
            'yml': True,
            'readiness': False,
            'service': False,
            'port': False,
            'markers': ','.join(markers),
            'exceptions': ','.join(exceptions),
        })
        _require('exit_code=1 jar_version=9.4.0 yml=true readiness=false' in formatted, 'unexpected diagnostic format')

        # 5. Verify provider-scoped result identity and all six aggregate attachment links (positive + negative)
        try:
            _validate_loopback_enclosure('http://example.invalid:54321/getnzb/1', 54321)
            raise AssertionError('non-loopback host should fail')
        except HarnessError as exc:
            _require(exc.phase == 'download_non_loopback_enclosure', 'unexpected phase for non-loopback host')

        try:
            _validate_loopback_enclosure('http://127.0.0.1:59999/getnzb/1', 54321)
            raise AssertionError('wrong port enclosure should fail')
        except HarnessError as exc:
            _require(exc.phase == 'download_unexpected_port', 'unexpected phase for wrong port')

        providers = [('north', prov_north), ('south', prov_south)]
        expected_by_title = _build_expected_release_map(providers)
        _require(len(expected_by_title) == 6, 'expected 6 active releases across north and south')

        def _make_item(title, guid, enc_url):
            item = ET.Element('item')
            ET.SubElement(item, 'title').text = title
            ET.SubElement(item, 'guid').text = guid
            ET.SubElement(item, 'enclosure', {'url': enc_url, 'type': 'application/x-nzb'})
            return item

        proxy_routes = {}
        synthetic_items = []
        idx = 0
        for _, prov in providers:
            prov_port = urlsplit(prov.base).port
            for rel in prov._active_releases():
                idx += 1
                proxy_path = f'/getnzb/api/{idx}?apikey=synthetic-key-1234'
                proxy_url = f'http://{LOOPBACK_HOST}:54321{proxy_path}'
                proxy_routes[proxy_path] = (prov_port, f'/download/{rel["id"]}?apikey={prov.key}')
                synthetic_items.append(_make_item(rel['title'], rel['guid'], proxy_url))

        plan = _extract_and_validate_search_items(synthetic_items, expected_by_title, 54321)
        _require(len(plan) == 6, 'expected 6 validated download plan entries')

        total_bytes, matched_count = _verify_aggregate_downloads(
            plan,
            lambda dl_path: _loopback_http_get(*proxy_routes[dl_path]),
            providers,
        )
        _require(matched_count == 6 and total_bytes > 0, 'all six aggregate downloads must match')
        _require(prov_north.downloads == 3 and prov_south.downloads == 3, 'provider download counters mismatch')

        # 6a. Verify OBSERVED stable ID mapping, order preservation, and 3+3 counters before negative tests fetch a 4th South attachment
        stable_by_title = _build_stable_id_map(providers)
        _require(len(stable_by_title) == 6, 'expected 6 stable IDs')
        observed_default = _extract_observed_ids(synthetic_items, stable_by_title, require_all=True)
        _require(
            observed_default == ['north:r1', 'north:r2', 'north:r3', 'south:r1', 'south:r2', 'south:r3'],
            f'unexpected default observed IDs: {observed_default}',
        )
        reordered_items = [synthetic_items[3], synthetic_items[0], synthetic_items[4], synthetic_items[1], synthetic_items[5], synthetic_items[2]]
        observed_reordered = _extract_observed_ids(reordered_items, stable_by_title, require_all=True)
        _require(
            observed_reordered == ['south:r1', 'north:r1', 'south:r2', 'north:r2', 'south:r3', 'north:r3'],
            f'unexpected reordered observed IDs: {observed_reordered}',
        )
        obs_line = _format_observed_metrics(
            observed_reordered,
            6,
            providers,
            scoped_count=2,
            scoped_reported_total=2,
        )
        _require(obs_line.startswith('OBSERVED verify_reference_hydra '), 'missing OBSERVED prefix')
        _require('aggregate_count=6 reported_total=6 ' in obs_line, 'missing aggregate_count or reported_total')
        _require('order=south:r1,north:r1,south:r2,north:r2,south:r3,north:r3 ' in obs_line, 'missing actual returned order')
        _require('upstream_searches=north:0,south:0 upstream_downloads=north:3,south:3 ' in obs_line, 'missing upstream counters')
        _require('scoped_count=2 scoped_reported_total=2' in obs_line, 'missing scoped counters')
        _require('Night.Ferry' not in obs_line and 'WEB-DL-GRP' not in obs_line, 'title leaked into OBSERVED')

        # Negative: swapped provider payload must fail identity check
        swapped_routes = dict(proxy_routes)
        first_path = plan[0][4]
        last_path = plan[-1][4]
        swapped_routes[first_path] = proxy_routes[last_path]
        try:
            _verify_aggregate_downloads(
                plan,
                lambda dl_path: _loopback_http_get(*swapped_routes[dl_path]),
                providers,
            )
            raise AssertionError('swapped provider payload should fail')
        except HarnessError as exc:
            _require(exc.phase == 'download_bytes_mismatch', 'unexpected phase for swapped provider payload')
        _require(prov_north.downloads == 3 and prov_south.downloads == 4, 'swapped payload must increment south downloads to 4')

        # Negative: duplicate enclosure URL must fail
        dup_url_items = list(synthetic_items)
        dup_url_items[1] = _make_item(
            dup_url_items[1].findtext('title'),
            dup_url_items[1].findtext('guid'),
            dup_url_items[0].find('enclosure').attrib['url'],
        )
        try:
            _extract_and_validate_search_items(dup_url_items, expected_by_title, 54321)
            raise AssertionError('duplicate enclosure URL should fail')
        except HarnessError as exc:
            _require(exc.phase == 'download_duplicate_enclosure_url', 'unexpected phase for duplicate enclosure URL')

        # Negative: duplicate GUID must fail
        dup_guid_items = list(synthetic_items)
        dup_guid_items[1] = _make_item(
            dup_guid_items[1].findtext('title'),
            dup_guid_items[0].findtext('guid'),
            dup_guid_items[1].find('enclosure').attrib['url'],
        )
        try:
            _extract_and_validate_search_items(dup_guid_items, expected_by_title, 54321)
            raise AssertionError('duplicate guid should fail')
        except HarnessError as exc:
            _require(exc.phase == 'search_duplicate_guid', 'unexpected phase for duplicate guid')

        # 6b. Verify OBSERVED absent total rendering, post-negative upstream counters, and fail-closed guards
        obs_absent = _format_observed_metrics(observed_default, None, providers)
        _require('reported_total=absent ' in obs_absent, 'missing absent total rendering')
        _require(obs_absent.endswith('upstream_searches=north:0,south:0 upstream_downloads=north:3,south:4'), 'missing post-negative upstream counters')

        try:
            _extract_observed_ids([_make_item('Unknown.Release.S01E01', 'guid-x', 'http://127.0.0.1:54321/getnzb/x')], stable_by_title)
            raise AssertionError('unknown title should fail closed')
        except HarnessError as exc:
            _require(exc.phase == 'search_unexpected_title', 'unexpected phase for unknown title')

        try:
            _extract_observed_ids([synthetic_items[0], synthetic_items[0]], stable_by_title, require_all=False)
            raise AssertionError('duplicate stable ID should fail closed')
        except HarnessError as exc:
            _require(exc.phase == 'search_duplicate_stable_id', 'unexpected phase for duplicate stable ID')

        try:
            _extract_observed_ids(synthetic_items[:5], stable_by_title, require_all=True)
            raise AssertionError('missing stable ID should fail closed')
        except HarnessError as exc:
            _require(exc.phase == 'search_missing_stable_ids', 'unexpected phase for missing stable ID')

        try:
            _resolve_release_slot(prov_north, '0000000000000000')
            raise AssertionError('unknown release slot should fail closed')
        except HarnessError as exc:
            _require(exc.phase == 'search_unknown_release_slot', 'unexpected phase for unknown release slot')

    print('PASS verify_reference_hydra self-test (config_patch, cli_guards, enclosure_guard, diagnostics, aggregate_identity, observed_metrics)')


def main(argv=None):
    parser = argparse.ArgumentParser(
        description='Offline loopback reference harness for NZBHydra2 against synthetic Newznab providers.',
    )
    parser.add_argument('--java', help='Absolute path to Java 21 binary.')
    parser.add_argument('--jar', help='Absolute path to NZBHydra2 executable jar.')
    parser.add_argument('--self-test', action='store_true', help='Run offline unit checks without Java/JAR.')
    args = parser.parse_args(argv)

    if args.self_test:
        _self_test()
        return 0

    if not args.java or not args.jar:
        print('FAIL verify_reference_hydra phase=cli_args error=MissingRequiredArgs', file=sys.stderr)
        return 2

    try:
        metrics = run_harness(args.java, args.jar)
    except HarnessError as exc:
        status_part = f' http_status={exc.http_status}' if exc.http_status is not None else ''
        diag_part = _format_diagnostics(exc.diagnostics)
        print(
            f'FAIL verify_reference_hydra phase={exc.phase} error={type(exc).__name__}{status_part}{diag_part}',
            file=sys.stderr,
        )
        return 1
    except Exception as exc:
        print(
            f'FAIL verify_reference_hydra phase=unexpected error={type(exc).__name__}',
            file=sys.stderr,
        )
        return 1

    print(
        'PASS verify_reference_hydra '
        f'http_status={metrics["http_status"]} '
        f'search_total={metrics["search_total"]} '
        f'scoped_total={metrics["scoped_total"]} '
        f'providers_matched={metrics["providers_matched"]} '
        f'download_bytes={metrics["download_bytes"]} '
        f'download_matched={metrics["download_matched"]}'
    )
    print(metrics['observed'])
    return 0


if __name__ == '__main__':
    sys.exit(main())
