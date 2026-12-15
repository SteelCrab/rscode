//! `PersistentProtocol` of src/vs/base/parts/ipc/common/ipc.net.ts over a TCP socket: numbered Regular messages that
//! stay queued until the other side acknowledges them, Control messages outside that flow, keep-alives every
//! `KEEP_ALIVE_SEND_TIME`, the socket timeout of `_recvAckCheck`, replay requests, and the socket swap of a reconnection
//! (`beginAcceptReconnection`, `endAcceptReconnection`). A writer thread owns the socket's write half, so a full send
//! buffer never blocks the reader, which needs the state lock to take acks.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use crate::frame::{Frame, FrameReader, FrameType, encode_frame};

/// `ProtocolConstants.KeepAliveSendTime`.
pub const KEEP_ALIVE_SEND_TIME: Duration = Duration::from_secs(5);
/// `ProtocolConstants.TimeoutTime`.
pub const TIMEOUT_TIME: Duration = Duration::from_secs(20);

/// What the protocol hands its reader.
#[derive(Debug, PartialEq)]
pub enum Event {
    /// `onMessage`: a Regular message, in order.
    Message(Vec<u8>),
    /// `onControlMessage`.
    Control(Vec<u8>),
    /// `onSocketClose` or `onSocketTimeout` of the current socket: a reconnection may follow.
    SocketClosed,
    /// `onDidDispose`: the other side sent Disconnect.
    Disconnect,
}

struct State {
    /// Bumped by every new socket: a reader of an older one reports nothing.
    generation: u64,
    outgoing_id: u32,
    incoming_id: u32,
    incoming_ack_id: u32,
    outgoing_ack_id: u32,
    unacked: VecDeque<(Frame, Instant)>,
    reconnecting: bool,
    disposed: bool,
    last_read: Instant,
    last_replay_request: Option<Instant>,
    last_keep_alive: Instant,
    /// The current socket, to shut it down on a timeout, a swap or `close`.
    socket: Option<TcpStream>,
}

enum Write_ {
    Bytes(u64, Vec<u8>),
    Socket(u64, TcpStream),
}

struct Inner {
    state: Mutex<State>,
    writer: Mutex<Sender<Write_>>,
    events: Sender<Event>,
}

/// A protocol on one connection; clones share it.
#[derive(Clone)]
pub struct Protocol {
    inner: Arc<Inner>,
}

impl Protocol {
    /// `new PersistentProtocol({ socket, initialChunk })`.
    pub fn new(socket: TcpStream, initial: &[u8]) -> anyhow::Result<(Protocol, Receiver<Event>)> {
        let (events, receiver) = channel();
        let (writer, writes) = channel();
        let state = State {
            generation: 0,
            outgoing_id: 0,
            incoming_id: 0,
            incoming_ack_id: 0,
            outgoing_ack_id: 0,
            unacked: VecDeque::new(),
            reconnecting: false,
            disposed: false,
            last_read: Instant::now(),
            last_replay_request: None,
            last_keep_alive: Instant::now(),
            socket: Some(socket.try_clone()?),
        };
        let inner = Arc::new(Inner { state: Mutex::new(state), writer: Mutex::new(writer), events });
        spawn_writer(writes);
        let protocol = Protocol { inner };
        protocol.write(Write_::Socket(0, socket.try_clone()?));
        spawn_reader(Arc::downgrade(&protocol.inner), socket, 0, initial.to_vec());
        spawn_keep_alive(Arc::downgrade(&protocol.inner));
        Ok((protocol, receiver))
    }

    fn write(&self, write: Write_) {
        let _ = self.inner.writer.lock().unwrap().send(write);
    }

    fn write_frame(&self, generation: u64, frame: &Frame) {
        let mut bytes = Vec::with_capacity(crate::frame::HEADER_LENGTH + frame.data.len());
        encode_frame(frame, &mut bytes);
        self.write(Write_::Bytes(generation, bytes));
    }

    /// `send`: a Regular message, kept until acknowledged; held back while reconnecting.
    pub fn send(&self, data: Vec<u8>) {
        let mut state = self.inner.state.lock().unwrap();
        if state.disposed {
            return;
        }
        state.outgoing_id += 1;
        state.incoming_ack_id = state.incoming_id;
        let frame = Frame { kind: FrameType::Regular, id: state.outgoing_id, ack: state.incoming_ack_id, data };
        let generation = state.generation;
        let reconnecting = state.reconnecting;
        state.unacked.push_back((frame.clone(), Instant::now()));
        drop(state);
        if !reconnecting {
            self.write_frame(generation, &frame);
        }
    }

    /// `sendControl`: outside the acknowledge flow.
    pub fn send_control(&self, data: Vec<u8>) {
        let generation = self.inner.state.lock().unwrap().generation;
        self.write_frame(generation, &Frame { kind: FrameType::Control, id: 0, ack: 0, data });
    }

    /// `beginAcceptReconnection`: the next messages go to `socket`; Regular ones wait for `end_accept_reconnection`.
    pub fn begin_accept_reconnection(&self, socket: TcpStream, initial: &[u8]) -> anyhow::Result<()> {
        let mut state = self.inner.state.lock().unwrap();
        if let Some(old) = state.socket.take() {
            let _ = old.shutdown(Shutdown::Both);
        }
        state.generation += 1;
        state.reconnecting = true;
        state.last_replay_request = None;
        state.last_read = Instant::now();
        state.socket = Some(socket.try_clone()?);
        let generation = state.generation;
        drop(state);
        self.write(Write_::Socket(generation, socket.try_clone()?));
        spawn_reader(Arc::downgrade(&self.inner), socket, generation, initial.to_vec());
        Ok(())
    }

    /// `endAcceptReconnection`: acknowledge what came in, then send again what the other side has not acknowledged.
    pub fn end_accept_reconnection(&self) {
        let mut state = self.inner.state.lock().unwrap();
        state.reconnecting = false;
        state.incoming_ack_id = state.incoming_id;
        let generation = state.generation;
        let ack = Frame { kind: FrameType::Ack, id: 0, ack: state.incoming_ack_id, data: Vec::new() };
        let now = Instant::now();
        let replay: Vec<Frame> = state.unacked.iter_mut().map(|(frame, written)| {
            *written = now;
            frame.clone()
        }).collect();
        drop(state);
        self.write_frame(generation, &ack);
        for frame in &replay {
            self.write_frame(generation, frame);
        }
    }

    /// `sendDisconnect` and `dispose`: tells the other side, then closes the socket.
    pub fn close(&self) {
        let mut state = self.inner.state.lock().unwrap();
        if state.disposed {
            return;
        }
        state.disposed = true;
        let generation = state.generation;
        let socket = state.socket.take();
        drop(state);
        self.write_frame(generation, &Frame { kind: FrameType::Disconnect, id: 0, ack: 0, data: Vec::new() });
        // The writer drains the Disconnect frame before the socket goes: shut down after it, from the writer's queue.
        if let Some(socket) = socket {
            self.write(Write_::Socket(u64::MAX, socket));
        }
    }

    /// Shuts the current socket down, as a timeout does: the reader reports `SocketClosed`.
    pub fn drop_socket(&self) {
        if let Some(socket) = self.inner.state.lock().unwrap().socket.as_ref() {
            let _ = socket.shutdown(Shutdown::Both);
        }
    }

    pub fn is_closed(&self) -> bool {
        self.inner.state.lock().unwrap().disposed
    }

    /// `getMillisSinceLastIncomingData`.
    pub fn millis_since_last_incoming_data(&self) -> u64 {
        self.inner.state.lock().unwrap().last_read.elapsed().as_millis() as u64
    }

    /// `readEntireBuffer` has no use here: leftover bytes go to the reader of the socket they came with.
    fn receive(inner: &Arc<Inner>, generation: u64, frame: Frame) {
        let protocol = Protocol { inner: inner.clone() };
        let mut state = inner.state.lock().unwrap();
        if state.generation != generation {
            return;
        }
        state.last_read = Instant::now();
        if frame.ack > state.outgoing_ack_id {
            state.outgoing_ack_id = frame.ack;
            while state.unacked.front().is_some_and(|(first, _)| first.id <= frame.ack) {
                state.unacked.pop_front();
            }
        }
        match frame.kind {
            FrameType::Regular => {
                if frame.id <= state.incoming_id {
                    return;
                }
                if frame.id != state.incoming_id + 1 {
                    // A message was missed: ask for the unacknowledged ones again, at most every 10 s.
                    if state.last_replay_request.is_none_or(|last| last.elapsed() > Duration::from_secs(10)) {
                        state.last_replay_request = Some(Instant::now());
                        drop(state);
                        protocol.write_frame(generation, &Frame { kind: FrameType::ReplayRequest, id: 0, ack: 0, data: Vec::new() });
                    }
                    return;
                }
                state.incoming_id = frame.id;
                drop(state);
                let _ = inner.events.send(Event::Message(frame.data));
            }
            FrameType::Control => {
                drop(state);
                let _ = inner.events.send(Event::Control(frame.data));
            }
            FrameType::Disconnect => {
                drop(state);
                let _ = inner.events.send(Event::Disconnect);
            }
            FrameType::ReplayRequest => {
                let now = Instant::now();
                let replay: Vec<Frame> = state.unacked.iter_mut().map(|(frame, written)| {
                    *written = now;
                    frame.clone()
                }).collect();
                drop(state);
                for frame in &replay {
                    protocol.write_frame(generation, frame);
                }
            }
            FrameType::None | FrameType::Ack | FrameType::Pause | FrameType::Resume | FrameType::KeepAlive => {}
        }
    }

    /// `_sendAckCheck`, without its 2 s delay: the reader acknowledges what one read brought in.
    fn send_ack(inner: &Arc<Inner>, generation: u64) {
        let mut state = inner.state.lock().unwrap();
        if state.generation != generation || state.incoming_id <= state.incoming_ack_id || state.reconnecting {
            return;
        }
        state.incoming_ack_id = state.incoming_id;
        let ack = Frame { kind: FrameType::Ack, id: 0, ack: state.incoming_ack_id, data: Vec::new() };
        drop(state);
        Protocol { inner: inner.clone() }.write_frame(generation, &ack);
    }
}

fn spawn_writer(writes: Receiver<Write_>) {
    std::thread::Builder::new()
        .name("remote-writer".into())
        .spawn(move || {
            let mut current: Option<(u64, TcpStream)> = None;
            for write in writes {
                match write {
                    Write_::Socket(u64::MAX, socket) => {
                        let _ = socket.shutdown(Shutdown::Both);
                    }
                    Write_::Socket(generation, socket) => {
                        let _ = socket.set_nodelay(true);
                        current = Some((generation, socket));
                    }
                    Write_::Bytes(generation, bytes) => {
                        if let Some((current_generation, socket)) = current.as_mut()
                            && *current_generation == generation
                        {
                            // A failed write means the socket is gone: its reader reports it.
                            let _ = socket.write_all(&bytes);
                        }
                    }
                }
            }
        })
        .expect("spawn remote writer thread");
}

fn spawn_reader(inner: Weak<Inner>, mut socket: TcpStream, generation: u64, initial: Vec<u8>) {
    std::thread::Builder::new()
        .name("remote-reader".into())
        .spawn(move || {
            let mut reader = FrameReader::default();
            reader.push(&initial);
            let mut chunk = vec![0u8; 64 * 1024];
            let mut first = true;
            loop {
                if !first {
                    let n = match socket.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    reader.push(&chunk[..n]);
                }
                first = false;
                let Some(inner) = inner.upgrade() else { return };
                loop {
                    match reader.next_frame() {
                        Ok(Some(frame)) => Protocol::receive(&inner, generation, frame),
                        Ok(None) => break,
                        Err(_) => {
                            let _ = socket.shutdown(Shutdown::Both);
                            break;
                        }
                    }
                }
                Protocol::send_ack(&inner, generation);
            }
            let Some(inner) = inner.upgrade() else { return };
            let state = inner.state.lock().unwrap();
            let current = state.generation == generation && !state.disposed;
            drop(state);
            if current {
                let _ = inner.events.send(Event::SocketClosed);
            }
        })
        .expect("spawn remote reader thread");
}

/// `_sendKeepAlive` every `KEEP_ALIVE_SEND_TIME`, and `_recvAckCheck`'s timeout: a message unacknowledged for
/// `TIMEOUT_TIME` while nothing came in for as long ends the socket.
fn spawn_keep_alive(inner: Weak<Inner>) {
    std::thread::Builder::new()
        .name("remote-keepalive".into())
        .spawn(move || {
            loop {
                std::thread::sleep(Duration::from_millis(500));
                let Some(inner) = inner.upgrade() else { return };
                let mut state = inner.state.lock().unwrap();
                if state.disposed {
                    return;
                }
                let timed_out = state.unacked.front().is_some_and(|(_, written)| written.elapsed() > TIMEOUT_TIME) && state.last_read.elapsed() > TIMEOUT_TIME;
                if timed_out && !state.reconnecting {
                    if let Some(socket) = state.socket.as_ref() {
                        let _ = socket.shutdown(Shutdown::Both);
                    }
                    continue;
                }
                let due = state.last_keep_alive.elapsed() >= KEEP_ALIVE_SEND_TIME;
                if due && !state.reconnecting {
                    state.last_keep_alive = Instant::now();
                    let frame = Frame { kind: FrameType::KeepAlive, id: 0, ack: state.incoming_ack_id, data: Vec::new() };
                    let generation = state.generation;
                    drop(state);
                    Protocol { inner }.write_frame(generation, &frame);
                }
            }
        })
        .expect("spawn remote keep-alive thread");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        (client, server)
    }

    fn recv(events: &Receiver<Event>) -> Event {
        events.recv_timeout(Duration::from_secs(5)).unwrap()
    }

    /// Two protocols talk; the acknowledged messages leave the queue, so a reconnection replays only the rest.
    #[test]
    fn messages_flow_and_a_reconnection_replays_the_unacknowledged() {
        let (a, b) = pair();
        let (left, left_events) = Protocol::new(a, &[]).unwrap();
        let (right, right_events) = Protocol::new(b, &[]).unwrap();
        left.send_control(b"hello".to_vec());
        assert_eq!(recv(&right_events), Event::Control(b"hello".to_vec()));
        left.send(b"one".to_vec());
        left.send(b"two".to_vec());
        assert_eq!(recv(&right_events), Event::Message(b"one".to_vec()));
        assert_eq!(recv(&right_events), Event::Message(b"two".to_vec()));
        right.send(b"back".to_vec());
        assert_eq!(recv(&left_events), Event::Message(b"back".to_vec()));
        // The acks of "one" and "two" reached the left side.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !left.inner.state.lock().unwrap().unacked.is_empty() {
            assert!(Instant::now() < deadline, "acks arrive");
            std::thread::sleep(Duration::from_millis(5));
        }
        // The socket drops; "three" waits, then goes over the new socket.
        left.drop_socket();
        assert_eq!(recv(&left_events), Event::SocketClosed);
        assert_eq!(recv(&right_events), Event::SocketClosed);
        left.send(b"three".to_vec());
        let (a, b) = pair();
        left.begin_accept_reconnection(a, &[]).unwrap();
        right.begin_accept_reconnection(b, &[]).unwrap();
        right.end_accept_reconnection();
        left.end_accept_reconnection();
        assert_eq!(recv(&right_events), Event::Message(b"three".to_vec()));
        left.close();
        assert_eq!(recv(&right_events), Event::Disconnect);
    }
}
