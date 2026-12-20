//! The handshake of remoteAgentConnection.ts `connectToRemoteExtensionHostAgent`: a socket upgraded as
//! nodeSocketFactory.ts does (managedSocket.ts `makeRawSocketHeaders`, `skipWebSocketFrames=true`), then the
//! `auth` / `sign` / `connectionType` control messages and the one control message the server answers with
//! (`connectToRemoteExtensionHostAgentAndReadOneMessage`). The OSS server has no `vsda` signer: it accepts the data
//! it asked to sign as it is, as the OSS client sends it (signService.ts without vsda).

use std::io::{Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::mpsc::Receiver;
use std::time::{Duration, Instant};

use base64::Engine;
use serde_json::{Value, json};

use crate::protocol::{Event, Protocol};

/// `ConnectionType`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionType {
    Management = 1,
    ExtensionHost = 2,
    Tunnel = 3,
}

impl ConnectionType {
    fn label(self) -> &'static str {
        match self {
            ConnectionType::Management => "Management",
            ConnectionType::ExtensionHost => "ExtensionHost",
            ConnectionType::Tunnel => "Tunnel",
        }
    }
}

/// `IAddress` of a `WebSocket` connection: where the resolver said the server listens, and its connection token.
#[derive(Clone, Debug, PartialEq)]
pub struct Address {
    pub host: String,
    pub port: u16,
    pub connection_token: Option<String>,
}

/// The address every connection of a window (re)connects to (`IAddressProvider`), shared by its connections.
pub type SharedAddress = std::sync::Arc<AddressProvider>;

/// remoteAgentService.ts `addressProvider`: the first connection takes the resolved address; each reconnection
/// attempt's `getAddress` asks the window to resolve the authority again (`onReconnecting`, abstractExtensionService.ts
/// `_resolveAuthorityAgain`) and waits for its answer, since the resolver may have moved its tunnel (a new SSH session
/// listens on another port, while the old one still accepts and never answers).
pub struct AddressProvider {
    state: std::sync::Mutex<AddressState>,
    changed: std::sync::Condvar,
    on_reconnecting: std::sync::Mutex<Option<Box<dyn Fn() + Send>>>,
}

struct AddressState {
    address: Address,
    /// Counts the window's answers, so a waiter sees one that came after its request.
    generation: u64,
    /// A resolve was asked for and has not answered: the attempts of the other connections wait for the same one.
    resolving: bool,
}

impl AddressProvider {
    pub fn new(address: Address) -> SharedAddress {
        std::sync::Arc::new(AddressProvider { state: std::sync::Mutex::new(AddressState { address, generation: 0, resolving: false }), changed: std::sync::Condvar::new(), on_reconnecting: std::sync::Mutex::new(None) })
    }

    /// The last resolved address.
    pub fn current(&self) -> Address {
        self.state.lock().unwrap().address.clone()
    }

    /// The window's way to resolve again: called on a connection's thread, it only starts the resolve.
    pub fn on_reconnecting(&self, listener: impl Fn() + Send + 'static) {
        *self.on_reconnecting.lock().unwrap() = Some(Box::new(listener));
    }

    /// The window's resolve answered with `address`.
    pub fn set(&self, address: Address) {
        let mut state = self.state.lock().unwrap();
        state.address = address;
        state.generation += 1;
        state.resolving = false;
        self.changed.notify_all();
    }

    /// The window's resolve failed: the waiting attempts go on with the last address.
    pub fn resolve_failed(&self) {
        let mut state = self.state.lock().unwrap();
        state.generation += 1;
        state.resolving = false;
        self.changed.notify_all();
    }

    /// `getAddress` of a reconnection attempt: the address of a resolve started now (or the one already running), or
    /// after `timeout` without an answer, or when no window listens, the last one.
    pub fn get_address_again(&self, timeout: Duration) -> Address {
        let (generation, request) = {
            let mut state = self.state.lock().unwrap();
            let request = !state.resolving;
            state.resolving = true;
            (state.generation, request)
        };
        // Called without the state's lock: a listener may answer at once.
        if request {
            let listener = self.on_reconnecting.lock().unwrap();
            let Some(listener) = listener.as_ref() else {
                let mut state = self.state.lock().unwrap();
                state.resolving = false;
                return state.address.clone();
            };
            listener();
        }
        let mut state = self.state.lock().unwrap();
        let deadline = Instant::now() + timeout;
        while state.generation == generation {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                state.resolving = false;
                break;
            }
            state = self.changed.wait_timeout(state, left).unwrap().0;
        }
        state.address.clone()
    }
}

/// `ISimpleConnectionOptions` without the address: the client's product identity.
#[derive(Clone, Debug, Default)]
pub struct Client {
    pub commit: Option<String>,
    pub quality: Option<String>,
}

/// remoteAgentConnection.ts `createSocket`'s time limit for the initial connection, and `RECONNECT_TIMEOUT`'s for
/// the resolve of a reconnection attempt.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// `readOneControlMessage`'s `createTimeoutCancellation(10000)`.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// A random uuid (`generateUuid`), the reconnection token of a new connection.
pub fn generate_uuid() -> String {
    let mut bytes = [0u8; 16];
    let _ = getrandom::fill(&mut bytes);
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let hex: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{}-{}-{}-{}-{}", &hex[0..8], &hex[8..12], &hex[12..16], &hex[16..20], &hex[20..32])
}

/// `RemoteAuthorities.getServerRootPath`: `/<quality>-<commit>` (network.ts `getServerProductSegment`).
fn server_root_path(client: &Client) -> String {
    format!("/{}-{}", client.quality.as_deref().unwrap_or("oss"), client.commit.as_deref().unwrap_or("dev"))
}

/// nodeSocketFactory.ts `connect`: a TCP socket, no Nagle, upgraded with the raw headers. Returns the socket and what
/// came after the response headers.
pub fn create_socket(address: &Address, client: &Client, reconnection_token: &str, reconnection: bool) -> anyhow::Result<(TcpStream, Vec<u8>)> {
    let target = (address.host.trim_start_matches('[').trim_end_matches(']'), address.port);
    let mut last_error = None;
    let mut socket = None;
    for candidate in target.to_socket_addrs()? {
        match TcpStream::connect_timeout(&candidate, CONNECT_TIMEOUT) {
            Ok(connected) => {
                socket = Some(connected);
                break;
            }
            Err(error) => last_error = Some(error),
        }
    }
    let mut socket = match socket {
        Some(socket) => socket,
        None => return Err(last_error.map(anyhow::Error::from).unwrap_or_else(|| anyhow::anyhow!("{}:{} resolves to no address", address.host, address.port))),
    };
    socket.set_nodelay(true)?;
    let mut nonce = [0u8; 16];
    let _ = getrandom::fill(&mut nonce);
    let nonce = base64::engine::general_purpose::STANDARD.encode(nonce);
    let query = format!("reconnectionToken={reconnection_token}&reconnection={reconnection}");
    let headers = format!("GET ws://localhost{}?{query}&skipWebSocketFrames=true HTTP/1.1\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: {nonce}\r\n\r\n", server_root_path(client));
    socket.write_all(headers.as_bytes())?;
    socket.set_read_timeout(Some(CONNECT_TIMEOUT))?;
    let mut received = Vec::new();
    let mut chunk = [0u8; 4096];
    let end = loop {
        let n = socket.read(&mut chunk)?;
        anyhow::ensure!(n > 0, "the server closed the connection before upgrading it");
        received.extend_from_slice(&chunk[..n]);
        if let Some(end) = received.windows(4).position(|window| window == b"\r\n\r\n") {
            break end;
        }
        anyhow::ensure!(received.len() < 64 * 1024, "the server's upgrade response has no end");
    };
    socket.set_read_timeout(None)?;
    let status = String::from_utf8_lossy(&received[..end]).lines().next().unwrap_or_default().to_owned();
    anyhow::ensure!(status.split_whitespace().nth(1) == Some("101"), "the server refused the connection: {status}");
    Ok((socket, received[end + 4..].to_vec()))
}

/// The failure a handshake ends with: an `error` control message (`getErrorFromMessage`), or a socket or timeout one.
#[derive(Debug)]
pub struct HandshakeError {
    pub message: String,
    /// The server refused this reconnection token: a reconnection can never succeed
    /// (`PersistentConnection._runReconnectingLoop`'s `Unknown reconnection token` and `Duplicate reconnection token`).
    pub permanent: bool,
}

impl std::fmt::Display for HandshakeError {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for HandshakeError {}

fn read_control(events: &Receiver<Event>, deadline: Instant, buffered: &mut Vec<Event>) -> Result<Value, HandshakeError> {
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        let event = events.recv_timeout(left).map_err(|_| HandshakeError { message: "Time limit reached".into(), permanent: false })?;
        match event {
            Event::Control(data) => {
                let message: Value = serde_json::from_slice(&data).map_err(|error| HandshakeError { message: format!("Invalid handshake message: {error}"), permanent: false })?;
                if message["type"] == "error" {
                    let reason = message["reason"].as_str().unwrap_or("Unknown error").to_owned();
                    let permanent = reason.contains("Unknown reconnection token") || reason.contains("Duplicate reconnection token");
                    return Err(HandshakeError { message: reason, permanent });
                }
                return Ok(message);
            }
            Event::SocketClosed | Event::Disconnect => return Err(HandshakeError { message: "The socket closed during the handshake".into(), permanent: false }),
            // A message the server sent right after its answer (a reconnection's replay): it stays for the reader.
            other @ Event::Message(_) => buffered.push(other),
        }
    }
}

/// Steps 3 to 6 of `connectToRemoteExtensionHostAgent` over `protocol`: auth, sign, connection type, and the server's
/// one answer (`{ type: 'ok' }`, or `{ debugPort }` for an extension host). Regular messages that arrive with it are
/// returned for the caller to handle first.
pub fn handshake(protocol: &Protocol, events: &Receiver<Event>, address: &Address, client: &Client, connection_type: ConnectionType, args: Option<Value>) -> Result<(Value, Vec<Event>), HandshakeError> {
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    let mut buffered = Vec::new();
    // signService.ts `createNewMessage`: without vsda the data is any value, which the server signs or ignores.
    let data = generate_uuid();
    let auth = json!({ "type": "auth", "auth": address.connection_token.as_deref().unwrap_or("00000000000000000000"), "data": data });
    protocol.send_control(auth.to_string().into_bytes());
    let sign = read_control(events, deadline, &mut buffered)?;
    if sign["type"] != "sign" || !sign["data"].is_string() {
        return Err(HandshakeError { message: "Unexpected handshake message".into(), permanent: false });
    }
    // signService.ts `sign` without vsda: the data as it came.
    let mut request = json!({ "type": "connectionType", "signedData": sign["data"], "desiredConnectionType": connection_type as u8 });
    if let Some(commit) = &client.commit {
        request["commit"] = json!(commit);
    }
    if let Some(args) = args {
        request["args"] = args;
    }
    protocol.send_control(request.to_string().into_bytes());
    let first = read_control(events, Instant::now() + CONNECT_TIMEOUT, &mut buffered)?;
    Ok((first, buffered))
}

/// A new connection: socket, protocol and handshake (`connectToRemoteExtensionHostAgentAndReadOneMessage`).
pub struct Connected {
    pub protocol: Protocol,
    pub events: Receiver<Event>,
    pub first_message: Value,
    pub buffered: Vec<Event>,
    pub reconnection_token: String,
}

pub fn connect(address: &Address, client: &Client, connection_type: ConnectionType, args: Option<Value>) -> anyhow::Result<Connected> {
    let reconnection_token = generate_uuid();
    let (socket, initial) = create_socket(address, client, &reconnection_token, false).map_err(|error| anyhow::anyhow!("Creating a socket ({}) failed: {error}", connection_type.label()))?;
    let (protocol, events) = Protocol::new(socket, &initial)?;
    match handshake(&protocol, &events, address, client, connection_type, args) {
        Ok((first_message, buffered)) => Ok(Connected { protocol, events, first_message, buffered, reconnection_token }),
        Err(error) => {
            protocol.close();
            Err(anyhow::Error::new(error))
        }
    }
}

/// A reconnection of `protocol` with its token (`PersistentConnection._runReconnectingLoop`): the new socket replaces
/// the old one, and once the server answers, the unacknowledged messages go again.
pub fn reconnect(protocol: &Protocol, events: &Receiver<Event>, address: &Address, client: &Client, reconnection_token: &str, connection_type: ConnectionType, args: Option<Value>) -> Result<Vec<Event>, HandshakeError> {
    let (socket, initial) = create_socket(address, client, reconnection_token, true).map_err(|error| HandshakeError { message: error.to_string(), permanent: false })?;
    protocol.begin_accept_reconnection(socket, &initial).map_err(|error| HandshakeError { message: error.to_string(), permanent: false })?;
    let (_, buffered) = handshake(protocol, events, address, client, connection_type, args)?;
    protocol.end_accept_reconnection();
    Ok(buffered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn address(port: u16) -> Address {
        Address { host: "127.0.0.1".into(), port, connection_token: None }
    }

    /// A reconnection attempt takes the address the window resolves after it asked, not the lost one; the attempts of
    /// the window's other connections wait for that same resolve instead of starting another.
    #[test]
    fn a_reconnection_attempt_waits_for_the_window_to_resolve_again() {
        let provider = AddressProvider::new(address(1000));
        let (asked, requests) = std::sync::mpsc::channel();
        provider.on_reconnecting(move || {
            let _ = asked.send(());
        });
        let window = {
            let provider = provider.clone();
            std::thread::spawn(move || {
                requests.recv().unwrap();
                std::thread::sleep(Duration::from_millis(100));
                provider.set(address(2000));
                requests
            })
        };
        let other = {
            let provider = provider.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(20));
                provider.get_address_again(Duration::from_secs(5))
            })
        };
        assert_eq!(provider.get_address_again(Duration::from_secs(5)).port, 2000);
        assert_eq!(other.join().unwrap().port, 2000);
        let requests = window.join().unwrap();
        assert!(requests.try_recv().is_err(), "one resolve for both connections");
        assert_eq!(provider.current().port, 2000);
    }

    /// No answer in time, a failed resolve, or no window: the attempt goes on with the last address.
    #[test]
    fn a_reconnection_attempt_without_an_answer_takes_the_last_address() {
        let provider = AddressProvider::new(address(1000));
        assert_eq!(provider.get_address_again(Duration::from_secs(5)).port, 1000, "no window listens");
        provider.on_reconnecting(|| {});
        let started = Instant::now();
        assert_eq!(provider.get_address_again(Duration::from_millis(50)).port, 1000);
        assert!(started.elapsed() >= Duration::from_millis(50));
        let failing = provider.clone();
        provider.on_reconnecting(move || {
            let failing = failing.clone();
            std::thread::spawn(move || failing.resolve_failed());
        });
        assert_eq!(provider.get_address_again(Duration::from_secs(5)).port, 1000);
    }

    #[test]
    fn uuids_are_version_4() {
        let uuid = generate_uuid();
        assert_eq!(uuid.len(), 36);
        assert_eq!(&uuid[14..15], "4");
        assert_ne!(generate_uuid(), uuid);
    }

    /// A fake server that upgrades, asks to sign, and answers `ok`: the client's messages are upstream's.
    #[test]
    fn the_handshake_sends_auth_and_the_connection_type() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 1024];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                let n = socket.read(&mut chunk).unwrap();
                request.extend_from_slice(&chunk[..n]);
            }
            let request = String::from_utf8(request).unwrap();
            socket.write_all(b"HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\r\n").unwrap();
            let (protocol, events) = Protocol::new(socket, &[]).unwrap();
            let Event::Control(auth) = events.recv().unwrap() else { panic!() };
            let auth: Value = serde_json::from_slice(&auth).unwrap();
            protocol.send_control(json!({ "type": "sign", "data": "to-sign", "signedData": "x" }).to_string().into_bytes());
            let Event::Control(kind) = events.recv().unwrap() else { panic!() };
            let kind: Value = serde_json::from_slice(&kind).unwrap();
            protocol.send_control(json!({ "type": "ok" }).to_string().into_bytes());
            (request, auth, kind)
        });
        let address = Address { host: "127.0.0.1".into(), port, connection_token: Some("tok".into()) };
        let client = Client { commit: Some("abc".into()), quality: Some("stable".into()) };
        let connected = connect(&address, &client, ConnectionType::Management, None).unwrap();
        assert_eq!(connected.first_message, json!({ "type": "ok" }));
        let (request, auth, kind) = server.join().unwrap();
        assert!(request.starts_with(&format!("GET ws://localhost/stable-abc?reconnectionToken={}&reconnection=false&skipWebSocketFrames=true HTTP/1.1\r\n", connected.reconnection_token)), "{request}");
        assert_eq!((auth["type"].as_str(), auth["auth"].as_str()), (Some("auth"), Some("tok")));
        assert_eq!(kind, json!({ "type": "connectionType", "signedData": "to-sign", "desiredConnectionType": 1, "commit": "abc" }));
    }
}
