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
    library
}

#[test]
fn looks_up_tracks() {
    let library = library();

    assert_eq!(library.len(), 3);
    assert_eq!(library.title_of(2), Some("Hallogallo"));
    assert_eq!(library.title_of(9), None);
    assert_eq!(library.first_by("New Order").map(|track| track.id), Some(1));
    assert_eq!(library.find(3).unwrap().duration_label(), "6:59");
}

#[test]
fn counts_plays() {
    let mut library = library();

    assert!(library.play(2));
    assert!(library.play(2));
    assert!(!library.play(9));

    assert_eq!(library.plays(2), 2);
    assert_eq!(library.plays(1), 0);
}

#[test]
fn filters_and_sorts() {
    let library = library();

    let synth: Vec<u32> = library
        .tagged("SYNTH")
        .iter()
        .map(|track| track.id)
        .collect();
    let longest: Vec<u32> = library.longest(2).iter().map(|track| track.id).collect();

    assert_eq!(synth, [1, 3]);
    assert_eq!(longest, [2, 1]);
    assert_eq!(library.total_label(), "24:34");
}
