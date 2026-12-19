# Security and Privacy


## Content Security Policy

Gloss's webview is configured with a restrictive CSP in
`src-tauri/tauri.conf.json` (`app.security.csp`):

```
default-src 'self'; connect-src 'self' http://localhost:* http://127.0.0.1:*
https://api.openai.com https://api.anthropic.com; img-src 'self' asset:
http://asset.localhost data: blob:; style-src 'self' 'unsafe-inline';
script-src 'self'; font-src 'self'; object-src 'none'; base-uri 'none';
frame-ancestors 'none'
```

The webview's `connect-src` permits the app origin, loopback HTTP, and
the named OpenAI and Anthropic API origins. Scripts and fonts are
restricted to the app origin, and `object-src 'none'` blocks objects.
This CSP does not govern requests made by the native Rust backend.

## Tauri capability permissions (least-privilege)

Gloss's main window capability (`src-tauri/capabilities/default.json`)
grants exactly four permissions, nothing broader:

- `core:event:allow-listen` / `core:event:allow-unlisten` — the frontend
  listens for backend-emitted events (chat streaming, ingestion status).
- `dialog:allow-open` / `dialog:allow-save` — the native file picker, used
  for importing sources and exporting notebook archives/Studio outputs.

The capability uses least-privilege permissions rather than broader
plugin defaults. App-specific Tauri commands, such as import and export,
are separate from these plugin permissions.

## Chat output rendering

Model responses are rendered through `react-markdown`
(`src/components/chat/ChatPanel.tsx`). The chat panel does not use `dangerouslySetInnerHTML`
to render model output.

## Data locality

Gloss stores notebook data and chat history in local SQLite databases.
Provider-backed features can send prompts, source excerpts, or text to
embed to their configured endpoints. Importing from a URL also makes a
network request. A loopback provider URL can forward to another machine
if it is backed by a tunnel or proxy.

## Verification

Re-derive the claims above directly from source rather than trusting this
document in isolation:

```bash
# CSP
python3 -c "import json; print(json.load(open('src-tauri/tauri.conf.json'))['app']['security']['csp'])"
# Capability permissions
cat src-tauri/capabilities/default.json
# Chat rendering safety
grep -n "dangerouslySetInnerHTML\|innerHTML\|ReactMarkdown" src/components/chat/ChatPanel.tsx
```

Run `python3 scripts/audit_tauri_security.py .` from the repository root
for static checks of CSP directives, capability grants, and chat rendering.
