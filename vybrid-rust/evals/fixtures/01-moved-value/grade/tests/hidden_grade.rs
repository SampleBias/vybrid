use audit_trail::{AuditTrail, Entry};

fn sample() -> AuditTrail {
    let mut trail = AuditTrail::new();
    trail.record("dana", "created invoice 41");
    trail.record("lee", "approved invoice 41");
    trail.record("dana", "paid invoice 41");
    trail
}

#[test]
fn record_borrows_its_arguments() {
    let actor = String::from("dana");
    let action = String::from("rotated signing key");
    let mut trail = AuditTrail::new();

    let first: u64 = trail.record(&actor, &action);
    let second: u64 = trail.record(&actor, "logged out");

    assert_eq!(actor, "dana");
    assert_eq!(action, "rotated signing key");
    assert_ne!(first, second);
    assert_eq!(trail.head(), second);
}

#[test]
fn entries_keep_the_canonical_line() {
    let trail = sample();
    let lines: Vec<&str> = trail
        .entries()
        .iter()
        .map(|entry| entry.line.as_str())
        .collect();

    assert_eq!(
        lines,
        [
            "1|dana|created invoice 41",
            "2|lee|approved invoice 41",
            "3|dana|paid invoice 41"
        ]
    );
    assert_eq!(trail.entries()[1].actor(), "lee");
    assert_eq!(trail.entries()[2].action(), "paid invoice 41");
}

#[test]
fn separator_in_the_actor_is_replaced_and_kept_in_the_action() {
    let mut trail = AuditTrail::new();
    trail.record(" ops|oncall ", " set mode a|b ");

    let entry = &trail.entries()[0];
    assert_eq!(entry.line, "1|ops/oncall|set mode a|b");
    assert_eq!(entry.actor(), "ops/oncall");
    assert_eq!(entry.action(), "set mode a|b");
}

#[test]
fn stored_digests_are_unchanged() {
    let trail = sample();
    let digests: Vec<u64> = trail.entries().iter().map(|entry| entry.digest).collect();

    assert_eq!(digests, EXPECTED_DIGESTS);
    assert_eq!(trail.head(), EXPECTED_DIGESTS[2]);
}

#[test]
fn each_digest_depends_on_the_history_before_it() {
    let mut left = AuditTrail::new();
    left.record("dana", "opened vault");
    let left_head = left.record("dana", "closed vault");

    let mut right = AuditTrail::new();
    right.record("lee", "opened vault");
    let right_head = right.record("dana", "closed vault");

    assert_ne!(left_head, right_head);
}

#[test]
fn a_reloaded_trail_verifies_and_continues_the_chain() {
    let original = sample();
    let mut reloaded = AuditTrail::from_entries(original.entries().to_vec());

    assert_eq!(reloaded.first_corrupt(), None);
    assert_eq!(reloaded.head(), original.head());

    reloaded.record("lee", "archived invoice 41");
    assert_eq!(reloaded.len(), 4);
    assert_eq!(reloaded.entries()[3].seq, 4);
    assert_eq!(reloaded.first_corrupt(), None);
}

#[test]
fn an_edited_line_is_reported_at_its_own_sequence_number() {
    let mut entries: Vec<Entry> = sample().entries().to_vec();
    entries[1].line = String::from("2|lee|approved invoice 99");

    assert_eq!(AuditTrail::from_entries(entries).first_corrupt(), Some(2));
}

#[test]
fn a_removed_entry_breaks_the_chain_after_it() {
    let mut entries: Vec<Entry> = sample().entries().to_vec();
    entries.remove(0);

    assert_eq!(AuditTrail::from_entries(entries).first_corrupt(), Some(2));
}

/// FNV-1a over the previous digest (little endian) followed by the line.
const EXPECTED_DIGESTS: [u64; 3] = [
    2_154_698_856_066_559_544,
    6_466_455_079_104_334_788,
    17_992_685_892_366_888_341,
];
