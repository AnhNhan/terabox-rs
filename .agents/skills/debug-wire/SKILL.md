---
name: debug-wire
description: >-
  Use this skill when diagnosing live TeraBox API errors (HTTP 404, unmapped errno,
  signature mismatches like errno 113, or terabox:// deep-link issues) using wire dumps
  and live endpoint probes.
---

# Debugging Live Wire Traffic & Deep Links

## 1. Inspect the Wire Dump First
- `terabox-ui` writes sanitized HTTP exchanges and raw invocation arguments (`"kind": "ui_args"`, `"source": "launch"|"handoff"`) to:
  `~/.local/state/terabox/wire-dump.jsonl`
- Enable persistently in **Settings → Wire dump (persistent)** (`wire_dump = true` in `~/.config/terabox/ui.toml`), or per-run via `terabox-ui --wire-dump [PATH]` / `TERABOX_WIRE_DUMP=1`.
- For CLI runs, pass `terabox --wire-dump <path> ...`.
- Always inspect the exact request URL, query parameters, `request_body`, `status`, and `response_body` before hypothesizing.

## 2. Probe Live Endpoint Liveness
When an endpoint returns HTTP 404 or an unexpected error, verify liveness directly across hosts (`www.terabox.com`, `www.1024terabox.com`, `d.terabox.com`, `c-all.terabox.com`) with `curl -sS -m 5` — a live authenticated endpoint typically returns HTTP 200 JSON with `errno: -6` (`user not login`) rather than `404 Not Found`.

## 3. Common Wire Pitfalls to Check
- **Missing `Content-Type`**: `reqwest::RequestBuilder::body(String)` does not auto-set `Content-Type: application/x-www-form-urlencoded`; missing it causes `errno: 2` on form-encoded POST endpoints.
- **Percent-encoded nested contexts**: Server-returned form contexts (e.g., `extra=%7B...%7D`) can trigger `errno: 113` if signed raw while the server decodes form parameters before verifying; check whether percent-decoding the context resolves the mismatch.
- **Account mismatch on deep links**: An invoker ticket (`terabox://transfer/?browserid=...&seq=...`) returns `errno: 0` with empty `task_info: ""` if expired, already consumed, or queued under a different browser account.
