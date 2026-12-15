//! The management connection of a remote window (remoteAgentConnection.ts `ManagementPersistentConnection`): the IPC
//! client of ipc.net.ts `Client` on a `PersistentProtocol` (its first message is the connection context, then both
//! sides' `ChannelServer` send `Initialize`), the calls and event listens of ipc.ts `ChannelClient`, and the reconnecting
//! loop of `PersistentConnection._runReconnectingLoop` with its state events. The calls of a lost connection wait for the
//! reconnection; a permanent failure fails them.

use std::collections::HashMap;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::connection::{self, Address, Client, ConnectionType, SharedAddress};
use crate::ipc::{self, Incoming, IpcValue};
use crate::protocol::{Event, Protocol};

/// An error a call ended with: the server's `Error` (`name`, `message`) or the connection's.
#[derive(Clone, Debug, PartialEq)]
pub struct RemoteError {
    pub name: String,
    pub message: String,
}

impl std::fmt::Display for RemoteError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for RemoteError {}

impl RemoteError {
    fn connection(message: impl Into<String>) -> Self {
        RemoteError { name: "Error".into(), message: message.into() }
    }
}

/// `RSCODE_REMOTE_TRACE=1` logs every call and answer of the management connection (ipc.ts `IIPCLogger`).
fn tracing() -> bool {
    static TRACE: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *TRACE.get_or_init(|| std::env::var_os("RSCODE_REMOTE_TRACE").is_some())
}

/// `PersistentConnectionEvent`.
#[derive(Clone, Debug, PartialEq)]
pub enum ConnectionEvent {
    ConnectionLost { millis_since_last_incoming_data: u64 },
    ReconnectionWait { seconds: u64 },
    ReconnectionRunning { attempt: u32 },
    ConnectionGain { attempt: u32 },
    ReconnectionPermanentFailure { message: String },
}

type Callback = Box<dyn FnOnce(Result<IpcValue, RemoteError>) + Send>;
type Listener = Arc<dyn Fn(IpcValue) + Send + Sync>;

#[derive(Default)]
struct ClientState {
    next_id: i32,
    /// `ChannelClient.state`: requests wait for the server's `Initialize`.
    initialized: bool,
    queued: Vec<Vec<u8>>,
    pending: HashMap<i32, Callback>,
    listeners: HashMap<i32, Listener>,
    failed: Option<String>,
}

struct Inner {
    protocol: Protocol,
    state: Mutex<ClientState>,
    on_event: Mutex<Vec<Box<dyn Fn(&ConnectionEvent) + Send>>>,
}

/// A management connection; clones share it. Dropping the last clone does not close it: `close` does.
#[derive(Clone)]
pub struct Management {
    inner: Arc<Inner>,
    pub reconnection_token: Arc<str>,
    /// Where it reconnects to, which a new resolve of the authority replaces.
    pub address: SharedAddress,
}

/// `PersistentConnection._runReconnectingLoop`'s waits, in seconds, by attempt.
const RECONNECT_WAITS: [u64; 9] = [0, 5, 5, 10, 10, 10, 10, 10, 30];
/// `ProtocolConstants.ReconnectionGraceTime`.
const RECONNECTION_GRACE_TIME: Duration = Duration::from_secs(3 * 60 * 60);

impl Management {
    /// `connectRemoteAgentManagement`: up to five attempts (`createInitialConnection`).
    pub fn connect(address: Address, client: Client, remote_authority: &str, client_id: &str) -> anyhow::Result<Management> {
        let mut last_error = None;
        let address: SharedAddress = Arc::new(Mutex::new(address));
        for attempt in 1..=5 {
            match Self::connect_once(&address, &client, remote_authority, client_id) {
                Ok(management) => return Ok(management),
                Err(error) => {
                    eprintln!("[remote-connection][attempt {attempt}] An error occurred in initial connection: {error:#}");
                    last_error = Some(error);
                }
            }
        }
        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("no connection")))
    }

    fn connect_once(address: &SharedAddress, client: &Client, remote_authority: &str, client_id: &str) -> anyhow::Result<Management> {
        let current = address.lock().unwrap().clone();
        let connected = connection::connect(&current, client, ConnectionType::Management, None)?;
        let protocol = connected.protocol;
        // ipc.net.ts `Client`: the context first, then this side's `ChannelServer` says `Initialize`.
        let mut context = Vec::new();
        ipc::serialize(&mut context, &IpcValue::Json(json!({ "remoteAuthority": remote_authority, "clientId": client_id })));
        protocol.send(context);
        protocol.send(ipc::message(vec![IpcValue::Int(ipc::RESPONSE_INITIALIZE)], &IpcValue::Undefined));
        let inner = Arc::new(Inner { protocol, state: Mutex::new(ClientState::default()), on_event: Mutex::new(Vec::new()) });
        let management = Management { inner: inner.clone(), reconnection_token: connected.reconnection_token.clone().into(), address: address.clone() };
        let reconnect = Reconnect { address: address.clone(), client: client.clone(), token: connected.reconnection_token };
        let events = connected.events;
        let buffered = connected.buffered;
        std::thread::Builder::new().name("remote-management".into()).spawn(move || dispatch(inner, events, buffered, reconnect))?;
        Ok(management)
    }

    /// Listens to `ConnectionEvent`s (`onDidStateChange`).
    pub fn on_event(&self, listener: impl Fn(&ConnectionEvent) + Send + 'static) {
        self.inner.on_event.lock().unwrap().push(Box::new(listener));
    }

    fn send_or_queue(&self, state: &mut ClientState, data: Vec<u8>) {
        if state.initialized {
            self.inner.protocol.send(data);
        } else {
            state.queued.push(data);
        }
    }

    /// `ChannelClient.requestPromise`, answered through `callback` on the connection's thread. Returns the request id,
    /// which `cancel` takes.
    pub fn call_with(&self, channel: &str, command: &str, arg: IpcValue, callback: impl FnOnce(Result<IpcValue, RemoteError>) + Send + 'static) -> i32 {
        let mut state = self.inner.state.lock().unwrap();
        if let Some(failure) = state.failed.clone() {
            drop(state);
            callback(Err(RemoteError::connection(failure)));
            return -1;
        }
        let id = state.next_id;
        state.next_id += 1;
        if tracing() {
            eprintln!("[remote-ipc] -> {id} {channel}.{command}");
        }
        state.pending.insert(id, Box::new(callback));
        let data = ipc::message(vec![IpcValue::Int(ipc::REQUEST_PROMISE), IpcValue::Int(id), IpcValue::String(channel.into()), IpcValue::String(command.into())], &arg);
        self.send_or_queue(&mut state, data);
        id
    }

    /// A call that waits for its answer on this thread.
    pub fn call(&self, channel: &str, command: &str, arg: IpcValue) -> Result<IpcValue, RemoteError> {
        let (sender, receiver) = channel_pair();
        self.call_with(channel, command, arg, move |result| {
            let _ = sender.send(result);
        });
        receiver.recv().unwrap_or_else(|_| Err(RemoteError::connection("Connection closed")))
    }

    /// `PromiseCancel`: the server stops the request; its callback gets a `Canceled` error now.
    pub fn cancel(&self, id: i32) {
        let mut state = self.inner.state.lock().unwrap();
        let Some(callback) = state.pending.remove(&id) else { return };
        let data = ipc::message(vec![IpcValue::Int(ipc::REQUEST_PROMISE_CANCEL), IpcValue::Int(id)], &IpcValue::Undefined);
        self.send_or_queue(&mut state, data);
        drop(state);
        callback(Err(RemoteError { name: "Canceled".into(), message: "Canceled".into() }));
    }

    /// `ChannelClient.requestEvent`'s first listener: `EventListen`, and `EventDispose` when the subscription goes.
    pub fn listen(&self, channel: &str, event: &str, arg: IpcValue, listener: impl Fn(IpcValue) + Send + Sync + 'static) -> Subscription {
        let mut state = self.inner.state.lock().unwrap();
        let id = state.next_id;
        state.next_id += 1;
        state.listeners.insert(id, Arc::new(listener));
        let data = ipc::message(vec![IpcValue::Int(ipc::REQUEST_EVENT_LISTEN), IpcValue::Int(id), IpcValue::String(channel.into()), IpcValue::String(event.into())], &arg);
        self.send_or_queue(&mut state, data);
        Subscription { management: self.clone(), id }
    }

    fn unlisten(&self, id: i32) {
        let mut state = self.inner.state.lock().unwrap();
        if state.listeners.remove(&id).is_none() {
            return;
        }
        let data = ipc::message(vec![IpcValue::Int(ipc::REQUEST_EVENT_DISPOSE), IpcValue::Int(id)], &IpcValue::Undefined);
        self.send_or_queue(&mut state, data);
    }

    /// `PersistentConnection.dispose`: Disconnect, then the socket closes; calls in flight fail.
    pub fn close(&self) {
        self.inner.protocol.close();
        fail_all(&self.inner, "Connection closed");
    }

    pub fn is_failed(&self) -> bool {
        self.inner.state.lock().unwrap().failed.is_some()
    }

    /// Drops the socket as a network failure would, for the reconnection's checks.
    pub fn drop_socket_for_test(&self) {
        self.inner.protocol.drop_socket();
    }
}

fn channel_pair<T>() -> (Sender<T>, Receiver<T>) {
    channel()
}

/// An event listen; dropping it disposes it (`EventDispose`).
pub struct Subscription {
    management: Management,
    id: i32,
}

impl Drop for Subscription {
    fn drop(&mut self) {
        self.management.unlisten(self.id);
    }
}

struct Reconnect {
    address: SharedAddress,
    client: Client,
    token: String,
}

fn emit(inner: &Inner, event: ConnectionEvent) {
    for listener in inner.on_event.lock().unwrap().iter() {
        listener(&event);
    }
}

fn fail_all(inner: &Inner, message: &str) {
    let mut state = inner.state.lock().unwrap();
    state.failed.get_or_insert_with(|| message.to_owned());
    let pending: Vec<Callback> = state.pending.drain().map(|(_, callback)| callback).collect();
    state.listeners.clear();
    drop(state);
    for callback in pending {
        callback(Err(RemoteError::connection(message)));
    }
}

fn dispatch(inner: Arc<Inner>, events: Receiver<Event>, buffered: Vec<Event>, reconnect: Reconnect) {
    let mut backlog: std::collections::VecDeque<Event> = buffered.into();
    loop {
        let event = match backlog.pop_front() {
            Some(event) => event,
            None => match events.recv() {
                Ok(event) => event,
                Err(_) => return,
            },
        };
        match event {
            Event::Message(data) => receive(&inner, &data),
            Event::Control(_) => {}
            Event::Disconnect => {
                emit(&inner, ConnectionEvent::ReconnectionPermanentFailure { message: "The remote server disconnected".into() });
                fail_all(&inner, "The remote server disconnected");
                inner.protocol.close();
                return;
            }
            Event::SocketClosed => {
                if inner.protocol.is_closed() {
                    return;
                }
                match reconnecting_loop(&inner, &events, &reconnect) {
                    Ok(more) => backlog.extend(more),
                    Err(message) => {
                        emit(&inner, ConnectionEvent::ReconnectionPermanentFailure { message: message.clone() });
                        fail_all(&inner, &message);
                        inner.protocol.close();
                        return;
                    }
                }
            }
        }
    }
}

/// `_runReconnectingLoop`: wait, try, until the server takes the token again, refuses it, or the grace time ends.
fn reconnecting_loop(inner: &Inner, events: &Receiver<Event>, reconnect: &Reconnect) -> Result<Vec<Event>, String> {
    let started = Instant::now();
    emit(inner, ConnectionEvent::ConnectionLost { millis_since_last_incoming_data: inner.protocol.millis_since_last_incoming_data() });
    let mut attempt: u32 = 0;
    loop {
        let wait = RECONNECT_WAITS[(attempt as usize).min(RECONNECT_WAITS.len() - 1)];
        attempt += 1;
        if wait > 0 {
            emit(inner, ConnectionEvent::ReconnectionWait { seconds: wait });
            std::thread::sleep(Duration::from_secs(wait));
        }
        if inner.protocol.is_closed() {
            return Err("Connection closed".into());
        }
        emit(inner, ConnectionEvent::ReconnectionRunning { attempt });
        // A resolve the window started on the lost connection may have changed the address since the last attempt.
        let address = reconnect.address.lock().unwrap().clone();
        match connection::reconnect(&inner.protocol, events, &address, &reconnect.client, &reconnect.token, ConnectionType::Management, None) {
            Ok(buffered) => {
                emit(inner, ConnectionEvent::ConnectionGain { attempt });
                return Ok(buffered);
            }
            Err(error) if error.permanent => return Err(error.message),
            Err(error) => {
                eprintln!("[remote-connection][Management][reconnect attempt {attempt}] {error}");
                if started.elapsed() > RECONNECTION_GRACE_TIME {
                    return Err(format!("The reconnection grace time ran out: {error}"));
                }
            }
        }
    }
}

fn receive(inner: &Inner, data: &[u8]) {
    let Ok(message) = Incoming::parse(data) else { return };
    match message.int(0) {
        Some(ipc::RESPONSE_INITIALIZE) => {
            let mut state = inner.state.lock().unwrap();
            if state.initialized {
                return;
            }
            state.initialized = true;
            for data in std::mem::take(&mut state.queued) {
                inner.protocol.send(data);
            }
        }
        Some(kind @ (ipc::RESPONSE_PROMISE_SUCCESS | ipc::RESPONSE_PROMISE_ERROR | ipc::RESPONSE_PROMISE_ERROR_OBJ)) => {
            let Some(id) = message.int(1) else { return };
            let Some(callback) = inner.state.lock().unwrap().pending.remove(&id) else { return };
            if tracing() {
                match kind {
                    ipc::RESPONSE_PROMISE_SUCCESS => eprintln!("[remote-ipc] <- {id} ok"),
                    _ => eprintln!("[remote-ipc] <- {id} error {}", message.body.clone().into_json()),
                }
            }
            let result = match kind {
                ipc::RESPONSE_PROMISE_SUCCESS => Ok(message.body),
                ipc::RESPONSE_PROMISE_ERROR => {
                    let error = message.body.into_json();
                    Err(RemoteError { name: error["name"].as_str().unwrap_or("Error").to_owned(), message: error["message"].as_str().unwrap_or_default().to_owned() })
                }
                _ => Err(RemoteError { name: "Error".into(), message: match message.body.into_json() {
                    Value::String(text) => text,
                    other => other.to_string(),
                } }),
            };
            callback(result);
        }
        Some(ipc::RESPONSE_EVENT_FIRE) => {
            let Some(id) = message.int(1) else { return };
            let listener = inner.state.lock().unwrap().listeners.get(&id).cloned();
            if let Some(listener) = listener {
                listener(message.body);
            }
        }
        // The server's `ChannelClient` asks this side's channels, which serve none: `Unknown channel`, as an unknown
        // one ends after `ChannelServer`'s timeout.
        Some(ipc::REQUEST_PROMISE) => {
            let Some(id) = message.int(1) else { return };
            let error = IpcValue::Json(json!({ "message": format!("Unknown channel: {}", message.string(2).unwrap_or_default()), "name": "Unknown channel", "stack": Value::Null }));
            inner.protocol.send(ipc::message(vec![IpcValue::Int(ipc::RESPONSE_PROMISE_ERROR), IpcValue::Int(id)], &error));
        }
        _ => {}
    }
}
