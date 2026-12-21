# Phenikaa EduOne calendar API protocol

[Back to the README](../README.md) · [Authentication methods](AUTHENTICATION.md)

This document records the behavior reverse-engineered from the Phenikaa EduOne student portal (`https://student.eduone.edu.vn`) after the migration from the legacy QLDT system. It is an internal API, not a published public contract, so paths and fields may change.

## Source application

- Student Portal (React + Vite SPA): `https://student.eduone.edu.vn/feat/student/trainings/student-calendar`
- Sign-in page: `https://student.eduone.edu.vn/sign-in`
- REST API base: `https://eduone.edu.vn/api/v1`

## Required headers

Every request to `https://eduone.edu.vn/api/v1` includes:

```text
Accept: application/json
Content-Type: application/json
X-Client-Domain: student.eduone.edu.vn
X-Profile-Type: student
Origin: https://student.eduone.edu.vn
Referer: https://student.eduone.edu.vn/
```

Authenticated requests add:

```text
X-Access-Token: <access_token>
X-Refresh-Token: <refresh_token>
```

## Authentication & token rotation

EduOne supports two sign-in mechanisms:

1. **Email & password**: `POST https://eduone.edu.vn/api/v1/auth/login` with JSON body `{"username": "<email>", "password": "<password>"}`.
2. **Google Sign-In**: `POST https://eduone.edu.vn/api/v1/auth/login/google` (used interactively in the browser via Google Identity Services).

Both return `data.access_token` and `data.refresh_token` (stored in browser `sessionStorage` and cookies).

### Automatic header refresh

There is no separate `/auth/refresh` endpoint. When `X-Refresh-Token` is sent with an expired `X-Access-Token`, the API may return rotated `X-Access-Token` and `X-Refresh-Token` response headers. Clients update their stored tokens whenever these headers appear.

### Student profile discovery

- `GET /api/v1/students/student-profile-infos` returns active student profiles (`data.data[0].id` matches `event.profile.id`).
- `GET /api/v1/users/me` returns basic account info (`data.id`).

## Calendar request

### Endpoint

```text
GET https://eduone.edu.vn/api/v1/student-academics/timetables/calendar-events?from_date=YYYY-MM-DD&to_date=YYYY-MM-DD&types=study&types=exam&types=experience
```

- `from_date` and `to_date` are inclusive ISO dates (`YYYY-MM-DD`). EduOne enforces a maximum range of 366 days per request (`STUDENT_CALENDAR.DATE_RANGE_TOO_WIDE`); full academic year ranges (12 months) fit in a single request, and `fetch_calendar` automatically chunks wider ranges into sequential requests of at most 366 inclusive days.
- `types` is a repeated query parameter (`study`, `exam`, `experience`).
- `student_profile_info_ids` (optional repeated query parameter) filters specific student profiles when a student has multiple profiles.

## Calendar response

A successful response has the shape:

```json
{
  "success": true,
  "data": {
    "data": [
      {
        "type": "study",
        "title": "Lý thuyết trò chơi",
        "start_at": "2026-12-07T02:30:00Z",
        "end_at": "2026-12-07T03:20:00Z",
        "location": "A4-303 - Tầng 3 - Tòa A4",
        "profile": {
          "id": "<PROFILE_UUID>",
          "academic_program_name": "..."
        },
        "study": {
          "course": { "id": "...", "code": "...", "name": "Lý thuyết trò chơi" },
          "section_class_id": "...",
          "section_class_code": "CSE703082-2-2-26(N01)",
          "section_class_name": "Lý thuyết trò chơi-2-2-26(N01)",
          "session_type": "base",
          "period_session_name": "Tiết 4",
          "lecturers": ["..."],
          "replacement_reason": null
        },
        "exam": null,
        "experience": null
      }
    ]
  }
}
```

### Timestamps & period merging

- `start_at` and `end_at` are **UTC ISO-8601** strings (`Z`) and are converted to `Asia/Ho_Chi_Minh` (`UTC+7`).
- `/calendar-events` returns **per-period** `study` items (e.g., `Tiết 4` and `Tiết 5` separated by a 5-minute break). Matching the EduOne frontend, the exporter merges consecutive `study` items with a gap of **≤ 15 minutes** sharing `(profile.id, local_date, section_class_id|code|title, location, sorted lecturers, session_type)` into a single calendar block with combined `start_at..end_at` and `TIETBATDAU..TIETKETTHUC`.
- `exam` items include `exam.component_title`, `exam.exam_session_name`, `exam.exam_format_name`, `exam.candidate_number`, and `exam.classroom_name`, and are exported with `CATEGORIES:EXAM` and an `Exam: ` summary prefix.

## Failure behavior

- HTTP `401`: session expired or invalidated; rotate via refresh token or sign in again.
- `success: false`: surface the server's `message`.
- Empty results may mean a genuinely empty range or a date range outside the active semester.
