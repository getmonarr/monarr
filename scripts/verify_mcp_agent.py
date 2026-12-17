#!/usr/bin/env python3
"""Exercise dedicated MCP observers over HTTP and stdio on a throwaway daemon."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import subprocess
import tempfile

from verify_installation_rehearsal import (
    http_call, pick_free_loopback_port, stop_daemon, wait_for_daemon_ready,
)
from verify_request_session import write_request_session_config


def verify_inventory(operator):
    """Compare the full administrator directory with the source, including exclusions.

    A source reference may be a guard, an alias or an implementation detail.
    Only the loopback workflow checks below exercise actual side effects.
    """
    crates = Path(__file__).resolve().parents[1] / "crates"
    mcp = crates / "monarr-mcp"
    control = (crates / "monarr-kernel/src/control.rs").read_text()
    trait = control.split("pub trait ControlPlane", 1)[1].split("pub struct McpHttpAuthContext", 1)[0]
    methods = set(re.findall(r"async fn (\w+)\s*\(", trait))
    source = "\n".join(
        re.split(r"\nmod (?:parity_)?tests \{", path.read_text(), 1)[0]
        for path in (mcp / "src").glob("*.rs") if not path.stem.endswith("_tests")
    )
    direct = methods.intersection(re.findall(r"\b(?:control|ctrl|cp)\s*\.\s*(\w+)\s*\(", source))
    expected = {}
    for line in (mcp / "operations.txt").read_text().splitlines():
        words = line.split("#", 1)[0].split()
        if words:
            mode, module, *names = words
            for name in names:
                assert name not in expected
                expected[name] = (mode, module)
    # Require an explicit disposition for every method without an MCP call.
    routes = {}
    for kind, target, names, guidance in json.loads((mcp / "workflows.json").read_text()):
        assert guidance and names
        for name in names.split():
            assert name not in routes
            routes[name] = (kind, target)
    excluded = set(routes)
    assert not direct.intersection(expected), "duplicate native command path"
    assert methods - direct - expected.keys() == excluded, sorted(
        (methods - direct - expected.keys()) ^ excluded
    )
    seen = {}
    while len(seen) < len(expected):
        page = operator("monarr_operations", offset=len(seen), limit=100)
        assert page["total"] == len(expected) and page["items"]
        for row in page["items"]:
            name = row["operation"]
            assert name not in seen and isinstance(row["available"], bool)
            assert row["tool"] == {"read": "monarr_query", "write": "monarr_action"}[row["mode"]]
            seen[name] = row["mode"], row["module"]
    assert seen == expected
    resolved = {}
    while len(resolved) < len(routes):
        page = operator("monarr_operations", directory="workflows", offset=len(resolved), limit=40)
        assert page["total"] == len(routes) and page["items"]
        for row in page["items"]:
            assert row["method"] not in resolved and row["guidance"]
            resolved[row["method"]] = (row["kind"], row["target"])
    assert resolved == routes
    fields = {}
    while True:
        page = operator("monarr_settings", offset=len(fields), limit=100)
        for row in page["fields"]:
            assert row["path"] not in fields
            if row["redacted"]:
                assert row["current"] == row["default"] == "[REDACTED]"
            fields[row["path"]] = row
        if page["next_offset"] is None:
            break
        assert page["next_offset"] == len(fields) and page["fields"]
    assert page["total"] == len(fields)
    for key in ("mcp.agents", "plex.history_links"):
        assert fields[key]["change"] == "offline_grants" and not fields[key]["patch_supported"]
    leaves = sum(f["type"] != "object" and f.get("items") != "object" for f in fields.values())
    print(f'PASS {len(methods)} control methods inventoried, {len(direct)} direct references, '
          f'{len(seen)} named operations, {len(excluded)} without direct calls, '
          f'{leaves} settings in {len(page["sections"])} sections')


def rpc(method, **params):
    return {"id": 1, "jsonrpc": "2.0", "method": method, "params": params}


def call(name, **arguments):
    return rpc("tools/call", name=name, arguments=arguments)


def verify(binary, root):
    port = pick_free_loopback_port()
    env = {"HOME": str(root), "TMPDIR": str(root), "PATH": os.environ["PATH"]}
    web, admin = secrets.token_hex(24), secrets.token_hex(24)
    initial, rotated = ("cap1." + secrets.token_hex(32) for _ in range(2))
    config = write_request_session_config(
        root, port, web, secrets.token_hex(24), root / "data" / "test.db"
    )
    base = (config.read_text().replace("mcp=false", "mcp=true")
            .replace("enable_mcp_http=false", "enable_mcp_http=true")
            .replace("auth_bypass_local_lan=false", "auth_bypass_local_lan=true"))
    secret, profile = root / "credential", root / "observer.toml"
    status, modules = "monarr_status", "monarr_modules_list"
    secret.write_text(initial)
    secret.chmod(0o600)

    def grant(token, tools):
        digest = hashlib.sha256(token.encode()).hexdigest()
        return ('\n[[mcp.agents]]\nactor_id="test-observer"\n'
                f'token_sha256="{digest}"\nallowed_tools={json.dumps(tools)}\n')

    profile.write_text(grant(initial, [status, modules]))

    def post(msg, token=None, expected=200):
        headers = {"Authorization": "Bearer " + token} if token else {}
        r = http_call(port, "POST", "/mcp", headers=headers, json_body=msg)
        assert r.status == expected, (msg["method"], r.status, expected)
        assert all(t.encode() not in r.body for t in (web, admin, initial, rotated))
        if expected == 200:
            payload = r.json()
            assert payload["id"] == 1
            return payload

    def relay(*messages, ok=True):
        p = subprocess.run(
            [binary, "-c", profile, "mcp-remote", "--endpoint", f"http://127.0.0.1:{port}/mcp",
             "--credential-file", secret], cwd=root, env=env, timeout=12,
            input="".join(json.dumps(m) + "\n" for m in messages), capture_output=True, text=True,
        )
        assert all(t not in p.stderr + p.stdout for t in (web, admin, initial, rotated))
        assert (p.returncode == 0) == ok
        return [json.loads(line) for line in p.stdout.splitlines()]

    bucket = {"name": "MCP fixture", "color": "sky"}
    action = {"operation": "create_bucket", "input": {"req": bucket}}
    for index, (key, tools) in enumerate([
        (initial, [status, modules]), (initial, [status]), (rotated, [status])
    ]):
        # Omit the dedicated admin token initially to catch implicit LAN fallback.
        admin_line = f'auth_token="{admin}"\n' if index else ""
        runtime = base.replace("lock_runtime_mutations=false", "lock_runtime_mutations=true") if index == 2 else base
        config.write_text(runtime + "\n[mcp]\n" + admin_line + grant(key, tools))
        proc = subprocess.Popen([binary, "-c", config, "serve"], cwd=root, env=env,
                                stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        try:
            wait_for_daemon_ready(port, proc, 12, "observer_start")
            for denied in (None, web, rotated if key == initial else initial):
                post(rpc("tools/list"), denied, 401)
            live = post(rpc("tools/list"), key)["result"]["tools"]
            assert {t["name"] for t in live} == set(tools)
            assert post(call(status), key)["result"]["isError"] is False
            assert post(call("monarr_config_patch", patch={"mcp": {"agents": []}}),
                        key)["result"]["structuredContent"]["code"] == "CAPABILITY_SCOPE_DENIED"
            assert post(call("monarr_action", **action), key)["result"]["isError"] is True
            assert "error" in post(rpc("resources/read", uri="monarr://config"), key)
            if index:
                assert post(call(modules), key)["result"]["isError"] is True
                assert post(call(modules), admin)["result"]["isError"] is False
            if index == 0:
                good, denied = relay(call(status), call("monarr_config_get"))
                assert good["result"]["isError"] is False
                assert denied["error"]["code"] == -32601
                secret.chmod(0o644)
                assert relay(call(status), ok=False) == []
                secret.chmod(0o600)
            if index == 1:
                assert relay(call(modules))[0]["result"]["isError"] is True
                def operator(name, **args):
                    r = post(call(name, **args), admin)["result"]
                    assert r["isError"] is False, name
                    return r["structuredContent"]

                verify_inventory(operator)
                readiness = operator("monarr_query", operation="cutover_readiness")
                web_check = http_call(port, "GET", "/api/v1/system/cutover-readiness",
                                      headers={"Authorization": "Bearer " + web})
                assert web_check.status == 200
                assert readiness["pending_duties"] == web_check.json()["pending_duties"]
                assert readiness["pending_duties"]["held"] == 0
                assert next(row for row in readiness["checks"]
                            if row["id"] == "pending_duties")["status"] == "ok"
                def apply(operation, **data):
                    args = {"operation": operation, "input": data}
                    ticket = operator("monarr_action", **args)
                    assert ticket["confirmation_required"] is True
                    return operator("monarr_action", **args, confirm_token=ticket["confirm_token"])

                slot = "plex.token"
                shown = operator("monarr_secrets_status")
                assert slot not in shown["hidden_slots"]
                apply("secrets_visibility_set", req={"action": "hide", "id": slot})
                assert slot in operator("monarr_secrets_status")["hidden_slots"]
                apply("secrets_visibility_set", req={"action": "show", "id": slot})
                assert slot not in operator("monarr_secrets_status")["hidden_slots"]
                assert operator("monarr_operations", search="detach_catalog_item_files", directory="workflows")["items"][0]["target"] == "detach_catalog_item_files_reviewed"
                directory = operator("monarr_operations", search="create_bucket")
                assert directory["items"][0]["tool"] == "monarr_action"
                assert directory["items"][0]["available"] is True
                assert operator("monarr_settings", prefix="plex")["total"] > 0
                for command, params in [
                    ("monarr_query", action),
                    ("monarr_action", {"operation": "delete_media_file", "input": {"opts": {"delete_from_disk": True}}}),
                    ("monarr_action", {"operation": "secrets_delete", "input": {"key": "plex.token"}}),
                    ("monarr_action", {"operation": "secrets_visibility_set", "input": {"req": {"action": "reset", "hidden": []}}}),
                    ("monarr_action", {"operation": "onboarding_configure_irc_bridge", "input": {"body": {"imap_host": "bad.invalid"}}}),
                    ("monarr_action", {"operation": "guardian_prune"}),
                    ("monarr_action", {"operation": "patch_config"}),
                    ("monarr_action", {"operation": "seerr_submit_rich_request", "input": {"req": {"user_id": "other"}}}),
                    ("monarr_action", {"operation": "upsert_native_indexer", "input": {"req": {"preset_id": "btn", "verify": True}}}),
                    ("monarr_action", {"operation": "create_bucket", "input": {"req": {"actor_id": "admin"}}}),
                    ("monarr_action", {"operation": "create_bucket", "input": {"req": bucket, "bad": 1}}),
                    ("monarr_action", {"operation": "update_bucket", "input": {"id": 2, "req": {}}}),
                ]:
                    assert post(call(command, **params), admin)["result"]["isError"] is True
                initial_rows = operator("monarr_query", operation="list_buckets")["buckets"]
                issued = operator("monarr_action", **action)["confirm_token"]
                assert operator("monarr_query", operation="list_buckets")["buckets"] == initial_rows
                changed = call("monarr_action", operation="create_bucket", input={"req": {"name": "Changed"}}, confirm_token=issued)
                assert post(changed, admin)["result"]["isError"] is True
                issued = operator("monarr_action", **action)["confirm_token"]
                made = operator("monarr_action", **action, confirm_token=issued)
                assert made["name"] == bucket["name"]
                assert post(call("monarr_action", **action, confirm_token=issued), admin)["result"]["isError"] is True
                listed = http_call(port, "GET", "/api/v1/buckets", headers={"Authorization": "Bearer " + web})
                assert listed.status == 200 and len(listed.json()["buckets"]) == len(initial_rows) + 1
            if index == 2:
                directory = post(call("monarr_operations", search="create_bucket"), admin)["result"]
                assert directory["structuredContent"]["items"][0]["available"] is False
                assert relay(call(status))[0]["error"]["code"] == -32001
                secret.write_text(rotated)
                assert relay(call(status), ok=False) == []
                profile.write_text(grant(rotated, [status]))
                assert relay(call(status))[0]["result"]["isError"] is False
                existing = post(call("monarr_query", operation="list_buckets"), admin)["result"]
                assert sum(row["name"] == bucket["name"] for row in existing["structuredContent"]["buckets"]) == 1
                assert post(call("monarr_action", **action), admin)["result"]["isError"] is True
                assert post(call("monarr_action", operation="secrets_visibility_set",
                                 input={"req": {"action": "reset"}}), admin)["result"]["isError"] is True
                locked = http_call(port, "POST", "/api/v1/buckets", headers={"Authorization": "Bearer " + web},
                                   json_body={"name": "Must not persist"})
                assert locked.status == 403, locked.status
        finally:
            stop_daemon(proc, 12, "observer_stop")
    print("PASS MCP observer, rotation, scope downgrade, admin commands, REST readback, replay denial, mutation lock, two restarts")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True)
    args = parser.parse_args()
    os.umask(0o077)
    with tempfile.TemporaryDirectory(prefix="monarr-agent-") as directory:
        verify(args.binary.resolve(), Path(directory).resolve())
