# SPDX-License-Identifier: Apache-2.0
from datetime import datetime, timedelta, timezone
import unittest

from tools.archive_layout import archive_bucket


class ArchiveLayoutTests(unittest.TestCase):
    def test_hourly_dates_take_precedence_at_month_and_year_rollover(self):
        for last_day in (datetime(2028, 2, 29, tzinfo=timezone.utc),
                         datetime(2028, 12, 31, tzinfo=timezone.utc)):
            event = last_day.replace(hour=23, minute=59, second=59, microsecond=999999)
            boundary = last_day + timedelta(days=2)
            with self.subTest(event=event):
                for as_of in (event, boundary - timedelta(microseconds=1)):
                    self.assertEqual(archive_bucket(event, as_of), ("hour", last_day.replace(hour=23)))
                self.assertEqual(archive_bucket(event, boundary), ("month", last_day.replace(day=1)))

    def test_day_partition_clips_historical_buckets_after_hourly_precedence(self):
        as_of = datetime(2028, 3, 16, tzinfo=timezone.utc)
        for day in (datetime(2028, 2, 29, tzinfo=timezone.utc),
                    datetime(2028, 3, 14, tzinfo=timezone.utc)):
            event = day.replace(hour=17, minute=12)
            self.assertEqual(archive_bucket(event, as_of, partition="day"), ("day", day))
        event = as_of - timedelta(minutes=5)
        self.assertEqual(archive_bucket(event, as_of, partition="day"),
                         ("hour", event.replace(minute=0)))
        with self.assertRaises(ValueError):
            archive_bucket(event, as_of, partition="year")

    def test_weeks_start_on_monday_and_stay_in_the_event_month(self):
        as_of = datetime(2028, 3, 16, tzinfo=timezone.utc)
        for day, expected_start in ((1, 1), (5, 1), (6, 6), (12, 6), (13, 13)):
            with self.subTest(day=day):
                self.assertEqual(archive_bucket(as_of.replace(day=day), as_of),
                                 ("week", as_of.replace(day=expected_start)))

    def test_both_dates_are_evaluated_in_utc(self):
        event = datetime(2028, 3, 8, 23, 45, tzinfo=timezone.utc)
        cutoff = datetime(2028, 3, 10, tzinfo=timezone.utc)
        east = timezone(timedelta(hours=3))
        west = timezone(timedelta(hours=-5))
        self.assertEqual(archive_bucket(event.astimezone(east), cutoff.astimezone(west)),
                         ("week", datetime(2028, 3, 6, tzinfo=timezone.utc)))
        for args in ((event.replace(tzinfo=None), cutoff), (event, cutoff.replace(tzinfo=None))):
            with self.assertRaises(ValueError):
                archive_bucket(*args)
