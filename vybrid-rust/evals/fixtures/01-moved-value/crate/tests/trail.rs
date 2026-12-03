use audit_trail::AuditTrail;

#[test]
fn records_entries_in_order() {
    let mut trail = AuditTrail::new();
    assert!(trail.is_empty());

    trail.record("dana", "created invoice 41");
    let head = trail.record("lee", "approved invoice 41");

    assert_eq!(trail.len(), 2);
    assert_eq!(trail.head(), head);
    assert_eq!(trail.entries()[0].actor(), "dana");
    assert_eq!(trail.entries()[1].action(), "approved invoice 41");
}

#[test]
fn an_untouched_trail_verifies() {
    let mut trail = AuditTrail::new();
    trail.record("dana", "created invoice 41");
    trail.record("lee", "approved invoice 41");

    assert_eq!(trail.first_corrupt(), None);
}
