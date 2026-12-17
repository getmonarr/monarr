"""Disposable Linux Prowlarr comparison harness using loopback synthetic Newznab feeds."""
import argparse
import contextlib
import copy
from http.client import HTTPConnection, HTTPException
import io
import json
import os
import re
import secrets
import signal
import socket
import subprocess
import sys
import tempfile
import time
from urllib.parse import parse_qs, urlencode, urlsplit
import xml.etree.ElementTree as ET
from xml.sax.saxutils import escape

try:
    from scripts.reference_indexer_feed import NEWZNAB_NS, Provider
except ImportError:
    from reference_indexer_feed import NEWZNAB_NS, Provider

LOOPBACK_HOST = '127.0.0.1'
NET_SYSFS_DIR = '/sys/class/net'
STAGE_TIMEOUTS_S = {
    'startup': 45.0,
    'schema': 50.0,
    'indexer_add': 35.0,
    'aggregate_search': 10.0,
    'indexer_search': 10.0,
    'download': 10.0,
}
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


class HarnessError(Exception):
    """Sanitized failure carrying stage and optional HTTP/process status."""

    def __init__(self, stage, message, status=None):
        super().__init__(message)
        self.stage = stage
        self.status = status


def _sanitize(text, secrets_to_redact):
    cleaned = str(text)
    for secret in secrets_to_redact:
        if secret:
            cleaned = cleaned.replace(secret, '[REDACTED]')
    cleaned = re.sub(r'https?://[^\s\'"<>]+', '[REDACTED_URL]', cleaned, flags=re.IGNORECASE)
    cleaned = re.sub(r'([?&](?:apikey|api_key|token|key)=)[^&\s\'"<>]+', r'\1[REDACTED]', cleaned, flags=re.IGNORECASE)
    return ' '.join(cleaned.split())


def _validate_prowlarr_path(prowlarr_path):
    if not prowlarr_path or not os.path.isabs(prowlarr_path):
        raise HarnessError('cli', '--prowlarr must be an absolute path')
    if not os.path.isfile(prowlarr_path):
        raise HarnessError('cli', '--prowlarr target does not exist or is not a file')
    if not os.access(prowlarr_path, os.X_OK):
        raise HarnessError('cli', '--prowlarr target is not executable')


def _assert_linux_loopback_only(
    platform=None,
    net_sysfs_dir=NET_SYSFS_DIR,
    if_nameindex_fn=None,
):
    plat = sys.platform if platform is None else platform
    if not plat.startswith('linux'):
        raise HarnessError('environment', 'harness requires Linux')

    get_if_nameindex = socket.if_nameindex if if_nameindex_fn is None else if_nameindex_fn
    try:
        raw_ifaces = list(get_if_nameindex())
    except (OSError, TypeError, ValueError) as exc:
        raise HarnessError(
            'environment',
            f'failed to enumerate network interfaces: {type(exc).__name__}',
        ) from exc
    socket_ifaces = {name for _, name in raw_ifaces}
    if socket_ifaces != {'lo'}:
        raise HarnessError(
            'environment',
            f'unexpected network interfaces present: {sorted(socket_ifaces)}',
        )

    if not net_sysfs_dir or not os.path.isdir(net_sysfs_dir):
        raise HarnessError('environment', 'missing /sys/class/net')
    try:
        entries = os.listdir(net_sysfs_dir)
    except OSError as exc:
        raise HarnessError(
            'environment',
            f'failed to read /sys/class/net: {type(exc).__name__}',
        ) from exc
    sysfs_ifaces = {
        entry
        for entry in entries
        if os.path.isdir(os.path.join(net_sysfs_dir, entry))
    }
    if sysfs_ifaces != {'lo'}:
        raise HarnessError(
            'environment',
            f'unexpected sysfs network interfaces present: {sorted(sysfs_ifaces)}',
        )


def _build_clean_env(home_dir, tmp_dir, source_env=None):
    src = os.environ if source_env is None else source_env
    clean_env = {
        'HOME': home_dir,
        'TMPDIR': tmp_dir,
        'PATH': src.get('PATH') or '/usr/local/bin:/usr/bin:/bin',
    }
    ld_lib_path = src.get('LD_LIBRARY_PATH')
    if ld_lib_path:
        clean_env['LD_LIBRARY_PATH'] = ld_lib_path
    for key in PROXY_ENV_KEYS:
        clean_env.pop(key, None)
    return clean_env


def _allocate_ephemeral_port():
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
        sock.bind((LOOPBACK_HOST, 0))
        return sock.getsockname()[1]


def _render_prowlarr_config_xml(port, api_key):
    return (
        '<Config>\n'
        f'  <BindAddress>{LOOPBACK_HOST}</BindAddress>\n'
        f'  <Port>{int(port)}</Port>\n'
        '  <SslPort>9697</SslPort>\n'
        '  <EnableSsl>False</EnableSsl>\n'
        '  <LaunchBrowser>False</LaunchBrowser>\n'
        f'  <ApiKey>{escape(api_key)}</ApiKey>\n'
        '  <AuthenticationMethod>None</AuthenticationMethod>\n'
        '  <AuthenticationRequired>DisabledForLocalAddresses</AuthenticationRequired>\n'
        '  <Branch>master</Branch>\n'
        '  <LogLevel>off</LogLevel>\n'
        '  <ConsoleLogLevel>off</ConsoleLogLevel>\n'
        '  <UpdateAutomatically>False</UpdateAutomatically>\n'
        '  <UpdateMechanism>External</UpdateMechanism>\n'
        '  <ProxyEnabled>False</ProxyEnabled>\n'
        '  <AnalyticsEnabled>False</AnalyticsEnabled>\n'
        '</Config>\n'
    )


def _aggregate_feed_counts(providers):
    return {
        'feeds': len(providers),
        'searches': sum(p.searches for p in providers),
        'downloads': sum(p.downloads for p in providers),
    }


def _emit_breadcrumb(
    breadcrumbs,
    stage,
    status,
    elapsed_s,
    providers=None,
    secrets_to_redact=(),
    detail=None,
    stream=None,
):
    parts = [f'stage={stage}', f'status={status}', f'elapsed={elapsed_s:.2f}s']
    if providers is not None:
        counts = _aggregate_feed_counts(providers)
        parts.append(
            f"feeds={counts['feeds']} searches={counts['searches']} downloads={counts['downloads']}"
        )
    if detail:
        parts.append(f'detail={_sanitize(detail, secrets_to_redact)}')
    line = ' '.join(parts)
    breadcrumbs.append(line)
    out = sys.stderr if stream is None else stream
    print(f'BREADCRUMB {line}', file=out, flush=True)
    return line


def _http_request(
    port,
    method,
    path,
    headers=None,
    body=None,
    timeout=10,
    stage='unexpected',
    secrets_to_redact=(),
):
    conn = HTTPConnection(LOOPBACK_HOST, port, timeout=timeout)
    try:
        conn.request(method, path, body=body, headers=headers or {})
        resp = conn.getresponse()
        return resp.status, {k.lower(): v for k, v in resp.getheaders()}, resp.read()
    except (TimeoutError, socket.timeout) as exc:
        safe_path = _sanitize(path.split('?', 1)[0], secrets_to_redact)
        raise HarnessError(
            stage,
            f'{method} {safe_path} timed out after {float(timeout):.1f}s',
        ) from exc
    except (OSError, HTTPException) as exc:
        safe_path = _sanitize(path.split('?', 1)[0], secrets_to_redact)
        raise HarnessError(
            stage,
            f'{method} {safe_path} failed: {type(exc).__name__}',
        ) from exc
    finally:
        conn.close()


def _wait_for_prowlarr(
    proc,
    port,
    api_key,
    timeout_s=STAGE_TIMEOUTS_S['startup'],
    request_timeout_s=2.0,
    poll_interval_s=0.25,
):
    deadline = time.monotonic() + timeout_s
    last_status = None
    last_error = None
    while True:
        rc = proc.poll()
        if rc is not None:
            raise HarnessError('startup', 'prowlarr exited before becoming ready', status=rc)
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            break
        probe_timeout = min(request_timeout_s, remaining)
        try:
            status, _, _ = _http_request(
                port,
                'GET',
                '/api/v1/system/status',
                headers={'X-Api-Key': api_key},
                timeout=probe_timeout,
                stage='startup',
                secrets_to_redact=(api_key,),
            )
            last_status = status
            if status == 200:
                return
            last_error = f'GET /api/v1/system/status returned HTTP {status}'
        except HarnessError as exc:
            last_status = exc.status
            last_error = str(exc)
        except OSError as exc:
            last_status = None
            last_error = type(exc).__name__
        remaining = deadline - time.monotonic()
        if remaining <= 0:
            break
        time.sleep(min(poll_interval_s, remaining))
    detail = 'timed out waiting for prowlarr readiness'
    if last_error:
        detail = f'{detail}: {last_error}'
    raise HarnessError('startup', detail, status=last_status)


def _terminate_process(proc):
    if proc is None or proc.poll() is not None:
        return
    try:
        os.killpg(proc.pid, signal.SIGTERM)
    except OSError:
        proc.terminate()
    try:
        proc.wait(timeout=5)
        return
    except subprocess.TimeoutExpired:
        pass
    try:
        os.killpg(proc.pid, signal.SIGKILL)
    except OSError:
        proc.kill()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        pass


def _find_newznab_schema(port, api_key):
    status, _, body = _http_request(
        port,
        'GET',
        '/api/v1/indexer/schema',
        headers={'X-Api-Key': api_key},
        timeout=STAGE_TIMEOUTS_S['schema'],
        stage='schema',
        secrets_to_redact=(api_key,),
    )
    if status != 200:
        raise HarnessError('schema', 'failed to fetch indexer schema', status=status)
    try:
        schemas = json.loads(body.decode('utf-8'))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise HarnessError('schema', f'invalid schema JSON: {type(exc).__name__}') from exc
    if not isinstance(schemas, list):
        raise HarnessError('schema', 'unexpected schema payload shape')

    for entry in schemas:
        if not isinstance(entry, dict):
            continue
        impl = str(entry.get('implementation') or '').lower()
        contract = str(entry.get('configContract') or '').lower()
        if impl == 'newznab' or contract == 'newznabsettings':
            return copy.deepcopy(entry)
    raise HarnessError('schema', 'Newznab schema template not found')


def _build_newznab_payload(schema, provider):
    payload = copy.deepcopy(schema)
    payload['name'] = provider.name
    payload['enable'] = True
    payload['redirect'] = True
    if not payload.get('appProfileId'):
        payload['appProfileId'] = 1

    fields = payload.get('fields')
    if not isinstance(fields, list):
        raise HarnessError('indexer_add', 'schema missing fields list')

    updates = {
        'baseurl': provider.base,
        'apipath': '/api',
        'apikey': provider.key,
        'categories': [5000, 5040],
    }
    seen = set()
    for field in fields:
        if not isinstance(field, dict):
            continue
        fname = str(field.get('name') or '').lower()
        if fname in updates:
            field['value'] = updates[fname]
            seen.add(fname)

    missing = {'baseurl', 'apipath', 'apikey'} - seen
    if missing:
        raise HarnessError('indexer_add', f'schema missing required fields: {sorted(missing)}')
    return payload


def _add_newznab_indexer(port, api_key, schema, provider):
    payload = _build_newznab_payload(schema, provider)
    raw = json.dumps(payload).encode('utf-8')
    status, _, body = _http_request(
        port,
        'POST',
        '/api/v1/indexer',
        headers={
            'X-Api-Key': api_key,
            'Content-Type': 'application/json',
        },
        body=raw,
        timeout=STAGE_TIMEOUTS_S['indexer_add'],
        stage='indexer_add',
        secrets_to_redact=(api_key, provider.key),
    )
    if status not in (200, 201):
        raise HarnessError('indexer_add', f'failed to add indexer {provider.name}', status=status)
    try:
        created = json.loads(body.decode('utf-8'))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise HarnessError('indexer_add', f'invalid add response JSON: {type(exc).__name__}') from exc
    indexer_id = created.get('id') if isinstance(created, dict) else None
    if not isinstance(indexer_id, int) or indexer_id <= 0:
        raise HarnessError('indexer_add', 'created indexer missing positive integer id')
    return indexer_id


def _verify_provider_caps(provider):
    parsed = urlsplit(provider.base or '')
    if parsed.scheme != 'http' or parsed.hostname != LOOPBACK_HOST or parsed.port is None:
        raise HarnessError('provider_caps', f'invalid loopback base for provider {provider.name}')
    query = urlencode({'t': 'caps', 'apikey': provider.key})
    status, _, body = _http_request(
        parsed.port,
        'GET',
        f'/api?{query}',
        timeout=5,
        stage='provider_caps',
        secrets_to_redact=(provider.key,),
    )
    if status != 200:
        raise HarnessError('provider_caps', f'provider {provider.name} caps failed', status=status)
    try:
        root = ET.fromstring(body)
    except ET.ParseError as exc:
        raise HarnessError('provider_caps', f'invalid caps XML for {provider.name}') from exc
    if root.tag != 'caps':
        raise HarnessError('provider_caps', f'unexpected caps root for {provider.name}')
    if root.find('./searching/search[@available="yes"]') is None:
        raise HarnessError('provider_caps', f'provider {provider.name} caps missing search=yes')
    if root.find('./categories/category[@id="5000"]') is None:
        raise HarnessError('provider_caps', f'provider {provider.name} caps missing category 5000')


def _build_aggregate_identity_map(provider_records):
    expected_by_id = {}
    all_expected_ids = set()
    for provider, indexer_id in provider_records:
        prov_name = getattr(provider, 'name', None)
        if not isinstance(prov_name, str) or not prov_name.strip():
            raise HarnessError('aggregate_search', 'provider missing valid name')
        title_to_id = {}
        slot_num = 0
        for rel in provider._active_releases():
            title = rel.get('title') if isinstance(rel, dict) else None
            if not isinstance(title, str) or not title:
                raise HarnessError('aggregate_search', f'fixture release missing title for {prov_name}')
            if rel.get('extra'):
                slot = 'extra'
            else:
                slot_num += 1
                slot = f'r{slot_num}'
            stable_id = f'{prov_name}:{slot}'
            if title in title_to_id or stable_id in all_expected_ids:
                raise HarnessError('aggregate_search', f'duplicate fixture identity {stable_id}')
            title_to_id[title] = stable_id
            all_expected_ids.add(stable_id)
        expected_by_id[indexer_id] = title_to_id
    return expected_by_id, all_expected_ids


def _verify_aggregate_results(results, provider_records):
    if not isinstance(results, list):
        raise HarnessError('aggregate_search', 'expected JSON array from aggregate search')

    expected_by_id, all_expected_ids = _build_aggregate_identity_map(provider_records)

    if len(results) != len(all_expected_ids):
        raise HarnessError(
            'aggregate_search',
            f'unexpected aggregate total: got {len(results)}, expected {len(all_expected_ids)}',
        )

    seen_ids = set()
    observed_order = []
    counts_by_id = {indexer_id: 0 for _, indexer_id in provider_records}
    for item in results:
        if not isinstance(item, dict):
            raise HarnessError('aggregate_search', 'non-object item in aggregate search')
        idx_id = item.get('indexerId')
        title = item.get('title')
        if idx_id not in expected_by_id:
            raise HarnessError('aggregate_search', f'unexpected indexerId: {idx_id}')
        if not isinstance(title, str) or title not in expected_by_id[idx_id]:
            raise HarnessError('aggregate_search', 'unexpected release title for indexerId')
        stable_id = expected_by_id[idx_id][title]
        if stable_id in seen_ids:
            raise HarnessError('aggregate_search', 'duplicate release id in aggregate search')
        seen_ids.add(stable_id)
        observed_order.append(stable_id)
        counts_by_id[idx_id] += 1

    for indexer_id, expected_map in expected_by_id.items():
        if counts_by_id[indexer_id] != len(expected_map):
            raise HarnessError(
                'aggregate_search',
                f'count mismatch for indexer {indexer_id}: {counts_by_id[indexer_id]}',
            )
    if seen_ids != all_expected_ids:
        raise HarnessError('aggregate_search', 'aggregate ids did not match synthetic set')
    return observed_order


def _format_observed_metrics(
    observed_order,
    providers,
    response_total_summary,
    aggregate_total='absent',
    scope_count=None,
    secrets_to_redact=(),
):
    searches_str = ','.join(f'{p.name}:{p.searches}' for p in providers)
    downloads_str = ','.join(f'{p.name}:{p.downloads}' for p in providers)
    order_str = ','.join(observed_order) if observed_order else 'none'
    scope_str = str(scope_count) if scope_count is not None else 'absent'
    raw = (
        f'aggregate_count={len(observed_order)} '
        f'aggregate_total={aggregate_total} '
        f'response_total={response_total_summary} '
        f'scope_count={scope_str} '
        f'provider_searches={searches_str} '
        f'provider_downloads={downloads_str} '
        f'aggregate_order={order_str}'
    )
    return f'OBSERVED {_sanitize(raw, secrets_to_redact)}'


def _verify_aggregate_search(port, api_key, provider_records):
    status, _, body = _http_request(
        port,
        'GET',
        '/api/v1/search?query=Night+Ferry',
        headers={'X-Api-Key': api_key},
        timeout=STAGE_TIMEOUTS_S['aggregate_search'],
        stage='aggregate_search',
        secrets_to_redact=(api_key,),
    )
    if status != 200:
        raise HarnessError('aggregate_search', 'aggregate search failed', status=status)
    try:
        results = json.loads(body.decode('utf-8'))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise HarnessError('aggregate_search', f'invalid search JSON: {type(exc).__name__}') from exc
    return _verify_aggregate_results(results, provider_records)


def _verify_enclosure_url(enclosure_url, expected_port, indexer_id):
    parsed = urlsplit(enclosure_url)
    if parsed.scheme and parsed.scheme != 'http':
        raise HarnessError('enclosure', f'unexpected enclosure scheme: {parsed.scheme}')
    if parsed.hostname and parsed.hostname not in (LOOPBACK_HOST, 'localhost'):
        raise HarnessError('enclosure', 'enclosure URL points to non-loopback host')
    if parsed.port is not None and parsed.port != expected_port:
        raise HarnessError('enclosure', 'enclosure URL port mismatch')
    expected_prefix = f'/{indexer_id}/download'
    if not parsed.path.startswith(expected_prefix):
        raise HarnessError('enclosure', 'enclosure path does not target /{id}/download')
    return f'{parsed.path}?{parsed.query}' if parsed.query else parsed.path


def _verify_provider_download_target(target_url, provider, expected_rel_id, stage='download'):
    base_parsed = urlsplit(provider.base or '')
    if base_parsed.scheme != 'http' or base_parsed.hostname != LOOPBACK_HOST or base_parsed.port is None:
        raise HarnessError(stage, f'invalid loopback base for provider {provider.name}')
    if not isinstance(target_url, str) or not target_url:
        raise HarnessError(stage, 'empty redirect target URL')

    parsed = urlsplit(target_url)
    if parsed.scheme != 'http':
        raise HarnessError(stage, 'redirect target must use http')
    if parsed.username is not None or parsed.password is not None:
        raise HarnessError(stage, 'redirect target must not include userinfo')
    if parsed.hostname != LOOPBACK_HOST:
        raise HarnessError(stage, 'redirect target must use 127.0.0.1')
    if parsed.port != base_parsed.port:
        raise HarnessError(stage, 'redirect target port mismatch')
    if parsed.path != f'/download/{expected_rel_id}':
        raise HarnessError(stage, 'redirect target path/id mismatch')
    if parsed.fragment:
        raise HarnessError(stage, 'redirect target must not include fragment')

    query_params = parse_qs(parsed.query, keep_blank_values=True)
    if list(query_params.keys()) != ['apikey'] or len(query_params['apikey']) != 1:
        raise HarnessError(stage, 'redirect target query must contain only apikey')
    if not secrets.compare_digest(query_params['apikey'][0], provider.key):
        raise HarnessError(stage, 'redirect target apikey mismatch')
    return base_parsed.port, f'{parsed.path}?{parsed.query}'


def _download_and_verify_attachment(
    enclosure_url,
    prowlarr_port,
    api_key,
    provider,
    indexer_id,
    expected_rel_id,
):
    expected_bytes = provider.payloads[expected_rel_id]
    enc_parsed = urlsplit(enclosure_url)
    if enc_parsed.path.startswith(f'/{indexer_id}/download'):
        dl_path = _verify_enclosure_url(enclosure_url, prowlarr_port, indexer_id)
        dl_status, dl_headers, dl_bytes = _http_request(
            prowlarr_port,
            'GET',
            dl_path,
            timeout=STAGE_TIMEOUTS_S['download'],
            stage='download',
            secrets_to_redact=(api_key, provider.key),
        )
        if dl_status == 200:
            mode = 'proxy_200'
        elif dl_status in (301, 302, 307):
            location = dl_headers.get('location')
            if not location:
                raise HarnessError(
                    'download',
                    f'redirect {dl_status} missing Location for indexer {indexer_id}',
                    status=dl_status,
                )
            target_port, target_path = _verify_provider_download_target(
                location,
                provider,
                expected_rel_id,
                stage='download',
            )
            hop_status, _, dl_bytes = _http_request(
                target_port,
                'GET',
                target_path,
                timeout=STAGE_TIMEOUTS_S['download'],
                stage='download',
                secrets_to_redact=(api_key, provider.key),
            )
            if hop_status != 200:
                raise HarnessError(
                    'download',
                    f'redirected download failed for indexer {indexer_id}',
                    status=hop_status,
                )
            mode = f'redirect_{dl_status}'
        else:
            raise HarnessError(
                'download',
                f'enclosure download failed for indexer {indexer_id}',
                status=dl_status,
            )
    else:
        target_port, target_path = _verify_provider_download_target(
            enclosure_url,
            provider,
            expected_rel_id,
            stage='enclosure',
        )
        hop_status, _, dl_bytes = _http_request(
            target_port,
            'GET',
            target_path,
            timeout=STAGE_TIMEOUTS_S['download'],
            stage='download',
            secrets_to_redact=(api_key, provider.key),
        )
        if hop_status != 200:
            raise HarnessError(
                'download',
                f'direct provider download failed for indexer {indexer_id}',
                status=hop_status,
            )
        mode = 'direct_redirect'

    if dl_bytes != expected_bytes:
        raise HarnessError('download', f'payload mismatch for indexer {indexer_id}')
    return mode


def _verify_per_indexer_search_xml(root, expected_releases, indexer_id):
    channel = root.find('./channel')
    if channel is None:
        raise HarnessError('indexer_search', f'indexer {indexer_id} missing channel')

    response_els = [el for el in channel if el.tag.rsplit('}', 1)[-1] == 'response']
    if len(response_els) > 1:
        raise HarnessError('indexer_search', f'indexer {indexer_id} duplicate response nodes')

    expected_total = str(len(expected_releases))
    if response_els:
        resp_el = response_els[0]
        raw_total = resp_el.attrib.get('total')
        if raw_total != expected_total:
            got_desc = 'missing' if raw_total is None else ('malformed' if not raw_total.isdigit() else raw_total)
            raise HarnessError(
                'indexer_search',
                f'indexer {indexer_id} total mismatch: got {got_desc}, expected {expected_total}',
            )
        raw_offset = resp_el.attrib.get('offset')
        if raw_offset is not None and raw_offset != '0':
            raise HarnessError('indexer_search', f'indexer {indexer_id} invalid response offset')
        total_state = 'present'
    else:
        total_state = 'absent'

    items = channel.findall('item')
    expected_titles = [r['title'] for r in expected_releases]
    if len(set(expected_titles)) != len(expected_titles):
        raise HarnessError('indexer_search', f'fixture titles not unique for indexer {indexer_id}')
    if len(items) != len(expected_titles):
        raise HarnessError(
            'indexer_search',
            f'indexer {indexer_id} item count mismatch: got {len(items)}, expected {len(expected_titles)}',
        )

    actual_titles = [it.findtext('title') for it in items]
    if any(not isinstance(t, str) or not t for t in actual_titles):
        raise HarnessError('indexer_search', f'indexer {indexer_id} item missing title')
    if len(set(actual_titles)) != len(actual_titles):
        raise HarnessError('indexer_search', f'indexer {indexer_id} duplicate item titles')
    if actual_titles != expected_titles:
        raise HarnessError('indexer_search', f'indexer {indexer_id} ordered titles mismatch')
    return items, total_state


def _verify_per_indexer_search_and_download(port, api_key, provider, indexer_id):
    query = urlencode({'t': 'search', 'q': 'Night Ferry', 'apikey': api_key})
    status, _, body = _http_request(
        port,
        'GET',
        f'/{indexer_id}/api?{query}',
        timeout=STAGE_TIMEOUTS_S['indexer_search'],
        stage='indexer_search',
        secrets_to_redact=(api_key, provider.key),
    )
    if status != 200:
        raise HarnessError('indexer_search', f'indexer {indexer_id} search failed', status=status)

    try:
        root = ET.fromstring(body)
    except ET.ParseError as exc:
        raise HarnessError('indexer_search', f'invalid XML from indexer {indexer_id}') from exc

    expected_releases = provider._active_releases()
    items, total_state = _verify_per_indexer_search_xml(root, expected_releases, indexer_id)

    by_title = {r['title']: r for r in expected_releases}
    downloads_before = provider.downloads
    modes = set()
    for item in items:
        title = item.findtext('title')
        enclosure = item.find('enclosure')
        if enclosure is None or not enclosure.attrib.get('url'):
            raise HarnessError('download', f'missing enclosure url for indexer {indexer_id}')
        rel = by_title[title]
        mode = _download_and_verify_attachment(
            enclosure.attrib['url'],
            port,
            api_key,
            provider,
            indexer_id,
            rel['id'],
        )
        modes.add(mode)

    if provider.downloads < downloads_before + len(expected_releases):
        raise HarnessError('download', f'provider {provider.name} download counter did not advance')
    return ','.join(sorted(modes)), total_state


def run_harness(prowlarr_path):
    secrets_to_redact = []
    proc = None
    breadcrumbs = []
    providers = []
    current_stage = 'cli'
    stage_start = time.monotonic()

    try:
        _validate_prowlarr_path(prowlarr_path)
        current_stage = 'environment'
        _assert_linux_loopback_only()

        api_key = secrets.token_hex(16)
        secrets_to_redact.append(api_key)

        with tempfile.TemporaryDirectory(prefix='monarr-prowlarr-') as tmp_root:
            os.chmod(tmp_root, 0o700)
            data_dir = os.path.join(tmp_root, 'data')
            home_dir = os.path.join(tmp_root, 'home')
            tmp_dir = os.path.join(tmp_root, 'tmp')
            for sub in (data_dir, home_dir, tmp_dir):
                os.mkdir(sub, 0o700)

            prowlarr_port = _allocate_ephemeral_port()
            config_path = os.path.join(data_dir, 'config.xml')
            with open(config_path, 'w', encoding='utf-8') as fh:
                fh.write(_render_prowlarr_config_xml(prowlarr_port, api_key))
            os.chmod(config_path, 0o600)

            clean_env = _build_clean_env(home_dir, tmp_dir)

            with Provider('north', 'newznab') as p1, Provider('south', 'newznab') as p2:
                providers = [p1, p2]
                secrets_to_redact.extend([p1.key, p2.key])

                current_stage = 'provider_caps'
                stage_start = time.monotonic()
                for prov in providers:
                    _verify_provider_caps(prov)
                _emit_breadcrumb(
                    breadcrumbs,
                    current_stage,
                    'ok',
                    time.monotonic() - stage_start,
                    providers=providers,
                    secrets_to_redact=secrets_to_redact,
                )

                proc = subprocess.Popen(
                    [prowlarr_path, f'-data={data_dir}', '-nobrowser'],
                    env=clean_env,
                    cwd=data_dir,
                    stdin=subprocess.DEVNULL,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    start_new_session=True,
                )
                try:
                    current_stage = 'startup'
                    stage_start = time.monotonic()
                    _wait_for_prowlarr(proc, prowlarr_port, api_key)
                    _emit_breadcrumb(
                        breadcrumbs,
                        current_stage,
                        'ok',
                        time.monotonic() - stage_start,
                        providers=providers,
                        secrets_to_redact=secrets_to_redact,
                    )

                    current_stage = 'schema'
                    stage_start = time.monotonic()
                    schema = _find_newznab_schema(prowlarr_port, api_key)
                    _emit_breadcrumb(
                        breadcrumbs,
                        current_stage,
                        'ok',
                        time.monotonic() - stage_start,
                        providers=providers,
                        secrets_to_redact=secrets_to_redact,
                    )

                    current_stage = 'indexer_add'
                    stage_start = time.monotonic()
                    id1 = _add_newznab_indexer(prowlarr_port, api_key, schema, p1)
                    id2 = _add_newznab_indexer(prowlarr_port, api_key, schema, p2)
                    if id1 == id2:
                        raise HarnessError('indexer_add', 'duplicate indexer ids returned')
                    _emit_breadcrumb(
                        breadcrumbs,
                        current_stage,
                        'ok',
                        time.monotonic() - stage_start,
                        providers=providers,
                        secrets_to_redact=secrets_to_redact,
                    )

                    provider_records = [(p1, id1), (p2, id2)]
                    current_stage = 'aggregate_search'
                    stage_start = time.monotonic()
                    observed_order = _verify_aggregate_search(prowlarr_port, api_key, provider_records)
                    _emit_breadcrumb(
                        breadcrumbs,
                        current_stage,
                        'ok',
                        time.monotonic() - stage_start,
                        providers=providers,
                        secrets_to_redact=secrets_to_redact,
                    )

                    current_stage = 'indexer_search'
                    stage_start = time.monotonic()
                    download_modes = []
                    response_totals = []
                    for provider, indexer_id in provider_records:
                        mode_str, total_state = _verify_per_indexer_search_and_download(
                            prowlarr_port,
                            api_key,
                            provider,
                            indexer_id,
                        )
                        download_modes.append(mode_str)
                        response_totals.append(total_state)
                    mode_summary = ','.join(sorted({
                        part
                        for item in download_modes
                        for part in item.split(',')
                        if part
                    }))
                    total_summary = ','.join(sorted(set(response_totals)))
                    _emit_breadcrumb(
                        breadcrumbs,
                        current_stage,
                        'ok',
                        time.monotonic() - stage_start,
                        providers=providers,
                        secrets_to_redact=secrets_to_redact,
                        detail=f'attachment_mode={mode_summary} response_total={total_summary}',
                    )
                finally:
                    _terminate_process(proc)
                    proc = None
    except HarnessError as exc:
        if providers:
            _emit_breadcrumb(
                breadcrumbs,
                exc.stage,
                'fail',
                max(0.0, time.monotonic() - stage_start),
                providers=providers,
                secrets_to_redact=secrets_to_redact,
                detail=str(exc),
            )
        sanitized = _sanitize(str(exc), secrets_to_redact)
        status_part = f' status={exc.status}' if exc.status is not None else ''
        counts_part = ''
        if providers:
            counts = _aggregate_feed_counts(providers)
            counts_part = (
                f" feeds={counts['feeds']} searches={counts['searches']} downloads={counts['downloads']}"
            )
        print(f'FAIL stage={exc.stage}{status_part}{counts_part} detail={sanitized}', file=sys.stderr)
        return 1
    except Exception as exc:
        if providers:
            _emit_breadcrumb(
                breadcrumbs,
                current_stage,
                'fail',
                max(0.0, time.monotonic() - stage_start),
                providers=providers,
                secrets_to_redact=secrets_to_redact,
                detail=f'{type(exc).__name__}: {exc}',
            )
        sanitized = _sanitize(f'{type(exc).__name__}: {exc} (at_stage={current_stage})', secrets_to_redact)
        print(f'FAIL stage=unexpected detail={sanitized}', file=sys.stderr)
        return 1

    observed_line = _format_observed_metrics(
        observed_order,
        providers,
        total_summary,
        secrets_to_redact=secrets_to_redact,
    )
    print(
        f'PASS verify_reference_prowlarr (2 newznab feeds, aggregate search, per-indexer search, response_total={total_summary}, enclosure download mode={mode_summary})'
    )
    print(observed_line)
    return 0


def _self_test():
    # Validate CLI path checks
    for bad in ('relative/Prowlarr', '', '/nonexistent/path/Prowlarr'):
        try:
            _validate_prowlarr_path(bad)
            raise AssertionError(f'expected failure for {bad!r}')
        except HarnessError:
            pass

    # Validate clean env strips proxies/production and preserves essential vars
    dirty = {
        'HOME': '/prod/home',
        'TMPDIR': '/prod/tmp',
        'PATH': '/usr/bin:/bin',
        'LD_LIBRARY_PATH': '/usr/local/lib',
        'HTTP_PROXY': 'http://proxy.invalid:8080',
        'https_proxy': 'http://proxy.invalid:8443',
        'PROD_SECRET': 'do-not-pass',
    }
    clean = _build_clean_env('/tmp/priv-home', '/tmp/priv-tmp', source_env=dirty)
    assert clean == {
        'HOME': '/tmp/priv-home',
        'TMPDIR': '/tmp/priv-tmp',
        'PATH': '/usr/bin:/bin',
        'LD_LIBRARY_PATH': '/usr/local/lib',
    }

    # Validate config XML content
    xml_text = _render_prowlarr_config_xml(19696, 'synthetic-key-123')
    root = ET.fromstring(xml_text)
    assert root.findtext('BindAddress') == '127.0.0.1'
    assert root.findtext('Port') == '19696'
    assert root.findtext('ApiKey') == 'synthetic-key-123'
    assert root.findtext('UpdateAutomatically') == 'False'
    assert root.findtext('UpdateMechanism') == 'External'
    assert root.findtext('ProxyEnabled') == 'False'
    assert root.findtext('LaunchBrowser') == 'False'
    assert STAGE_TIMEOUTS_S['schema'] == 50.0
    assert STAGE_TIMEOUTS_S['indexer_add'] <= 40.0
    for stage_name in ('indexer_add', 'aggregate_search', 'indexer_search', 'download'):
        assert 0 < STAGE_TIMEOUTS_S[stage_name] <= 40.0

    # Validate sanitizer and enclosure URL checks
    assert _sanitize('bad token=secret123 here', ['secret123']) == 'bad token=[REDACTED] here'
    assert _sanitize('error http://127.0.0.1:9696/api?apikey=secret123', ['secret123']) == 'error [REDACTED_URL]'
    assert _verify_enclosure_url('http://127.0.0.1:19696/2/download?apikey=k&link=x', 19696, 2) == '/2/download?apikey=k&link=x'
    try:
        _verify_enclosure_url('http://example.com:19696/2/download?apikey=k', 19696, 2)
        raise AssertionError('expected non-loopback enclosure rejection')
    except HarnessError:
        pass
    try:
        _verify_enclosure_url('http://127.0.0.1:19696/1/download?apikey=k', 19696, 2)
        raise AssertionError('expected wrong indexer id enclosure rejection')
    except HarnessError:
        pass

    # Validate Linux loopback-only check (ignores non-interface files like bonding_masters, rejects eth0)
    with tempfile.TemporaryDirectory(prefix='monarr-net-test-') as net_root:
        os.mkdir(os.path.join(net_root, 'lo'))
        with open(os.path.join(net_root, 'bonding_masters'), 'w', encoding='utf-8') as fh:
            fh.write('')
        _assert_linux_loopback_only(
            platform='linux',
            net_sysfs_dir=net_root,
            if_nameindex_fn=lambda: [(1, 'lo')],
        )
        try:
            _assert_linux_loopback_only(
                platform='linux',
                net_sysfs_dir=os.path.join(net_root, 'missing'),
                if_nameindex_fn=lambda: [(1, 'lo')],
            )
            raise AssertionError('expected missing sysfs rejection')
        except HarnessError:
            pass
        try:
            _assert_linux_loopback_only(
                platform='linux',
                net_sysfs_dir=net_root,
                if_nameindex_fn=lambda: [],
            )
            raise AssertionError('expected empty if_nameindex rejection')
        except HarnessError:
            pass
        try:
            _assert_linux_loopback_only(
                platform='linux',
                net_sysfs_dir=net_root,
                if_nameindex_fn=lambda: [(1, 'lo'), (2, 'eth0')],
            )
            raise AssertionError('expected eth0 rejection from socket.if_nameindex')
        except HarnessError:
            pass
        os.mkdir(os.path.join(net_root, 'eth0'))
        try:
            _assert_linux_loopback_only(
                platform='linux',
                net_sysfs_dir=net_root,
                if_nameindex_fn=lambda: [(1, 'lo')],
            )
            raise AssertionError('expected eth0 rejection from sysfs')
        except HarnessError:
            pass

    # Validate structured timeout handling and sanitized breadcrumbs + feed counts
    import threading

    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as srv_sock:
        srv_sock.bind((LOOPBACK_HOST, 0))
        srv_sock.listen(1)
        stall_port = srv_sock.getsockname()[1]

        def _stall_once():
            conn, _ = srv_sock.accept()
            try:
                time.sleep(0.3)
            finally:
                conn.close()

        th = threading.Thread(target=_stall_once, daemon=True)
        th.start()
        try:
            _http_request(
                stall_port,
                'POST',
                '/api/v1/indexer?apikey=secret-tok',
                timeout=0.05,
                stage='indexer_add',
                secrets_to_redact=('secret-tok',),
            )
            raise AssertionError('expected structured timeout HarnessError')
        except HarnessError as exc:
            assert exc.stage == 'indexer_add'
            assert 'timed out' in str(exc)
            assert 'secret-tok' not in str(exc)
        finally:
            th.join(timeout=1.0)

    class _DummyProc:
        def poll(self):
            return None

    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as slow_sock:
        slow_sock.bind((LOOPBACK_HOST, 0))
        slow_sock.listen(4)
        slow_port = slow_sock.getsockname()[1]
        stop_slow = threading.Event()

        def _slow_status_srv():
            slow_sock.settimeout(0.05)
            while not stop_slow.is_set():
                try:
                    conn, _ = slow_sock.accept()
                except socket.timeout:
                    continue
                try:
                    stop_slow.wait(0.8)
                finally:
                    conn.close()

        slow_th = threading.Thread(target=_slow_status_srv, daemon=True)
        slow_th.start()
        t0 = time.monotonic()
        try:
            _wait_for_prowlarr(
                _DummyProc(),
                slow_port,
                'secret-key',
                timeout_s=0.2,
                request_timeout_s=2.0,
                poll_interval_s=0.25,
            )
            raise AssertionError('expected startup timeout HarnessError on slow status')
        except HarnessError as exc:
            elapsed = time.monotonic() - t0
            assert elapsed < 0.8, f'expected bounded cancellation, took {elapsed:.2f}s'
            assert exc.stage == 'startup'
            assert exc.status is None
            assert 'timed out waiting for prowlarr readiness' in str(exc)
            assert 'timed out after' in str(exc)
            assert 'secret-key' not in str(exc)
        finally:
            stop_slow.set()
            slow_th.join(timeout=1.0)

    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as err_sock:
        err_sock.bind((LOOPBACK_HOST, 0))
        err_sock.listen(4)
        err_port = err_sock.getsockname()[1]
        stop_err = threading.Event()

        def _503_status_srv():
            err_sock.settimeout(0.05)
            while not stop_err.is_set():
                try:
                    conn, _ = err_sock.accept()
                except socket.timeout:
                    continue
                try:
                    conn.recv(1024)
                    conn.sendall(b'HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n')
                except OSError:
                    pass
                finally:
                    conn.close()

        err_th = threading.Thread(target=_503_status_srv, daemon=True)
        err_th.start()
        try:
            _wait_for_prowlarr(
                _DummyProc(),
                err_port,
                'secret-key',
                timeout_s=0.15,
                request_timeout_s=0.1,
                poll_interval_s=0.05,
            )
            raise AssertionError('expected startup timeout HarnessError on 503 status')
        except HarnessError as exc:
            assert exc.stage == 'startup'
            assert exc.status == 503
            assert 'HTTP 503' in str(exc)
        finally:
            stop_err.set()
            err_th.join(timeout=1.0)

    with Provider('self-test-caps', 'newznab') as test_prov, Provider('self-test-other', 'newznab') as other_prov:
        _verify_provider_caps(test_prov)
        assert _aggregate_feed_counts([test_prov]) == {'feeds': 1, 'searches': 0, 'downloads': 0}

        sample_schema = {
            'implementation': 'Newznab',
            'configContract': 'NewznabSettings',
            'fields': [
                {'name': 'baseUrl', 'value': ''},
                {'name': 'apiPath', 'value': ''},
                {'name': 'apiKey', 'value': ''},
                {'name': 'categories', 'value': []},
            ],
        }
        built_payload = _build_newznab_payload(sample_schema, test_prov)
        assert built_payload['redirect'] is True
        assert built_payload['enable'] is True

        rel = test_prov._active_releases()[0]
        other_rel = other_prov._active_releases()[0]
        allowed_target = f'{test_prov.base}/download/{rel["id"]}?apikey={test_prov.key}'
        t_port, t_path = _verify_provider_download_target(allowed_target, test_prov, rel['id'])
        assert t_port == urlsplit(test_prov.base).port
        assert t_path == f'/download/{rel["id"]}?apikey={test_prov.key}'

        rejected_targets = [
            f'{other_prov.base}/download/{other_rel["id"]}?apikey={other_prov.key}',
            f'{other_prov.base}/download/{rel["id"]}?apikey={test_prov.key}',
            f'{test_prov.base}/download/{rel["id"]}?apikey={other_prov.key}',
            f'{test_prov.base}/download/{other_rel["id"]}?apikey={test_prov.key}',
            f'http://localhost:{t_port}/download/{rel["id"]}?apikey={test_prov.key}',
            f'{allowed_target}&extra=1',
            f'{allowed_target}#frag',
            f'http://user@{LOOPBACK_HOST}:{t_port}/download/{rel["id"]}?apikey={test_prov.key}',
            f'https://{LOOPBACK_HOST}:{t_port}/download/{rel["id"]}?apikey={test_prov.key}',
        ]
        for bad_target in rejected_targets:
            try:
                _verify_provider_download_target(bad_target, test_prov, rel['id'])
                raise AssertionError(f'expected strict target rejection for {bad_target!r}')
            except HarnessError:
                pass

        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as dl_sock:
            dl_sock.bind((LOOPBACK_HOST, 0))
            dl_sock.listen(4)
            dl_port = dl_sock.getsockname()[1]
            stop_dl = threading.Event()
            seen_requests = []

            def _dl_stub_srv():
                dl_sock.settimeout(0.05)
                while not stop_dl.is_set():
                    try:
                        conn, _ = dl_sock.accept()
                    except socket.timeout:
                        continue
                    try:
                        req_line = conn.recv(4096).decode('utf-8', errors='replace').splitlines()[0]
                        seen_requests.append(req_line)
                        if '/1/download?mode=proxy' in req_line:
                            payload_bytes = test_prov.payloads[rel['id']]
                            hdr = (
                                'HTTP/1.1 200 OK\r\n'
                                'Content-Type: application/x-nzb\r\n'
                                f'Content-Length: {len(payload_bytes)}\r\n\r\n'
                            ).encode('ascii')
                            conn.sendall(hdr + payload_bytes)
                        elif '/1/download?mode=redir_ok' in req_line:
                            redir_status = 301 if 'status=301' in req_line else 302
                            reason = 'Moved Permanently' if redir_status == 301 else 'Found'
                            conn.sendall(
                                (
                                    f'HTTP/1.1 {redir_status} {reason}\r\n'
                                    f'Location: {allowed_target}\r\n'
                                    'Content-Length: 0\r\n\r\n'
                                ).encode('ascii')
                            )
                        elif '/1/download?mode=redir_other' in req_line:
                            other_target = f'{other_prov.base}/download/{other_rel["id"]}?apikey={other_prov.key}'
                            conn.sendall(
                                (
                                    'HTTP/1.1 307 Temporary Redirect\r\n'
                                    f'Location: {other_target}\r\n'
                                    'Content-Length: 0\r\n\r\n'
                                ).encode('ascii')
                            )
                        else:
                            conn.sendall(b'HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n')
                    except OSError:
                        pass
                    finally:
                        conn.close()

            dl_th = threading.Thread(target=_dl_stub_srv, daemon=True)
            dl_th.start()
            try:
                prowlarr_key = 'prowlarr-self-test-key'
                assert _download_and_verify_attachment(
                    f'http://127.0.0.1:{dl_port}/1/download?mode=proxy&apikey={prowlarr_key}',
                    dl_port,
                    prowlarr_key,
                    test_prov,
                    1,
                    rel['id'],
                ) == 'proxy_200'
                assert test_prov.downloads == 0

                for expected_downloads, redir_status in enumerate((302, 301), start=1):
                    assert _download_and_verify_attachment(
                        f'http://127.0.0.1:{dl_port}/1/download?mode=redir_ok&status={redir_status}&apikey={prowlarr_key}',
                        dl_port,
                        prowlarr_key,
                        test_prov,
                        1,
                        rel['id'],
                    ) == f'redirect_{redir_status}'
                    assert test_prov.downloads == expected_downloads

                assert _download_and_verify_attachment(
                    allowed_target,
                    dl_port,
                    prowlarr_key,
                    test_prov,
                    1,
                    rel['id'],
                ) == 'direct_redirect'
                assert test_prov.downloads == 3

                try:
                    _download_and_verify_attachment(
                        f'http://127.0.0.1:{dl_port}/1/download?mode=redir_other&apikey={prowlarr_key}',
                        dl_port,
                        prowlarr_key,
                        test_prov,
                        1,
                        rel['id'],
                    )
                    raise AssertionError('expected redirect refusal for other provider')
                except HarnessError as exc:
                    assert exc.stage == 'download'
                    assert prowlarr_key not in str(exc)
                    assert other_prov.key not in str(exc)

                try:
                    _download_and_verify_attachment(
                        f'{other_prov.base}/download/{other_rel["id"]}?apikey={other_prov.key}',
                        dl_port,
                        prowlarr_key,
                        test_prov,
                        1,
                        rel['id'],
                    )
                    raise AssertionError('expected direct enclosure refusal for other provider')
                except HarnessError as exc:
                    assert exc.stage == 'enclosure'
                    assert other_prov.key not in str(exc)

                assert other_prov.downloads == 0
            finally:
                stop_dl.set()
                dl_th.join(timeout=1.0)

        crumbs = []
        with Provider('self-test-crumb', 'newznab') as crumb_prov:
            crumb_buf = io.StringIO()
            _emit_breadcrumb(
                crumbs,
                'indexer_add',
                'ok',
                0.12,
                providers=[crumb_prov],
                secrets_to_redact=(crumb_prov.key,),
                detail=f'response_total=absent http://127.0.0.1:9999/api?apikey={crumb_prov.key}',
                stream=crumb_buf,
            )
            crumb_out = crumb_buf.getvalue()
            assert 'BREADCRUMB stage=indexer_add status=ok elapsed=0.12s feeds=1 searches=0 downloads=0' in crumb_out
            assert 'response_total=absent' in crumb_out
            assert crumb_prov.key not in crumb_out
            assert 'http://' not in crumb_out

        dl_crumb_buf = io.StringIO()
        _emit_breadcrumb(
            crumbs,
            'download',
            'ok',
            0.34,
            providers=[test_prov, other_prov],
            secrets_to_redact=(test_prov.key, other_prov.key),
            detail=f'mode=redirect_302 http://127.0.0.1:9999/download?apikey={test_prov.key}',
            stream=dl_crumb_buf,
        )
        dl_crumb_out = dl_crumb_buf.getvalue()
        assert 'BREADCRUMB stage=download status=ok elapsed=0.34s feeds=2 searches=0 downloads=3' in dl_crumb_out
        assert 'mode=redirect_302' in dl_crumb_out
        assert test_prov.key not in dl_crumb_out
        assert other_prov.key not in dl_crumb_out
        assert 'http://' not in dl_crumb_out

        expected_rels = test_prov._active_releases()
        items_xml = ''.join(f'<item><title>{escape(r["title"])}</title></item>' for r in expected_rels)
        _, state_absent = _verify_per_indexer_search_xml(
            ET.fromstring(f'<rss version="2.0"><channel><title>Prowlarr</title>{items_xml}</channel></rss>'),
            expected_rels,
            1,
        )
        assert state_absent == 'absent'
        _, state_present = _verify_per_indexer_search_xml(
            ET.fromstring(
                f'<rss version="2.0" xmlns:newznab="{NEWZNAB_NS}"><channel>'
                f'<newznab:response offset="0" total="{len(expected_rels)}"/>{items_xml}</channel></rss>'
            ),
            expected_rels,
            1,
        )
        assert state_present == 'present'
        for bad_xml in (
            f'<rss version="2.0" xmlns:newznab="{NEWZNAB_NS}"><channel><newznab:response/>{items_xml}</channel></rss>',
            f'<rss version="2.0" xmlns:torznab="http://torznab.com/schemas/2015/feed"><channel><torznab:response total="bad"/>{items_xml}</channel></rss>',
            f'<rss version="2.0" xmlns:newznab="{NEWZNAB_NS}"><channel><newznab:response total="99"/>{items_xml}</channel></rss>',
            f'<rss version="2.0" xmlns:newznab="{NEWZNAB_NS}"><channel><newznab:response total="{len(expected_rels)}"/><response total="{len(expected_rels)}"/>{items_xml}</channel></rss>',
            f'<rss version="2.0"><channel><item><title>{escape(expected_rels[0]["title"])}</title></item></channel></rss>',
        ):
            try:
                _verify_per_indexer_search_xml(ET.fromstring(bad_xml), expected_rels, 1)
                raise AssertionError('expected indexer_search XML rejection')
            except HarnessError as exc:
                assert exc.stage == 'indexer_search'

    # Validate aggregate identity mapping, fail-closed checks, and OBSERVED formatting
    obs_north = Provider('north', 'newznab')
    obs_south = Provider('south', 'newznab')
    obs_north.searches = 2
    obs_north.downloads = 3
    obs_south.searches = 1
    obs_south.downloads = 3
    obs_records = [(obs_north, 10), (obs_south, 20)]
    n_rels = obs_north._active_releases()
    s_rels = obs_south._active_releases()
    reordered_results = [
        {'indexerId': 20, 'title': s_rels[1]['title']},
        {'indexerId': 10, 'title': n_rels[0]['title']},
        {'indexerId': 20, 'title': s_rels[2]['title']},
        {'indexerId': 10, 'title': n_rels[2]['title']},
        {'indexerId': 20, 'title': s_rels[0]['title']},
        {'indexerId': 10, 'title': n_rels[1]['title']},
    ]
    observed_order = _verify_aggregate_results(reordered_results, obs_records)
    assert observed_order == [
        'south:r2',
        'north:r1',
        'south:r3',
        'north:r3',
        'south:r1',
        'north:r2',
    ]
    observed_line = _format_observed_metrics(
        observed_order,
        [obs_north, obs_south],
        'present',
        secrets_to_redact=(obs_north.key, obs_south.key),
    )
    assert observed_line == (
        'OBSERVED aggregate_count=6 aggregate_total=absent response_total=present '
        'scope_count=absent provider_searches=north:2,south:1 '
        'provider_downloads=north:3,south:3 '
        'aggregate_order=south:r2,north:r1,south:r3,north:r3,south:r1,north:r2'
    )
    assert 'Night.Ferry' not in observed_line
    assert obs_north.key not in observed_line
    assert obs_south.key not in observed_line

    bad_aggregate_cases = (
        {},
        reordered_results[:-1],
        reordered_results[:-1] + [{'indexerId': 999, 'title': n_rels[0]['title']}],
        reordered_results[:-1] + [{'indexerId': 10, 'title': 'Unknown.Title'}],
        reordered_results[:-1] + [{'indexerId': 20, 'title': s_rels[1]['title']}],
    )
    for bad_results in bad_aggregate_cases:
        try:
            _verify_aggregate_results(bad_results, obs_records)
            raise AssertionError('expected aggregate_search fail-closed rejection')
        except HarnessError as exc:
            assert exc.stage == 'aggregate_search'

    # Validate outer CLI suppresses tracebacks on pre-launch errors
    err_buf = io.StringIO()
    with contextlib.redirect_stderr(err_buf):
        rc = main(['--prowlarr', 'relative/Prowlarr'])
    assert rc == 1
    err_text = err_buf.getvalue()
    assert 'FAIL stage=cli' in err_text
    assert 'Traceback' not in err_text

    print('PASS verify_reference_prowlarr self-test')
    return 0


def main(argv=None):
    try:
        parser = argparse.ArgumentParser(
            description='Disposable Linux Prowlarr comparison harness using synthetic Newznab feeds.',
        )
        parser.add_argument('--prowlarr', help='Absolute path to Prowlarr executable.')
        parser.add_argument('--self-test', action='store_true', help='Run built-in unit self-test.')
        args = parser.parse_args(argv)
        if args.self_test:
            return _self_test()
        if not args.prowlarr:
            print('FAIL stage=cli detail=--prowlarr is required', file=sys.stderr)
            return 2
        return run_harness(args.prowlarr)
    except SystemExit:
        raise
    except HarnessError as exc:
        sanitized = _sanitize(str(exc), [])
        status_part = f' status={exc.status}' if exc.status is not None else ''
        print(f'FAIL stage={exc.stage}{status_part} detail={sanitized}', file=sys.stderr)
        return 1
    except Exception as exc:
        sanitized = _sanitize(f'{type(exc).__name__}: {exc}', [])
        print(f'FAIL stage=unexpected detail={sanitized}', file=sys.stderr)
        return 1


if __name__ == '__main__':
    raise SystemExit(main())
