use layered_settings::{layered, lookup, or_fallback, Profile, Settings};

fn defaults() -> Settings {
    Settings::parse("theme = light\nfont = mono\ntab_width = 4\nline_height =\n")
}

fn user() -> Settings {
    Settings::parse("# my overrides\ntheme = dark\nfont =\neditor.tab_width = 2\nnot a setting\n")
}

#[test]
fn lookup_reads_one_layer_and_skips_empty_values() {
    let user = user();

    let theme: Option<&str> = lookup(&user, "theme");

    assert_eq!(theme, Some("dark"));
    assert_eq!(lookup(&user, "font"), None);
    assert_eq!(lookup(&user, "tab_width"), None);
}

#[test]
fn layered_prefers_the_user_layer() {
    let (user, defaults) = (user(), defaults());

    let theme: Option<&str> = layered(&user, &defaults, "theme");

    assert_eq!(theme, Some("dark"));
    assert_eq!(layered(&user, &defaults, "font"), Some("mono"));
    assert_eq!(layered(&user, &defaults, "tab_width"), Some("4"));
    assert_eq!(layered(&user, &defaults, "line_height"), None);
    assert_eq!(layered(&user, &defaults, "missing"), None);
}

#[test]
fn lookup_result_outlives_a_temporary_key() {
    let user = user();

    let value = {
        let key = String::from("theme");
        lookup(&user, &key)
    };

    assert_eq!(value, Some("dark"));
}

#[test]
fn layered_result_outlives_a_temporary_key() {
    let (user, defaults) = (user(), defaults());

    let value = {
        let key = format!("tab_{}", "width");
        layered(&user, &defaults, &key)
    };

    assert_eq!(value, Some("4"));
}

#[test]
fn or_fallback_returns_either_borrow() {
    let defaults = defaults();
    let fallback = String::from("serif");

    let found: &str = or_fallback(lookup(&defaults, "font"), &fallback);
    let missing: &str = or_fallback(lookup(&defaults, "heading_font"), &fallback);

    assert_eq!(found, "mono");
    assert_eq!(missing, "serif");
}

#[test]
fn profile_resolves_plain_and_scoped_keys() {
    let profile = Profile::new(user(), defaults());

    assert_eq!(profile.get("theme"), Some("dark"));
    assert_eq!(profile.get_scoped("editor", "tab_width"), Some("2"));
    assert_eq!(profile.get_scoped("terminal", "tab_width"), Some("4"));
    assert_eq!(profile.get_scoped("editor", "missing"), None);
}

#[test]
fn describe_lists_every_key_once_in_order() {
    let profile = Profile::new(user(), defaults());

    assert_eq!(
        profile.describe(),
        "editor.tab_width = 2\nfont = mono\nline_height = <unset>\ntab_width = 4\ntheme = dark\n"
    );
}
