//! `workbench.action.restartExtensionHost` and the restart a profile switch needs (`stopExtensionHosts`, then
//! `startExtensionHosts`): the host is told to terminate, what it registered in the workbench is disposed as each
//! MainThread* `dispose` does, and a new host starts with the window's current extensions, settings and storage.

use crate::nls::localize_key;
use config::configuration::Overrides;
use exthost::WakingSender;
use exthost::extension_development::ExtensionDevelopment;
use exthost::extension_management::add_user_extensions;
use exthost::scan::ScannedExtension;
use exthost::session::ForwardedRequest;
use futures::StreamExt;
use futures::channel::mpsc::UnboundedReceiver;
use gpui::{App, Context, PromptLevel, Task, Window};
use serde_json::Value;

use super::Workbench;
use super::host_requests::uri_parts;
use crate::commands::Outcome;
use crate::extension_host_start::HostStart;
use crate::main_thread::HostRequest;
use crate::markers::ReadOptions;


impl Workbench {
    pub(super) fn register_extension_host_commands(&mut self) {
        self.commands.register("workbench.action.restartExtensionHost", |workbench, _, window, cx| {
            workbench.restart_extension_host(&localize_key(Some("vs/workbench/services/extensions/electron-browser/nativeExtensionService#restartExtensionHost.reason"), "An explicit request"), window, cx);
            Outcome::done()
        });
    }

    /// `stopExtensionHosts` then, unless vetoed, `startExtensionHosts`, with the user extensions of the current profile.
    pub(crate) fn restart_extension_host(&mut self, reason: &str, window: &mut Window, cx: &mut Context<Self>) {
        let stopped = self.stop_extension_hosts(reason, window, cx);
        cx.spawn_in(window, async move |workbench, cx| {
            if stopped.await {
                let _ = workbench.update_in(cx, |workbench, window, cx| workbench.start_extension_hosts(window, cx));
            }
        })
        .detach();
    }

    /// abstractExtensionService.ts `_doStopExtensionHostsWithVeto`: the `onWillStop` listeners veto, a veto asks to
    /// restart anyway; true when the host stopped.
    pub(crate) fn stop_extension_hosts(&mut self, reason: &str, window: &mut Window, cx: &mut Context<Self>) -> Task<bool> {
        if self.extension_hosts_stopping {
            return Task::ready(false);
        }
        let mut vetoes = Vec::new();
        // debugService.ts
        if !self.debug.sessions.is_empty() {
            vetoes.push(localize_key(Some("vs/workbench/contrib/debug/browser/debugService#active debug session"), "A debug session is still running that would terminate.").into_owned());
        }
        // mainThreadCustomEditors.ts `MainThreadCustomEditorModel` of an editable document.
        for document in self.webview_panels.custom_editors.documents.iter().filter(|document| document.editable) {
            let name = uri_parts(&document.resource).ok().and_then(|(_, path)| path.file_name().map(|name| name.to_string_lossy().into_owned())).unwrap_or_default();
            vetoes.push(crate::nls::localize_args("vs/workbench/api/browser/mainThreadCustomEditors#vetoExtHostRestart", "An extension provided editor for '{0}' is still open that would close otherwise.", &[&name]));
        }
        // customTextEditorModel.ts
        for panel in self.webview_panels.panels.iter().filter(|panel| panel.editor.is_some()) {
            vetoes.push(crate::nls::localize_args("vs/workbench/contrib/customEditor/common/customTextEditorModel#vetoExtHostRestart", "An extension provided text editor for '{0}' is still open that would close otherwise.", &[&panel.title]));
        }
        // notebookEditorInput.ts: a dirty notebook vetoes unless it saves.
        let dirty: Vec<String> = self.host.notebooks.models.iter().filter(|model| model.dirty).map(|model| model.uri_string()).collect();
        let mut saves = Vec::new();
        for key in dirty {
            let name = key.rsplit('/').next().unwrap_or_default();
            let veto = crate::nls::localize_args("vs/workbench/contrib/notebook/common/notebookEditorInput#vetoExtHostRestart", "An extension provided notebook for '{0}' could not be saved.", &[name]);
            saves.push((self.save_notebook_editor(&key, cx), veto));
        }
        let reason = reason.to_owned();
        cx.spawn_in(window, async move |workbench, cx| {
            for (saved, veto) in saves {
                if saved.await != Ok(true) {
                    vetoes.push(veto);
                }
            }
            let mut reasons: Vec<String> = Vec::new();
            for veto in vetoes {
                if !reasons.contains(&veto) {
                    reasons.push(veto);
                }
            }
            if !reasons.is_empty() {
                eprintln!("Extension host was not stopped because of veto (stop reason: {reason}, veto reason: {})", reasons.join(", "));
                let detail = reasons.join("\n -");
                let Ok(answer) = workbench.update_in(cx, |_, window, cx| crate::dialog::show_message_box(window, crate::dialog::InTests::Confirm, PromptLevel::Warning, &localize_key(Some("vs/workbench/services/extensions/common/abstractExtensionService#extensionStopVetoMessage"), "Please confirm restart of extensions."), Some(&detail), &[&localize_key(Some("vs/workbench/services/extensions/common/abstractExtensionService#proceedAnyways"), "Restart Anyway"), &localize_key(Some("vs/platform/dialogs/common/dialogs#cancelButton"), "Cancel")], None, cx)) else { return false };
                if !matches!(answer.await, Ok((0, _))) {
                    return false;
                }
            }
            let Ok((start, drain)) = workbench.update(cx, |workbench, cx| (workbench.extension_host_starts, workbench.drain_extension_locks(cx))) else { return false };
            drain.await;
            match workbench.update(cx, |workbench, cx| {
                if workbench.extension_host_starts != start || workbench.extension_hosts_stopping {
                    return None;
                }
                Some(workbench.stop_extension_host(cx))
            }) {
                Ok(Some(stopped)) => {
                    stopped.await;
                    true
                }
                Ok(None) | Err(_) => false,
            }
        })
    }

    /// `startExtensionHosts`: a new host with the window's extensions to run.
    pub(super) fn start_extension_hosts(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let extensions = self.extensions_to_run();
        self.set_running_extensions_after_restart(extensions, cx);
        self.start_extension_host(window, cx);
    }

    /// The language feature providers of the workbench itself (the editor worker's words and links, the output's
    /// links), which no extension host owns: they outlive a host's stop.
    pub(super) fn register_builtin_providers(&mut self) {
        self.register_link_providers();
        self.register_word_based_provider();
    }

    pub(super) fn stop_extension_host(&mut self, cx: &mut Context<Self>) -> Task<()> {
        self.extension_locks.dispose(cx);
        self.host.stop_extension_host();
        self.host.started = false;
        self.host.installed_extensions_registered = false;
        self.host.folder_locations_requested = false;
        // abstractExtensionService.ts `_doStopExtensionHosts` disposes all the host managers and their registrations.
        // Both hosts must stop in a remote window: their registrations are shared by this workbench.
        self.extension_host_stopped = Some(self.extension_host_starts);
        let local = self.remote.local_host.take();
        self.remote.local_host_start = None;
        self.remote.resolve_started = false;
        // MainThreadCommands: the commands the host registered.
        for (id, registration) in std::mem::take(&mut self.extension_commands) {
            self.commands.dispose(&id, registration);
        }
        // MainThreadLanguageFeatures, MainThreadSCM, MainThreadWebview*, MainThreadUrls, MainThreadUriOpeners.
        self.language_features = Default::default();
        self.register_builtin_providers();
        self.folding_providers = Default::default();
        self.scm_extension_host_stopping();
        self.scm.model = Default::default();
        self.webview_views = Default::default();
        self.urls.handlers.clear();
        self.urls.openers.clear();
        // MainThreadLabelService.
        self.dispose_label_formatters();
        // MainThreadDiagnostics: `changeAll(owner, [])` for each owner the host used.
        let host_markers = self.diagnostics.service.read(ReadOptions::default());
        let mut owners: Vec<String> = host_markers.iter().filter(|marker| marker.origin.as_deref() == Some(super::diagnostics::EXT_HOST_ID)).map(|marker| marker.owner.clone()).collect();
        owners.dedup();
        for owner in owners {
            self.clear_markers(&owner, cx);
        }
        self.trigger_folding_model_changed(cx);
        if self.remote.authority.is_none() {
            return Task::ready(());
        }
        // Stop in reverse order (`stopAllInReverse`): keep the resolver's tunnel open until the remote
        // session has stopped. The next start resolves the authority with the new local host.
        let session = self.lifecycle.session.take();
        let local_session = self.remote.local_session.take();
        self.extension_hosts_stopping = true;
        cx.spawn(async move |workbench, cx| {
            let executor = cx.background_executor().clone();
            if let Some(session) = session {
                session.wait_for_stop(&executor).await;
            }
            if let Some(local) = local {
                local.stop_extension_host();
            }
            if let Some(session) = local_session {
                session.wait_for_stop(&executor).await;
            }
            match workbench.update(cx, |workbench, _| workbench.extension_hosts_stopping = false) {
                Ok(()) | Err(_) => {}
            }
        })
    }

    /// The installed extensions less those disabled in the profile or workspace and those an untrusted workspace
    /// turns off, as main.rs picks them at startup.
    pub(super) fn extensions_to_run(&mut self) -> Vec<ScannedExtension> {
        let viewlet = &self.extensions_viewlet;
        let mut installed = viewlet.builtins.clone();
        match viewlet.user.as_ref().map(|user| user.scan()).transpose() {
            Ok(user) => add_user_extensions(&mut installed, user.unwrap_or_default()),
            Err(error) => eprintln!("[extensions] scanning the user extensions: {error:#}"),
        }
        let development = self.development_without_tests();
        if let Some(development) = &development
            && let Err(error) = development.add_extension(&mut installed)
        {
            eprintln!("[extensions] {error:#}");
        }
        self.proposed_api.update_enabled_api_proposals(&mut installed);
        let developed = viewlet.development.clone();
        let virtual_workspace = self.virtual_workspace_configuration();
        let disabled = {
            let mut profile = self.profile_storage.lock().unwrap();
            let mut workspace = self.workspace_storage.lock().unwrap();
            super::extensions_view::disabled_at_startup(
                &installed,
                &mut profile,
                self.folder.is_some().then_some(&mut *workspace),
                &self.extensions_viewlet.disabled_in_env,
                self.extensions_viewlet.disable_all_in_env,
                &developed,
                self.extensions_viewlet.bisect.as_ref(),
                virtual_workspace.as_ref(),
            )
        };
        installed.retain(|extension| !disabled.contains(&extension.id));
        if !self.workspace_trust.is_trusted() {
            let configured = self.settings.lock().unwrap().get_value(Some("extensions.supportUntrustedWorkspaces"), &Overrides::default()).unwrap_or_default();
            let workspace = self.workspace().cloned();
            let authority = self.remote.authority.clone();
            installed.retain(|extension| crate::remote_extensions::is_resolver_for(extension, authority.as_deref()) || !crate::workspace_trust::disabled_when_untrusted(extension, workspace.as_ref(), &configured));
        }
        installed
    }

    fn set_running_extensions_after_restart(&mut self, extensions: Vec<ScannedExtension>, cx: &mut Context<Self>) {
        self.set_running_extensions_with_registry(extensions, cx);
    }

    /// The running extensions with their configuration and static status bar entries.
    /// In a connected remote window `extensions` are the local ones: the server's join them.
    pub(super) fn set_running_extensions_with_registry(&mut self, extensions: Vec<ScannedExtension>, cx: &mut Context<Self>) {
        let merged = self.with_remote_extensions(extensions.clone());
        let described: Vec<(&str, &Value)> = merged.iter().map(|extension| (extension.id.as_str(), &*extension.description)).collect();
        let before = self.model_creation_options();
        let change = self.settings.lock().unwrap().set_registry(config::registry::Registry::with_extensions(&described));
        self.observe_relaunch_settings();
        self.status_entries = crate::main_thread_status_bar::static_entries(&merged);
        self.set_running_extensions(extensions, cx);
        self.configuration_changed(&change, before, cx);
    }

    /// A new host for the window's running extensions; the old one's documents, editors and tabs are sent again.
    fn start_extension_host(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(launch) = self.host_launch.clone() else {
            self.extension_host_started(cx);
            return;
        };
        let (start, mut host) = HostStart::new(self.theme.kind, &self.languages);
        host.configuration_scopes = self.host.configuration_scopes;
        host.untitled_names_from_content = self.host.untitled_names_from_content;
        host.search_tabs = std::mem::take(&mut self.host.search_tabs);
        host.terminal_tabs = std::mem::take(&mut self.host.terminal_tabs);
        self.host = host;
        self.send_host_changes();
        let development = self.development_without_tests();
        drop(self.spawn_extension_host(start, launch, development, window, cx));
    }
}

impl Workbench {
    /// Counts a host this window starts, whose exit is reported with the returned number, and has a debug session
    /// attach to its inspector port.
    pub fn extension_host_started(&mut self, cx: &mut App) -> u32 {
        self.extension_host_starts += 1;
        super::host::attach_extension_host_session(&self.extension_host_debug, cx);
        self.extension_host_starts
    }

    /// Whether the host of `start` is the window's running one: neither replaced by a restart nor stopped, whose
    /// manager upstream disposed with its listeners.
    pub(crate) fn is_current_host(&self, start: u32) -> bool {
        start == self.extension_host_starts && self.extension_host_stopped != Some(start)
    }

    /// abstractExtensionService.ts `_onExtensionHostCrashOrExit` of the current host: `_onExtensionHostCrashed` of a
    /// local process host and nativeExtensionService.ts `_onExtensionHostExit` both run `_doStopExtensionHosts` first,
    /// which disposes what the host registered; then an extension development window closes. A host a restart
    /// replaced or `stop_extension_host` stopped does not count: upstream disposed its manager, which then fires no exit.
    /// The CLI extension-test branch of `_onExtensionHostExit` (`exit(code)`) is the session thread's own exit.
    pub fn extension_host_exited(&mut self, start: u32, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_current_host(start) && self.remote.local_host_start != Some(start) {
            return;
        }
        self.stop_extension_host(cx).detach();
        if !self.extension_development {
            return;
        }
        _ = self.execute_command("workbench.action.closeWindow", vec![], window, cx);
    }

    /// The extension under development without its tests: a restarted host does not run them again.
    fn development_without_tests(&self) -> Option<ExtensionDevelopment> {
        let development = self.development.clone()?;
        Some(ExtensionDevelopment { tests_path: None, ..development })
    }
}

/// Answers the host requests the session forwards to the workbench, each on the window's thread.
pub fn serve_host_requests(start: u32, mut requests: UnboundedReceiver<ForwardedRequest>, reply_sender: WakingSender<(u32, Result<Value, Value>)>, window: &mut Window, cx: &mut Context<Workbench>) {
    cx.spawn_in(window, async move |workbench, cx| {
        while let Some(request) = requests.next().await {
            let req = request.req;
            // A cancellation answers nothing itself; the request it cancels gets its answer. An observed call
            // was answered by the session.
            let cancel = request.method == "$cancel" || req == exthost::session::OBSERVED_REQ;
            // The same generation check answers both forwarded and blocking calls from stopped hosts.
            let Ok(outcome) = workbench.update_in(cx, |workbench, window, cx| workbench.handle_host_request_of(start, request, window, cx)) else { break };
            let result = match outcome {
                _ if cancel => continue,
                Outcome::Ready(result) => result,
                // Requests from the host may overlap, so a pending answer is awaited off this loop.
                Outcome::Pending(pending) => {
                    let reply_sender = reply_sender.clone();
                    cx.background_executor()
                        .spawn(async move {
                            let _ = reply_sender.send((req, pending.await.unwrap_or(Ok(Value::Null))));
                        })
                        .detach();
                    continue;
                }
            };
            let _ = reply_sender.send((req, result));
        }
    })
    .detach();
}

/// Runs the MainThread* calls the workbench implements (`WorkbenchMainThread`) on the window's thread.
pub fn serve_main_thread_requests(start: u32, mut requests: UnboundedReceiver<HostRequest>, window: &mut Window, cx: &mut Context<Workbench>) {
    cx.spawn_in(window, async move |workbench, cx| {
        while let Some(request) = requests.next().await {
            let HostRequest { proxy, method, args, reply } = request;
            // A blocking call's answer goes back through `reply`, never by its `req`.
            let request = ForwardedRequest { req: 0, proxy, method, args };
            let result = match workbench.update_in(cx, |workbench, window, cx| workbench.handle_host_request_of(start, request, window, cx)) {
                Ok(Outcome::Ready(result)) => result,
                // A save waits on its dialogs; the session pumps meanwhile (main_thread.rs `ask_while_pumping`).
                Ok(Outcome::Pending(pending)) => pending.await.unwrap_or_else(|_| Err(exthost::main_thread::serialized_error("Canceled"))),
                Err(_) => Err(exthost::main_thread::serialized_error("Canceled")),
            };
            let _ = reply.send(result);
        }
    })
    .detach();
}

#[cfg(test)]
mod tests;


