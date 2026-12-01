/// Most characters a one-line review may hold (`agent_core::MAX_EDIT_ONE_LINE_CHARS`).
const maxOneLineChars = 280;

/// What Approve posts for a review draft (review-graph 2c): the full review, the
/// condensed bullets, the one line, or the bullets with the full review collapsed
/// under them. The wire spellings are the agent's `PostVersion`.
enum PostChoice {
  full('full', 'Full review'),
  condensed('condensed', 'Concise'),
  oneLine('one_line', 'One line'),
  both('both', 'Concise + full');

  const PostChoice(this.wire, this.label);

  /// The roster's and `ApproveRequest.post`'s spelling.
  final String wire;

  /// What the operator sees.
  final String label;

  /// The choice a roster row's `post` names. Empty is the agent's default (full);
  /// an unknown value — which the agent refuses to store — also reads as full.
  static PostChoice fromWire(String s) =>
      PostChoice.values.where((c) => c.wire == s).firstOrNull ?? PostChoice.full;

  /// Whether a wire value is one the agent accepts on a roster row.
  static bool validWire(String s) =>
      s.isEmpty || PostChoice.values.any((c) => c.wire == s);
}

/// Whether [choice] has something of its own to post for a draft. The agent falls
/// back when it hasn't (one line → concise → full), so this only decides what the
/// Approve dialog offers.
bool postChoiceAvailable(
  PostChoice choice, {
  required bool hasCondensed,
  required String oneLine,
}) =>
    switch (choice) {
      PostChoice.full => true,
      PostChoice.condensed || PostChoice.both => hasCondensed,
      PostChoice.oneLine => oneLine.trim().isNotEmpty,
    };

/// The choice the Approve dialog starts on: the row's, when the draft has it,
/// else the full review.
PostChoice initialPostChoice(
  String rowPost, {
  required bool hasCondensed,
  required String oneLine,
}) {
  final row = PostChoice.fromWire(rowPost);
  return postChoiceAvailable(row, hasCondensed: hasCondensed, oneLine: oneLine)
      ? row
      : PostChoice.full;
}
