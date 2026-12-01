import 'package:agent_portal/src/post_choice.dart';
import 'package:flutter_test/flutter_test.dart';

/// The Approve "what to post" choice (review-graph 2c): the wire spellings, what a
/// draft can offer, and where the dialog starts.
void main() {
  group('PostChoice.fromWire / validWire', () {
    for (final (name, wire, want, valid) in [
      ('positive_full', 'full', PostChoice.full, true),
      ('positive_condensed', 'condensed', PostChoice.condensed, true),
      ('positive_one_line', 'one_line', PostChoice.oneLine, true),
      ('positive_both', 'both', PostChoice.both, true),
      ('corner_empty_is_full', '', PostChoice.full, true),
      ('negative_wrong_case', 'Both', PostChoice.full, false),
      ('adversarial_unknown', 'everything', PostChoice.full, false),
      ('adversarial_padded', ' both', PostChoice.full, false),
    ]) {
      test(name, () {
        expect(PostChoice.fromWire(wire), want);
        expect(PostChoice.validWire(wire), valid);
      });
    }
  });

  group('postChoiceAvailable', () {
    for (final (name, choice, hasCondensed, oneLine, want) in [
      ('positive_full_always', PostChoice.full, false, '', true),
      ('positive_condensed_present', PostChoice.condensed, true, '', true),
      ('negative_condensed_missing', PostChoice.condensed, false, 'x', false),
      ('negative_both_needs_condensed', PostChoice.both, false, 'x', false),
      ('positive_one_line_present', PostChoice.oneLine, false, 'LGTM.', true),
      ('corner_blank_one_line_is_none', PostChoice.oneLine, true, '  ', false),
    ]) {
      test(name, () {
        expect(
            postChoiceAvailable(choice,
                hasCondensed: hasCondensed, oneLine: oneLine),
            want);
      });
    }
  });

  group('initialPostChoice', () {
    for (final (name, row, hasCondensed, oneLine, want) in [
      ('positive_row_choice_kept', 'condensed', true, '', PostChoice.condensed),
      ('positive_unset_row_is_full', '', true, 'x', PostChoice.full),
      ('negative_missing_version_falls_to_full', 'one_line', true, '', PostChoice.full),
      ('negative_both_without_condensed_is_full', 'both', false, 'x', PostChoice.full),
      ('adversarial_unknown_row_value_is_full', 'everything', true, 'x', PostChoice.full),
    ]) {
      test(name, () {
        expect(
            initialPostChoice(row, hasCondensed: hasCondensed, oneLine: oneLine),
            want);
      });
    }
  });
}
