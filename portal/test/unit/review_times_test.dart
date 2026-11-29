import 'package:agent_portal/src/gen/agent/v1/review_fleet.pb.dart';
import 'package:agent_portal/src/review_times.dart';
import 'package:fixnum/fixnum.dart';
import 'package:flutter_test/flutter_test.dart';

/// L0 tests for the review times the Fleet page shows: the UTC format and the
/// rounded age match agent-core `utc_time`, and an untrusted server timestamp
/// (unset, negative, past `DateTime`'s range) shows nothing instead of throwing.
void main() {
  // 2026-11-20T14:03:05Z, the Rust tests' NOV20.
  const nov20 = 1795183385000;
  const hour = 3600000;
  final now = DateTime.fromMillisecondsSinceEpoch(nov20 + 5 * 24 * hour + 3 * hour,
      isUtc: true);

  group('formatUtcMinute', () {
    for (final (name, ms, want) in [
      ('positive_minute_precision', nov20, '2026-11-20 14:03 UTC'),
      ('boundary_epoch', 0, '1970-01-01 00:00 UTC'),
      ('corner_seconds_truncate', nov20 + 54999, '2026-11-20 14:03 UTC'),
      ('corner_leap_day', 1709164800000, '2024-02-29 00:00 UTC'),
    ]) {
      test(name, () => expect(formatUtcMinute(ms), want));
    }
  });

  group('ageHours', () {
    for (final (name, from, to, want) in [
      ('positive_hours', nov20, nov20 + 7 * hour, '7h'),
      ('positive_days_and_hours', nov20, nov20 + 123 * hour, '5d 3h'),
      ('boundary_under_half_an_hour', nov20, nov20 + hour ~/ 2 - 1, '<1h'),
      ('boundary_half_an_hour_rounds_up', nov20, nov20 + hour ~/ 2, '1h'),
      ('boundary_one_day', nov20, nov20 + 24 * hour, '1d 0h'),
      ('corner_same_instant', nov20, nov20, '<1h'),
      ('negative_from_after_to', nov20 + hour, nov20, null),
    ]) {
      test(name, () => expect(ageHours(from, to), want));
    }
  });

  group('reviewTimesLine', () {
    ReviewSummary s(int opened, int reviewed) => ReviewSummary(
        prCreatedAtMs: Int64(opened), reviewedAtMs: Int64(reviewed));

    for (final (name, summary, want) in [
      (
        'positive_both_times',
        s(nov20, nov20 + 2 * hour),
        'PR opened 2026-11-20 14:03 UTC (5d 3h ago) · '
            'reviewed 2026-11-20 16:03 UTC (5d 1h ago)',
      ),
      (
        'negative_neither_known',
        ReviewSummary(),
        '',
      ),
      (
        'corner_only_reviewed',
        s(0, nov20),
        'reviewed 2026-11-20 14:03 UTC (5d 3h ago)',
      ),
      (
        'corner_future_time_has_no_age',
        s(now.millisecondsSinceEpoch + hour, 0),
        'PR opened 2026-11-25 18:03 UTC',
      ),
    ]) {
      test(name, () => expect(reviewTimesLine(summary, now), want));
    }

    for (final (name, bad) in [
      ('adversarial_max_uint64', Int64.MAX_VALUE),
      ('adversarial_negative', Int64(-1)),
      ('adversarial_one_past_datetime_range', Int64(8640000000000001)),
    ]) {
      test(name, () {
        final r = ReviewSummary(prCreatedAtMs: bad, reviewedAtMs: bad);
        expect(reviewTimesLine(r, now), '');
        expect(openedAgo(r, now), isNull);
      });
    }
  });

  group('openedAgo', () {
    test('positive_age', () {
      expect(openedAgo(ReviewSummary(prCreatedAtMs: Int64(nov20)), now),
          'opened 5d 3h ago');
    });
    test('negative_unset', () {
      expect(openedAgo(ReviewSummary(), now), isNull);
    });
  });
}
