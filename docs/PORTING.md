# Python to Rust port status (EduOne)

The Python server and CLI have been fully ported to the pure-Rust workspace (`crates/phenikaa-core`, `crates/phenikaa-cli`, `crates/phenikaa-server`) targeting the Phenikaa EduOne portal (`student.eduone.edu.vn`).

## Modules in `crates/phenikaa-server`

- `auth.rs` & `session.rs`: HMAC-SHA256 signed cookies (`phenikaa_session`), Google OIDC + PKCE login (`/auth/login`, `/auth/google/callback`), generic OIDC + PKCE login (`/auth/callback`), logout (`/auth/logout`), and Google Calendar OAuth start (`/auth/google/authorize`).
- `web.rs` & `pages.rs`: Bilingual (VI/EN) server-rendered UI (`/`, `/dashboard`, `/developers`, `/settings`, `/status`, `/about`, `/privacy`, `/terms`, `/language`, `/healthz`, `/export/download`, `/exports/{session_id}/{filename}`).
- `login_broker.rs`: Pure-Rust CDP client driving headless Chromium for live MJPEG EduOne portal sign-in (`/sessions/{id}/login`, `/stream`, `/event`, `/status`).
- `api_v1.rs`: Authenticated REST API (`/api/v1/health`, `/status`, `/openapi.json`, `/me`, `/tokens`, `/tokens/{id}`, `/tokens/{id}/revoke`, `/sessions`, `/sessions/{id}`, `/sessions/{id}/credentials`, `/sessions/{id}/events`, `/sessions/{id}/exports`, `/sessions/{id}/exports/{filename}`, `/sessions/{id}/sync`, `/sessions/{id}/sync_runs`, `/export/one-shot`, `/google/*`).
- `sync.rs`, `google.rs`, `rate_limit.rs`, `db.rs`: Serialized FIFO sync queue with backoff/cooldown, Google Calendar sync, per-IP one-shot rate limiting, and SQLite persistence.
