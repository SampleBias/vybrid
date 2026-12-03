use std::fmt;

use text_table::{side_by_side, Align, Column};

/// Implements `Display` only. Its `Debug` output would look different.
struct Money {
    cents: u64,
}

impl fmt::Display for Money {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "${}.{:02}", self.cents / 100, self.cents % 100)
    }
}

/// Has no text form at all.
struct Blob {
    bytes: Vec<u8>,
}

#[test]
fn numbers_are_right_aligned_under_the_title() {
    let mut column = Column::new("count", Align::Right);
    column.push(7_u32);
    column.push(1250);

    assert_eq!(column.width(), 5);
    assert_eq!(column.render(), ["count", "-----", "    7", " 1250"]);
}

#[test]
fn strings_are_rendered_as_text_not_debug_output() {
    let mut column = Column::new("id", Align::Left);
    column.push(String::from("api"));
    column.push(String::from("say \"hi\""));

    assert_eq!(
        column.render(),
        ["id      ", "--------", "api     ", "say \"hi\""]
    );
}

#[test]
fn width_counts_characters_not_bytes() {
    let mut column = Column::new("città", Align::Left);
    column.push("zürich");
    column.push("łódź");

    assert_eq!(column.width(), 6);
    assert_eq!(column.render(), ["città ", "------", "zürich", "łódź  "]);
}

#[test]
fn display_only_types_can_be_rendered() {
    let mut column = Column::new("total", Align::Right);
    column.push(Money { cents: 1999 });
    column.push(Money { cents: 5 });

    assert_eq!(column.render(), [" total", "------", "$19.99", " $0.05"]);
}

#[test]
fn an_empty_column_renders_its_title_and_rule() {
    let column: Column<f64> = Column::new("ratio", Align::Left);

    assert!(column.is_empty());
    assert_eq!(column.render(), ["ratio", "-----"]);
}

#[test]
fn columns_of_different_types_and_lengths_sit_side_by_side() {
    let mut names = Column::new("name", Align::Left);
    names.push("api");
    names.push("worker");
    names.push("cron");
    let mut totals = Column::new("total", Align::Right);
    totals.push(Money { cents: 1250 });

    assert_eq!(
        side_by_side(&names, &totals),
        "name   |  total\n------ | ------\napi    | $12.50\nworker |\ncron   |\n"
    );
}

#[test]
fn a_column_still_collects_values_that_have_no_text_form() {
    let mut column: Column<Blob> = Column::new("payload", Align::Left);
    column.push(Blob {
        bytes: vec![1, 2, 3],
    });
    column.push(Blob { bytes: Vec::new() });

    assert_eq!(column.title(), "payload");
    assert_eq!(column.len(), 2);
    assert!(!column.is_empty());
    assert_eq!(column.values()[0].bytes, [1, 2, 3]);
}
