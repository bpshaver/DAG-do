use dagdo_config::Config;
use dagdo_model::Status;

fn parse(text: &str) -> Config {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, text).unwrap();
    Config::load(&path).expect("valid config")
}

#[test]
fn a_missing_file_means_no_integrations_not_an_error() {
    // The correct state for someone who has not set any up.
    let dir = tempfile::tempdir().unwrap();
    let config = Config::load(&dir.path().join("nothing.toml")).unwrap();
    assert!(config.azure.is_empty());
    assert!(config.github.is_empty());
}

#[test]
fn the_documented_example_parses() {
    let config = parse(
        r#"
[[azure]]
organization = "ClearFracture"
project      = "Belvedere"
area_path    = 'Belvedere\Compilation Agent Team'
parent       = "Work / Compilation Agent"

[[github]]
repo   = "ClearFracture/belvedere"
parent = "Work / Belvedere issues"
"#,
    );

    let azure = &config.azure[0];
    assert_eq!(azure.organization, "ClearFracture");
    assert_eq!(azure.area_path, r"Belvedere\Compilation Agent Team");
    assert_eq!(azure.parent, "Work / Compilation Agent");
    assert_eq!(azure.organization_url(), "https://dev.azure.com/ClearFracture");
    assert_eq!(config.github[0].repo, "ClearFracture/belvedere");
}

#[test]
fn several_integrations_can_land_under_different_parents() {
    let config = parse(
        r#"
[[azure]]
organization = "ClearFracture"
project      = "Belvedere"
area_path    = 'Belvedere\Compilation Agent Team'
parent       = "Work / Compilation Agent"

[[azure]]
organization = "ClearFracture"
project      = "Belvedere"
area_path    = 'Belvedere\Platform'
parent       = "Work / Platform"
"#,
    );

    assert_eq!(config.azure.len(), 2);
    assert_ne!(config.azure[0].parent, config.azure[1].parent);
}

#[test]
fn states_fall_back_to_the_defaults_when_unspecified() {
    let config = parse(
        r#"
[[azure]]
organization = "o"
project      = "p"
area_path    = "a"
parent       = "P"
"#,
    );
    let states = &config.azure[0].states;
    assert_eq!(states.status_of("Closed"), Status::Done);
    assert_eq!(states.status_of("New"), Status::Open);
}

#[test]
fn states_can_be_overridden_for_an_unusual_process_template() {
    let config = parse(
        r#"
[[azure]]
organization = "o"
project      = "p"
area_path    = "a"
parent       = "P"

[azure.states]
done      = ["Shipped"]
dropped   = ["Binned"]
close_as  = "Shipped"
reopen_as = "In Progress"
"#,
    );
    let states = &config.azure[0].states;
    assert_eq!(states.status_of("Shipped"), Status::Done);
    assert_eq!(states.status_of("Binned"), Status::Dropped);
    // Overriding replaces the defaults rather than adding to them.
    assert_eq!(states.status_of("Closed"), Status::Open);
    assert_eq!(states.state_for(Status::Done), Some("Shipped"));
}

#[test]
fn an_integration_can_be_switched_off_without_deleting_it() {
    let config = parse(
        r#"
[[azure]]
organization = "o"
project      = "p"
area_path    = "a"
parent       = "P"
enabled      = false
"#,
    );
    assert_eq!(config.azure.len(), 1);
    assert_eq!(config.active_azure().count(), 0);
}

#[test]
fn an_incomplete_integration_is_skipped_rather_than_half_run() {
    // A half-filled section should not produce a query against nothing.
    let config = parse(
        r#"
[[azure]]
parent = "P"
"#,
    );
    assert_eq!(config.active_azure().count(), 0);
}

#[test]
fn malformed_toml_names_the_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    std::fs::write(&path, "[[azure]\nbroken").unwrap();

    let err = Config::load(&path).unwrap_err();
    assert!(err.to_string().contains("config.toml"), "{err}");
}

#[test]
fn the_starter_template_is_itself_valid() {
    // It is written out for people to edit, so it must parse as-is.
    let config = parse(Config::TEMPLATE);
    assert!(config.azure.is_empty(), "everything is commented out");
}

#[test]
fn the_config_path_follows_the_xdg_spec() {
    let path = Config::default_path().expect("HOME or XDG_CONFIG_HOME is set");
    assert!(path.ends_with("dagdo/config.toml"), "{path:?}");
    let text = path.to_string_lossy();
    assert!(
        std::env::var_os("XDG_CONFIG_HOME").is_some() || text.contains("/.config/"),
        "config belongs under XDG_CONFIG_HOME, not with the data: {text}"
    );
}
