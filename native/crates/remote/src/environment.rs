//! The server's environment and extensions (remoteAgentEnvironmentChannel.ts `RemoteExtensionEnvironmentChannelClient`
//! over `remoteextensionsenvironment`, remoteExtensionsScanner.ts over `remoteExtensionsScanner`). Uris come back as
//! `vscode-remote` ones of the window's authority.

use serde_json::{Value, json};

use crate::ipc::IpcValue;
use crate::management::{Management, RemoteError};

/// `OperatingSystem` of platform.ts.
pub const OS_WINDOWS: u64 = 1;
pub const OS_MACINTOSH: u64 = 2;
pub const OS_LINUX: u64 = 3;

/// `IRemoteAgentEnvironmentDTO`, kept as it came; the fields the window reads have accessors.
#[derive(Clone, Debug)]
pub struct Environment(pub Value);

impl Environment {
    pub fn os(&self) -> u64 {
        self.0["os"].as_u64().unwrap_or(OS_LINUX)
    }

    pub fn arch(&self) -> &str {
        self.0["arch"].as_str().unwrap_or_default()
    }

    pub fn pid(&self) -> u64 {
        self.0["pid"].as_u64().unwrap_or_default()
    }

    /// A `vscode-remote` `UriComponents` field (`userHome`, `appRoot`, `globalStorageHome`, ...).
    pub fn uri(&self, key: &str) -> &Value {
        &self.0[key]
    }

    pub fn path(&self, key: &str) -> &str {
        self.0[key]["path"].as_str().unwrap_or_default()
    }

    pub fn is_unsupported_glibc(&self) -> bool {
        self.0["isUnsupportedGlibc"] == true
    }
}

/// `getEnvironmentData`.
pub fn environment_data(management: &Management, remote_authority: &str) -> Result<Environment, RemoteError> {
    let value = management.call("remoteextensionsenvironment", "getEnvironmentData", IpcValue::Json(json!({ "remoteAuthority": remote_authority })))?;
    Ok(Environment(value.into_json()))
}

/// `whenExtensionsReady`: the server installed the extensions it was started with (`--install-extension`).
pub fn when_extensions_ready(management: &Management) -> Result<(), RemoteError> {
    management.call("remoteExtensionsScanner", "whenExtensionsReady", IpcValue::Undefined).map(drop)
}

/// `scanExtensions(language, profileLocation, workspaceExtensionLocations, extensionDevelopmentLocations,
/// languagePackId)`: `IExtensionDescription`s with `vscode-remote` locations.
pub fn scan_extensions(management: &Management, language: &str, development: &[Value]) -> Result<Vec<Value>, RemoteError> {
    let development = match development.is_empty() {
        true => IpcValue::Undefined,
        false => IpcValue::Json(Value::Array(development.to_vec())),
    };
    let args = IpcValue::Array(vec![IpcValue::String(language.into()), IpcValue::Undefined, IpcValue::Undefined, development, IpcValue::Undefined]);
    let value = management.call("remoteExtensionsScanner", "scanExtensions", args)?.into_json();
    Ok(value.as_array().cloned().unwrap_or_default())
}

/// `getExtensionHostExitInfo` of an extension host connection's reconnection token.
pub fn extension_host_exit_info(management: &Management, reconnection_token: &str) -> Result<Value, RemoteError> {
    let value = management.call("remoteextensionsenvironment", "getExtensionHostExitInfo", IpcValue::Json(json!({ "reconnectionToken": reconnection_token })))?;
    Ok(value.into_json())
}
