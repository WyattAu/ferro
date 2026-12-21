# Ferro mobile — session continuation notes (Nov 6-7)

## Completed this arc

1. **Video share + Range on production** — 206 video/mp4 verified through Cloudflare.
2. **Mobile web UI** (Samsung, CDP-verified): basic-auth login, listing, 18MB upload, video playback + seek.
3. **Android app (vivo, CDP-verified):** fresh APK (current trunk dist + SPA fallback + Cache-Control + login fixes); login flow, listing with 4463.mp4, in-app video playback + seek at 16.5s.
4. **AssetServer fixes:** accept-encoding strip (binary-garbage JSON responses), SPA fallback (deep links 404), Cache-Control no-store on proxied responses, configurable backend URL (SharedPreferences server_url).
5. **30 cargo-deny advisories → 0**; wasmtime 48; config-leak CI fix; rclone_e2e 120s.

## Key mechanisms (do not regress)

- AssetServer proxy strips accept-encoding from forwarded requests (else compressed bodies parsed as text = binary garbage).
- /api responses carry Cache-Control: no-store (stale cached /api/config flipped the login page to the wrong auth mode).
- Web UI basic-login verifies against an authenticated endpoint before storing creds; /api/auth/info is public and useless as a probe.
- Cedar middleware: OPTIONS bypasses policy (WebDAV discovery); /api/config through the app proxy is same-origin (AssetServer) so the OIDC/auth layer never gates it.

## Environment (dev server on box:8199)

- systemd-run units survive harness restarts; setsid nohup mostly survives.
- After any relaunch: rotate the admin password (env reset → default-password gate 403s everything).
- CORS origins must include http://127.0.0.1:8888 (app WebView origin).
- adb reverse rules are per-device and per-session: re-add `adb -s <dev> reverse tcp:8080 tcp:8199` after replug.

## The mobile auth flow (in-app)

- Login page variant: auth_mode from /api/config — 'basic' → form, else OIDC redirect.
- Stored creds: SharedPreferences (ferro_mobile? no — the WebView localStorage ferro_basic_auth), verified via /api/v1/files probe; network failure keeps creds (no logout on outage).
- Backend URL: SharedPreferences server_url (default http://127.0.0.1:8080 for adb reverse).
