//! A remote window up to its resolved authority (P0 of port/notes.md "Remote (proposal)"): the resolve through the
//! local extension host (abstractExtensionService.ts `_resolveAuthorityInitial`, nativeExtensionService.ts
//! `_resolveExtensions`), the `status.host` entry (remoteIndicator.ts), the label formatters it names the host with
//! (labelService.ts, mainThreadLabelService.ts), the `remoteName` and `remoteConnectionState` context keys, and the
//! window commands a resolver extension calls (workspaceCommands.ts `vscode.newWindow`, `vscode.openFolder`;
//! remoteIndicator.ts `workbench.action.remote.close`), then the connection (remoteAgentService.ts): the management
//! connection, the `vscode-remote` file system the window's sessions serve, and the remote extension host, which
//! becomes the window's host while the local one keeps running the resolver and the other `ui` extensions. A local
//! window has no entry, `remoteName` and `remoteConnectionState` empty, and only in a virtual workspace "Close Remote
//! Connection", as upstream does.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Instant;

use futures::StreamExt;
use gpui::{AppContext, AsyncWindowContext, Context, WeakEntity, Window};
use serde_json::{Value, json};

use super::Workbench;
use super::command_line::FilesToOpen;
use super::lifecycle::ShutdownReason;
use super::workspace_actions::OpenConfig;
use crate::commands::Outcome;
use crate::main_thread_status_bar::StatusEntry;
use crate::remote_authority::{self, ConnectTo, ErrorCode, ResolvedAuthority, ResolverError, remote_name};

const CLOSE_REMOTE_COMMAND_ID: &str = "workbench.action.remote.close";
/// remoteIndicator.ts `REMOTE_ACTIONS_COMMAND_ID`.
const SHOW_REMOTE_MENU_COMMAND_ID: &str = "workbench.action.remote.showMenu";

/// A `statusBar/remoteIndicator` menu item.
struct RemoteMenuItem {
    command: String,
    group: String,
    order: f64,
    when: Option<crate::contextkey::Expr>,
    title: String,
    category: Option<String>,
}

#[derive(Default)]
pub(crate) struct Remote {
    /// environmentService.ts `remoteAuthority`.
    pub authority: Option<String>,
    pub state: ConnectionState,
    /// abstractExtensionService.ts `_resolveAuthorityInitial`: started by the local host's handshake.
    pub(super) resolve_started: bool,
    /// mainThreadLabelService.ts: the formatters extensions registered, by handle.
    formatters: Vec<(u64, Value)>,
    /// labelService.ts `formatters` as the service starts: the profile's cached ones (`storedFormatters`).
    cached_formatters: Vec<Value>,
    /// remoteIndicator.ts `updateRemoteStatusIndicator`'s host label, truncated: computed as the authority, the
    /// formatters or the extensions contributing them change (`onDidChangeFormatters`), not on every render.
    host_label: Option<String>,
    /// The `vscode-remote` file system the window's sessions serve, filled when the connection is up.
    pub fs_slot: exthost::main_thread_files::RemoteSlot,
    /// remoteAgentService.ts `IRemoteAgentConnection`, once connected.
    pub connection: Option<Arc<RemoteConnection>>,
    /// The local host once the remote host is the window's (`host`): it keeps the resolver and the `ui` extensions.
    pub local_host: Option<crate::host_sync::HostSync>,
    /// The start number of that local host, whose requests `handle_host_request_of` answers with `local_host`.
    pub local_host_start: Option<u32>,
    /// The local session while the remote one is the window's. It keeps the resolver's tunnel alive.
    pub(super) local_session: Option<super::lifecycle::HostSession>,
    /// Settings changes to send to the remote host when a local request returns to it.
    pub(crate) deferred_configuration_change: Option<config::model::Change>,
    /// The workbench's own watch of the remote folders (fileService.ts over the remote provider).
    watcher: Option<Arc<remote::fs::RemoteWatcher>>,
    /// tunnelService.ts: the window's forwarded ports, shared with its sessions (`$asExternalUri`).
    pub ports_slot: RemotePortsSlot,
    /// The ports `$onFoundNewCandidates` reported first, which are not forwarded on their own.
    pub(super) initial_candidates: Option<HashSet<u16>>,
    /// remoteTerminalBackend.ts: the terminals of the window start on the server once connected.
    pub terminal_context: Option<Arc<crate::terminal::remote_pty::RemoteTerminalContext>>,
    /// The server's extensions whose contributions the workbench reads beside the local ones, once their files are
    /// readable here.
    pub contributions: Option<crate::remote_extensions::RemoteContributions>,
    /// The local running extensions while `contributions` merges the remote ones into `Workbench::extensions`.
    pub local_extensions: Vec<exthost::scan::ScannedExtension>,
    /// terminalProfileService.ts `availableProfiles` of a remote window: the server's, with its default shell.
    pub terminal_profiles: Option<RemoteTerminalProfiles>,
}

/// The server's terminal profiles (`$getProfiles`) and default shell (`$getDefaultSystemShell`).
#[derive(Clone, Debug, Default)]
pub(crate) struct RemoteTerminalProfiles {
    pub profiles: Vec<crate::terminal::profiles::Profile>,
    pub system_shell: String,
}

/// An `ITerminalProfile` the server detected.
fn remote_profile(profile: &Value) -> Option<crate::terminal::profiles::Profile> {
    let args = match &profile["args"] {
        Value::Array(args) => args.iter().filter_map(|arg| arg.as_str().map(str::to_owned)).collect(),
        Value::String(arg) => vec![arg.clone()],
        _ => Vec::new(),
    };
    Some(crate::terminal::profiles::Profile {
        name: profile["profileName"].as_str()?.to_owned(),
        path: std::path::PathBuf::from(profile["path"].as_str()?),
        args,
        env: profile["env"].as_object().into_iter().flatten().map(|(key, value)| (key.clone(), value.as_str().map(str::to_owned))).collect(),
        icon: profile["icon"]["id"].as_str().or_else(|| profile["icon"].as_str()).map(str::to_owned),
        color: profile["color"].as_str().map(str::to_owned),
        override_name: profile["overrideName"] == true,
        auto_detected: profile["isAutoDetected"] == true,
        is_from_path: profile["isFromPath"] == true,
    })
}

/// remoteAgentService.ts `IRemoteAgentConnection` with what it brought: the management connection, the server's
/// environment and extensions; the management connection holds the address the resolver gave. The window's end closes it (Disconnect), so the
/// server lets go of what the window had there.
pub(crate) struct RemoteConnection {
    pub management: remote::management::Management,
    pub environment: remote::environment::Environment,
    pub client: remote::connection::Client,
    pub extensions: Vec<Value>,
    /// The text of the server's machine settings (`settingsPath`), its absence, or why it could not be read.
    pub machine_settings: Result<Option<String>, String>,
}

impl Drop for RemoteConnection {
    fn drop(&mut self) {
        self.management.close();
    }
}

/// The forwarded ports of a remote window once connected.
pub(crate) type RemotePortsSlot = Arc<std::sync::Mutex<Option<Arc<remote::tunnel::PortForwarder>>>>;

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
    Connected,
    Reconnecting,
    Disconnected,
}

impl Workbench {
    pub(super) fn register_remote_commands(&mut self) {
        // remoteIndicator.ts "Close Remote Connection" (`openWindow({ forceReuseWindow: true, remoteAuthority: null })`):
        // this window again, local and empty. Its palette entry is the reference's, shown with `remoteName` or
        // `virtualWorkspace`, so a local virtual workspace closes into an empty local window too.
        self.register_remote_extension_commands();
        self.commands.register(SHOW_REMOTE_MENU_COMMAND_ID, |workbench, _, window, cx| workbench.show_remote_menu(window, cx));
        self.register_remote_port_commands();
        self.register_download_command();
        // A lost network for the management connection: its socket drops and the reconnection runs (a check of P6).
        self.commands.register("_remote.simulateConnectionLoss", |workbench, _, _, _| {
            if let Some(connection) = &workbench.remote.connection {
                connection.management.drop_socket_for_test();
            }
            Outcome::done()
        });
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

    /// `ICompleteTerminalConfiguration` of `createProcess`, as the settings are now.
    fn remote_terminal_configuration(&self) -> Value {
        let setting = |key: &str| self.setting(key);
        json!({
            "terminal.integrated.env.windows": setting("terminal.integrated.env.windows"),
            "terminal.integrated.env.osx": setting("terminal.integrated.env.osx"),
            "terminal.integrated.env.linux": setting("terminal.integrated.env.linux"),
            "terminal.integrated.cwd": setting("terminal.integrated.cwd"),
            "terminal.integrated.detectLocale": setting("terminal.integrated.detectLocale"),
        })
    }

    /// terminalProfileService.ts `getPlatformKey`: the server's OS in a connected remote window, else this machine's.
    pub(super) fn terminal_profile_setting(&self, name: &str) -> String {
        let os = self.remote.terminal_context.as_ref().map(|context| context.os);
        let key = match os {
            Some(remote::environment::OS_WINDOWS) => "windows",
            Some(remote::environment::OS_MACINTOSH) => "osx",
            Some(_) => "linux",
            None => return crate::terminal::profiles::setting(name),
        };
        format!("terminal.integrated.{name}.{key}")
    }

    /// terminalProfileService.ts `_refreshAvailableProfilesNow` of a remote window: the server detects the profiles
    /// over `terminal.integrated.profiles.<server os>`, off the window's thread; the remote host hears of the default.
    pub(super) fn refresh_remote_terminal_profiles(&mut self, cx: &mut Context<Self>) {
        let Some(context) = self.remote.terminal_context.clone() else { return };
        let profiles = self.setting(&self.terminal_profile_setting("profiles"));
        let default_profile = self.setting(&self.terminal_profile_setting("defaultProfile"));
        let (sender, receiver) = futures::channel::oneshot::channel();
        std::thread::Builder::new()
            .name("remote-terminal-profiles".into())
            .spawn(move || {
                let detected = context.terminals.profiles(&context.workspace_id, &profiles, &default_profile, true);
                let shell = context.terminals.default_system_shell(context.os);
                drop(sender.send(detected.and_then(|detected| Ok((detected, shell?)))));
            })
            .expect("spawn the remote terminal profiles thread");
        cx.spawn(async move |this, cx| {
            let Ok(result) = receiver.await else { return };
            let _ = this.update(cx, |workbench, cx| match result {
                Ok((detected, system_shell)) => {
                    let profiles = detected.iter().filter_map(remote_profile).collect();
                    workbench.remote.terminal_profiles = Some(RemoteTerminalProfiles { profiles, system_shell });
                    workbench.send_default_terminal_profile();
                    cx.notify();
                }
                Err(error) => eprintln!("[remote] terminal profiles: {error}"),
            });
        })
        .detach();
    }

    /// baseTerminalBackend.ts `onPtyHostRequestResolveVariables`: the server's pty host asks for the variables of the
    /// profile paths it detects; this window answers those of its workspace, with `resolveAsync` and no folder (the
    /// last active `file` root, which a remote window has not).
    fn answer_remote_variable_requests(&mut self, cx: &mut Context<Self>) {
        let Some(context) = self.remote.terminal_context.clone() else { return };
        let (requests, mut requested) = futures::channel::mpsc::unbounded();
        context.terminals.on_resolve_variables(move |request| drop(requests.unbounded_send(request)));
        cx.spawn(async move |this, cx| {
            while let Some(request) = requested.next().await {
                let answered = this.update(cx, |workbench, _| {
                    if request.workspace_id != context.workspace_id {
                        return;
                    }
                    let resolved = request.texts.iter().map(|text| match workbench.resolve_variables(&Value::String(text.clone()), None) {
                        Ok(Value::String(resolved)) => resolved,
                        _ => text.clone(),
                    });
                    context.terminals.accept_resolved_variables(request.id, resolved.collect());
                });
                if answered.is_err() {
                    return;
                }
            }
        })
        .detach();
    }

    /// remoteTerminalBackend.ts `createProcess`'s workspace and configuration, as the window has them now.
    fn remote_terminal_context(&self, connection: &RemoteConnection) -> crate::terminal::remote_pty::RemoteTerminalContext {
        let folders: Vec<Value> = self.workspace().map(|workspace| workspace.folders.iter().enumerate().filter(|(_, folder)| folder.uri().scheme == remote::fs::SCHEME).map(|(index, folder)| {
            let uri = folder.uri();
            json!({ "uri": { "$mid": 1, "scheme": uri.scheme, "authority": uri.authority, "path": uri.path }, "name": folder.name, "index": index })
        }).collect()).unwrap_or_default();
        let configuration = self.remote_terminal_configuration();
        crate::terminal::remote_pty::RemoteTerminalContext {
            terminals: remote::terminal::RemoteTerminals::new(connection.management.clone()),
            os: connection.environment.os(),
            workspace_id: self.remote.authority.clone().unwrap_or_default(),
            workspace_name: self.workspace().map(|workspace| workspace.label()).unwrap_or_default(),
            workspace_folders: folders,
            configuration,
            shell_integration: self.setting("terminal.integrated.shellIntegration.enabled") == true,
        }
    }

    /// The cwd of a new remote terminal: the first remote folder's path, else the server's home (an empty cwd).
    pub(super) fn remote_terminal_cwd(&self) -> Option<std::path::PathBuf> {
        let workspace = self.workspace()?;
        let folder = workspace.folders.iter().find(|folder| folder.uri().scheme == remote::fs::SCHEME)?;
        Some(std::path::PathBuf::from(&folder.uri().path))
    }

    /// `prepare_terminal_launch` of a remote terminal: the nonce, the settings as they are now and the extensions'
    /// environment variable collections, which the server applies with shell integration (remoteTerminalChannel.ts
    /// `createProcess`).
    pub(super) fn prepare_remote_terminal_launch(&self, launch: &mut crate::terminal::ShellLaunchConfig) {
        if launch.nonce.is_empty() {
            launch.nonce = exthost::main_thread_storage::generate_uuid();
        }
        launch.remote_arguments = json!({
            "configuration": self.remote_terminal_configuration(),
            "envVariableCollections": self.terminal_view.host.environment_collections.serialized_with_descriptions(),
        });
    }

    /// A remote terminal's environment: the launch's own variables; the server adds its environment and
    /// `terminal.integrated.env.<server os>` (remoteTerminalChannel.ts `_createProcess`).
    pub(super) fn remote_terminal_environment(launch_env: &HashMap<String, Option<String>>) -> HashMap<String, String> {
        launch_env.iter().filter_map(|(key, value)| Some((key.clone(), value.clone()?))).collect()
    }

    /// A remote window still resolving or connecting, or whose remote host has not started yet.
    pub(crate) fn remote_starting(&self) -> bool {
        self.remote.authority.is_some() && match self.remote.state {
            ConnectionState::Initializing => true,
            ConnectionState::Connected => self.remote.local_host_start.is_some_and(|local| self.extension_host_starts == local),
            ConnectionState::Reconnecting | ConnectionState::Disconnected => false,
        }
    }

    /// workbench/common/contextkeys.ts `RemoteNameContext` and remoteIndicator.ts `remoteConnectionState`.
    pub(super) fn remote_context(&self, context: &mut crate::contextkey::KeyContext) {
        context.insert("remoteName".into(), json!(self.remote.authority.as_deref().map(remote_name).unwrap_or_default()));
        // `RawContextKey('remoteConnectionState', '')`: empty in a local window.
        let state = match (&self.remote.authority, self.remote.state) {
            (None, _) => "",
            (Some(_), ConnectionState::Initializing) => "initializing",
            (Some(_), ConnectionState::Connected) => "connected",
            (Some(_), ConnectionState::Reconnecting) => "reconnecting",
            (Some(_), ConnectionState::Disconnected) => "disconnected",
        };
        context.insert("remoteConnectionState".into(), json!(state));
        // tunnelModel.ts `forwardedPortsViewEnabled` ('forwardedPortsViewOnlyEnabled'), the `when` of tunnelView.ts's
        // Forward a Port and Stop Forwarding Port palette items. Upstream sets it for an extension
        // activated `onTunnel` (the built-in tunnel-forwarding, removed here) or a resolver's tunnel factory; here, once
        // the window's connection can forward ports.
        if self.remote.ports_slot.lock().unwrap().is_some() {
            context.insert("forwardedPortsViewOnlyEnabled".into(), json!(true));
        }
    }

    /// nativeExtensionService.ts `_resolveExtensions` of a remote window, once the local host runs: resolve with
    /// retries, then connect. On a restart the new local host resolves the authority again for the existing connection.
    pub(crate) fn resolve_remote_authority(&mut self, window: &Window, cx: &Context<Self>) {
        let Some(authority) = self.remote.authority.clone().filter(|_| !self.remote.resolve_started && self.remote.local_host.is_none()) else { return };
        self.remote.resolve_started = true;
        let start = self.extension_host_starts;
        // A direct connection already has the address the user approved on its first resolve.
        let direct = self.remote.connection.as_ref().filter(|_| !authority.contains('+')).map(|connection| connection.management.address.current());
        cx.spawn_in(window, async move |this, cx| {
            let result = match direct {
                Some(address) => Ok(ResolvedAuthority { authority: authority.clone(), connect_to: ConnectTo::WebSocket { host: address.host, port: address.port }, connection_token: address.connection_token }),
                None => {
                    let attempt_cx = cx.clone();
                    remote_authority::resolve_initial(|attempt| resolve_with_logging(this.clone(), attempt_cx.clone(), authority.clone(), start, attempt)).await
                }
            };
            let _ = this.update_in(cx, |workbench, window, cx| {
                if workbench.is_current_host(start) {
                    workbench.remote_authority_resolved(result, window, cx);
                }
            });
        })
        .detach();
    }

    fn remote_authority_resolved(&mut self, result: Result<ResolvedAuthority, ResolverError>, window: &mut Window, cx: &mut Context<Self>) {
        match result {
            Ok(resolved) => self.connect_remote(resolved, window, cx),
            Err(error) => {
                if let Some(connection) = &self.remote.connection {
                    connection.management.address.resolve_failed();
                }
                self.remote.state = ConnectionState::Disconnected;
                // remoteAgentService.ts `RemoteConnectionFailureNotificationContribution`, unless the resolver handled
                // it (`RemoteAuthorityResolverError.isHandled`: `NotAvailable(message, true)`).
                if !error.handled {
                    self.notify_error(connection_error(&error.message));
                }
                cx.notify();
            }
        }
    }

    /// remoteAgentService.ts `RemoteAgentConnection._createConnection` and the window's first calls on it
    /// (`getEnvironment`, remoteExtensionsScanner.ts `scanExtensions`), off the window's thread.
    fn connect_remote(&mut self, resolved: ResolvedAuthority, window: &mut Window, cx: &mut Context<Self>) {
        let Some(authority) = self.remote.authority.clone() else { return };
        let address = match resolved.connect_to {
            ConnectTo::WebSocket { host, port } => remote::connection::Address { host, port, connection_token: resolved.connection_token },
            ConnectTo::Managed { .. } => {
                if let Some(connection) = &self.remote.connection {
                    connection.management.address.resolve_failed();
                }
                self.remote.state = ConnectionState::Disconnected;
                self.notify_error(connection_error("Managed remote connections are not supported"));
                return cx.notify();
            }
        };
        // Only the extension hosts restart. The management connection, terminal backend and watches belong
        // to the window; reconnect by the address from the replacement resolver if its tunnel has moved.
        if let Some(connection) = self.remote.connection.clone() {
            connection.management.address.set(address);
            self.start_remote_extension_host(&connection, window, cx);
            return cx.notify();
        }
        // A thread of its own would wake the window's task off the test scheduler's thread: tests get no connection.
        if cfg!(test) {
            let error = anyhow::anyhow!("Tests make no connection: RSCode does not connect to the remote extension host server at WebSocket({}:{})", address.host, address.port);
            return self.remote_connected(Err(error), window, cx);
        }
        let client = remote::connection::Client { commit: crate::product::get("commit").as_str().map(String::from), quality: crate::product::quality().map(String::from) };
        let language = exthost::language_packs::nls().language.clone();
        let start = self.extension_host_starts;
        let (sender, receiver) = futures::channel::oneshot::channel();
        std::thread::Builder::new()
            .name("remote-connect".into())
            .spawn(move || drop(sender.send(connect_blocking(address, client, &authority, &language))))
            .expect("spawn the remote connect thread");
        cx.spawn_in(window, async move |this, cx| {
            let result = receiver.await.unwrap_or_else(|_| Err(anyhow::anyhow!("The connection was canceled")));
            let _ = this.update_in(cx, |workbench, window, cx| {
                if workbench.is_current_host(start) {
                    workbench.remote_connected(result, window, cx);
                }
            });
        })
        .detach();
    }

    fn remote_connected(&mut self, result: anyhow::Result<RemoteConnection>, window: &mut Window, cx: &mut Context<Self>) {
        let connection = match result {
            Ok(connection) => Arc::new(connection),
            Err(error) => {
                self.remote.state = ConnectionState::Disconnected;
                let message = format!("{error:#}");
                eprintln!("[remote] {message}");
                self.output.log_window(5, &format!("[remote] {message}"));
                self.notify_error(connection_error(&message));
                return cx.notify();
            }
        };
        if connection.environment.is_unsupported_glibc() {
            self.notify_error("The remote host does not meet the prerequisites for running the server (unsupported glibc)".to_owned());
        }
        eprintln!("[remote] connected: {} {} (server pid {})", self.remote.authority.as_deref().unwrap_or_default(), connection.environment.arch(), connection.environment.pid());
        let case_sensitive = connection.environment.os() == remote::environment::OS_LINUX;
        let fs = remote::fs::RemoteFileSystem::new(connection.management.clone(), case_sensitive);
        *self.remote.fs_slot.lock().unwrap() = Some(fs.clone());
        self.remote.state = ConnectionState::Connected;
        // Before the watcher, the terminals and the remote host read the machine settings.
        self.apply_remote_settings(&connection.extensions, &connection.machine_settings, cx);
        // remoteAgentService.ts `onDidStateChange`, on the window's thread.
        let (events, mut received) = futures::channel::mpsc::unbounded();
        connection.management.on_event(move |event| drop(events.unbounded_send(event.clone())));
        cx.spawn_in(window, async move |this, cx| {
            while let Some(event) = received.next().await {
                if this.update_in(cx, |workbench, _, cx| workbench.remote_connection_event(event, cx)).is_err() {
                    return;
                }
            }
        })
        .detach();
        // remoteAgentService.ts `addressProvider.getAddress` fires `onReconnecting` on the attempts of every
        // connection of the window; the resolve runs on the window's thread.
        let (requests, mut requested) = futures::channel::mpsc::unbounded();
        connection.management.address.on_reconnecting(move || drop(requests.unbounded_send(())));
        cx.spawn_in(window, async move |this, cx| {
            while requested.next().await.is_some() {
                if this.update(cx, |workbench, cx| workbench.resolve_authority_again(cx)).is_err() {
                    return;
                }
            }
        })
        .detach();
        // fileService.ts `registerProvider` of the `vscode-remote` provider: the Explorer and folder settings read it.
        self.file_system_providers.insert(remote::fs::SCHEME.to_owned(), false);
        self.send_readonly_states();
        self.provider_files_changed(remote::fs::SCHEME, None, cx);
        self.watch_remote_folders(fs, window, cx);
        self.remote.terminal_context = Some(Arc::new(self.remote_terminal_context(&connection)));
        self.answer_remote_variable_requests(cx);
        self.refresh_remote_terminal_profiles(cx);
        *self.remote.ports_slot.lock().unwrap() = Some(remote::tunnel::PortForwarder::new(connection.management.address.clone(), connection.client.clone()));
        self.remote.connection = Some(connection.clone());
        self.start_remote_extension_host(&connection, window, cx);
        // terminalService.ts `_reconnectToRemoteTerminals`: the stored terminals start on the server, seen by the
        // remote host; then the terminals asked for while connecting.
        self.revive_terminals(window, cx);
        self.create_pending_terminals(window, cx);
        self.offer_local_extensions_for_remote();
        cx.notify();
    }

    /// remoteConnectionHealth / remote.contribution.ts `RemoteAgentConnectionStatusListener`: the status entry follows
    /// the connection; a permanent failure says so.
    fn remote_connection_event(&mut self, event: remote::management::ConnectionEvent, cx: &mut Context<Self>) {
        use remote::management::ConnectionEvent;
        eprintln!("[remote] connection: {event:?}");
        match event {
            // Each reconnection attempt asks for a resolve of its own (`on_reconnecting`).
            ConnectionEvent::ConnectionLost { .. } => self.remote.state = ConnectionState::Reconnecting,
            ConnectionEvent::ReconnectionWait { .. } | ConnectionEvent::ReconnectionRunning { .. } => self.remote.state = ConnectionState::Reconnecting,
            ConnectionEvent::ConnectionGain { .. } => self.remote.state = ConnectionState::Connected,
            ConnectionEvent::ReconnectionPermanentFailure { message } => {
                self.remote.state = ConnectionState::Disconnected;
                // remote.contribution.ts `RemoteAgentConnectionStatusListener`: the failure dialog's Reload Window.
                let text = localize("vs/workbench/contrib/remote/browser/remote#reconnectionPermanentFailure", "Cannot reconnect. Please reload the window.");
                let mut notification = crate::notifications::Notification::new(crate::notifications::Severity::Error, format!("{text} ({message})"));
                notification.sticky = true;
                notification.primary.push(crate::notifications::Action { id: "remote.reload".into(), label: "Reload Window".into(), run: crate::notifications::Run::Command("workbench.action.reloadWindow".into(), Vec::new()) });
                self.notify(notification);
            }
        }
        cx.notify();
    }

    /// abstractExtensionService.ts `_resolveAuthorityAgain`, on a reconnection attempt's `getAddress`: the resolver (on
    /// the local host) is asked again, and its address is where the attempt goes; an SSH resolver may have opened a new
    /// tunnel on another port. Without a resolve the attempt goes on with the last address.
    fn resolve_authority_again(&mut self, cx: &mut Context<Self>) {
        let Some(connection) = self.remote.connection.clone() else { return };
        let Some(authority) = self.remote.authority.clone().filter(|authority| authority.contains('+')) else {
            return connection.management.address.resolve_failed();
        };
        // While the hosts restart, the replacement resolver's initial resolve answers the address request.
        let (Some(local), Some(start)) = (self.remote.local_host.as_ref(), self.remote.local_host_start) else { return };
        let reply = local.call("ExtHostExtensionService", "$resolveAuthority", vec![json!(authority), json!(1)]);
        cx.spawn(async move |workbench, cx| {
            let result = match reply.await {
                Ok(reply) => remote_authority::parse_result(reply),
                Err(_) => Err(ResolverError { message: "Canceled".into(), code: ErrorCode::NotAvailable, handled: true }),
            };
            if workbench.update(cx, |workbench, _| {
                if workbench.remote.local_host_start != Some(start) {
                    return;
                }
                match result {
                    Ok(ResolvedAuthority { connect_to: ConnectTo::WebSocket { host, port }, connection_token, .. }) => {
                        eprintln!("[remote] resolveAuthority({}) again: WebSocket({host}:{port})", remote_name(&authority));
                        connection.management.address.set(remote::connection::Address { host, port, connection_token });
                    }
                    Ok(_) => connection.management.address.resolve_failed(),
                    Err(error) => {
                        eprintln!("[remote] resolveAuthority({}) again failed: {}", remote_name(&authority), error.message);
                        connection.management.address.resolve_failed();
                    }
                }
            }).is_err() {
                connection.management.address.resolve_failed();
            }
        })
        .detach();
    }

    /// The workbench's watch of the workspace's remote folders: their changes refresh the Explorer and the folder
    /// settings, as a provider's changes do.
    fn watch_remote_folders(&mut self, fs: remote::fs::RemoteFileSystem, window: &mut Window, cx: &mut Context<Self>) {
        let folders: Vec<files::Resource> = self.workspace().map(|workspace| workspace.folders.iter().filter(|folder| folder.uri().scheme == remote::fs::SCHEME).map(|folder| {
            let uri = folder.uri();
            files::Resource { scheme: uri.scheme.clone(), authority: uri.authority.clone(), path: uri.path.clone(), query: String::new() }
        }).collect()).unwrap_or_default();
        if folders.is_empty() {
            return;
        }
        let (sender, mut changes) = futures::channel::mpsc::unbounded::<Vec<(files::Resource, u8)>>();
        let watcher = remote::fs::RemoteWatcher::new(fs, move |batch| drop(sender.unbounded_send(batch)));
        let excludes: Vec<String> = self.settings.lock().unwrap().get_value(Some("files.watcherExclude"), &config::configuration::Overrides::default()).and_then(|excludes| excludes.as_object().map(|excludes| excludes.iter().filter(|(_, on)| **on == true).map(|(pattern, _)| pattern.clone()).collect())).unwrap_or_default();
        for folder in &folders {
            watcher.watch(folder, true, &excludes);
        }
        self.remote.watcher = Some(watcher);
        cx.spawn_in(window, async move |this, cx| {
            while let Some(batch) = changes.next().await {
                let updated = this.update(cx, |workbench, cx| {
                    for (resource, _) in &batch {
                        workbench.provider_files_changed(&resource.scheme, Some(&resource.path), cx);
                    }
                    workbench.remote_files_changed(&batch, cx);
                    // mainThreadFileSystemEventService.ts: the workspace's changes reach the host as `$onFileEvent`.
                    let uris = |kind: u8| batch.iter().filter(|(_, change)| *change == kind).map(|(resource, _)| json!({ "$mid": 1, "scheme": resource.scheme, "authority": resource.authority, "path": resource.path, "query": resource.query })).collect::<Vec<_>>();
                    let event = json!({ "created": uris(remote::fs::CHANGE_ADDED), "changed": uris(remote::fs::CHANGE_UPDATED), "deleted": uris(remote::fs::CHANGE_DELETED) });
                    workbench.host.send("ExtHostFileSystemEventService", "$onFileEvent", vec![event]);
                });
                if updated.is_err() {
                    return;
                }
            }
        })
        .detach();
    }

    /// remoteExtensionHost.ts: the window's host from now on runs on the server, with the remote extensions whose kinds
    /// pick it. The local host goes on beside it (`local_host`) for the resolver, which holds the SSH tunnel.
    fn start_remote_extension_host(&mut self, connection: &RemoteConnection, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(authority), Some(local_launch)) = (self.remote.authority.clone(), self.host_launch.clone()) else { return };
        let runs = self.remote_host_extensions(&connection.extensions);
        eprintln!("[remote] the remote extension host runs {} of the server's {} extensions", runs.len(), connection.extensions.len());
        let launch = crate::extension_host_start::HostLaunch {
            process: crate::extension_host_start::HostProcess::Remote(Arc::new(crate::extension_host_start::RemoteLaunch {
                authority,
                address: connection.management.address.clone(),
                client: connection.client.clone(),
                environment: connection.environment.clone(),
                extensions: crate::remote_extensions::scanned(&runs),
            })),
            user_data: local_launch.user_data.clone(),
        };
        let (start, mut host) = crate::extension_host_start::HostStart::new(self.theme.kind, &self.languages);
        host.configuration_scopes = self.host.configuration_scopes;
        host.untitled_names_from_content = self.host.untitled_names_from_content;
        host.search_tabs = std::mem::take(&mut self.host.search_tabs);
        host.terminal_tabs = std::mem::take(&mut self.host.terminal_tabs);
        let local = std::mem::replace(&mut self.host, host);
        self.remote.local_host = Some(local);
        self.remote.local_host_start = Some(self.extension_host_starts);
        self.remote.local_session = self.lifecycle.session.take();
        self.send_host_changes();
        drop(self.spawn_extension_host(start, launch, None, window, cx));
        self.load_remote_contributions(connection, runs, window, cx);
        // mainThreadTunnelService.ts: the remote host looks for ports that processes listen on
        // (`remote.autoForwardPortsSource` `process`).
        self.host.send("ExtHostTunnelService", "$registerCandidateFinder", vec![json!(self.setting("remote.autoForwardPorts") != false)]);
    }

    /// The server's extensions that run on the remote host.
    fn remote_host_extensions(&self, extensions: &[Value]) -> Vec<Value> {
        let local_ids: HashSet<String> = self.local_running_extensions().iter().map(|extension| extension.id.to_lowercase()).collect();
        extensions.iter().filter(|extension| crate::remote_extensions::runs_on_remote_host(extension, &local_ids)).cloned().collect()
    }

    /// configurationService.ts in a remote window: the registry of the extensions both hosts will run, from the server's
    /// manifests, then the server's machine settings (`RemoteUserConfiguration`); a file that could not be read is an
    /// empty layer, as upstream's, and a notification.
    pub(super) fn apply_remote_settings(&mut self, extensions: &[Value], machine_settings: &Result<Option<String>, String>, cx: &mut Context<Self>) {
        let local = self.local_running_extensions().to_vec();
        let contributions = crate::remote_extensions::RemoteContributions {
            installed: extensions.iter().map(|extension| crate::remote_extensions::identifier(extension).to_lowercase()).collect(),
            running: crate::remote_extensions::scanned(&self.remote_host_extensions(extensions)),
        };
        let merged = crate::remote_extensions::merge(&local, &contributions);
        let described: Vec<(&str, &Value)> = merged.iter().map(|extension| (extension.id.as_str(), &*extension.description)).collect();
        let before = self.model_creation_options();
        let change = {
            let mut settings = self.settings.lock().unwrap();
            let registry = settings.set_registry(config::registry::Registry::with_extensions(&described));
            let content = match machine_settings {
                Ok(Some(content)) => content.clone(),
                Ok(None) | Err(_) => String::new(),
            };
            let remote = settings.set_remote_user_settings(content);
            config::model::merge_changes(&[registry, remote])
        };
        if let Err(error) = machine_settings {
            eprintln!("[remote] reading the server's machine settings: {error}");
            self.notify_warning(format!("The remote machine settings could not be read: {error}"));
        }
        self.configuration_changed(&change, before, cx);
    }

    /// The running extensions of this machine: in a connected remote window `extensions` also holds the server's.
    pub(crate) fn local_running_extensions(&self) -> &[exthost::scan::ScannedExtension] {
        match self.remote.contributions {
            Some(_) => &self.remote.local_extensions,
            None => &self.extensions,
        }
    }

    /// `local` with the remote host's extensions (abstractExtensionService.ts `_doHandleExtensionPoints` over both hosts'
    /// extensions), keeping `local` for what concerns this machine only.
    pub(super) fn with_remote_extensions(&mut self, local: Vec<exthost::scan::ScannedExtension>) -> Vec<exthost::scan::ScannedExtension> {
        let Some(contributions) = &self.remote.contributions else { return local };
        // A list that is already merged (a caller passing `extensions` back) is taken apart first.
        let local: Vec<_> = local.into_iter().filter(|extension| !contributions.running.iter().any(|remote| remote.id == extension.id && Arc::ptr_eq(&remote.description, &extension.description))).collect();
        let merged = crate::remote_extensions::merge(&local, contributions);
        self.remote.local_extensions = local;
        merged
    }

    /// The remote host's extensions become readable here off the window's thread (their files copied from the server
    /// once per version), then their contributions join the local ones.
    fn load_remote_contributions(&mut self, connection: &RemoteConnection, running: Vec<Value>, window: &mut Window, cx: &mut Context<Self>) {
        let (Some(authority), Some(launch)) = (self.remote.authority.clone(), self.host_launch.as_ref()) else { return };
        let cache = crate::remote_extensions::contributions_cache(&launch.user_data, &authority);
        let installed = connection.extensions.clone();
        let local = self.local_running_extensions().to_vec();
        let mut fs = remote::fs::RemoteFileSystem::new(connection.management.clone(), true);
        let start = self.extension_host_starts;
        let (sender, receiver) = futures::channel::oneshot::channel();
        std::thread::Builder::new()
            .name("remote-contributions".into())
            .spawn(move || drop(sender.send(crate::remote_extensions::remote_contributions(&mut fs, &installed, &running, &local, &cache))))
            .expect("spawn the remote contributions thread");
        cx.spawn_in(window, async move |this, cx| {
            let Ok(contributions) = receiver.await else { return };
            let _ = this.update(cx, |workbench, cx| {
                if !workbench.is_current_host(start) {
                    return;
                }
                eprintln!("[remote] the workbench reads the contributions of {} remote extensions", contributions.running.len());
                let local = workbench.local_running_extensions().to_vec();
                workbench.remote.contributions = Some(contributions);
                workbench.set_running_extensions_with_registry(local, cx);
            });
        })
        .detach();
    }

    /// remoteIndicator.ts `status.host`, leftmost (priority Infinity): a remote window's host and connection state; a
    /// local window's `$(remote)` "Open a Remote Window" once an extension contributes to its menu (`statusBar/
    /// remoteIndicator`; the port shows no remote UI without one, port/notes.md "Remote (proposal)").
    pub(super) fn remote_status_entry(&self) -> Option<StatusEntry> {
        const NLS: &str = "vs/workbench/contrib/remote/browser/remoteIndicator";
        let (text, tooltip, show_progress, kind) = match self.remote.host_label.as_deref() {
            None if self.remote.authority.is_none() && !self.remote_indicator_contributions().is_empty() => ("$(remote)".to_owned(), Some(localize(&format!("{NLS}#noHost.tooltip"), "Open a Remote Window")), false, None),
            None => return None,
            Some(host_label) => {
                let (text, tooltip, show_progress) = match self.remote.state {
                    ConnectionState::Initializing => {
                        let opening = localize(&format!("{NLS}#host.open"), "Opening Remote...");
                        (opening.clone(), Some(opening), true)
                    }
                    ConnectionState::Connected => (format!("$(remote) {host_label}"), Some(localize(&format!("{NLS}#host.tooltip"), "Editing on {0}").replace("{0}", host_label)), false),
                    ConnectionState::Reconnecting => (localize(&format!("{NLS}#host.reconnecting"), "Reconnecting to {0}...").replace("{0}", host_label), None, true),
                    // A disconnected window's entry has no tooltip of its own.
                    ConnectionState::Disconnected => (format!("$(alert) {}", localize(&format!("{NLS}#disconnectedFrom"), "Disconnected from {0}").replace("{0}", host_label)), None, false),
                };
                (text, tooltip, show_progress, Some("remote"))
            }
        };
        Some(StatusEntry {
            entry_id: "status.host".into(),
            extension_id: None,
            id: "status.host".into(),
            name: localize(&format!("{NLS}#remoteHost"), "Remote Host"),
            text,
            tooltip,
            command: Some(json!({ "id": SHOW_REMOTE_MENU_COMMAND_ID, "title": "" })),
            color: None,
            background_color: None,
            kind,
            align_left: true,
            priority: f64::INFINITY,
            secondary: 0,
            show_progress,
        })
    }

    /// The `statusBar/remoteIndicator` menu items the running extensions contribute, with a valid group
    /// (remoteIndicator.ts `validatedGroup`): command, group, `when`, title and category.
    fn remote_indicator_contributions(&self) -> Vec<RemoteMenuItem> {
        let valid_group = |group: &str| {
            let mut parts = group.splitn(4, '_');
            let (kind, order, name) = (parts.next(), parts.next(), parts.next());
            matches!(kind, Some("remote" | "virtualfs")) && order.is_some_and(|order| order.len() == 2 && order.bytes().all(|byte| byte.is_ascii_digit())) && name.is_some_and(|name| name.starts_with(|first: char| first.is_ascii_lowercase())) && parts.next().is_some()
        };
        let mut items = Vec::new();
        for extension in &self.extensions {
            let contributes = &extension.description["contributes"];
            for entry in contributes["menus"]["statusBar/remoteIndicator"].as_array().into_iter().flatten() {
                let (Some(command), group) = (entry["command"].as_str(), entry["group"].as_str().unwrap_or_default()) else { continue };
                let (group, order) = match group.rsplit_once('@') {
                    Some((group, order)) => (group.to_owned(), order.parse::<f64>().unwrap_or(0.)),
                    None => (group.to_owned(), 0.),
                };
                if !valid_group(&group) {
                    continue;
                }
                let declared = contributes["commands"].as_array().into_iter().flatten().find(|declared| declared["command"] == command);
                let text = |value: &Value| value.as_str().or_else(|| value["value"].as_str()).map(str::to_owned);
                let title = declared.and_then(|declared| text(&declared["title"])).unwrap_or_else(|| command.to_owned());
                let category = declared.and_then(|declared| text(&declared["category"]));
                items.push(RemoteMenuItem { command: command.to_owned(), group, order, when: entry["when"].as_str().and_then(crate::contextkey::Expr::deserialize), title, category });
            }
        }
        items
    }

    /// remoteIndicator.ts `showRemoteMenu`: the indicator menu's commands whose `when` holds, by group with the
    /// current remote's first and their category as separators, then Close Remote Connection (and Reload Window once
    /// disconnected) in a remote window.
    fn show_remote_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Outcome {
        use crate::quick_input::{Entry, Item, Kind, QuickInput};
        let context = self.key_context(window);
        let mut items: Vec<RemoteMenuItem> = self.remote_indicator_contributions().into_iter().filter(|item| item.when.as_ref().is_none_or(|when| when.evaluate(&context))).collect();
        // `matchCurrentRemote`: `remote_<order>_<remote name>_`.
        let current = self.remote.authority.as_deref().map(|authority| format!("{}_", remote_name(authority)));
        let is_current = |item: &RemoteMenuItem| {
            let name = item.group.strip_prefix("remote_").and_then(|rest| rest.get(3..));
            current.as_ref().is_some_and(|current| name.is_some_and(|name| name.starts_with(current.as_str())))
        };
        items.sort_by(|a, b| is_current(b).cmp(&is_current(a)).then_with(|| a.group.cmp(&b.group)).then_with(|| a.order.partial_cmp(&b.order).unwrap_or(std::cmp::Ordering::Equal)));
        let mut commands: Vec<String> = Vec::new();
        let mut entries = Vec::new();
        let mut last_category: Option<String> = None;
        let mut last_group: Option<String> = None;
        for item in items {
            if last_group.as_deref() != Some(item.group.as_str()) {
                if item.category != last_category {
                    entries.push(Entry::Separator(item.category.clone()));
                    last_category = item.category.clone();
                }
                last_group = Some(item.group.clone());
            }
            entries.push(Entry::Item(Item { handle: commands.len() as i64, label: item.title.clone(), ..Item::default() }));
            commands.push(item.command);
        }
        if self.remote.authority.is_some() {
            entries.push(Entry::Separator(None));
            entries.push(Entry::Item(Item { handle: commands.len() as i64, label: localize("vs/workbench/contrib/remote/browser/remoteIndicator#closeRemoteConnection.title", "Close Remote Connection"), ..Item::default() }));
            commands.push(CLOSE_REMOTE_COMMAND_ID.into());
            if self.remote.state == ConnectionState::Disconnected {
                entries.push(Entry::Item(Item { handle: commands.len() as i64, label: localize("vs/workbench/contrib/remote/browser/remoteIndicator#reloadWindow", "Reload Window"), ..Item::default() }));
                commands.push("workbench.action.reloadWindow".into());
            }
        }
        if commands.is_empty() {
            return Outcome::done();
        }
        let mut input = QuickInput::new(0, Kind::QuickPick);
        input.placeholder = Some(localize("vs/workbench/contrib/remote/browser/remoteIndicator#remoteActions", "Select an option to open a Remote Window"));
        input.set_items(entries);
        let picked = self.choose(input, window, cx);
        cx.spawn_in(window, async move |this, cx| {
            let Some(index) = picked.await.ok().and_then(Result::ok).and_then(|picked| picked.as_i64()) else { return };
            let Some(command) = commands.get(index as usize).cloned() else { return };
            let _ = this.update_in(cx, |workbench, window, cx| drop(workbench.execute_command(&command, Vec::new(), window, cx)));
        })
        .detach();
        Outcome::done()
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

/// The connection and its first calls: management connection, environment, the server's extensions.
fn connect_blocking(address: remote::connection::Address, client: remote::connection::Client, authority: &str, language: &str) -> anyhow::Result<RemoteConnection> {
    let client_id = remote::connection::generate_uuid();
    let management = remote::management::Management::connect(address, client.clone(), authority, &client_id)?;
    let environment = remote::environment::environment_data(&management, authority)?;
    remote::environment::when_extensions_ready(&management)?;
    let extensions = remote::environment::scan_extensions(&management, language, &[])?;
    let mut fs = remote::fs::RemoteFileSystem::new(management.clone(), environment.os() == remote::environment::OS_LINUX);
    let deadline = std::time::Instant::now() + MACHINE_SETTINGS_DEADLINE;
    let machine_settings = read_machine_settings(&mut fs, &remote::fs::resource(environment.uri("settingsPath")), &|| std::time::Instant::now() >= deadline);
    Ok(RemoteConnection { management, environment, client, extensions, machine_settings })
}

/// How long the connection waits for the server's machine settings before it goes on without them.
const MACHINE_SETTINGS_DEADLINE: std::time::Duration = std::time::Duration::from_secs(10);

/// configuration.ts `FileServiceBasedRemoteUserConfiguration.reload`: the server's settings file, empty when it does
/// not exist. A read that fails, or is still running when `expired` turns true, is an error.
fn read_machine_settings(fs: &mut impl files::FileSystem, settings: &files::Resource, expired: &dyn Fn() -> bool) -> Result<Option<String>, String> {
    if settings.scheme != remote::fs::SCHEME || settings.authority.is_empty() || !settings.path.starts_with('/') {
        return Err("Invalid remote settings resource".into());
    }
    if expired() {
        return Err("Reading remote settings timed out".into());
    }
    let result = fs.read_file(settings, expired);
    if expired() {
        return Err("Reading remote settings timed out".into());
    }
    match result {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(text) => Ok(Some(text)),
            Err(error) => Err(format!("Remote settings are not valid UTF-8: {error}")),
        },
        Err(error) if files::provider_code(&error) == files::FILE_NOT_FOUND => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

/// abstractExtensionService.ts `_resolveAuthorityWithLogging` over `_resolveAuthority`: an authority without `+` is a
/// direct `host:port` (nativeExtensionService.ts), any other goes to the local host's `$resolveAuthority`.
async fn resolve_with_logging(this: WeakEntity<Workbench>, mut cx: AsyncWindowContext, authority: String, start: u32, attempt: u32) -> Result<ResolvedAuthority, ResolverError> {
    if !matches!(this.update(&mut cx, |workbench, _| workbench.is_current_host(start)), Ok(true)) {
        return Err(ResolverError { message: "Canceled".into(), code: ErrorCode::NotAvailable, handled: true });
    }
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

impl Workbench {
    /// textFileEditorModelManager.ts `onDidFilesChange` of the remote provider: an open, unchanged remote file reloads
    /// when it changes on the server.
    fn remote_files_changed(&mut self, changes: &[(files::Resource, u8)], cx: &mut Context<Self>) {
        for (resource, kind) in changes {
            if *kind == remote::fs::CHANGE_DELETED {
                continue;
            }
            // editor.rs: a model of another scheme is keyed by `//authority/path`.
            let path = std::path::PathBuf::from(format!("//{}{}", resource.authority, resource.path));
            let Some(model) = self.editors.model(remote::fs::SCHEME, &path) else { continue };
            if model.is_dirty() {
                continue;
            }
            let encoding = model.document().encoding.clone();
            let read = self.host.read_file(resource.clone());
            cx.spawn(async move |workbench, cx| {
                let Ok(Ok(bytes)) = read.await else { return };
                let _ = workbench.update(cx, |workbench, cx| {
                    if workbench.editors.model(remote::fs::SCHEME, &path).is_some_and(|model| !model.is_dirty()) {
                        workbench.update_model(remote::fs::SCHEME, &path, &files::encoding::decode(&bytes, &encoding), true, cx);
                        cx.notify();
                    }
                });
            })
            .detach();
        }
    }
}

impl Workbench {
    /// simpleFileDialog.ts of a remote window (`files.simpleDialog` is how upstream opens remote files): a quick pick
    /// over the server's folders, read through the remote file system as it navigates. `folders_only` picks a folder
    /// to open in this or a new window (`vscode.openFolder`); else a file opens in an editor and a folder can be picked
    /// too.
    pub(super) fn pick_remote_and_open(&mut self, folders_only: bool, force_new_window: bool, window: &mut Window, cx: &mut Context<Self>) -> Outcome {
        use crate::quick_input::{Entry, Item, Kind, QuickInput};
        let (Some(authority), Some(connection)) = (self.remote.authority.clone(), self.remote.connection.clone()) else {
            self.notify_error("The remote connection is not ready yet.");
            return Outcome::done();
        };
        let start = self.remote_terminal_cwd().map(|path| path.to_string_lossy().into_owned()).unwrap_or_else(|| connection.environment.path("userHome").to_owned());
        cx.spawn_in(window, async move |this, cx| {
            let mut current = if start.is_empty() { "/".to_owned() } else { start };
            loop {
                let resource = files::Resource { scheme: remote::fs::SCHEME.into(), authority: authority.clone(), path: current.clone(), query: String::new() };
                let Ok(read) = this.update(cx, |workbench, _| workbench.host.read_dir(resource)) else { return };
                let mut entries = match read.await {
                    Ok(Ok(entries)) => entries,
                    Ok(Err(error)) => {
                        let _ = this.update(cx, |workbench, cx| {
                            workbench.notify_error(format!("Unable to read '{current}': {}", error.message));
                            cx.notify();
                        });
                        Vec::new()
                    }
                    Err(_) => return,
                };
                entries.retain(|(name, kind)| (kind & files::DIRECTORY != 0 || !folders_only) && !name.starts_with('.'));
                entries.sort_by(|(a, a_kind), (b, b_kind)| (b_kind & files::DIRECTORY).cmp(&(a_kind & files::DIRECTORY)).then_with(|| a.to_lowercase().cmp(&b.to_lowercase())));
                let mut items = vec![
                    Entry::Item(Item { handle: -1, label: format!("$(check) {}", if folders_only { "Open This Folder" } else { "Open This Folder in the Window" }), description: Some(current.clone()), ..Item::default() }),
                    Entry::Item(Item { handle: -2, label: "$(arrow-up) ..".into(), ..Item::default() }),
                ];
                for (index, (name, kind)) in entries.iter().enumerate() {
                    let icon = if kind & files::DIRECTORY != 0 { "$(folder)" } else { "$(file)" };
                    items.push(Entry::Item(Item { handle: index as i64, label: format!("{icon} {name}"), ..Item::default() }));
                }
                let mut input = QuickInput::new(0, Kind::QuickPick);
                input.title = Some(if folders_only { "Open Folder (Remote)".into() } else { "Open File (Remote)".into() });
                input.placeholder = Some(current.clone());
                input.set_items(items);
                let Ok(picked) = this.update_in(cx, |workbench, window, cx| workbench.choose(input, window, cx)) else { return };
                let Some(handle) = picked.await.ok().and_then(Result::ok).and_then(|picked| picked.as_i64()) else { return };
                let join = |name: &str| format!("{}/{name}", current.trim_end_matches('/'));
                match handle {
                    -2 => current = std::path::Path::new(&current).parent().map(|parent| parent.to_string_lossy().into_owned()).unwrap_or_else(|| "/".into()),
                    -1 => {
                        let uri = json!({ "$mid": 1, "scheme": remote::fs::SCHEME, "authority": authority, "path": current });
                        let _ = this.update_in(cx, |workbench, window, cx| drop(workbench.execute_command("vscode.openFolder", vec![uri, json!({ "forceNewWindow": force_new_window })], window, cx)));
                        return;
                    }
                    index => {
                        let Some((name, kind)) = entries.get(index as usize) else { return };
                        if kind & files::DIRECTORY != 0 {
                            current = join(name);
                            continue;
                        }
                        let uri = json!({ "$mid": 1, "scheme": remote::fs::SCHEME, "authority": authority, "path": join(name) });
                        let _ = this.update_in(cx, |workbench, window, cx| drop(workbench.open_with_resolver(&uri, None, json!({ "pinned": true }), window, cx)));
                        return;
                    }
                }
            }
        })
        .detach();
        Outcome::done()
    }
}

/// The OSS server has no `@vscode/vsce-sign`: without `extensions.verifySignature: false` in its machine settings
/// every gallery install fails with "Signature verification was not executed" (extensionManagementService.ts
/// `downloadExtension`), as in VSCodium. The setting goes into the server's settings file unless it is set there.
fn allow_unsigned_extensions(fs: &mut impl files::FileSystem, settings: &files::Resource) -> Result<(), String> {
    // Only a missing file is empty: a file that could not be read is not written over.
    let deadline = std::time::Instant::now() + MACHINE_SETTINGS_DEADLINE;
    let expired = || std::time::Instant::now() >= deadline;
    let original = match read_machine_settings(fs, settings, &expired) {
        Ok(text) => text,
        Err(error) => return Err(error),
    };
    let content = match &original {
        Some(text) => text.as_str(),
        None => "{}",
    };
    let mut errors = Vec::new();
    let value = config::json::parse(content, &mut errors, config::json::ParseOptions { allow_empty_content: true, ..Default::default() });
    if !errors.is_empty() {
        return Err("Remote settings contain invalid JSON".into());
    }
    match value {
        Some(Value::Object(values)) if values.contains_key("extensions.verifySignature") || config::model::get_configuration_value(&values, "extensions.verifySignature").is_some() => return Ok(()),
        Some(Value::Object(_)) | None => {}
        Some(_) => return Err("Remote settings must be a JSON object".into()),
    }
    // Edit just the setting, preserving the server's other settings and comments.
    let lines: Vec<&str> = content.lines().collect();
    let (tab_size, insert_spaces) = config::indentation::guess_indentation(&lines, 4, true);
    let eol = if content.matches("\r\n").count() * 2 > content.matches('\n').count() { "\r\n" } else { "\n" };
    let options = config::json_edit::FormattingOptions { tab_size, insert_spaces, eol: eol.into() };
    let edits = config::json_edit::set_property(content, &[config::json::Segment::Key("extensions.verifySignature".into())], Some(&json!(false)), &options);
    let content = config::json_edit::apply_edits(content, &edits);
    if original.is_none() {
        match fs.mkdir(&settings.dirname()) {
            Ok(()) => {}
            Err(error) if files::provider_code(&error) == files::FILE_EXISTS => {}
            Err(error) => return Err(error.to_string()),
        }
        return fs.write_file(settings, content.as_bytes(), true, false).map_err(|error| error.to_string());
    }
    // Detect another writer's changes before updating the file. Creating a missing file above
    // also refuses to overwrite one that appeared after the read.
    match read_machine_settings(fs, settings, &expired) {
        Ok(current) if current == original => fs.write_file(settings, content.as_bytes(), false, true).map_err(|error| error.to_string()),
        Ok(_) => Err("Remote settings changed while preparing the extension installation".into()),
        Err(error) => Err(error),
    }
}

/// extensionsActions.ts `InstallLocalExtensionsInRemoteAction`.
const INSTALL_LOCAL_IN_REMOTE: &str = "workbench.extensions.actions.installLocalExtensionsInRemote";

impl Workbench {
    pub(super) fn register_remote_extension_commands(&mut self) {
        self.commands.register(INSTALL_LOCAL_IN_REMOTE, |workbench, args, window, cx| workbench.install_local_extensions_in_remote(args.first().cloned(), window, cx));
    }

    /// The local user extensions whose kinds run them on the server and that the server does not have
    /// (extensionsActions.ts `InstallLocalExtensionsInRemoteAction.getExtensionsToInstall`).
    fn local_extensions_missing_on_remote(&self) -> Vec<String> {
        let Some(connection) = &self.remote.connection else { return Vec::new() };
        let remote: HashSet<String> = connection.extensions.iter().map(|extension| crate::remote_extensions::identifier(extension).to_lowercase()).collect();
        self.local_running_extensions()
            .iter()
            .filter(|extension| extension.description["isBuiltin"] != true && extension.has_code())
            .filter(|extension| !remote.contains(&extension.id.to_lowercase()))
            .filter(|extension| crate::remote_extensions::pick_running_location(&crate::remote_extensions::extension_kinds(&extension.description), true, true) == crate::remote_extensions::Location::Remote)
            .map(|extension| extension.id.clone())
            .collect()
    }

    /// remoteExtensionsInstaller: once connected, the local extensions that run on the server but are not installed
    /// there are offered for installation, as the Extensions view's "Install in SSH" does one by one.
    fn offer_local_extensions_for_remote(&mut self) {
        let missing = self.local_extensions_missing_on_remote();
        if missing.is_empty() {
            return;
        }
        let host = self.remote.host_label.clone().unwrap_or_default();
        let message = format!("{} local extension(s) run on the remote host but are not installed in '{host}': {}.", missing.len(), missing.join(", "));
        let mut notification = crate::notifications::Notification::new(crate::notifications::Severity::Info, message);
        notification.primary.push(crate::notifications::Action { id: "remote.installLocalExtensions".into(), label: "Install".into(), run: crate::notifications::Run::Command(INSTALL_LOCAL_IN_REMOTE.into(), vec![json!(missing)]) });
        self.notify(notification);
    }

    /// Installs local extensions on the server with its CLI (`<server> --install-extension <id>`, from its gallery and
    /// for its platform), then offers to reload the window so that the remote host runs them.
    fn install_local_extensions_in_remote(&mut self, ids: Option<Value>, window: &mut Window, cx: &mut Context<Self>) -> Outcome {
        let ids: Vec<String> = ids.and_then(|ids| serde_json::from_value(ids).ok()).unwrap_or_else(|| self.local_extensions_missing_on_remote());
        let (Some(connection), Some(context)) = (self.remote.connection.clone(), self.remote.terminal_context.clone()) else {
            self.notify_error("The remote connection is not ready yet.");
            return Outcome::done();
        };
        if ids.is_empty() {
            self.notify(crate::notifications::Notification::new(crate::notifications::Severity::Info, "All local extensions that run on the remote host are installed there."));
            return Outcome::done();
        }
        let server_name = crate::product::get("serverApplicationName").as_str().unwrap_or("rscode-server").to_owned();
        let executable = format!("{}/bin/{server_name}", connection.environment.path("appRoot").trim_end_matches('/'));
        let args: Vec<String> = ids.iter().flat_map(|id| ["--install-extension".to_owned(), id.clone()]).collect();
        let workspace_id = self.remote.authority.clone().unwrap_or_default();
        let (sender, receiver) = futures::channel::oneshot::channel();
        let terminals = context.terminals.clone();
        let settings = remote::fs::resource(connection.environment.uri("settingsPath"));
        let mut fs = remote::fs::RemoteFileSystem::new(connection.management.clone(), true);
        std::thread::Builder::new()
            .name("remote-install".into())
            .spawn(move || {
                // The running server reads its machine settings, its CLI (remoteExtensionHostAgentCli.ts) the default
                // profile's settings beside them.
                let user_settings = files::Resource { path: settings.path.replace("/Machine/settings.json", "/User/settings.json"), ..settings.clone() };
                for settings in [&settings, &user_settings] {
                    if let Err(error) = allow_unsigned_extensions(&mut fs, settings) {
                        eprintln!("[remote] preparing extension installation settings: {error}");
                    }
                }
                drop(sender.send(terminals.run(&executable, &args, None, &workspace_id)));
            })
            .expect("spawn the remote install thread");
        self.notify(crate::notifications::Notification::new(crate::notifications::Severity::Info, format!("Installing {} in the remote host...", ids.join(", "))));
        cx.spawn_in(window, async move |this, cx| {
            let result = receiver.await;
            match &result {
                Ok(Ok((code, output))) => eprintln!("[remote] install in the remote host: exit {code:?}\n{output}"),
                Ok(Err(error)) => eprintln!("[remote] install in the remote host failed: {error}"),
                Err(_) => {}
            }
            let _ = this.update(cx, |workbench, cx| {
                match result {
                    Ok(Ok((Some(0), _))) => {
                        let mut notification = crate::notifications::Notification::new(crate::notifications::Severity::Info, format!("Installed {} in the remote host. Reload the window to run them there.", ids.join(", ")));
                        notification.primary.push(crate::notifications::Action { id: "remote.reload".into(), label: "Reload Window".into(), run: crate::notifications::Run::Command("workbench.action.reloadWindow".into(), Vec::new()) });
                        workbench.notify(notification);
                    }
                    Ok(Ok((code, output))) => {
                        let tail: String = output.lines().rev().take(6).collect::<Vec<_>>().into_iter().rev().collect::<Vec<_>>().join(" ");
                        workbench.notify_error(format!("Installing the extensions in the remote host failed ({code:?}): {tail}"));
                    }
                    Ok(Err(error)) => workbench.notify_error(format!("Installing the extensions in the remote host failed: {error}")),
                    Err(_) => {}
                }
                cx.notify();
            });
        })
        .detach();
        Outcome::done()
    }
}

impl Workbench {
    /// downloadService.ts behind `_workbench.downloadResource`: the resource in a new temporary file, whose uri it
    /// answers. open-remote-ssh downloads the server with it when the host cannot (`remote.SSH.localServerDownload`).
    pub(super) fn register_download_command(&mut self) {
        self.commands.register("_workbench.downloadResource", |_, args, _, cx| {
            let Some(uri) = args.first().and_then(|uri| crate::uri::Uri::from_json(uri).ok()) else { return Outcome::error("A resource to download is needed") };
            let (sender, receiver) = futures::channel::oneshot::channel();
            let target = std::env::temp_dir().join(format!("rscode-download-{}", remote::connection::generate_uuid()));
            cx.background_spawn(async move {
                let downloaded = match uri.scheme.as_str() {
                    "file" => std::fs::copy(uri.fs_path(), &target).map(drop).map_err(anyhow::Error::from),
                    _ => exthost::request::download(&uri.to_string(false), &target),
                };
                let reply = match downloaded {
                    Ok(()) => Ok(json!({ "$mid": 1, "scheme": "file", "path": target.to_string_lossy() })),
                    Err(error) => Err(crate::commands::error_value(&format!("Downloading {} failed: {error:#}", uri.to_string(false)))),
                };
                let _ = sender.send(reply);
            })
            .detach();
            Outcome::Pending(receiver)
        });
    }
}
