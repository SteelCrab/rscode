//! The remote connection of a remote window (port/notes.md "Remote (proposal)"): the socket to the remote extension
//! host agent server (nodeSocketFactory.ts), `PersistentProtocol` (ipc.net.ts), the handshake of
//! remoteAgentConnection.ts, the IPC channels of ipc.ts, and the clients of the server's channels the workbench uses.
#![forbid(unsafe_code)]

pub mod frame;
pub mod ipc;
pub mod protocol;
pub mod connection;
pub mod environment;
pub mod fs;
pub mod management;
pub mod terminal;
pub mod tunnel;
