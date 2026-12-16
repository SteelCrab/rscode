//! The terminals of a remote window (remoteTerminalBackend.ts and remoteTerminalChannel.ts over the server's
//! `remoteterminal` channel): the shell runs in the server's pty host, its output comes as `$onProcessDataEvent`, and
//! this side acknowledges every `CHAR_COUNT_ACK_SIZE` characters so the pty host's flow control lets it go on.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::ipc::IpcValue;
use crate::management::{Management, RemoteError, Subscription};

/// remoteTerminalChannel.ts `REMOTE_TERMINAL_CHANNEL_NAME`.
pub const CHANNEL: &str = "remoteterminal";
/// terminal.ts `FlowControlConstants.CharCountAckSize`.
pub const CHAR_COUNT_ACK_SIZE: usize = 5000;

/// What a remote process reports.
#[derive(Debug, PartialEq)]
pub enum ProcessEvent {
    /// `onProcessReady`: the shell's pid and cwd on the server.
    Ready { pid: i64, cwd: String },
    /// `onProcessData`, and the replay of a reattached process.
    Data(String),
    /// `onProcessExit`.
    Exit(Option<i32>),
}

type Listener = Box<dyn Fn(ProcessEvent) + Send>;

/// `IRequestResolveVariablesEvent`: the server's pty host asks the windows to resolve the variables of terminal
/// profile paths (terminalProfiles.ts `getValidatedProfile`, `RequestStore` with a 15 s timeout).
#[derive(Debug, PartialEq)]
pub struct ResolveVariablesRequest {
    pub id: i64,
    pub workspace_id: String,
    pub texts: Vec<String>,
}

type Resolver = Box<dyn Fn(ResolveVariablesRequest) + Send>;

/// The window's terminal backend on the server: its event listens, shared by every remote terminal.
pub struct RemoteTerminals {
    management: Management,
    listeners: Arc<Mutex<HashMap<i64, Listener>>>,
    /// Events of processes whose listener is not registered yet (created a moment ago).
    early: Arc<Mutex<HashMap<i64, Vec<ProcessEvent>>>>,
    resolver: Arc<Mutex<Option<Resolver>>>,
    _subscriptions: Vec<Subscription>,
}

fn dispatch(listeners: &Mutex<HashMap<i64, Listener>>, early: &Mutex<HashMap<i64, Vec<ProcessEvent>>>, id: i64, event: ProcessEvent) {
    let listeners = listeners.lock().unwrap();
    match listeners.get(&id) {
        Some(listener) => listener(event),
        None => early.lock().unwrap().entry(id).or_default().push(event),
    }
}

fn accept_resolved_variables(management: &Management, id: i64, resolved: Vec<String>) {
    management.call_with(CHANNEL, "$acceptPtyHostResolvedVariables", IpcValue::Array(vec![IpcValue::Int(id as i32), IpcValue::Json(Value::from(resolved))]), |result| {
        if let Err(error) = result {
            eprintln!("[remote terminal] {error}");
        }
    });
}

impl RemoteTerminals {
    pub fn new(management: Management) -> Arc<Self> {
        let listeners: Arc<Mutex<HashMap<i64, Listener>>> = Arc::default();
        let early: Arc<Mutex<HashMap<i64, Vec<ProcessEvent>>>> = Arc::default();
        let listen = |event: &str, parse: fn(&Value) -> Option<ProcessEvent>| {
            let (listeners, early) = (listeners.clone(), early.clone());
            management.listen(CHANNEL, event, IpcValue::Undefined, move |value| {
                let value = value.into_json();
                let Some(id) = value["id"].as_i64() else { return };
                if let Some(event) = parse(&value["event"]) {
                    dispatch(&listeners, &early, id, event);
                }
            })
        };
        // baseTerminalBackend.ts `onPtyHostRequestResolveVariables`: the window answers; without one yet, the texts as
        // they are, rather than leave the profiles waiting for the timeout.
        let resolver: Arc<Mutex<Option<Resolver>>> = Arc::default();
        let resolve = {
            let (resolver, answering) = (resolver.clone(), management.clone());
            management.listen(CHANNEL, "$onPtyHostRequestResolveVariablesEvent", IpcValue::Undefined, move |value| {
                let value = value.into_json();
                let Some(id) = value["requestId"].as_i64() else { return };
                let texts: Vec<String> = value["originalText"].as_array().into_iter().flatten().map(|text| text.as_str().unwrap_or_default().to_owned()).collect();
                let request = ResolveVariablesRequest { id, workspace_id: value["workspaceId"].as_str().unwrap_or_default().to_owned(), texts };
                match resolver.lock().unwrap().as_ref() {
                    Some(resolver) => resolver(request),
                    None => accept_resolved_variables(&answering, request.id, request.texts),
                }
            })
        };
        let subscriptions = vec![
            resolve,
            listen("$onProcessDataEvent", |event| {
                let data = event.as_str().or_else(|| event["data"].as_str())?;
                Some(ProcessEvent::Data(data.to_owned()))
            }),
            listen("$onProcessReadyEvent", |event| Some(ProcessEvent::Ready { pid: event["pid"].as_i64().unwrap_or_default(), cwd: event["cwd"].as_str().unwrap_or_default().to_owned() })),
            listen("$onProcessExitEvent", |event| Some(ProcessEvent::Exit(event.as_i64().map(|code| code as i32)))),
            listen("$onProcessReplayEvent", |event| {
                let data: String = event["events"].as_array().into_iter().flatten().filter_map(|chunk| chunk["data"].as_str()).collect();
                Some(ProcessEvent::Data(data))
            }),
        ];
        Arc::new(RemoteTerminals { management, listeners, early, resolver, _subscriptions: subscriptions })
    }

    /// The window's answer to the pty host's variable requests; it calls `accept_resolved_variables`.
    pub fn on_resolve_variables(&self, resolver: impl Fn(ResolveVariablesRequest) + Send + 'static) {
        *self.resolver.lock().unwrap() = Some(Box::new(resolver));
    }

    /// `$acceptPtyHostResolvedVariables(requestId, resolved)`.
    pub fn accept_resolved_variables(&self, id: i64, resolved: Vec<String>) {
        accept_resolved_variables(&self.management, id, resolved);
    }

    fn call(&self, command: &str, args: Vec<IpcValue>) -> Result<Value, RemoteError> {
        Ok(self.management.call(CHANNEL, command, IpcValue::Array(args))?.into_json())
    }

    fn notify(&self, command: &str, args: Vec<IpcValue>) {
        self.management.call_with(CHANNEL, command, IpcValue::Array(args), |result| {
            if let Err(error) = result {
                eprintln!("[remote terminal] {error}");
            }
        });
    }

    /// `$getDefaultSystemShell(os)`.
    pub fn default_system_shell(&self, os: u64) -> Result<String, RemoteError> {
        Ok(self.call("$getDefaultSystemShell", vec![IpcValue::Int(os as i32)])?.as_str().unwrap_or("/bin/sh").to_owned())
    }

    /// `$getProfiles(workspaceId, profiles, defaultProfile, includeDetectedProfiles)`: terminalProfiles.ts
    /// `detectAvailableProfiles` on the server, over the window's `terminal.integrated.profiles.<server os>`.
    pub fn profiles(&self, workspace_id: &str, profiles: &Value, default_profile: &Value, include_detected: bool) -> Result<Vec<Value>, RemoteError> {
        let optional = |value: &Value| if value.is_null() { IpcValue::Undefined } else { IpcValue::Json(value.clone()) };
        let args = vec![IpcValue::String(workspace_id.to_owned()), optional(profiles), optional(default_profile), IpcValue::Json(Value::Bool(include_detected))];
        Ok(self.call("$getProfiles", args)?.as_array().cloned().unwrap_or_default())
    }

    /// `$createProcess(ICreateTerminalProcessArguments)`: the persistent id of a process that has not started yet.
    pub fn create_process(&self, arguments: Value) -> Result<i64, RemoteError> {
        // remoteTerminalChannel.ts passes the arguments object itself, where the other calls take an array.
        let result = self.management.call(CHANNEL, "$createProcess", IpcValue::Json(arguments))?.into_json();
        result["persistentTerminalId"].as_i64().ok_or_else(|| RemoteError { name: "Error".into(), message: "The server created no terminal".into() })
    }

    /// Delivers `id`'s events to `listener`, those that came already first.
    pub fn listen(&self, id: i64, listener: impl Fn(ProcessEvent) + Send + 'static) {
        let mut listeners = self.listeners.lock().unwrap();
        for event in self.early.lock().unwrap().remove(&id).unwrap_or_default() {
            listener(event);
        }
        listeners.insert(id, Box::new(listener));
    }

    /// `$start(id)`: a launch error (`ITerminalLaunchError`) or nothing.
    pub fn start(&self, id: i64) -> Result<Option<String>, RemoteError> {
        let result = self.call("$start", vec![IpcValue::Int(id as i32)])?;
        Ok(result["message"].as_str().map(str::to_owned))
    }

    pub fn input(&self, id: i64, data: &str) {
        self.notify("$input", vec![IpcValue::Int(id as i32), IpcValue::String(data.to_owned())]);
    }

    pub fn resize(&self, id: i64, cols: u16, rows: u16) {
        self.notify("$resize", vec![IpcValue::Int(id as i32), IpcValue::Int(cols as i32), IpcValue::Int(rows as i32)]);
    }

    pub fn acknowledge(&self, id: i64, chars: usize) {
        self.notify("$acknowledgeDataEvent", vec![IpcValue::Int(id as i32), IpcValue::Int(chars as i32)]);
    }

    pub fn send_signal(&self, id: i64, signal: &str) {
        self.notify("$sendSignal", vec![IpcValue::Int(id as i32), IpcValue::String(signal.to_owned())]);
    }

    /// `$shutdown(id, immediate)`.
    pub fn shutdown(&self, id: i64, immediate: bool) {
        self.listeners.lock().unwrap().remove(&id);
        self.notify("$shutdown", vec![IpcValue::Int(id as i32), IpcValue::Json(json!(immediate))]);
    }

    /// `$getInitialCwd(id)` and `$getCwd(id)`.
    pub fn cwd(&self, id: i64) -> Option<String> {
        self.call("$getCwd", vec![IpcValue::Int(id as i32)]).ok()?.as_str().map(str::to_owned)
    }
}

impl RemoteTerminals {
    /// Runs `executable` with `args` on the server in a pty no one sees, and waits for its exit: its exit code and
    /// output. remoteTerminalChannel.ts has no exec; a feature terminal is how the workbench runs a command there.
    pub fn run(self: &Arc<Self>, executable: &str, args: &[String], cwd: Option<&str>, workspace_id: &str) -> Result<(Option<i32>, String), RemoteError> {
        let arguments = json!({
            "configuration": {},
            "resolvedVariables": {},
            "envVariableCollections": [],
            "shellLaunchConfig": { "executable": executable, "args": args, "env": {}, "useShellEnvironment": true, "isFeatureTerminal": true, "hideFromUser": true },
            "workspaceId": workspace_id,
            "workspaceName": "",
            "workspaceFolders": [],
            "activeWorkspaceFolder": null,
            "shouldPersistTerminal": false,
            "options": { "shellIntegration": { "enabled": false, "suggestEnabled": false, "nonce": "" }, "windowsEnableConpty": false, "windowsUseConptyDll": false },
            "cols": 200,
            "rows": 50,
            "unicodeVersion": "11",
        });
        let mut arguments = arguments;
        // remoteTerminalChannel.ts revives a cwd that is not a string or undefined: `null` is no cwd only when left out.
        if let Some(cwd) = cwd {
            arguments["shellLaunchConfig"]["cwd"] = json!(cwd);
        }
        let id = self.create_process(arguments)?;
        let (sender, receiver) = std::sync::mpsc::channel();
        let output = Arc::new(Mutex::new(String::new()));
        let collected = output.clone();
        let terminals = self.clone();
        self.listen(id, move |event| match event {
            ProcessEvent::Data(data) => {
                terminals.acknowledge(id, data.encode_utf16().count());
                collected.lock().unwrap().push_str(&data);
            }
            ProcessEvent::Exit(code) => drop(sender.send(code)),
            ProcessEvent::Ready { .. } => {}
        });
        if let Some(message) = self.start(id)? {
            return Err(RemoteError { name: "Error".into(), message });
        }
        let code = receiver.recv().unwrap_or(None);
        self.listeners.lock().unwrap().remove(&id);
        let output = output.lock().unwrap().clone();
        Ok((code, output))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::connection::{Address, Client};
    use crate::ipc::{self, Incoming};
    use crate::protocol::{Event, Protocol};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc::{Receiver, channel};
    use std::time::Duration;

    /// A server's side of a management connection: the handshake, then its `ChannelServer`'s `Initialize`.
    fn accept(listener: &TcpListener) -> (Protocol, Receiver<Event>) {
        let (mut socket, _) = listener.accept().unwrap();
        let mut request = Vec::new();
        let mut chunk = [0u8; 1024];
        while !request.windows(4).any(|window| window == b"\r\n\r\n") {
            let n = socket.read(&mut chunk).unwrap();
            request.extend_from_slice(&chunk[..n]);
        }
        socket.write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n").unwrap();
        let (protocol, events) = Protocol::new(socket, &[]).unwrap();
        let Event::Control(_) = events.recv().unwrap() else { panic!("auth") };
        protocol.send_control(json!({ "type": "sign", "data": "to-sign", "signedData": "x" }).to_string().into_bytes());
        let Event::Control(_) = events.recv().unwrap() else { panic!("connectionType") };
        protocol.send_control(json!({ "type": "ok" }).to_string().into_bytes());
        protocol.send(ipc::message(vec![IpcValue::Int(ipc::RESPONSE_INITIALIZE)], &IpcValue::Undefined));
        (protocol, events)
    }

    /// The next IPC message of the window that `matches`.
    fn next(events: &Receiver<Event>, matches: impl Fn(&Incoming) -> bool) -> Incoming {
        loop {
            let Event::Message(data) = events.recv_timeout(Duration::from_secs(5)).expect("a message from the window") else { continue };
            match Incoming::parse(&data) {
                Ok(message) if matches(&message) => return message,
                _ => {}
            }
        }
    }

    /// The pty host asks for the variables of profile paths, and reads the window's answer.
    fn ask_to_resolve(answer_after: Receiver<()>) -> (std::thread::JoinHandle<(String, Value)>, Address) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = Address { host: "127.0.0.1".into(), port: listener.local_addr().unwrap().port(), connection_token: None };
        let server = std::thread::spawn(move || {
            let (protocol, events) = accept(&listener);
            let listen = next(&events, |message| message.int(0) == Some(ipc::REQUEST_EVENT_LISTEN) && message.string(3) == Some("$onPtyHostRequestResolveVariablesEvent"));
            assert_eq!(listen.string(2), Some(CHANNEL));
            answer_after.recv().unwrap();
            let request = json!({ "requestId": 7, "workspaceId": "ssh-remote+host", "originalText": ["${env:HOME}/bin/fish", "bash"] });
            protocol.send(ipc::message(vec![IpcValue::Int(ipc::RESPONSE_EVENT_FIRE), IpcValue::Int(listen.int(1).unwrap())], &IpcValue::Json(request)));
            let accept = next(&events, |message| message.int(0) == Some(ipc::REQUEST_PROMISE));
            (accept.string(3).unwrap_or_default().to_owned(), accept.body.into_json())
        });
        (server, address)
    }

    /// baseTerminalBackend.ts `onPtyHostRequestResolveVariables`: the window resolves what the pty host asks and
    /// answers with `$acceptPtyHostResolvedVariables`, so `$getProfiles` does not wait for the 15 s timeout.
    #[test]
    fn the_window_answers_the_pty_hosts_variable_requests() {
        let (go, answer_after) = channel();
        let (server, address) = ask_to_resolve(answer_after);
        let management = Management::connect(address, Client::default(), "ssh-remote+host", "client").unwrap();
        let terminals = RemoteTerminals::new(management);
        let (asked, requests) = channel();
        let answering = terminals.clone();
        terminals.on_resolve_variables(move |request| {
            let resolved = request.texts.iter().map(|text| text.replace("${env:HOME}", "/home/me")).collect();
            answering.accept_resolved_variables(request.id, resolved);
            drop(asked.send(request));
        });
        go.send(()).unwrap();
        let (command, args) = server.join().unwrap();
        assert_eq!(command, "$acceptPtyHostResolvedVariables");
        assert_eq!(args, json!([7, ["/home/me/bin/fish", "bash"]]));
        let request = requests.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(request, ResolveVariablesRequest { id: 7, workspace_id: "ssh-remote+host".into(), texts: vec!["${env:HOME}/bin/fish".into(), "bash".into()] });
    }

    /// Before the window listens, the texts go back as they are.
    #[test]
    fn without_a_window_the_variables_go_back_unresolved() {
        let (go, answer_after) = channel();
        let (server, address) = ask_to_resolve(answer_after);
        let management = Management::connect(address, Client::default(), "ssh-remote+host", "client").unwrap();
        let _terminals = RemoteTerminals::new(management);
        go.send(()).unwrap();
        let (command, args) = server.join().unwrap();
        assert_eq!(command, "$acceptPtyHostResolvedVariables");
        assert_eq!(args, json!([7, ["${env:HOME}/bin/fish", "bash"]]));
    }
}
