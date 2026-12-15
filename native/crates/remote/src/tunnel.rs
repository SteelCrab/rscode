//! Port forwarding of a remote window (P5 of port/notes.md "Remote (proposal)"): tunnelService.ts's default tunnels,
//! remoteTunnelService's `connectRemoteAgentTunnel` (remoteAgentConnection.ts `doConnectRemoteAgentTunnel`). A local
//! listener on 127.0.0.1 (`remote.localPortHost` `localhost`, never all interfaces) opens a `Tunnel` connection per
//! accepted socket; after its handshake the server pipes the raw socket to `host:port` on its side
//! (remoteExtensionHostAgentServer.ts `_createTunnel`), and so does this side.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};

use crate::connection::{self, Address, Client, ConnectionType, SharedAddress};
use crate::frame::{Frame, FrameReader, FrameType, encode_frame};

/// The Tunnel handshake on the raw socket, without a `PersistentProtocol`: the server stops speaking it after its
/// answer. Returns the socket and the tunnel bytes that came with the answer.
pub fn connect_tunnel(address: &Address, client: &Client, host: &str, port: u16) -> anyhow::Result<(TcpStream, Vec<u8>)> {
    let (mut socket, initial) = connection::create_socket(address, client, &connection::generate_uuid(), false)?;
    let mut reader = FrameReader::default();
    reader.push(&initial);
    let send_control = |socket: &mut TcpStream, value: Value| -> std::io::Result<()> {
        let mut bytes = Vec::new();
        encode_frame(&Frame { kind: FrameType::Control, id: 0, ack: 0, data: value.to_string().into_bytes() }, &mut bytes);
        socket.write_all(&bytes)
    };
    socket.set_read_timeout(Some(Duration::from_secs(30)))?;
    let read_control = |socket: &mut TcpStream, reader: &mut FrameReader| -> anyhow::Result<Value> {
        let mut chunk = [0u8; 16 * 1024];
        loop {
            if let Some(frame) = reader.next_frame()? {
                if frame.kind != FrameType::Control {
                    continue;
                }
                let message: Value = serde_json::from_slice(&frame.data)?;
                anyhow::ensure!(message["type"] != "error", "{}", message["reason"].as_str().unwrap_or("The tunnel was refused"));
                return Ok(message);
            }
            let n = socket.read(&mut chunk)?;
            anyhow::ensure!(n > 0, "The server closed the tunnel during its handshake");
            reader.push(&chunk[..n]);
        }
    };
    send_control(&mut socket, json!({ "type": "auth", "auth": address.connection_token.as_deref().unwrap_or("00000000000000000000"), "data": connection::generate_uuid() }))?;
    let sign = read_control(&mut socket, &mut reader)?;
    let mut request = json!({ "type": "connectionType", "signedData": sign["data"], "desiredConnectionType": ConnectionType::Tunnel as u8, "args": { "host": host, "port": port } });
    if let Some(commit) = &client.commit {
        request["commit"] = json!(commit);
    }
    send_control(&mut socket, request)?;
    let answer = read_control(&mut socket, &mut reader)?;
    anyhow::ensure!(answer["type"] == "ok", "Unexpected tunnel answer {answer}");
    socket.set_read_timeout(None)?;
    Ok((socket, reader.take_rest()))
}

/// A forwarded port: `remote_host:remote_port` on the server is `127.0.0.1:local_port` here.
#[derive(Clone, Debug, PartialEq)]
pub struct Tunnel {
    pub remote_host: String,
    pub remote_port: u16,
    pub local_port: u16,
}

struct Forward {
    tunnel: Tunnel,
    stop: Arc<AtomicBool>,
}

/// The forwarded ports of a remote window.
pub struct PortForwarder {
    address: SharedAddress,
    client: Client,
    forwards: Mutex<Vec<Forward>>,
}

fn pipe(mut from: TcpStream, mut to: TcpStream) {
    let mut chunk = vec![0u8; 64 * 1024];
    loop {
        match from.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if to.write_all(&chunk[..n]).is_err() {
                    break;
                }
            }
        }
    }
    let _ = to.shutdown(Shutdown::Write);
}

impl PortForwarder {
    pub fn new(address: SharedAddress, client: Client) -> Arc<Self> {
        Arc::new(PortForwarder { address, client, forwards: Mutex::new(Vec::new()) })
    }

    pub fn tunnels(&self) -> Vec<Tunnel> {
        self.forwards.lock().unwrap().iter().map(|forward| forward.tunnel.clone()).collect()
    }

    /// tunnelService.ts `openTunnel`: the local port of `remote_host:remote_port`, forwarded now unless it is already.
    /// The local port is the remote one when it is free (`local_port` asks for another), else any free one.
    pub fn forward(&self, remote_host: &str, remote_port: u16, local_port: Option<u16>) -> std::io::Result<Tunnel> {
        let mut forwards = self.forwards.lock().unwrap();
        if let Some(forward) = forwards.iter().find(|forward| forward.tunnel.remote_port == remote_port && forward.tunnel.remote_host == remote_host) {
            return Ok(forward.tunnel.clone());
        }
        let wanted = local_port.unwrap_or(remote_port);
        let listener = TcpListener::bind(("127.0.0.1", wanted)).or_else(|_| TcpListener::bind(("127.0.0.1", 0)))?;
        let tunnel = Tunnel { remote_host: remote_host.to_owned(), remote_port, local_port: listener.local_addr()?.port() };
        listener.set_nonblocking(true)?;
        let stop = Arc::new(AtomicBool::new(false));
        let (address, client, host, accept_stop) = (self.address.clone(), self.client.clone(), remote_host.to_owned(), stop.clone());
        std::thread::Builder::new().name(format!("remote-forward-{remote_port}")).spawn(move || {
            while !accept_stop.load(Ordering::Relaxed) {
                let local = match listener.accept() {
                    Ok((local, _)) => local,
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(100));
                        continue;
                    }
                    Err(_) => break,
                };
                let (address, client, host) = (address.lock().unwrap().clone(), client.clone(), host.clone());
                let _ = std::thread::Builder::new().name("remote-tunnel".into()).spawn(move || {
                    let _ = local.set_nonblocking(false);
                    let _ = local.set_nodelay(true);
                    let (remote, rest) = match connect_tunnel(&address, &client, &host, remote_port) {
                        Ok(connected) => connected,
                        Err(error) => {
                            eprintln!("[remote] tunnel to {host}:{remote_port} failed: {error:#}");
                            return;
                        }
                    };
                    let mut to_local = match local.try_clone() {
                        Ok(local) => local,
                        Err(_) => return,
                    };
                    if !rest.is_empty() && to_local.write_all(&rest).is_err() {
                        return;
                    }
                    let (Ok(from_remote), Ok(to_remote)) = (remote.try_clone(), remote.try_clone()) else { return };
                    let downstream = std::thread::spawn(move || pipe(from_remote, to_local));
                    pipe(local, to_remote);
                    let _ = downstream.join();
                    let _ = remote.shutdown(Shutdown::Both);
                });
            }
        })?;
        forwards.push(Forward { tunnel: tunnel.clone(), stop });
        Ok(tunnel)
    }

    /// `closeTunnel`: the listener stops; open connections end on their own.
    pub fn close(&self, remote_host: &str, remote_port: u16) -> bool {
        let mut forwards = self.forwards.lock().unwrap();
        let before = forwards.len();
        forwards.retain(|forward| {
            let matches = forward.tunnel.remote_port == remote_port && (forward.tunnel.remote_host == remote_host || remote_host.is_empty());
            if matches {
                forward.stop.store(true, Ordering::Relaxed);
            }
            !matches
        });
        forwards.len() != before
    }

    pub fn close_all(&self) {
        for forward in self.forwards.lock().unwrap().drain(..) {
            forward.stop.store(true, Ordering::Relaxed);
        }
    }
}

impl Drop for PortForwarder {
    fn drop(&mut self) {
        self.close_all();
    }
}
