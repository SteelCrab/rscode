//! A terminal process on the server of a remote window (remoteTerminalBackend.ts `RemotePty`): created and started off
//! the window's thread, its output and exit sent as the local pty's events, input and resizes queued until the server
//! named the process.

use std::sync::{Arc, Mutex};

use futures::channel::mpsc::UnboundedSender;
use remote::terminal::{CHAR_COUNT_ACK_SIZE, ProcessEvent, RemoteTerminals};
use serde_json::{Value, json};

use super::ShellLaunchConfig;
use super::pty::PtyEvent;

/// What every remote terminal of a window shares: the backend and the workspace the server resolves the launch in
/// (`ICreateTerminalProcessArguments` without the process's own fields).
pub struct RemoteTerminalContext {
    pub terminals: Arc<RemoteTerminals>,
    /// The server's `OperatingSystem`, for `$getDefaultSystemShell`.
    pub os: u64,
    pub workspace_id: String,
    pub workspace_name: String,
    /// `IWorkspaceFolderData[]` with `vscode-remote` uris.
    pub workspace_folders: Vec<Value>,
    /// `ICompleteTerminalConfiguration`.
    pub configuration: Value,
    pub shell_integration: bool,
}

#[derive(Default)]
struct State {
    id: Option<i64>,
    pending_input: String,
    pending_resize: Option<(u16, u16)>,
    exited: bool,
}

pub struct RemotePty {
    context: Arc<RemoteTerminalContext>,
    state: Arc<Mutex<State>>,
}

impl RemotePty {
    /// remoteTerminalBackend.ts `createProcess` then `RemotePty.start`. An empty executable is the server's default
    /// shell (terminalProfileResolverService.ts `getDefaultShell` of the remote OS).
    pub fn spawn(context: Arc<RemoteTerminalContext>, launch: &ShellLaunchConfig, cols: u16, rows: u16, events: UnboundedSender<PtyEvent>) -> RemotePty {
        let state = Arc::new(Mutex::new(State::default()));
        let pty = RemotePty { context: context.clone(), state: state.clone() };
        let executable = launch.executable.to_string_lossy().into_owned();
        let args = launch.args.clone();
        let cwd = launch.cwd.to_string_lossy().into_owned();
        let name = launch.name.clone();
        let nonce = launch.nonce.clone();
        let env = launch.env.clone();
        let launch_arguments = launch.remote_arguments.clone();
        std::thread::Builder::new()
            .name("remote-pty".into())
            .spawn(move || {
                let failed = |message: String| {
                    let _ = events.unbounded_send(PtyEvent::Data(format!("\x1b[31m{message}\x1b[0m\r\n").into_bytes()));
                    let _ = events.unbounded_send(PtyEvent::Exit(Some(1)));
                };
                let terminals = &context.terminals;
                let executable = match executable.is_empty() {
                    true => match terminals.default_system_shell(context.os) {
                        Ok(shell) => shell,
                        Err(error) => return failed(format!("The terminal process failed to launch: {error}")),
                    },
                    false => executable,
                };
                let active = context.workspace_folders.first().cloned().unwrap_or(Value::Null);
                let arguments = json!({
                    "configuration": if launch_arguments["configuration"].is_object() { &launch_arguments["configuration"] } else { &context.configuration },
                    "resolvedVariables": {},
                    "envVariableCollections": if launch_arguments["envVariableCollections"].is_array() { launch_arguments["envVariableCollections"].clone() } else { json!([]) },
                    "shellLaunchConfig": { "name": name, "executable": executable, "args": args, "env": env, "useShellEnvironment": true },
                    "workspaceId": context.workspace_id,
                    "workspaceName": context.workspace_name,
                    "workspaceFolders": context.workspace_folders,
                    "activeWorkspaceFolder": active,
                    "shouldPersistTerminal": false,
                    "options": { "shellIntegration": { "enabled": context.shell_integration, "suggestEnabled": false, "nonce": nonce }, "windowsEnableConpty": false, "windowsUseConptyDll": false },
                    "cols": cols,
                    "rows": rows,
                    "unicodeVersion": "11",
                });
                let mut arguments = arguments;
                // remoteTerminalChannel.ts revives a cwd that is not a string or undefined: no cwd is left out.
                if !cwd.is_empty() {
                    arguments["shellLaunchConfig"]["cwd"] = json!(cwd);
                }
                let id = match terminals.create_process(arguments) {
                    Ok(id) => id,
                    Err(error) => return failed(format!("The terminal process failed to launch: {error}")),
                };
                // remoteTerminalBackend.ts `RemotePty.handleData`: every CharCountAckSize characters are acknowledged.
                let unacknowledged = Mutex::new(0usize);
                let ack_terminals = terminals.clone();
                let listener_events = events.clone();
                let exited_state = state.clone();
                terminals.listen(id, move |event| match event {
                    ProcessEvent::Data(data) => {
                        let mut count = unacknowledged.lock().unwrap();
                        *count += data.encode_utf16().count();
                        if *count >= CHAR_COUNT_ACK_SIZE {
                            ack_terminals.acknowledge(id, *count);
                            *count = 0;
                        }
                        let _ = listener_events.unbounded_send(PtyEvent::Data(data.into_bytes()));
                    }
                    ProcessEvent::Ready { pid, .. } => drop(listener_events.unbounded_send(PtyEvent::Ready(pid as i32))),
                    ProcessEvent::Exit(code) => {
                        exited_state.lock().unwrap().exited = true;
                        let _ = listener_events.unbounded_send(PtyEvent::Exit(code));
                    }
                });
                match terminals.start(id) {
                    Ok(None) => {}
                    Ok(Some(message)) => return failed(message),
                    Err(error) => return failed(format!("The terminal process failed to launch: {error}")),
                }
                let mut state = state.lock().unwrap();
                state.id = Some(id);
                if !state.pending_input.is_empty() {
                    terminals.input(id, &std::mem::take(&mut state.pending_input));
                }
                if let Some((cols, rows)) = state.pending_resize.take() {
                    terminals.resize(id, cols, rows);
                }
            })
            .expect("spawn the remote pty thread");
        pty
    }

    pub fn write(&mut self, data: &[u8]) {
        let text = String::from_utf8_lossy(data);
        let mut state = self.state.lock().unwrap();
        match state.id {
            Some(id) => self.context.terminals.input(id, &text),
            None => state.pending_input.push_str(&text),
        }
    }

    pub fn resize(&self, cols: u16, rows: u16) {
        let mut state = self.state.lock().unwrap();
        match state.id {
            Some(id) => self.context.terminals.resize(id, cols, rows),
            None => state.pending_resize = Some((cols, rows)),
        }
    }

    /// node-pty `kill(signal)` of the remote shell: `$sendSignal` with the signal's name, SIGHUP as a shutdown.
    pub fn kill(&self, signal: i32) {
        let Some(id) = self.state.lock().unwrap().id else { return };
        let name = match signal {
            2 => "SIGINT",
            15 => "SIGTERM",
            9 => "SIGKILL",
            _ => return self.context.terminals.shutdown(id, true),
        };
        self.context.terminals.send_signal(id, name);
    }
}

impl Drop for RemotePty {
    fn drop(&mut self) {
        let state = self.state.lock().unwrap();
        if let (Some(id), false) = (state.id, state.exited) {
            self.context.terminals.shutdown(id, true);
        }
    }
}
