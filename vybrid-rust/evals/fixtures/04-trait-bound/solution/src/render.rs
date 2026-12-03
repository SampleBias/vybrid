use std::fmt::Display;

use crate::column::{Align, Column};

/// Pads `text` with spaces to `width` characters.
pub(crate) fn pad(text: &str, width: usize, align: Align) -> String {
    let fill = " ".repeat(width.saturating_sub(text.chars().count()));
    match align {
        Align::Left => format!("{text}{fill}"),
        Align::Right => format!("{fill}{text}"),
    }
}

/// Formats one value as a padded cell.
pub(crate) fn cell<T: Display>(value: &T, width: usize, align: Align) -> String {
    pad(&value.to_string(), width, align)
}

/// Renders two columns next to each other, separated by ` | `.
/// The shorter column is padded with blank cells.
pub fn side_by_side<A: Display, B: Display>(left: &Column<A>, right: &Column<B>) -> String {
    let (left_lines, right_lines) = (left.render(), right.render());
    let (left_width, right_width) = (left.width(), right.width());
    let mut output = String::new();
    for index in 0..left_lines.len().max(right_lines.len()) {
        let left_cell = left_lines.get(index).map_or("", String::as_str);
        let right_cell = right_lines.get(index).map_or("", String::as_str);
        let line = format!(
            "{} | {}",
            pad(left_cell, left_width, Align::Left),
            pad(right_cell, right_width, Align::Left)
        );
        output.push_str(line.trim_end());
        output.push('\n');
    }
    output
}
