"""Fixed civil time used for project calendars and human-readable timestamps."""

from datetime import timedelta, timezone

PROJECT_TIMEZONE = timezone(timedelta(hours=8))
