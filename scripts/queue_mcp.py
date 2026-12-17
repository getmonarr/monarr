"""P06 acceptance against an isolated, confirmation-enabled Monarr /mcp.

Use the paused native fixture or the historical failed NZBGet unpack.
Never run this against a production queue.
"""

from datetime import datetime
import http.client
import json
import re
import secrets


def _require(condition, reason):
    if not condition:
        raise AssertionError("MCP qualification failed at " + reason)


def verify_mcp(base, token, instance, info_hash, *, action="retry_processing", check_stage=False):
    """Submit a single guarded job edit. Return only safe test counters.

    No transport retries, redirects, proxy lookup, or arbitrary resource URLs.
    Any error after sending is ambiguous. Inspect the fixture before rerunning.
    """
    match = re.fullmatch(r"http://127\.0\.0\.1:([1-9][0-9]{0,4})", base) if isinstance(base, str) else None
    _require(match and int(match.group(1)) <= 65535, "numeric loopback endpoint")
    port = int(match.group(1))
    _require(isinstance(token, str) and re.fullmatch(r"[!-~]{1,4096}", token), "bearer format")
    native = instance == "usenet"
    _require(isinstance(instance, str) and re.fullmatch(r"[A-Za-z0-9_.-]+", instance)
             and (native or instance.lower() != "usenet"), "instance")
    _require(isinstance(info_hash, str) and re.fullmatch(r"[a-fA-F0-9]{40}", info_hash), "job hash")
    _require(action == ("schedule" if native else "retry_processing"), "fixture action")
    read, edit = "monarr_usenet_job", "monarr_usenet_job_edit"
    target = {"instance_id": instance, "info_hash": info_hash.lower()}
    sequence = 0

    def rpc(method, params, stage, *, credential=token, denied=False):
        nonlocal sequence
        sequence += 1
        headers = {"Content-Type": "application/json", "Accept": "application/json"}
        if credential is not None:
            headers["Authorization"] = "Bearer " + credential
        body = json.dumps({"jsonrpc": "2.0", "id": sequence, "method": method, "params": params})
        conn = http.client.HTTPConnection("127.0.0.1", port, timeout=60)
        conn.set_debuglevel(0)
        try:
            conn.request("POST", "/mcp", body, headers)
            res = conn.getresponse()
            if denied:
                _require(res.status in (401, 403), stage)
                return
            _require(res.status == 200, stage + " transport status")
            payload = res.read(4 * 1024 * 1024 + 1)
            _require(len(payload) <= 4 * 1024 * 1024, stage + " response limit")
            reply = json.loads(payload)
        except (OSError, http.client.HTTPException, ValueError, RecursionError):
            raise AssertionError("MCP qualification failed at " + stage + " transport or JSON") from None
        finally:
            conn.close()
        _require(isinstance(reply, dict) and reply.get("jsonrpc") == "2.0"
                 and reply.get("id") == sequence and "error" not in reply
                 and isinstance(reply.get("result"), dict), stage + " JSON-RPC envelope")
        return reply["result"]

    def call(tool, arguments, stage, *, rejected=False):
        result = rpc("tools/call", {"name": tool, "arguments": arguments}, stage)
        _require(result.get("isError") is rejected, stage + " tool outcome")
        data = result.get("structuredContent")
        if rejected:
            _require(not isinstance(data, dict) or
                     not (data.get("confirmation_required") or data.get("confirm_token")),
                     stage + " unexpected confirmation")
            return
        _require(isinstance(data, dict), stage + " structured response")
        return data

    rpc("tools/list", {}, "absent bearer", credential=None, denied=True)
    rpc("tools/list", {}, "incorrect bearer", credential=secrets.token_hex(24), denied=True)
    tools = rpc("tools/list", {}, "tool discovery").get("tools")
    _require(isinstance(tools, list), "tool inventory")
    edit_keys = {"generation", "operation"} if native else {"generation", "remote_id", "operation"}
    for tool, required, flag in (
        (read, set(target), "readOnlyHint"),
        (edit, set(target) | edit_keys, "destructiveHint"),
    ):
        found = [t for t in tools if isinstance(t, dict) and t.get("name") == tool]
        _require(len(found) == 1, "one definition per operator tool")
        schema = found[0].get("inputSchema")
        annotations = found[0].get("annotations")
        _require(isinstance(schema, dict) and set(schema.get("required", [])) == required
                 and schema.get("additionalProperties") is False
                 and isinstance(annotations, dict) and annotations.get(flag) is True,
                 "typed operator schema and policy")

    view = call(read, target, "owned job discovery")
    _require(all(view.get(k) == v for k, v in target.items()), "target")
    if native:
        schedule = view["schedule"]
        _require(schedule["state"] == "paused" and schedule["editable"] and action in view["actions"],
                 "editable native group")
        command = dict(target, generation=view["generation"],
                       operation=dict(action=action, priority=37, resume_at=schedule["resume_at"]))
        call(edit, dict(command, remote_id="29"), "remote identity denied", rejected=True)
        call(edit, dict(command, generation="2000-01-01T00:00:00Z"), "stale generation", rejected=True)
        preview = call(edit, command, "schedule preview")
        token = preview.get("confirm_token")
        _require(preview.get("confirmation_required") is True and preview.get("dry_run") is True
                 and preview.get("tool") == edit and isinstance(token, str) and token.strip(),
                 "single-use confirmation")
        _require(call(read, target, "preview was non-mutating") == view, "unchanged preview target")
        confirmed = dict(command, confirm_token=token)
        result = call(edit, confirmed, "confirmed priority")
        _require(result["generation"] == view["generation"] and result["schedule"]["priority"] == 37
                 and result["schedule"]["state"] == "paused", "observed native update")
        call(edit, confirmed, "replayed confirmation", rejected=True)
        return {"auth_denials": 2, "identity_denials": 2, "previews": 1,
                "confirmed": 1, "replay_denied": True, "state": "paused"}
    _require(view.get("driver") == "nzbget"
             and view.get("version") == "26.3" and view.get("state") == "error"
             and view.get("actions") == [action], "eligible failed NZBGet unpack")
    if check_stage:
        _require(view.get("client_state") == "FAILURE/UNPACK"
                 and view.get("state_reason") == "external client failed to unpack the archive",
                 "verified unpack diagnosis")
    rid = view.get("remote_id")
    generation = view.get("generation")
    _require(isinstance(rid, str) and re.fullmatch(r"[1-9][0-9]{0,9}", rid)
             and int(rid) <= 2147483647, "remote identity")
    try:
        when = datetime.fromisoformat(generation.replace("Z", "+00:00"))
    except (AttributeError, TypeError, ValueError):
        raise AssertionError("MCP qualification failed at generation format") from None
    _require(when.tzinfo is not None and when.year > 2000, "fresh generation")
    command = dict(target, generation=generation, remote_id=rid, operation={"action": action})
    call(edit, dict(command, remote_id=str(int(rid) % 2147483647 + 1)),
         "wrong remote identity", rejected=True)
    call(edit, dict(command, generation="2000-01-01T00:00:00Z"),
         "stale generation", rejected=True)
    preview = call(edit, command, "retry preview")
    confirmation = preview.get("confirm_token")
    _require(preview.get("confirmation_required") is True and preview.get("dry_run") is True
             and preview.get("tool") == edit and isinstance(confirmation, str)
             and bool(confirmation.strip()), "single-use confirmation")
    _require(call(read, target, "preview was non-mutating") == view, "unchanged preview target")
    confirmed = dict(command, confirm_token=confirmation)
    committed = call(edit, confirmed, "confirmed retry")
    for key in ("instance_id", "info_hash", "generation", "remote_id", "driver", "version"):
        _require(committed.get(key) == view[key], "confirmed identity")
    _require(committed.get("state") == "checking" and committed.get("actions") == []
             and not committed.get("confirmation_required"), "observed retry")
    if check_stage:
        _require(committed.get("client_state") in ("PP_QUEUED", "VERIFYING_SOURCES", "UNPACKING",
                 "RENAMING", "POST_UNPACK_RENAMING", "MOVING", "PP_FINISHED")
                 and committed.get("state_reason") is None, "processing state after retry")
    call(edit, confirmed, "replayed confirmation", rejected=True)
    return {"auth_denials": 2, "identity_denials": 2, "previews": 1,
            "confirmed": 1, "replay_denied": True, "state": "checking"}
