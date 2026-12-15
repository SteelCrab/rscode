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

/// The window's terminal backend on the server: its event listens, shared by every remote terminal.
pub struct RemoteTerminals {
    management: Management,
    listeners: Arc<Mutex<HashMap<i64, Listener>>>,
    /// Events of processes whose listener is not registered yet (created a moment ago).
    early: Arc<Mutex<HashMap<i64, Vec<ProcessEvent>>>>,
    _subscriptions: Vec<Subscription>,
}

fn dispatch(listeners: &Mutex<HashMap<i64, Listener>>, early: &Mutex<HashMap<i64, Vec<ProcessEvent>>>, id: i64, event: ProcessEvent) {
    let listeners = listeners.lock().unwrap();
    match listeners.get(&id) {
        Some(listener) => listener(event),
        None => early.lock().unwrap().entry(id).or_default().push(event),
    }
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
        let subscriptions = vec![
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
        Arc::new(RemoteTerminals { management, listeners, early, _subscriptions: subscriptions })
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
