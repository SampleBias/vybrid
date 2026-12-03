use std::fmt::Display;

use crate::render::{cell, pad};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Align {
    Left,
    Right,
}

/// A titled column of values. It is a plain container: values of any type
/// can be collected, and only rendering needs to turn them into text.
#[derive(Debug, Clone)]
pub struct Column<T> {
    title: String,
    align: Align,
    values: Vec<T>,
}

impl<T> Column<T> {
    pub fn new(title: &str, align: Align) -> Self {
        Self {
            title: title.to_string(),
            align,
            values: Vec::new(),
        }
    }

    pub fn push(&mut self, value: T) {
        self.values.push(value);
    }

    pub fn title(&self) -> &str {
        &self.title
    }

    pub fn values(&self) -> &[T] {
        &self.values
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }
}

/// Rendering is the only part that needs the values as text, so the
/// `Display` bound lives here and not on the container itself.
impl<T: Display> Column<T> {
    /// Characters needed to show the title and every value.
    pub fn width(&self) -> usize {
        self.values
            .iter()
            .map(|value| value.to_string().chars().count())
            .fold(self.title.chars().count(), usize::max)
    }

    /// The title, a rule, and one padded line per value.
    pub fn render(&self) -> Vec<String> {
        let width = self.width();
        let mut lines = vec![pad(&self.title, width, self.align), "-".repeat(width)];
        lines.extend(
            self.values
                .iter()
                .map(|value| cell(value, width, self.align)),
        );
        lines
    }
}
