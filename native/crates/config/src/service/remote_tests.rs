//! A remote window's user layers (configurationService.ts `getLocalUserConfigurationScopes`, `RemoteUserConfiguration`
//! and `toEditableConfigurationTarget`): the local file without the machine settings, the server's file with them.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use super::{REMOTE_WRITE_ERROR, Settings, Target, UserFiles};
use crate::configuration::Overrides;
use crate::registry::Registry;

const MACHINE: &str = "remote.test.machineSetting";
const MACHINE_OVERRIDABLE: &str = "remote.test.machineOverridableSetting";
const WINDOW: &str = "remote.test.windowSetting";
const APPLICATION: &str = "remote.test.applicationSetting";
const LATE: &str = "remote.test.late";

struct Fixture {
    root: PathBuf,
    settings: Settings,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

/// The test settings, `late` with the scope given (`None`: not registered).
fn registry(late_scope: Option<&str>) -> Registry {
    let mut properties = json!({
        MACHINE: { "type": "string", "default": "default", "scope": "machine" },
        MACHINE_OVERRIDABLE: { "type": "string", "default": "default", "scope": "machine-overridable" },
        WINDOW: { "type": "string", "default": "default", "scope": "window" },
        APPLICATION: { "type": "string", "default": "default", "scope": "application" },
    });
    if let Some(scope) = late_scope {
        properties[LATE] = json!({ "type": "string", "default": "default", "scope": scope });
    }
    let mut registry = Registry::core();
    registry.register_configuration("test", &json!({ "contributes": { "configuration": { "id": "_test", "properties": properties } } }));
    registry.finish();
    registry
}

impl Fixture {
    /// A window whose user settings.json is `local`; `profile` puts it in a profile with its own settings.
    fn new(name: &str, local: &Value, profile: bool, late_scope: Option<&str>) -> Fixture {
        let root = std::env::temp_dir().join(format!("config-remote-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let user_home = root.join("User");
        let files = match profile {
            true => {
                let location = user_home.join("profiles/temp");
                UserFiles { settings: location.join("settings.json"), tasks: location.join("tasks.json"), mcp: location.join("mcp.json"), default_settings: Some(user_home.join("settings.json")) }
            }
            false => UserFiles::default_profile(&user_home),
        };
        write(&files.settings, &local.to_string());
        let settings = Settings::load_with_profile(registry(late_scope), user_home, files, None);
        Fixture { root, settings }
    }

    fn value(&self, key: &str) -> Option<Value> {
        self.settings.get_value(Some(key), &Overrides::default())
    }

    fn local_file(&self) -> PathBuf {
        self.root.join("User/settings.json")
    }
}

fn write(path: &Path, content: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, content).unwrap();
}

fn sorted(mut keys: Vec<String>) -> Vec<String> {
    keys.sort();
    keys
}

#[test]
fn a_remote_window_drops_the_local_machine_settings() {
    let mut fixture = Fixture::new("drops", &json!({ MACHINE: "local", MACHINE_OVERRIDABLE: "local", WINDOW: "local", APPLICATION: "local" }), false, None);
    assert_eq!(fixture.value(MACHINE), Some(json!("local")), "a local window reads every scope");
    let change = fixture.settings.set_remote();
    assert_eq!(sorted(change.keys), [MACHINE_OVERRIDABLE, MACHINE]);
    assert_eq!((fixture.value(MACHINE), fixture.value(MACHINE_OVERRIDABLE)), (Some(json!("default")), Some(json!("default"))));
    assert_eq!((fixture.value(WINDOW), fixture.value(APPLICATION)), (Some(json!("local")), Some(json!("local"))), "LOCAL_MACHINE_SCOPES");
}

#[test]
fn a_named_profile_in_a_remote_window_drops_application_settings_too() {
    let mut fixture = Fixture::new("profile", &json!({ MACHINE: "local", WINDOW: "local", APPLICATION: "local" }), true, None);
    fixture.settings.set_remote();
    assert_eq!((fixture.value(MACHINE), fixture.value(APPLICATION), fixture.value(WINDOW)), (Some(json!("default")), Some(json!("default")), Some(json!("local"))), "LOCAL_MACHINE_PROFILE_SCOPES");
}

#[test]
fn the_remote_user_layer_wins_over_the_local_one_and_is_sent_with_its_raw_text() {
    let mut fixture = Fixture::new("layer", &json!({ WINDOW: "local" }), false, None);
    fixture.settings.set_remote();
    let content = json!({ WINDOW: "remote", MACHINE: "remote", APPLICATION: "remote" }).to_string();
    let change = fixture.settings.set_remote_user_settings(content);
    assert!(change.keys.contains(&WINDOW.to_owned()) && change.keys.contains(&MACHINE.to_owned()));
    assert_eq!((fixture.value(WINDOW), fixture.value(MACHINE)), (Some(json!("remote")), Some(json!("remote"))));
    assert_eq!(fixture.value(APPLICATION), Some(json!("default")), "REMOTE_MACHINE_SCOPES has no APPLICATION");
    let configuration = &fixture.settings.configuration;
    let inspected = configuration.inspect(WINDOW, &Overrides::default());
    assert_eq!((inspected.user_local.value, inspected.user_remote.value), (Some(json!("local")), Some(json!("remote"))));
    assert_eq!(configuration.context_keys()[&format!("config.{MACHINE}")], json!("remote"));
    let data = configuration.to_data();
    assert_eq!(data["userRemote"]["raw"][MACHINE], json!("remote"));
    assert_eq!(data["userRemote"]["raw"][APPLICATION], json!("remote"), "the raw text, as upstream's `toData`");
}

#[test]
fn registering_a_machine_setting_drops_the_local_value_and_names_it() {
    let mut fixture = Fixture::new("registry", &json!({ LATE: "local" }), false, Some("window"));
    fixture.settings.set_remote();
    assert_eq!(fixture.value(LATE), Some(json!("local")), "a window setting stays local");
    let change = fixture.settings.set_registry(registry(Some("machine")));
    assert!(change.keys.contains(&LATE.to_owned()), "the scope moved, the default did not: {:?}", change.keys);
    assert_eq!(fixture.value(LATE), Some(json!("default")));

    let mut fixture = Fixture::new("unregistered", &json!({ LATE: "local" }), false, None);
    fixture.settings.set_remote();
    fixture.settings.set_remote_user_settings(json!({ LATE: "remote" }).to_string());
    assert_eq!(fixture.settings.configuration.inspect(LATE, &Overrides::default()).user_local.value, Some(json!("local")), "an unregistered setting is read");
    fixture.settings.set_registry(registry(Some("machine")));
    let inspected = fixture.settings.configuration.inspect(LATE, &Overrides::default());
    assert_eq!((inspected.user_local.value, inspected.user_remote.value), (None, Some(json!("remote"))));
}

#[test]
fn reparsing_scopes_reports_language_override_changes() {
    let mut fixture = Fixture::new("registry-language", &json!({ "[rust]": { LATE: "local" } }), false, Some("language-overridable"));
    fixture.settings.set_remote();
    let overrides = Overrides { resource: None, override_identifier: Some("rust") };
    assert_eq!(fixture.settings.get_value(Some(LATE), &overrides), Some(json!("local")));
    let change = fixture.settings.set_registry(registry(Some("machine")));
    assert!(change.overrides.iter().any(|(language, keys)| language == "rust" && keys.iter().any(|key| key == LATE)), "{change:?}");
    assert_eq!(fixture.settings.get_value(Some(LATE), &overrides), Some(json!("default")));
}

#[test]
fn applying_remote_settings_also_filters_local_machine_settings() {
    let mut fixture = Fixture::new("remote-initial", &json!({ MACHINE: "client" }), false, None);
    fixture.settings.set_remote_user_settings("{}".to_owned());
    assert_eq!(fixture.value(MACHINE), Some(json!("default")));
    assert_eq!(fixture.settings.configuration.inspect(MACHINE, &Overrides::default()).user_local.value, None);
}

#[test]
fn a_machine_setting_written_to_user_in_a_remote_window_errs_and_leaves_the_file() {
    let mut fixture = Fixture::new("write-machine", &json!({ WINDOW: "local" }), false, None);
    fixture.settings.set_remote();
    let before = std::fs::read(fixture.local_file()).unwrap();
    for (key, target) in [(MACHINE, Target::User), (MACHINE_OVERRIDABLE, Target::User), (WINDOW, Target::UserRemote)] {
        assert_eq!(fixture.settings.update_value(key, Some(&json!("written")), target, None, &[]), Err(REMOTE_WRITE_ERROR.to_owned()), "{key} {target:?}");
    }
    assert_eq!(fixture.settings.update_value_derived(MACHINE, Some(&json!("written"))), Err(REMOTE_WRITE_ERROR.to_owned()));
    assert_eq!(std::fs::read(fixture.local_file()).unwrap(), before);
}

#[test]
fn a_window_setting_written_to_user_in_a_remote_window_writes_the_local_file() {
    let mut fixture = Fixture::new("write-window", &json!({}), false, None);
    fixture.settings.set_remote();
    fixture.settings.update_value(WINDOW, Some(&json!("written")), Target::User, None, &[]).unwrap();
    assert_eq!(fixture.value(WINDOW), Some(json!("written")));
    assert!(std::fs::read_to_string(fixture.local_file()).unwrap().contains("written"));
}

#[test]
fn a_setting_with_a_remote_value_is_not_written_locally() {
    let mut fixture = Fixture::new("write-remote-value", &json!({}), false, None);
    fixture.settings.set_remote();
    fixture.settings.set_remote_user_settings(json!({ WINDOW: "remote" }).to_string());
    let before = std::fs::read(fixture.local_file()).unwrap();
    assert_eq!(fixture.settings.update_value_derived(WINDOW, Some(&json!("written"))), Err(REMOTE_WRITE_ERROR.to_owned()));
    assert_eq!(fixture.settings.update_value(WINDOW, Some(&json!("written")), Target::User, None, &[]), Err(REMOTE_WRITE_ERROR.to_owned()));
    assert_eq!(std::fs::read(fixture.local_file()).unwrap(), before);
}

#[test]
fn a_reset_with_an_unsupported_remote_target_leaves_the_workspace_file() {
    let mut fixture = Fixture::new("reset-remote", &json!({ WINDOW: "local" }), false, None);
    let workspace = fixture.root.join("project.code-workspace");
    let before = json!({ "folders": [], "settings": { WINDOW: "workspace" } }).to_string();
    write(&workspace, &before);
    fixture.settings.set_workspace(crate::workspace::Workspace::from_file(workspace.clone()));
    fixture.settings.set_remote_user_settings(json!({ WINDOW: "remote" }).to_string());
    assert_eq!(fixture.value(WINDOW), Some(json!("workspace")));
    assert_eq!(fixture.settings.update_value_derived(WINDOW, None), Err(REMOTE_WRITE_ERROR.to_owned()));
    assert!(matches!(std::fs::read_to_string(workspace), Ok(content) if content == before));
    assert_eq!(fixture.value(WINDOW), Some(json!("workspace")));
}

#[test]
fn a_local_window_writes_machine_settings_to_the_local_file() {
    let mut fixture = Fixture::new("local", &json!({}), false, None);
    fixture.settings.update_value(MACHINE, Some(&json!("written")), Target::User, None, &[]).unwrap();
    assert_eq!(fixture.value(MACHINE), Some(json!("written")));
}
