import 'package:fixnum/fixnum.dart';

import 'gen/agent/v1/review_fleet.pb.dart';

/// The latest instant `DateTime` can hold (275760-09-13), in Unix milliseconds.
/// The server's value is untrusted, so anything past it is treated as unknown
/// rather than thrown on.
const int _maxDateMs = 8640000000000000;

/// A server timestamp in Unix milliseconds, or null when it is unset (0) or out
/// of `DateTime`'s range. Compared as an `Int64` before narrowing, so a huge
/// value never loses precision on the web build.
int? _ms(Int64 v) {
  if (v <= Int64.ZERO || v > Int64(_maxDateMs)) return null;
  return v.toInt();
}

/// `2026-11-20 14:03 UTC`, the draft `.md`'s format (agent-core `utc_time`).
String formatUtcMinute(int ms) {
  final t = DateTime.fromMillisecondsSinceEpoch(ms, isUtc: true);
  String two(int n) => n.toString().padLeft(2, '0');
  return '${t.year.toString().padLeft(4, '0')}-${two(t.month)}-${two(t.day)} '
      '${two(t.hour)}:${two(t.minute)} UTC';
}

/// How long from `fromMs` to `toMs`, rounded to the nearest hour: `<1h`, `7h`,
/// `5d 3h`. Null when `fromMs` is later (clock skew), as in the Rust helper.
String? ageHours(int fromMs, int toMs) {
  if (fromMs > toMs) return null;
  const hour = 3600000;
  final hours = (toMs - fromMs + hour ~/ 2) ~/ hour;
  if (hours == 0) return '<1h';
  if (hours < 24) return '${hours}h';
  return '${hours ~/ 24}d ${hours % 24}h';
}

/// The detail header's times line: when the PR was opened and when it was
/// reviewed, each with its age at `now`. Empty when neither is known (a draft
/// from before the fields existed).
String reviewTimesLine(ReviewSummary r, DateTime now) {
  final nowMs = now.millisecondsSinceEpoch;
  String part(String label, int ms) {
    final age = ageHours(ms, nowMs);
    return '$label ${formatUtcMinute(ms)}${age == null ? '' : ' ($age ago)'}';
  }

  final opened = _ms(r.prCreatedAtMs);
  final reviewed = _ms(r.reviewedAtMs);
  return [
    if (opened != null) part('PR opened', opened),
    if (reviewed != null) part('reviewed', reviewed),
  ].join(' · ');
}

/// The list row's short age, `opened 5d 3h ago`, or null when unknown.
String? openedAgo(ReviewSummary r, DateTime now) {
  final opened = _ms(r.prCreatedAtMs);
  if (opened == null) return null;
  final age = ageHours(opened, now.millisecondsSinceEpoch);
  return age == null ? null : 'opened $age ago';
}
