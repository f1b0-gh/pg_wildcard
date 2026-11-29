# SPDX-License-Identifier: Apache-2.0
"""Event-time file grouping for a month-partitioned Iceberg archive."""
from datetime import datetime, timedelta, timezone


def archive_bucket(event_time: datetime, as_of: datetime) -> tuple[str, datetime]:
    """Return the tier and UTC bucket start for an admitted event and a fixed run time."""
    if event_time.utcoffset() is None or as_of.utcoffset() is None:
        raise ValueError("event_time and as_of must have explicit time zones")
    hour = event_time.astimezone(timezone.utc).replace(minute=0, second=0, microsecond=0)
    day = hour.replace(hour=0)
    today = as_of.astimezone(timezone.utc).date()
    if (today - day.date()).days <= 1:
        return "hour", hour
    month = day.replace(day=1)
    if month.date() < today.replace(day=1):
        return "month", month
    monday = day - timedelta(days=day.weekday())
    return "week", max(monday, month)
