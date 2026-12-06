//! A remote window up to its resolved authority (P0 of port/notes.md "Remote (proposal)"): the resolve through the
//! local extension host (abstractExtensionService.ts `_resolveAuthorityInitial`, nativeExtensionService.ts
//! `_resolveExtensions`), the `status.host` entry (remoteIndicator.ts), the label formatters it names the host with
//! (labelService.ts, mainThreadLabelService.ts), the `remoteName` and `remoteConnectionState` context keys, and the
//! window commands a resolver extension calls (workspaceCommands.ts `vscode.newWindow`, `vscode.openFolder`;
//! remoteIndicator.ts `workbench.action.remote.close`). No remote agent connection exists yet (P1): a resolved window
//! ends `disconnected` with a notification that says so. A local window has no entry, `remoteName` and
//! `remoteConnectionState` empty, and only in a virtual workspace "Close Remote Connection", as upstream does.

use std::collections::HashMap;
use std::time::Instant;

use gpui::{AsyncWindowContext, Context, WeakEntity, Window};
use serde_json::{Value, json};

use super::Workbench;
use super::command_line::FilesToOpen;
use super::lifecycle::ShutdownReason;
use super::workspace_actions::OpenConfig;
use crate::commands::Outcome;
use crate::main_thread_status_bar::StatusEntry;
use crate::remote_authority::{self, ConnectTo, ErrorCode, ResolvedAuthority, ResolverError, remote_name};

const CLOSE_REMOTE_COMMAND_ID: &str = "workbench.action.remote.close";

#[derive(Default)]
pub(crate) struct Remote {
    /// environmentService.ts `remoteAuthority`.
    pub authority: Option<String>,
    pub state: ConnectionState,
    /// abstractExtensionService.ts `_resolveAuthorityInitial` runs once: started by the first host handshake.
    resolve_started: bool,
    /// mainThreadLabelService.ts: the formatters extensions registered, by handle.
    formatters: Vec<(u64, Value)>,
    /// labelService.ts `formatters` as the service starts: the profile's cached ones (`storedFormatters`).
    cached_formatters: Vec<Value>,
    /// remoteIndicator.ts `updateRemoteStatusIndicator`'s host label, truncated: computed as the authority, the
    /// formatters or the extensions contributing them change (`onDidChangeFormatters`), not on every render.
    host_label: Option<String>,
}

/// labelService.ts `storedFormattersMemento`: `Memento('cachedResourceLabelFormatters2')` in StorageScope.PROFILE.
const FORMATTER_CACHE_KEY: &str = "memento/cachedResourceLabelFormatters2";
/// labelService.ts `FORMATTER_CACHE_SIZE`.
const FORMATTER_CACHE_SIZE: usize = 50;

/// `nls.localize` of a `module#key`.
fn localize(key: &str, english: &str) -> String {
    crate::nls::localize_key(Some(key), english).into_owned()
}

/// remoteIndicator.ts `remoteConnectionState` of a remote window.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ConnectionState {
    #[default]
    Initializing,
    Disconnected,
}

impl Workbench {
    pub(super) fn register_remote_commands(&mut self) {
        // remoteIndicator.ts "Close Remote Connection" (`openWindow({ forceReuseWindow: true, remoteAuthority: null })`):
        // this window again, local and empty. Its palette entry is the reference's, shown with `remoteName` or
        // `virtualWorkspace`, so a local virtual workspace closes into an empty local window too.
        self.commands.register(CLOSE_REMOTE_COMMAND_ID, |workbench, _, window, cx| workbench.open_remote_window(&OpenConfig::default(), true, FilesToOpen::default(), window, cx));
    }

    /// `hostService.openWindow({ remoteAuthority, forceReuseWindow })` of an empty window on `config`'s authority,
    /// profile and recent entry. `files` holds no paths before the connection (P1), only a command line's `--wait`
    /// marker, which the window deletes as it closes.
    pub(super) fn open_remote_window(&mut self, config: &OpenConfig, reuse: bool, files: FilesToOpen, window: &mut Window, cx: &mut Context<Self>) -> Outcome {
        if !reuse {
            // After this window's update, so the new window's state can read this one's (windowsStateHandler.ts
            // `doGetNewWindowState` of `window.newWindowDimensions`), as `open_command_line_window` does.
            let request = config.window_request(files);
            cx.defer(move |cx| super::host::open_request(request, cx));
            return Outcome::done();
        }
        self.relaunch_with(ShutdownReason::Load, None, files, config, window, cx)
    }

    /// workbench/common/contextkeys.ts `RemoteNameContext` and remoteIndicator.ts `remoteConnectionState`.
    pub(super) fn remote_context(&self, context: &mut HashMap<String, Value>) {
        context.insert("remoteName".into(), json!(self.remote.authority.as_deref().map(remote_name).unwrap_or_default()));
        // `RawContextKey('remoteConnectionState', '')`: empty in a local window.
        let state = match (&self.remote.authority, self.remote.state) {
            (None, _) => "",
            (Some(_), ConnectionState::Initializing) => "initializing",
            (Some(_), ConnectionState::Disconnected) => "disconnected",
        };
        context.insert("remoteConnectionState".into(), json!(state));
    }

    /// nativeExtensionService.ts `_resolveExtensions` of a remote window, once the local host runs: resolve with
    /// retries, then the connection, which P0 does not have.
    /// The first host handshake while the window is `Initializing` resolves, whichever start it is.
    pub(crate) fn resolve_remote_authority(&mut self, window: &Window, cx: &Context<Self>) {
        let Some(authority) = self.remote.authority.clone().filter(|_| !self.remote.resolve_started && self.remote.state == ConnectionState::Initializing) else { return };
        self.remote.resolve_started = true;
        cx.spawn_in(window, async move |this, cx| {
            let attempt_cx = cx.clone();
            let result = remote_authority::resolve_initial(|attempt| resolve_with_logging(this.clone(), attempt_cx.clone(), authority.clone(), attempt)).await;
            let _ = this.update(cx, |workbench, cx| workbench.remote_authority_resolved(result, cx));
        })
        .detach();
    }

    fn remote_authority_resolved(&mut self, result: Result<ResolvedAuthority, ResolverError>, cx: &mut Context<Self>) {
        self.remote.state = ConnectionState::Disconnected;
        // remoteAgentService.ts `RemoteConnectionFailureNotificationContribution`, unless the resolver handled it
        // (`RemoteAuthorityResolverError.isHandled`: `NotAvailable(message, true)`).
        let error = match result {
            Ok(resolved) => Some(format!("Remote connections are not supported yet: RSCode cannot connect to the remote extension host server at {}", resolved.connect_to)),
            Err(error) if error.handled => None,
            Err(error) => Some(error.message),
        };
        if let Some(error) = error {
            self.notify_error(connection_error(&error));
        }
        cx.notify();
    }

    /// remoteIndicator.ts `status.host` of a remote window, leftmost (priority Infinity).
    pub(super) fn remote_status_entry(&self) -> Option<StatusEntry> {
        const NLS: &str = "vs/workbench/contrib/remote/browser/remoteIndicator";
        let host_label = self.remote.host_label.as_deref()?;
        // A disconnected window's entry has no tooltip of its own.
        let (text, tooltip, show_progress) = match self.remote.state {
            ConnectionState::Initializing => {
                let opening = localize(&format!("{NLS}#host.open"), "Opening Remote...");
                (opening.clone(), Some(opening), true)
            }
            ConnectionState::Disconnected => (format!("$(alert) {}", localize(&format!("{NLS}#disconnectedFrom"), "Disconnected from {0}").replace("{0}", host_label)), None, false),
        };
        Some(StatusEntry {
            entry_id: "status.host".into(),
            extension_id: None,
            id: "status.host".into(),
            name: localize(&format!("{NLS}#remoteHost"), "Remote Host"),
            text,
            tooltip,
            // remoteIndicator.ts runs `workbench.action.remote.showMenu`, which is not ported: no command, rather than
            // one that closes the connection on a click.
            command: None,
            color: None,
            background_color: None,
            kind: Some("remote"),
            align_left: true,
            priority: f64::INFINITY,
            secondary: 0,
            show_progress,
        })
    }

    /// labelService.ts: the formatters the profile cached (`this.storedFormatters?.formatters?.slice() || []`).
    pub(super) fn load_cached_label_formatters(&mut self) {
        let stored = self.profile_storage.lock().unwrap().get(FORMATTER_CACHE_KEY).and_then(|text| serde_json::from_str::<Value>(text).ok());
        self.remote.cached_formatters = stored.and_then(|stored| stored["formatters"].as_array().cloned()).unwrap_or_default();
        self.update_remote_host_label();
    }

    /// remoteIndicator.ts `updateRemoteStatusIndicator` on `labelService.onDidChangeFormatters`: labelService.ts
    /// `getHostLabel`, the formatter's `workspaceSuffix`, else the authority.
    pub(crate) fn update_remote_host_label(&mut self) {
        self.remote.host_label = self.remote.authority.as_deref().map(|authority| {
            let host_label = self.find_label_formatting(remote_authority::REMOTE_SCHEME, authority).and_then(|formatting| formatting["workspaceSuffix"].as_str().filter(|suffix| !suffix.is_empty()).map(String::from)).unwrap_or_else(|| authority.to_owned());
            truncate(&host_label, REMOTE_STATUS_LABEL_MAX_LENGTH)
        });
    }

    /// mainThreadLabelService.ts `$registerResourceLabelFormatter`: an extension's formatter wins over the contributed
    /// ones of the same authority (`priority = true`), and the profile caches it (`registerCachedFormatter`).
    pub(crate) fn register_label_formatter(&mut self, args: &[Value], cx: &mut Context<Self>) -> Outcome {
        let (Some(handle), Some(formatter)) = (args.first().and_then(Value::as_u64), args.get(1)) else { return Outcome::done() };
        let mut formatter = formatter.clone();
        formatter["priority"] = json!(true);
        self.cache_label_formatter(&formatter);
        self.remote.formatters.push((handle, formatter));
        self.update_remote_host_label();
        cx.notify();
        Outcome::done()
    }

    /// labelService.ts `registerCachedFormatter`: the formatter first in the profile's cache, replacing the one of its
    /// scheme and authority, else the last one of a full cache.
    fn cache_label_formatter(&self, formatter: &Value) {
        let mut storage = self.profile_storage.lock().unwrap();
        let mut stored = storage.get(FORMATTER_CACHE_KEY).and_then(|text| serde_json::from_str::<Value>(text).ok()).filter(Value::is_object).unwrap_or_else(|| json!({}));
        let mut list = stored["formatters"].as_array().cloned().unwrap_or_default();
        let mut replace = list.iter().position(|cached| cached["scheme"] == formatter["scheme"] && cached["authority"] == formatter["authority"]);
        if replace.is_none() && list.len() >= FORMATTER_CACHE_SIZE {
            replace = Some(FORMATTER_CACHE_SIZE - 1);
        }
        if let Some(replace) = replace {
            list.remove(replace);
        }
        list.insert(0, formatter.clone());
        stored["formatters"] = Value::Array(list);
        storage.set(FORMATTER_CACHE_KEY, stored.to_string());
    }

    /// mainThreadLabelService.ts disposed with its extension host: the host's registrations go, the profile's cache
    /// stays.
    pub(super) fn dispose_label_formatters(&mut self) {
        self.remote.formatters.clear();
        self.update_remote_host_label();
    }

    pub(crate) fn unregister_label_formatter(&mut self, args: &[Value], cx: &mut Context<Self>) -> Outcome {
        let handle = args.first().and_then(Value::as_u64);
        self.remote.formatters.retain(|(registered, _)| Some(*registered) != handle);
        self.update_remote_host_label();
        cx.notify();
        Outcome::done()
    }

    /// labelService.ts `findFormatting`: of the cached, contributed (`resourceLabelFormatters`) and registered
    /// formatters of the scheme, in that order, one without authority, else the longest matching authority glob, a later `priority` one winning a tie.
    fn find_label_formatting(&self, scheme: &str, authority: &str) -> Option<&Value> {
        let contributed = self.extensions.iter().flat_map(|extension| extension.description["contributes"]["resourceLabelFormatters"].as_array().into_iter().flatten());
        let registered = self.remote.formatters.iter().map(|(_, formatter)| formatter);
        let formatters = self.remote.cached_formatters.iter().chain(contributed).chain(registered);
        let mut best: Option<&Value> = None;
        for formatter in formatters {
            // A `home` formatter (string or template uri) labels paths under that home, not the authority.
            let home = &formatter["home"];
            if !(home.is_null() || *home == false || *home == "") || formatter["scheme"].as_str() != Some(scheme) {
                continue;
            }
            let priority = formatter["priority"] == true;
            let Some(pattern) = formatter["authority"].as_str().filter(|pattern| !pattern.is_empty()) else {
                if best.is_none() || priority {
                    best = Some(formatter);
                }
                continue;
            };
            let best_authority = best.and_then(|best| best["authority"].as_str()).filter(|authority| !authority.is_empty());
            let wins = best_authority.is_none_or(|best| pattern.len() > best.len() || (pattern.len() == best.len() && priority));
            if wins && files::glob::match_pattern(pattern, authority, files::glob::Options { ignore_case: true, ..Default::default() }) {
                best = Some(formatter);
            }
        }
        best.map(|formatter| &formatter["formatting"])
    }
}

/// remoteIndicator.ts `REMOTE_STATUS_LABEL_MAX_LENGTH`.
const REMOTE_STATUS_LABEL_MAX_LENGTH: usize = 40;

/// strings.ts `truncate`: the first `max` UTF-16 code units (`value.length`, `substr`) and an ellipsis.
fn truncate(text: &str, max: usize) -> String {
    let units: Vec<u16> = text.encode_utf16().collect();
    match units.len() > max {
        true => format!("{}…", String::from_utf16_lossy(&units[..max])),
        false => text.to_owned(),
    }
}

/// remoteAgentService.ts `RemoteConnectionFailureNotificationContribution`'s message.
fn connection_error(error: &str) -> String {
    localize("vs/workbench/services/remote/electron-browser/remoteAgentService#connectionError", "Failed to connect to the remote extension host server (Error: {0})").replace("{0}", error)
}

/// abstractExtensionService.ts `_resolveAuthorityWithLogging` over `_resolveAuthority`: an authority without `+` is a
/// direct `host:port` (nativeExtensionService.ts), any other goes to the local host's `$resolveAuthority`.
async fn resolve_with_logging(this: WeakEntity<Workbench>, mut cx: AsyncWindowContext, authority: String, attempt: u32) -> Result<ResolvedAuthority, ResolverError> {
    let prefix = remote_name(&authority).to_owned();
    let started = Instant::now();
    let log = |cx: &mut AsyncWindowContext, level: u8, message: String| {
        eprintln!("[remote] {message}");
        let _ = this.update(cx, |workbench, _| workbench.output.log_window(level, &message));
    };
    log(&mut cx, 3, format!("Invoking resolveAuthority({prefix})..."));
    crate::perf::mark(&format!("code/willResolveAuthority/{prefix}"));
    let result = match authority.contains('+') {
        false => resolve_direct(this.clone(), &mut cx, &authority).await,
        true => match this.update(&mut cx, |workbench, _| workbench.host.call("ExtHostExtensionService", "$resolveAuthority", vec![json!(authority), json!(attempt)])) {
            Ok(reply) => remote_authority::parse_result(reply.await.unwrap_or_else(|_| Err(json!({ "message": "Cannot resolve authority" })))),
            Err(_) => Err(ResolverError { message: "Cannot resolve authority".into(), code: ErrorCode::Unknown, handled: false }),
        },
    };
    let elapsed = started.elapsed().as_millis();
    match &result {
        Ok(resolved) => {
            crate::perf::mark(&format!("code/didResolveAuthorityOK/{prefix}"));
            log(&mut cx, 3, format!("resolveAuthority({prefix}) returned '{}' after {elapsed} ms", resolved.connect_to));
        }
        Err(error) => {
            crate::perf::mark(&format!("code/didResolveAuthorityError/{prefix}"));
            log(&mut cx, 5, format!("resolveAuthority({prefix}) returned an error after {elapsed} ms: {}", error.message));
        }
    }
    result
}

/// nativeExtensionService.ts `_resolveAuthority` of `<host>:<port>`: a host that is not loopback connects only once
/// the user allows it (`_confirmDirectRemoteConnection`), since the authority can come from an untrusted source.
async fn resolve_direct(this: WeakEntity<Workbench>, cx: &mut AsyncWindowContext, authority: &str) -> Result<ResolvedAuthority, ResolverError> {
    const NLS: &str = "vs/workbench/services/extensions/electron-browser/nativeExtensionService";
    // A thrown `Error`, not a resolver error: `_resolveAuthorityInitial` retries it as an Unknown one.
    let (host, port) = remote_authority::parse_authority_with_port(authority).map_err(|message| ResolverError { message, code: ErrorCode::Unknown, handled: false })?;
    if !remote_authority::is_loopback_host(host) {
        let format = |key: &str, english: &str| localize(&format!("{NLS}#{key}"), english).replace("{0}", host).replace("{1}", &port.to_string());
        let message = format("remoteConnectionConfirm", "Allow connecting to the remote server '{0}:{1}'?");
        let detail = format("remoteConnectionConfirmDetail", "Code is about to connect to '{0}:{1}' to host a remote extension host. Only continue if you trust this server, as it will be able to run code and access files on your behalf.");
        let connect = format("remoteConnectionConfirmButton", "Connect");
        let answer = this.update_in(cx, |_, window, cx| crate::dialog::show_message_box(window, crate::dialog::InTests::Confirm, gpui::PromptLevel::Warning, &message, Some(&detail), &[connect.as_str(), &localize("vs/platform/dialogs/common/dialogs#cancelButton", "Cancel")], None, cx));
        let confirmed = match answer {
            Ok(answer) => matches!(answer.await, Ok((0, _))),
            Err(_) => false,
        };
        if !confirmed {
            return Err(ResolverError { message: format("remoteConnectionRejected", "Connection to '{0}:{1}' was not allowed."), code: ErrorCode::NotAvailable, handled: false });
        }
    }
    // remoteHosts.ts `parseAuthority` keeps an IPv6 host's brackets.
    Ok(ResolvedAuthority { authority: authority.to_owned(), connect_to: ConnectTo::WebSocket { host: host.to_owned(), port }, connection_token: None })
}

#[cfg(test)]
mod tests;
