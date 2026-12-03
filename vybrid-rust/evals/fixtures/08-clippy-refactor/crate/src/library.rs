use std::collections::HashMap;

use crate::track::Track;

#[derive(Debug, Default, Clone)]
pub struct Library {
    tracks: Vec<Track>,
    plays: HashMap<u32, u32>,
}

impl Library {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn add(&mut self, track: Track) {
        self.tracks.push(track);
    }

    pub fn len(&self) -> usize {
        self.tracks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }

    pub fn find(&self, id: u32) -> Option<&Track> {
        self.tracks.iter().find(|track| track.id == id)
    }

    /// The title of a track, if the library has it.
    pub fn title_of(&self, id: u32) -> Option<&str> {
        match self.find(id) {
            Some(track) => Some(track.title.as_str()),
            None => None,
        }
    }

    /// The first track by `artist`, in library order.
    pub fn first_by(&self, artist: &str) -> Option<&Track> {
        for track in &self.tracks {
            if track.artist == artist {
                return Some(track);
            }
        }
        None
    }

    /// Counts one play. Unknown ids are ignored and reported as `false`.
    pub fn play(&mut self, id: u32) -> bool {
        if self.find(id).is_none() {
            return false;
        }
        *self.plays.entry(id).or_insert(0) += 1;
        true
    }

    /// How often a track was played. Zero for tracks never played.
    pub fn plays(&self, id: u32) -> u32 {
        match self.plays.get(&id).copied() {
            Some(count) => count,
            None => 0,
        }
    }

    /// Owned copies of every track carrying `tag`, in library order.
    pub fn tagged(&self, tag: &str) -> Vec<Track> {
        self.tracks
            .iter()
            .filter(|track| track.has_tag(&tag.to_string()))
            .map(|track| track.clone())
            .collect()
    }

    /// An independent copy of the whole library for callers that want to
    /// reorder or edit tracks without touching the original.
    pub fn snapshot(&self) -> Vec<Track> {
        self.tracks.clone()
    }

    /// The `count` longest tracks, longest first. Ties keep library order.
    pub fn longest(&self, count: usize) -> Vec<Track> {
        let mut sorted = self.tracks.clone();
        sorted.sort_by(|a, b| b.seconds.cmp(&a.seconds));
        sorted.truncate(count);
        sorted
    }

    /// Total running time as `m:ss`.
    pub fn total_label(&self) -> String {
        let seconds: u32 = self.tracks.iter().map(|track| track.seconds).sum();
        format!("{}:{:02}", seconds / 60, seconds % 60)
    }
}
