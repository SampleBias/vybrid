#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Track {
    pub id: u32,
    pub title: String,
    pub artist: String,
    pub seconds: u32,
    pub tags: Vec<String>,
}

impl Track {
    pub fn new(id: u32, title: &str, artist: &str, seconds: u32) -> Self {
        Self {
            id,
            title: title.to_string(),
            artist: artist.to_string(),
            seconds,
            tags: Vec::new(),
        }
    }

    /// Adds a tag, builder style.
    pub fn with_tag(mut self, tag: &str) -> Self {
        self.tags.push(tag.to_string());
        self
    }

    /// Tags are matched without regard to ASCII case.
    pub fn has_tag(&self, tag: &str) -> bool {
        self.tags.iter().any(|own| own.eq_ignore_ascii_case(tag))
    }

    /// The length as `m:ss`.
    pub fn duration_label(&self) -> String {
        let seconds = self.seconds.clone();
        format!("{}:{:02}", seconds / 60, seconds % 60)
    }
}
