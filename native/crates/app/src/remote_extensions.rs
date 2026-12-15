//! Which extension host runs an extension in a remote window, and the remote host's extensions and init data
//! (P2 of port/notes.md "Remote (proposal)"): extensionsUtil.ts `getExtensionKind`, extensionRunningLocationTracker.ts
//! `_pickRunningLocation`, remoteExtensionHost.ts `_createExtHostInitData`.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;

use exthost::scan::ScannedExtension;
use serde_json::{Value, json};

/// `ExtensionKind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Ui,
    Workspace,
    Web,
}

/// extensionsUtil.ts `getExtensionKind` without the product's overrides: the manifest's `extensionKind`, else
/// `workspace` (and `web` with a `browser` entry) for code, `web` for browser-only code, and anywhere for an extension
/// without code.
pub fn extension_kinds(manifest: &Value) -> Vec<Kind> {
    let parse = |kind: &Value| match kind.as_str() {
        Some("ui") => Some(Kind::Ui),
        Some("workspace") => Some(Kind::Workspace),
        Some("web") => Some(Kind::Web),
        _ => None,
    };
    match &manifest["extensionKind"] {
        Value::String(_) => return parse(&manifest["extensionKind"]).into_iter().collect(),
        Value::Array(kinds) if !kinds.is_empty() => return kinds.iter().filter_map(parse).collect(),
        _ => {}
    }
    let has_main = manifest.get("main").is_some();
    let has_browser = manifest.get("browser").is_some();
    match (has_main, has_browser) {
        (true, true) => vec![Kind::Workspace, Kind::Web],
        (true, false) => vec![Kind::Workspace],
        (false, true) => vec![Kind::Web],
        // extensionsUtil.ts: an extension pack or a declarative extension runs where it is installed.
        (false, false) => vec![Kind::Ui, Kind::Workspace, Kind::Web],
    }
}

/// `ExtensionRunningLocation` of a remote window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Location {
    Local,
    Remote,
    None,
}

/// extensionRunningLocationTracker.ts `_pickRunningLocation` of a desktop remote window: the first kind with an
/// installation of its side.
pub fn pick_running_location(kinds: &[Kind], installed_locally: bool, installed_remotely: bool) -> Location {
    for kind in kinds {
        match kind {
            Kind::Ui if installed_locally => return Location::Local,
            Kind::Workspace if installed_remotely => return Location::Remote,
            _ => {}
        }
    }
    Location::None
}

/// The local host of a remote window runs the local extensions whose kinds put them on the user's machine. Before the
/// connection the remote installation is not known: a `workspace` extension is taken to be installed there too.
pub fn runs_on_local_host(extension: &ScannedExtension) -> bool {
    pick_running_location(&extension_kinds(&extension.description), true, true) == Location::Local
}

/// The remote extensions the remote host runs: those whose kinds pick the remote side, given the local ones.
pub fn runs_on_remote_host(extension: &Value, local_ids: &HashSet<String>) -> bool {
    let id = identifier(extension).to_lowercase();
    pick_running_location(&extension_kinds(extension), local_ids.contains(&id), true) == Location::Remote
}

/// extensions.ts `isResolverExtension`: the extension resolves `authority`'s remote name, so it runs whatever the
/// workspace trust, as the window cannot connect without it.
pub fn is_resolver_for(extension: &ScannedExtension, authority: Option<&str>) -> bool {
    let Some(authority) = authority else { return false };
    let event = format!("onResolveRemoteAuthority:{}", crate::remote_authority::remote_name(authority));
    extension.description["activationEvents"].as_array().into_iter().flatten().any(|activation| activation.as_str() == Some(event.as_str()))
}

/// `IExtensionDescription.identifier.value`.
pub fn identifier(description: &Value) -> &str {
    description["identifier"]["value"].as_str().or_else(|| description["identifier"].as_str()).unwrap_or_default()
}

/// The remote scan's descriptions as the session's extensions; `location` is the path on the server.
pub fn scanned(descriptions: &[Value]) -> Vec<ScannedExtension> {
    descriptions
        .iter()
        .map(|description| ScannedExtension {
            id: identifier(description).to_owned(),
            location: PathBuf::from(description["extensionLocation"]["path"].as_str().unwrap_or_default()),
            description: Arc::new(description.clone()),
        })
        .collect()
}

/// remoteExtensionHost.ts `_createExtHostInitData` over the local host's init data: the server's paths, the server's
/// process as the parent (the host exits when it is gone), `isRemote` with the connection, and the extensions of this
/// host. `autoStart` stays false: the session sends `$startExtensionHost` as for the local host.
pub fn remote_init_data(init: &mut Value, environment: &remote::environment::Environment, authority: &str, address: &remote::connection::Address) {
    init["parentPid"] = json!(environment.pid());
    for key in ["appRoot", "globalStorageHome", "workspaceStorageHome"] {
        init["environment"][key] = environment.uri(key).clone();
    }
    init["logsLocation"] = environment.uri("extensionHostLogsPath").clone();
    init["remote"] = json!({
        "isRemote": true,
        "authority": authority,
        // `RemoteConnectionType.WebSocket` (0).
        "connectionData": { "connectTo": { "type": 0, "host": address.host, "port": address.port }, "connectionToken": address.connection_token },
    });
    init["consoleForward"] = json!({ "includeStack": false, "logNative": false });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_follow_the_manifest_then_its_code() {
        assert_eq!(extension_kinds(&json!({ "extensionKind": ["ui", "workspace"], "main": "x" })), [Kind::Ui, Kind::Workspace]);
        assert_eq!(extension_kinds(&json!({ "extensionKind": "workspace" })), [Kind::Workspace]);
        assert_eq!(extension_kinds(&json!({ "main": "x" })), [Kind::Workspace]);
        assert_eq!(extension_kinds(&json!({ "main": "x", "browser": "y" })), [Kind::Workspace, Kind::Web]);
        assert_eq!(extension_kinds(&json!({ "contributes": {} })), [Kind::Ui, Kind::Workspace, Kind::Web]);
    }

    /// extensionRunningLocationTracker.test.ts's cases of a desktop remote window.
    #[test]
    fn the_first_kind_with_an_installation_picks_the_side() {
        use Kind::*;
        assert_eq!(pick_running_location(&[Ui, Workspace], true, true), Location::Local);
        assert_eq!(pick_running_location(&[Workspace, Ui], true, true), Location::Remote);
        assert_eq!(pick_running_location(&[Workspace], true, false), Location::None);
        assert_eq!(pick_running_location(&[Ui, Workspace], false, true), Location::Remote);
        assert_eq!(pick_running_location(&[Web], true, true), Location::None);
    }

    #[test]
    fn a_resolver_runs_locally_and_a_language_server_remotely() {
        let resolver = ScannedExtension { id: "jeanp413.open-remote-ssh".into(), location: PathBuf::new(), description: Arc::new(json!({ "extensionKind": ["ui"], "main": "x" })) };
        let server = ScannedExtension { id: "rust-lang.rust-analyzer".into(), location: PathBuf::new(), description: Arc::new(json!({ "main": "x" })) };
        assert!(runs_on_local_host(&resolver));
        assert!(!runs_on_local_host(&server));
        let local: HashSet<String> = ["vscode.theme-defaults".to_owned()].into();
        assert!(runs_on_remote_host(&json!({ "identifier": { "value": "vscode.git" }, "main": "x" }), &local));
        assert!(!runs_on_remote_host(&json!({ "identifier": { "value": "vscode.theme-defaults" }, "contributes": {} }), &local));
    }
}
