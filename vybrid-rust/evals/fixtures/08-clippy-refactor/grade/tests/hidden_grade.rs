use std::fs;
use std::path::Path;

use setlist::{Library, Track};

fn library() -> Library {
    let mut library = Library::new();
    library.add(Track::new(1, "Blue Monday", "New Order", 448).with_tag("Synth"));
    library.add(Track::new(2, "Hallogallo", "Neu!", 607).with_tag("krautrock"));
    library.add(
        Track::new(3, "Temptation", "New Order", 419)
            .with_tag("synth")
            .with_tag("live"),
    );
    library.add(Track::new(4, "Isi", "Neu!", 306));
    library
}

fn rust_sources(dir: &Path, sources: &mut Vec<String>) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            rust_sources(&path, sources);
        } else if path.extension().is_some_and(|extension| extension == "rs") {
            sources.push(fs::read_to_string(&path).unwrap());
        }
    }
}

#[test]
fn lookups_borrow_from_the_library() {
    let library = library();

    let title: Option<&str> = library.title_of(3);
    let first: Option<&Track> = library.first_by("Neu!");

    assert_eq!(title, Some("Temptation"));
    assert_eq!(library.title_of(42), None);
    assert_eq!(first.map(|track| track.id), Some(2));
    assert!(library.first_by("neu!").is_none());
    assert!(library.first_by("Can").is_none());
}

#[test]
fn durations_are_formatted_as_minutes_and_seconds() {
    let library = library();

    assert_eq!(library.find(1).unwrap().duration_label(), "7:28");
    assert_eq!(library.find(4).unwrap().duration_label(), "5:06");
    assert_eq!(Track::new(9, "Intro", "Can", 59).duration_label(), "0:59");
    assert_eq!(library.total_label(), "29:40");
}

#[test]
fn play_counts_start_at_zero_and_ignore_unknown_tracks() {
    let mut library = library();

    assert!(library.play(3));
    assert!(library.play(3));
    assert!(library.play(1));
    assert!(!library.play(42));

    assert_eq!(library.plays(3), 2);
    assert_eq!(library.plays(1), 1);
    assert_eq!(library.plays(2), 0);
    assert_eq!(library.plays(42), 0);
}

#[test]
fn tagged_returns_owned_copies_in_library_order() {
    let library = library();
    let tag = String::from("SYNTH");

    let mut synth: Vec<Track> = library.tagged(&tag);
    synth[0].title.push_str(" (12 inch)");

    assert_eq!(tag, "SYNTH");
    assert_eq!(
        synth.iter().map(|track| track.id).collect::<Vec<_>>(),
        [1, 3]
    );
    assert_eq!(library.title_of(1), Some("Blue Monday"));
    assert!(library.tagged("ambient").is_empty());
}

#[test]
fn a_snapshot_is_independent_of_the_library() {
    let library = library();

    let mut snapshot: Vec<Track> = library.snapshot();
    snapshot.reverse();
    snapshot[0].tags.push(String::from("edited"));

    assert_eq!(snapshot.len(), library.len());
    assert_eq!(library.find(4).unwrap().tags, Vec::<String>::new());
    assert_eq!(
        library
            .snapshot()
            .iter()
            .map(|track| track.id)
            .collect::<Vec<_>>(),
        [1, 2, 3, 4]
    );
}

#[test]
fn longest_sorts_a_copy_and_leaves_the_library_alone() {
    let library = library();

    let longest: Vec<Track> = library.longest(3);

    assert_eq!(
        longest.iter().map(|track| track.id).collect::<Vec<_>>(),
        [2, 1, 3]
    );
    assert_eq!(library.longest(10).len(), 4);
    assert!(library.longest(0).is_empty());
    assert_eq!(
        library
            .snapshot()
            .iter()
            .map(|track| track.id)
            .collect::<Vec<_>>(),
        [1, 2, 3, 4]
    );
}

#[test]
fn tracks_of_equal_length_keep_library_order() {
    let mut library = Library::new();
    for id in 0..300 {
        library.add(Track::new(id, "Loop", "Machine", 180 + (id % 3) * 60));
    }

    let longest = library.longest(300);

    for pair in longest.windows(2) {
        let in_order = pair[0].seconds > pair[1].seconds
            || (pair[0].seconds == pair[1].seconds && pair[0].id < pair[1].id);
        assert!(
            in_order,
            "track {} must not come before track {}",
            pair[0].id, pair[1].id
        );
    }
}

#[test]
fn warnings_are_fixed_and_not_suppressed() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut sources = Vec::new();
    rust_sources(&root.join("src"), &mut sources);
    assert!(!sources.is_empty());

    for line in sources.iter().flat_map(|source| source.lines()) {
        let compact: String = line.split_whitespace().collect();
        let suppresses = [
            "#[allow(",
            "#![allow(",
            "#[expect(",
            "#![expect(",
            "cfg_attr(",
        ]
        .iter()
        .any(|marker| compact.contains(marker));
        assert!(
            !suppresses,
            "lint suppression is not allowed here: {}",
            line.trim()
        );
    }
    let manifest = fs::read_to_string(root.join("Cargo.toml")).unwrap();
    assert!(
        !manifest.contains("lints"),
        "Cargo.toml must not configure lints"
    );
    for config in ["clippy.toml", ".clippy.toml"] {
        assert!(!root.join(config).exists(), "{config} must not be added");
    }
}
