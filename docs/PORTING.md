# Python to Rust port map

Source of truth: `server/*.py` at git `88c6b7b` (last Python server, before `b6c24f5`).
Rust crate: `crates/phenikaa-server`. Production auth is `PHENIKAA_SERVER_AUTH=google`.

## Already in Rust

- Calendar fetch, ICS, XLSX: `phenikaa-core`
- SQLite schema: users, sessions, google_user_grants, sync_runs, google_connections, google_event_links, api_tokens
- Partial DB: get/create user, one session per owner, credentials, due sessions, sync runs, google connection, event links
- Google calendar sync worker and `exchange_code` into `google_connections`
- API: `/api/v1/health`, sessions list/create/get, sync trigger, sync runs, `/google/auth_url`, `/google/callback`
- Pages: `/`, `/about`, `/privacy`, `/terms`, `/healthz`, `/static/styles.css`

## Slice 1 — signed cookie, Google login, dashboard (this change)

Python: `SignedSessions` in `server/oidc.py`, `GoogleLoginService.login` in `server/google_login.py`, `_dashboard` in `server/web.py`.

- HMAC-SHA256 cookie `phenikaa_session`, same payload shape as Python (`exp` + claims)
- `GET /auth/login` starts Google OIDC + PKCE, cookie `phenikaa_google_oauth`
- `GET /auth/google/callback` verifies the Google id_token (RS256, nonce, iss, aud), stores the user grant, sets the app cookie, redirects to `/dashboard`
- `POST /auth/logout` clears the cookie
- `GET /dashboard` lists the user's Phenikaa session and Google connection state
- `POST /sessions` creates the one Phenikaa session (credentials pasted; Playwright stream is slice 3)
- `POST /sessions/{id}/sync` queues a sync
- `GET /auth/google/authorize` starts calendar OAuth for that session
- Home page links to sign in / dashboard

Not in this slice: OIDC mode, one-shot HTML export, developers/token UI, settings, account delete, pause/resume, language switch, MJPEG login, legacy primary-calendar cleanup scope.

## Slice 2 — API parity (done)

Python `server/api_v1.py` routes now in Rust:

- bearer auth, `GET /api/v1/me`
- token create (session cookie + `X-CSRF-Token`) / list / revoke. Secret shown once, SHA-256 stored
- `PATCH` / `DELETE /api/v1/sessions/{id}`
- `POST /api/v1/export/one-shot` returns JSON events + ICS. Not a ZIP
- `GET /api/v1/status`, `GET /api/v1/openapi.json`

Still missing from this slice: per-token rate limit, session events filter, exports list, the old OpenAPI document body.

## Slice 3 — Phenikaa login capture (this change)

The old MJPEG stream (`server/login_broker.py`, CDP screencast, mouse and keyboard into Playwright) is not restored. That needs a browser inside the request and a long-lived multipart response.

This slice restores `phenikaa_login.py` with `--profile`, `--out`, `--timeout`, `--headless`. The dashboard button `POST /sessions/portal-login` creates the session and runs that script, then stores `userId` and `tokenJWT`. The script opens a real browser window. The cluster image has the script and no Playwright, so the button fails there until Chromium is installed on that host. Paste-the-token still works.

## Slice 4 — account and settings UI (this change)

Signed-in pages:

- `GET /settings` — session, pause or resume Google sync, disconnect the stored calendar connection, delete account
- `POST /account/google/pause` and `/resume` — sets `google_user_grants.sync_enabled`. Does not call Google. Resume queues a sync when the session is active
- `POST /sessions/{id}/google/disconnect` — deletes the local `google_connections` row. Does not revoke the Google token
- `POST /account/delete` — requires the field `confirmation=DELETE`. Deletes the user, session, and local Google connection. Leaves the Google calendar in the user's account. The old hide/delete calendar choices are not ported
- `GET /developers` — lists API tokens and revokes one. Creating a token is still `POST /api/v1/tokens` with the session cookie and `X-CSRF-Token`

Not in this slice: `/language`, the old bilingual copy, and removing or hiding the Google calendar itself.

## Slice 5 — language switch, quick export form, range edit, token form (this change)

- `GET /language?lang=vi|en&return=...` — sets `phenikaa_lang` cookie and redirects 303. All public and signed-in pages honor it.
- `/` now includes the Quick export form (`POST /export`) for `user_id`, `token_jwt`, date range, and format (`.ics`, `.xlsx`, `.json`) without storing credentials.
- `/settings` adds `POST /sessions/{id}/range` to edit label, `range_start`, `range_end`, and `sync_interval_hours`.
- `/developers` adds `POST /developers/tokens` form to mint a token and display the one-time `phk_...` secret in the browser.

Still unported: OIDC mode (non-Google login), saved-HTML file upload in `/export`, ZIP bundle response, per-token rate limit, full OpenAPI spec, Google Calendar hide/delete/revoke on account deletion, and live MJPEG Playwright stream.

## Slice 6 — HTML upload + ZIP bundle, session events/exports API, rate limiting (this change)

- `POST /export` now accepts `multipart/form-data` with optional `html_file` upload (parsed via `phenikaa_core::crypto::parse_bootstrap_html`) and `format=zip` bundling `.ics`, `.xlsx`, `.json` into `phenikaa-calendar.zip`.
- `GET /api/v1/sessions/{id}/events` (`events:read`, optional `start`, `end`, `kind=class|exam`), `GET /api/v1/sessions/{id}/exports` (`sessions:read`), and `GET /api/v1/sessions/{id}/exports/{filename}` (`sessions:read`, generates `.xlsx` on demand).
- Per-token sliding-window rate limiter (`RateLimiter`, 60 req/min) returning `429 Too Many Requests` with `Retry-After`.

Still unported: OIDC mode (non-Google login), Google Calendar hide/delete/revoke on account deletion, and live MJPEG Playwright stream.

## Slice 7 — Google Calendar revoke/hide/delete & OIDC login mode (this change)

- `POST /sessions/{id}/google/disconnect` now revokes the Google token at `oauth2.googleapis.com/revoke` before deleting `google_connections`.
- `POST /account/delete` now supports `calendar_action` (`keep` | `hide` | `delete`) to hide or delete the app-created Google calendar via Google Calendar API, revokes the user's Google grant token, and deletes session export/profile directories. `/settings` shows the `calendar_action` selector.
- `PHENIKAA_SERVER_AUTH=oidc` mode: `GET /auth/login` fetches OIDC discovery (`/.well-known/openid-configuration`) and redirects with PKCE; `GET /auth/callback` verifies RS256 `id_token` via JWKS, creates/loads user, and sets `phenikaa_session` (`auth_mode: "oidc"`).

Still unported: live MJPEG Playwright stream (`server/login_broker.py`), which requires Chromium/Playwright inside the container.

## Slice 8 — live MJPEG portal login stream (this change)

- `phenikaa_login.py --stream-stdio` runs headless Playwright + CDP `Page.startScreencast`, emitting JSON-line JPEG frames to stdout and reading sanitized UI events (`click`, `char`, `special`, `insert`) from stdin.
- `crates/phenikaa-server/src/portal_login.rs` adds `LoginBroker`, `LoginAttempt`, and `validate_event`.
- `ui.rs` adds `GET /sessions/{id}/login` (streamed sign-in console), `GET /sessions/{id}/stream` (`multipart/x-mixed-replace; boundary=frame`), `POST /sessions/{id}/event`, and `GET /sessions/{id}/status.json`.

Note: `portal_login.rs` now uses a pure-Rust CDP client (`tokio-tungstenite`) driving Chromium directly (`--headless=new --remote-debugging-port=0`), and `Dockerfile` installs `chromium` + `fonts-liberation` with zero Python runtime dependencies.

## Out of this map

Web3 token gate, Celo credits. Different repo.
