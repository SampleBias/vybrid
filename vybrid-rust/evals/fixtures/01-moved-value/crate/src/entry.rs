//! One line of the audit trail and its text encoding.

const SEPARATOR: char = '|';

/// A recorded action. `line` is the canonical text the digest is computed over.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub seq: u64,
    pub line: String,
    pub digest: u64,
}

impl Entry {
    /// Who performed the action.
    pub fn actor(&self) -> &str {
        self.field(1)
    }

    /// What was done.
    pub fn action(&self) -> &str {
        self.field(2)
    }

    fn field(&self, index: usize) -> &str {
        self.line.splitn(3, SEPARATOR).nth(index).unwrap_or("")
    }
}

/// Builds the canonical `seq|actor|action` line. The actor may not contain
/// the separator, so it is replaced there; the action is kept verbatim.
pub(crate) fn render(seq: u64, actor: &str, action: &str) -> String {
    let actor = actor.trim().replace(SEPARATOR, "/");
    format!("{seq}{SEPARATOR}{actor}{SEPARATOR}{}", action.trim())
}
