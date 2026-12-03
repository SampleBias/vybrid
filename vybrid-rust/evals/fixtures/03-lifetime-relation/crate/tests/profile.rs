use layered_settings::{layered, lookup, or_fallback, Profile, Settings};

fn defaults() -> Settings {
    Settings::parse("theme = light\nfont = mono\ntab_width = 4\n")
}

fn user() -> Settings {
    Settings::parse("# my overrides\ntheme = dark\nfont =\neditor.tab_width = 2\n")
}

#[test]
fn user_values_win_over_defaults() {
    let (user, defaults) = (user(), defaults());

    assert_eq!(layered(&user, &defaults, "theme"), Some("dark"));
    assert_eq!(layered(&user, &defaults, "tab_width"), Some("4"));
    assert_eq!(layered(&user, &defaults, "missing"), None);
}

#[test]
fn an_empty_value_counts_as_unset() {
    let (user, defaults) = (user(), defaults());

    assert_eq!(lookup(&user, "font"), None);
    assert_eq!(layered(&user, &defaults, "font"), Some("mono"));
}

#[test]
fn scoped_keys_fall_back_to_the_plain_key() {
    let profile = Profile::new(user(), defaults());

    assert_eq!(profile.get_scoped("editor", "tab_width"), Some("2"));
    assert_eq!(profile.get_scoped("terminal", "tab_width"), Some("4"));
}

#[test]
fn unset_keys_use_the_fallback() {
    let profile = Profile::new(user(), defaults());

    assert_eq!(or_fallback(profile.get("line_height"), "1.5"), "1.5");
    assert_eq!(or_fallback(profile.get("theme"), "light"), "dark");
}
