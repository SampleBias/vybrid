use text_table::{side_by_side, Align, Column};

#[test]
fn renders_right_aligned_numbers() {
    let mut column = Column::new("count", Align::Right);
    column.push(7);
    column.push(1250);

    assert_eq!(column.width(), 5);
    assert_eq!(column.render(), ["count", "-----", "    7", " 1250"]);
}

#[test]
fn renders_two_columns_side_by_side() {
    let mut names = Column::new("name", Align::Left);
    names.push("api");
    names.push("worker");
    let mut counts = Column::new("n", Align::Right);
    counts.push(3);
    counts.push(12);

    assert_eq!(
        side_by_side(&names, &counts),
        "name   |  n\n------ | --\napi    |  3\nworker | 12\n"
    );
}
