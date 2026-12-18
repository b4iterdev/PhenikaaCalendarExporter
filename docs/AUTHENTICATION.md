# Authentication

[Back to the README](../README.md)

The exporter never stores passwords. It uses EduOne session tokens (`access_token` and `refresh_token`) produced by your own authenticated session on `https://student.eduone.edu.vn`. Choose one authentication source.

## Automated browser login (recommended — supports Google Sign-In & email/password)

```bash
python -m pip install -e ".[login]"
playwright install chromium
python phenikaa_exporter.py --start 2026-08-01 --end 2027-01-31 --browser-login --out-dir exports
```

Chromium opens `https://student.eduone.edu.vn/feat/student/trainings/student-calendar` and passively captures `access_token`, `refresh_token`, and `profile_id` after you sign in (whether via Google Sign-In or email/password). Credentials are written to `.auth.json` with `0600` permissions, and `.browser-profile/` retains cookies between runs.

## Direct email & password exchange (CLI)

If your EduOne account uses an email and password (not Google-only):

```bash
python phenikaa_exporter.py --start 2026-08-01 --end 2027-01-31 --email student@phenikaa-uni.edu.vn --save-auth .auth.json --out-dir exports
```

You will be prompted for your password securely (or you can provide `PHENIKAA_EDUONE_PASSWORD` in the environment). The password is sent once to `POST https://eduone.edu.vn/api/v1/auth/login` and is never stored. Passing `--save-auth .auth.json` saves only the returned tokens (`0600`).

## Private authentication JSON

Create `.auth.json` containing your EduOne tokens:

```json
{
  "access_token": "YOUR_EDUONE_ACCESS_TOKEN",
  "refresh_token": "YOUR_EDUONE_REFRESH_TOKEN",
  "profile_id": "OPTIONAL_STUDENT_PROFILE_UUID"
}
```

```bash
chmod 600 .auth.json
python phenikaa_exporter.py --start 2026-08-01 --end 2027-01-31 --auth-json .auth.json --out-dir exports
```

You can inspect `X-Access-Token` and `X-Refresh-Token` from any authenticated request to `https://eduone.edu.vn/api/v1/...` in your browser DevTools Network tab (or `active_access_token` / `active_refresh_token` in `sessionStorage`). Never share either token.

## Server one-shot export & persistent sessions

- **One-shot export (`/`, `POST /export`, `POST /api/v1/export/one-shot`)**: provide either your EduOne email & password (exchanged for temporary tokens and never stored) or `access_token` (with optional `refresh_token`). Returns a ZIP containing JSON, XLSX, and ICS files without storing credentials or starting sync.
- **Retained dashboard session**: sign in via the streamed browser (supports Google Sign-In & email/password) or the direct EduOne email/password form on the session login page. The server encrypts and stores only `access_token` and `refresh_token`, automatically persisting rotated tokens returned by EduOne response headers.

## Security

- `.auth.json` contains live session tokens and is git-ignored; never commit, paste, or screenshot it.
- `.browser-profile/` contains live cookies and should be treated like a password.
- Exports may contain private academic information.

See [Troubleshooting](TROUBLESHOOTING.md) for expired sessions and browser-login problems.
