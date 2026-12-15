//! platform/remote: the remote authority of a window (remoteHosts.ts), the resolver's answer
//! (remoteAuthorityResolver.ts `IResolveAuthorityResult`) and the workbench's retry of it
//! (abstractExtensionService.ts `_resolveAuthorityInitial`). P0 of the remote plan (port/notes.md "Remote (proposal)"):
//! a remote window resolves its authority through the local extension host and stops there, as no remote agent
//! connection exists yet.

use std::future::Future;

use serde_json::Value;

use crate::argv::ParsedArgs;
use crate::uri::Uri;

/// Network.ts `Schemas.vscodeRemote`.
pub const REMOTE_SCHEME: &str = "vscode-remote";

/// remoteHosts.ts `getRemoteName`: `ssh-remote` of `ssh-remote+host`, the whole authority without a `+`.
pub fn remote_name(authority: &str) -> &str {
    authority.split_once('+').map_or(authority, |(name, _)| name)
}

/// The authority of a `vscode-remote` uri (`URI.parse`, so `ssh-remote%2Bhost` is `ssh-remote+host`).
pub fn authority_of_uri(uri: &str) -> Option<String> {
    Uri::parse(uri).ok().filter(|uri| uri.scheme == REMOTE_SCHEME && !uri.authority.is_empty()).map(|uri| uri.authority)
}

/// The authority of the remote window a parsed command line opens, at startup and for a launch a running instance
/// receives. windowsMainService.ts `doResolveRemoteOpenable`: `getRemoteAuthority(uri) || options.remoteAuthority`, so
/// the authority of the first `--folder-uri` or `--file-uri` of the remote scheme. Else `--remote` (an empty one is a
/// local window), which `doExtractPathsFromCLI` gives the positional paths (`doResolveRemotePath`): its window opens
/// for them, or for a command line without folder or file uris; a `file` uri opens locally (`resolveOpenable`) and a
/// folder uri of another scheme in a window of its own on `--remote` (`folder_uri_authority`).
pub fn of_command_line(parsed: &ParsedArgs) -> Option<String> {
    let remote_uri = ["folder-uri", "file-uri"].iter().flat_map(|id| parsed.strings(id)).find_map(|uri| authority_of_uri(uri));
    remote_uri.or_else(|| remote_flag(parsed).filter(|_| !parsed.positional.is_empty() || ["folder-uri", "file-uri"].iter().all(|id| parsed.strings(id).is_empty())))
}

/// `--remote`, unless empty.
fn remote_flag(parsed: &ParsedArgs) -> Option<String> {
    parsed.string("remote").filter(|_| parsed.flag("remote")).map(String::from)
}

/// windowsMainService.ts `resolveOpenable` of a command line's `--folder-uri`: a `file` folder opens locally
/// (`doResolveFilePath`), one of another scheme on `--remote` (`doResolveRemoteOpenable`, `options.remoteAuthority`).
pub fn folder_uri_authority(uri: &Uri, parsed: &ParsedArgs) -> Option<String> {
    if uri.scheme == REMOTE_SCHEME && !uri.authority.is_empty() {
        return Some(uri.authority.clone());
    }
    remote_flag(parsed).filter(|_| uri.scheme != "file")
}

/// remoteAuthorityResolver.ts `RemoteAuthorityResolverErrorCode`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorCode {
    Unknown,
    NotAvailable,
    TemporarilyNotAvailable,
    NoResolverFound,
    InvalidAuthority,
}

impl ErrorCode {
    fn parse(code: &Value) -> ErrorCode {
        match code.as_str() {
            Some("NotAvailable") => ErrorCode::NotAvailable,
            Some("TemporarilyNotAvailable") => ErrorCode::TemporarilyNotAvailable,
            Some("NoResolverFound") => ErrorCode::NoResolverFound,
            Some("InvalidAuthority") => ErrorCode::InvalidAuthority,
            _ => ErrorCode::Unknown,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ResolverError {
    pub message: String,
    pub code: ErrorCode,
    /// `RemoteAuthorityResolverError.isHandled`: `NotAvailable` with `detail === true`, the resolver told the user
    /// already.
    pub handled: bool,
}

/// remoteAuthorityResolver.ts `RemoteConnection`.
#[derive(Clone, Debug, PartialEq)]
pub enum ConnectTo {
    WebSocket { host: String, port: u16 },
    Managed { id: u64 },
}

/// `WebSocketRemoteConnection.toString` and `ManagedRemoteConnection.toString`, as the workbench logs them.
impl std::fmt::Display for ConnectTo {
    fn fmt(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            ConnectTo::WebSocket { host, port } => write!(formatter, "WebSocket({host}:{port})"),
            ConnectTo::Managed { id } => write!(formatter, "Managed({id})"),
        }
    }
}

/// `ResolvedAuthority`; `options` and `tunnelInformation` have no consumer before the connection (P1).
#[derive(Clone, Debug, PartialEq)]
pub struct ResolvedAuthority {
    pub authority: String,
    pub connect_to: ConnectTo,
    pub connection_token: Option<String>,
}

/// The local host's answer to `$resolveAuthority`: `{ type: 'ok', value: ResolverResult }` or
/// `{ type: 'error', error }`. A call that failed in the host is an `Unknown` error with its message
/// (extensionHostManager.ts `resolveAuthority`).
pub fn parse_result(reply: Result<Value, Value>) -> Result<ResolvedAuthority, ResolverError> {
    let unknown = |message: String| ResolverError { message, code: ErrorCode::Unknown, handled: false };
    let result = reply.map_err(|error| unknown(error["message"].as_str().unwrap_or("Cannot resolve authority").to_owned()))?;
    match result["type"].as_str() {
        Some("ok") => {
            let authority = &result["value"]["authority"];
            let connect_to = &authority["connectTo"];
            let connect_to = match connect_to["type"].as_u64() {
                // RemoteConnectionType.WebSocket
                Some(0) => ConnectTo::WebSocket { host: connect_to["host"].as_str().unwrap_or_default().to_owned(), port: connect_to["port"].as_u64().and_then(|port| u16::try_from(port).ok()).ok_or_else(|| unknown("Invalid resolver result: no port".into()))? },
                Some(1) => ConnectTo::Managed { id: connect_to["id"].as_u64().unwrap_or_default() },
                _ => return Err(unknown("Invalid resolver result".into())),
            };
            Ok(ResolvedAuthority { authority: authority["authority"].as_str().unwrap_or_default().to_owned(), connect_to, connection_token: authority["connectionToken"].as_str().map(String::from) })
        }
        Some("error") => {
            let error = &result["error"];
            let code = ErrorCode::parse(&error["code"]);
            Err(ResolverError { message: error["message"].as_str().unwrap_or_default().to_owned(), code, handled: code == ErrorCode::NotAvailable && error["detail"] == true })
        }
        _ => Err(unknown("Cannot resolve authority".into())),
    }
}

/// abstractExtensionService.ts `_resolveAuthorityInitial`: up to five attempts; no resolver, or one that says not to
/// retry (`NotAvailable`), ends it at once. `resolve` gets the attempt number (`_resolveAuthorityAttempt`, from 1).
pub async fn resolve_initial<F, R>(mut resolve: F) -> Result<ResolvedAuthority, ResolverError>
where
    F: FnMut(u32) -> R,
    R: Future<Output = Result<ResolvedAuthority, ResolverError>>,
{
    const MAX_ATTEMPTS: u32 = 5;
    let mut attempt = 1;
    loop {
        match resolve(attempt).await {
            Ok(resolved) => return Ok(resolved),
            Err(error) if matches!(error.code, ErrorCode::NoResolverFound | ErrorCode::NotAvailable) || attempt >= MAX_ATTEMPTS => return Err(error),
            Err(_) => attempt += 1,
        }
    }
}

/// remoteHosts.ts `parseAuthorityWithPort`: `<host>:<port>`, an IPv6 host with its brackets (`parseAuthority`: its
/// three patterns come to the last `:` followed by digits only). A port past 65535 is no port here, where upstream
/// takes the number and fails to connect.
pub fn parse_authority_with_port(authority: &str) -> Result<(&str, u16), String> {
    authority
        .rsplit_once(':')
        .filter(|(_, port)| !port.is_empty() && port.bytes().all(|byte| byte.is_ascii_digit()))
        .and_then(|(host, port)| Some((host, port.parse().ok()?)))
        .ok_or_else(|| format!("Invalid remote authority: {authority}. It must either be a remote of form <remoteName>+<arg> or a remote host of form <host>:<port>."))
}

/// remoteHosts.ts `loopbackHosts`.
const LOOPBACK_HOSTS: [&str; 6] = ["localhost", "127.0.0.1", "::1", "[::1]", "0000:0000:0000:0000:0000:0000:0000:0001", "[0000:0000:0000:0000:0000:0000:0000:0001]"];

/// remoteHosts.ts `isLoopbackHost`: only `localhost` and the loopback literals, in any case.
pub fn is_loopback_host(host: &str) -> bool {
    LOOPBACK_HOSTS.contains(&host.to_lowercase().as_str())
}

#[cfg(test)]
mod tests;
