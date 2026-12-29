# Diagnose a problem with local rules

[Documentation](README.md) · [Health checks](OPERATIONS.md#2-health-probes-structured-logs--least-privilege-metrics) · [Passive MCP checks](MCP_AND_API_AGENT_GUIDE.md#investigate-without-sending-a-provider-request)

Monarr can suggest checks for a reported problem using rules that run inside the server. It needs no model, Python, Node.js, command-line assistant, external service or network connection for diagnosis. This option is off by default.

## Enable local rules

Use a Monarr build with the `web` feature. To use Help, keep `web = true` under `[modules]`. Edit the existing `[web]` section of `monarr.toml`, then restart the daemon. The live configuration API and MCP cannot switch the diagnosis backend.

```toml
[web]
assistant_native_incidents = true
assistant_builtin_diagnosis = true
assistant_auto_triage = false
assistant_auto_repair = false
assistant_allow_ui_merge = false
```

Omit `assistant_ollama` when using built-in rules. Startup rejects conflicting providers, a disabled local incident queue, automatic repair or repository merge permissions. A configured `assistant_url` stays unused in this mode. Choosing another backend requires an explicit configuration change and restart.

The file controls the built-in switch. When it is on, older saved provider, repair and merge settings cannot override it. Monarr preserves those settings for installations still using their existing assistant.

Keep `assistant_auto_triage = false` for manual diagnosis. To also diagnose eligible warnings from Monarr automatically, set it to `true`. Existing incident cooldown and hourly limits still apply. The selected mode does not turn on automatic reporting.

## Check a problem

Open **Help → Assistant and TV alerts**. Describe the symptom in **Your question** and choose **Check symptoms**. Try a short error code first. A response should suggest what to inspect without applying a change.

| Example symptom | Check before retrying |
| --- | --- |
| `ENOSPC` during an import | Check free space, inodes and quotas on the staging volume and destination separately. If a recent cleanup freed less space than expected, [read the storage report](REPLACEMENT_SPACE.md). |
| `HTTP 429` during a search | Check the service’s cooldown and the last recorded request. Wait before testing the provider again. |
| No matching advice | Find the earliest related error and add the operation and error code to your question. Leave private details out. |

The built-in rules recognize storage and permission errors, missing paths, memory and database pressure, authentication failures, throttling, network failures, unsupported codecs, stalled transfers and integrity errors. They also recognize Monarr’s module, indexer, Guardian, retention, blocklist and post-processing incident types. An unknown symptom prompts you to check the earliest relevant error. The answer is a suggestion. The rules do not inspect files, run commands, query providers, change settings, open pull requests or apply repairs.

## Privacy and recovery

Interactive requests use bounded, scrubbed report fields and return fixed advice. No recent event log is attached. Leave private URLs and credentials out of reports. The local queue keeps scrubbed incident details and results in Monarr’s database. The usual authentication, manual review, dismissal, approval expiry and runtime mutation controls continue to apply. An interrupted or invalidated investigation requires an explicit retry. The worker records the selected ruleset version for each new request.

### Verify the backend over HTTP

The authenticated `GET /api/v1/assistant/status` endpoint reports `builtin_diagnosis: true` without probing optional services. `POST /api/v1/assistant/diagnose` accepts a JSON object such as `{"error_text":"HTTP 429"}` and returns the existing `answer` field with `backend` set to `builtin`. Use `GET /api/v1/assistant/incidents` to inspect the local queue and its results.

For a manual investigation, send `{"force":true,"title":"Storage alert","summary":"ENOSPC"}` to `POST /api/v1/assistant/auto-remediate`. A queued request returns HTTP 202. If supplied, `approved_revision` must be a positive integer and `approval_expires_at_epoch` must be an integer Unix timestamp in seconds. Omit optional fields to use the defaults. An expired request requires a new review and retry.

Sidecar installation, authentication, model downloads, configuration writes and repair requests are unavailable. The optional IRC bridge skips assistant-generated summaries. Separate TV gateway endpoints are independent.

## Keep an existing assistant

Leave `assistant_builtin_diagnosis` false for existing deployments. An explicitly configured `assistant_ollama` still uses its selected endpoint and model. A sidecar can still provide its existing services when configured. Failure of an explicit provider never selects built-in rules automatically.
