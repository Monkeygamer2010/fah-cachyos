//! Talks to fah-client over its WebSocket, on a thread of its own.
//!
//! This is the same connection the `fahctl` script makes:
//! ws://127.0.0.1:7396/api/websocket, without an Origin header (fahctl uses
//! `suppress_origin=True`; the client checks Origin against the web pages it
//! trusts, and a local tool has no web origin). Commands are the JSON that
//! fahctl sends: `{"cmd": "state", "state": "fold"}`, plus `"group"` to
//! target one resource group. Schedules also set the cause the way Web
//! Control does: `{"cmd": "config", "config": {"cause": "cancer"}}`.
//!
//! The thread reconnects on its own when the client is not running yet or
//! restarts. The background runner (runner.rs) uses `connect_once`, `send`
//! and `close` for a single short connection instead.

use serde_json::{Map, Value};
use std::collections::HashMap;
use std::io::ErrorKind;
use std::net::{SocketAddr, TcpStream};
use std::sync::mpsc::{Receiver, Sender, TryRecvError};
use std::thread;
use std::time::{Duration, Instant};
use tungstenite::{Message, WebSocket};

use crate::event::Event;

const ADDRESS: &str = "127.0.0.1:7396";
const URL: &str = "ws://127.0.0.1:7396/api/websocket";

/// Wait this long between connection attempts. Connecting to a port nobody
/// listens on fails at once, so trying every second costs nothing and the
/// tray notices a restarted client within about a second.
const RETRY_DELAY: Duration = Duration::from_secs(1);
/// How long one read may block, so queued commands are sent promptly.
const READ_TIMEOUT: Duration = Duration::from_millis(200);
/// How long the WebSocket handshake, or sending one command, may take. The
/// client is on the same computer and answers at once; without a limit, a
/// client that accepts the connection but never answers (hung, say) would
/// block this thread for good, and the tray would never reconnect.
const STALL_LIMIT: Duration = Duration::from_secs(5);
/// The client sends at least a "ping" every 15 s; silence longer than this
/// means the connection is dead even if the socket has not noticed.
const SILENCE_LIMIT: Duration = Duration::from_secs(40);
/// The client drops a "state" (or "config") command whose timestamp (in
/// whole seconds) is not newer than the previous one of the same kind
/// (App::validateChange), so two in the same second would lose the second.
/// Keep them this far apart, also across reconnections: the client
/// remembers the last time even when it restarts.
const COMMAND_GAP: Duration = Duration::from_millis(1100);

/// The folding states the client understands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoldState {
    Fold,
    Pause,
    Finish,
}

impl FoldState {
    /// The word used in the protocol.
    pub fn as_str(self) -> &'static str {
        match self {
            FoldState::Fold => "fold",
            FoldState::Pause => "pause",
            FoldState::Finish => "finish",
        }
    }
}

/// A command for the client, sent from the main loop to this thread.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Fold, pause or finish.
    State {
        state: FoldState,
        /// `None` means every group, like fahctl without a group argument.
        group: Option<String>,
    },
    /// Set the cause to fold for (a machine-wide setting).
    Cause(String),
}

impl Command {
    /// The "cmd" word, which the client keeps separate times for.
    fn kind(&self) -> &'static str {
        match self {
            Command::State { .. } => "state",
            Command::Cause(_) => "config",
        }
    }
}

#[cfg(test)]
impl Command {
    /// The fold state a state command asks for (for tests).
    pub fn state(&self) -> Option<FoldState> {
        match self {
            Command::State { state, .. } => Some(*state),
            Command::Cause(_) => None,
        }
    }
}

/// The JSON text for a command, exactly what fahctl (for states) and Web
/// Control (for the cause) send.
pub fn command_json(command: &Command) -> String {
    let mut message = Map::new();
    message.insert("cmd".to_string(), Value::from(command.kind()));
    match command {
        Command::State { state, group } => {
            message.insert("state".to_string(), Value::from(state.as_str()));
            if let Some(group) = group {
                message.insert("group".to_string(), Value::from(group.as_str()));
            }
        }
        Command::Cause(cause) => {
            let config = serde_json::json!({ "cause": cause });
            message.insert("config".to_string(), config);
        }
    }
    Value::Object(message).to_string()
}

/// Runs forever on its own thread: connect, pass messages to the main loop
/// and commands to the client, reconnect when the connection drops. Returns
/// only when the main loop has gone away.
pub fn run(events: Sender<Event>, commands: Receiver<Command>) {
    // When the last command of each kind was sent, on any connection.
    let mut last_sent: HashMap<&'static str, Instant> = HashMap::new();
    loop {
        if let Ok(socket) = connect() {
            if events.send(Event::ClientConnected).is_err() {
                return;
            }
            match talk(socket, &events, &commands, &mut last_sent) {
                Ended::MainLoopGone => return,
                // Stopping or restarting the client ends the connection;
                // that is normal and the tray icon already shows it.
                Ended::ClientWentAway => {}
                Ended::Error(reason) => {
                    eprintln!("fah-tray: lost the connection to fah-client: {reason}")
                }
            }
        }

        // Not connected (any more). Said after every failed attempt too, so
        // the tray can keep its tooltip up to date while the client is
        // stopped (e.g. "Stopped on battery"); nothing changes on screen
        // unless the tooltip text does.
        if events.send(Event::ClientDisconnected).is_err() {
            return;
        }

        // Commands that arrive while disconnected cannot be delivered.
        loop {
            match commands.try_recv() {
                Ok(_) => {}
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return,
            }
        }
        thread::sleep(RETRY_DELAY);
    }
}

/// Opens the TCP connection and does the WebSocket handshake.
fn connect() -> Result<WebSocket<TcpStream>, String> {
    let address: SocketAddr = ADDRESS.parse().map_err(|_| "bad address".to_string())?;
    let stream =
        TcpStream::connect_timeout(&address, Duration::from_secs(2)).map_err(|e| e.to_string())?;
    // Limits for the handshake below; sends keep this write limit.
    stream
        .set_read_timeout(Some(STALL_LIMIT))
        .and_then(|()| stream.set_write_timeout(Some(STALL_LIMIT)))
        .map_err(|e| e.to_string())?;

    // Given just a URL, tungstenite sends only the five headers a WebSocket
    // handshake needs (Host, Connection, Upgrade, Sec-WebSocket-Version,
    // Sec-WebSocket-Key) and no Origin header.
    let (socket, _response) = tungstenite::client(URL, stream).map_err(|e| e.to_string())?;

    // From now on, give up waiting for a message after READ_TIMEOUT so the
    // loop in talk() can send queued commands.
    socket
        .get_ref()
        .set_read_timeout(Some(READ_TIMEOUT))
        .map_err(|e| e.to_string())?;
    Ok(socket)
}

/// For the background runner (runner.rs): connects and waits for the
/// client's whole state, the first message it sends after connecting.
/// Returns the open connection and that state.
pub fn connect_once() -> Result<(WebSocket<TcpStream>, Value), String> {
    let mut socket = connect()?;
    socket
        .get_ref()
        .set_read_timeout(Some(STALL_LIMIT))
        .map_err(|e| e.to_string())?;
    loop {
        match socket.read() {
            Ok(Message::Text(text)) => {
                let message: Value =
                    serde_json::from_str(text.as_str()).map_err(|e| e.to_string())?;
                // The whole state is an object; "ping" and changes are not.
                if message.is_object() {
                    return Ok((socket, message));
                }
            }
            Ok(Message::Close(_)) => return Err("the client closed the connection".to_string()),
            Ok(_) => {}
            Err(error) => return Err(error.to_string()),
        }
    }
}

/// Ends a connection politely: says goodbye, then waits (at most 2 s) for
/// the client's goodbye, so everything sent before it has arrived.
pub fn close(socket: &mut WebSocket<TcpStream>) {
    let _ = socket.get_ref().set_read_timeout(Some(READ_TIMEOUT));
    let _ = socket.close(None);
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        match socket.read() {
            Ok(_) => {}
            Err(tungstenite::Error::Io(error))
                if error.kind() == ErrorKind::WouldBlock || error.kind() == ErrorKind::TimedOut => {
            }
            Err(_) => return, // closed
        }
    }
}

/// Why a connection ended.
enum Ended {
    /// The main loop has quit, so this thread should stop too.
    MainLoopGone,
    /// The client closed the connection or stopped: normal.
    ClientWentAway,
    /// Something unusual, worth printing.
    Error(String),
}

/// Handles one open connection until it ends, and says why it ended.
fn talk<S: std::io::Read + std::io::Write>(
    mut socket: WebSocket<S>,
    events: &Sender<Event>,
    commands: &Receiver<Command>,
    last_sent: &mut HashMap<&'static str, Instant>,
) -> Ended {
    let mut last_heard = Instant::now();

    loop {
        // 1. Send every command that is waiting.
        loop {
            match commands.try_recv() {
                Ok(command) => {
                    if let Err(error) = send(&mut socket, &command, last_sent) {
                        return ended_by(error);
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => return Ended::MainLoopGone,
            }
        }

        // 2. Wait a little for a message from the client.
        match socket.read() {
            Ok(Message::Text(text)) => {
                last_heard = Instant::now();
                match serde_json::from_str::<Value>(text.as_str()) {
                    Ok(message) => {
                        if events.send(Event::ClientMessage(message)).is_err() {
                            return Ended::MainLoopGone;
                        }
                    }
                    Err(error) => {
                        eprintln!("fah-tray: ignoring a message that is not JSON: {error}")
                    }
                }
            }
            Ok(Message::Close(_)) => return Ended::ClientWentAway,
            // WebSocket-level pings (tungstenite answers them for us) etc.
            Ok(_) => last_heard = Instant::now(),
            // No message within READ_TIMEOUT (or waking from sleep ended
            // the wait: Interrupted): normal, unless it goes on too long.
            Err(tungstenite::Error::Io(error))
                if matches!(
                    error.kind(),
                    ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted
                ) =>
            {
                if last_heard.elapsed() > SILENCE_LIMIT {
                    return Ended::Error("no message from the client for 40 seconds".to_string());
                }
            }
            Err(error) => return ended_by(error),
        }
    }
}

/// Sorts a WebSocket error into "the client went away" (it stopped or
/// restarted, which drops the connection without a goodbye) or a real
/// error.
fn ended_by(error: tungstenite::Error) -> Ended {
    use tungstenite::error::ProtocolError;
    let went_away = match &error {
        tungstenite::Error::ConnectionClosed | tungstenite::Error::AlreadyClosed => true,
        tungstenite::Error::Protocol(ProtocolError::ResetWithoutClosingHandshake) => true,
        tungstenite::Error::Io(io) => matches!(
            io.kind(),
            ErrorKind::ConnectionReset
                | ErrorKind::ConnectionAborted
                | ErrorKind::BrokenPipe
                | ErrorKind::UnexpectedEof
        ),
        _ => false,
    };
    if went_away {
        Ended::ClientWentAway
    } else {
        Ended::Error(error.to_string())
    }
}

/// Sends one command, waiting first if the previous command of the same
/// kind was less than COMMAND_GAP ago.
pub fn send<S: std::io::Read + std::io::Write>(
    socket: &mut WebSocket<S>,
    command: &Command,
    last_sent: &mut HashMap<&'static str, Instant>,
) -> Result<(), tungstenite::Error> {
    if let Some(previous) = last_sent.get(command.kind()) {
        let since = previous.elapsed();
        if since < COMMAND_GAP {
            thread::sleep(COMMAND_GAP - since);
        }
    }
    socket.send(Message::text(command_json(command)))?;
    last_sent.insert(command.kind(), Instant::now());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::ClientState;
    use std::sync::mpsc;

    #[test]
    fn commands_match_fahctl() {
        // fahctl: msg = dict(cmd = 'state', state = args.command), plus
        // msg['group'] when a group is given.
        let all = Command::State {
            state: FoldState::Pause,
            group: None,
        };
        assert_eq!(command_json(&all), r#"{"cmd":"state","state":"pause"}"#);

        let default_group = Command::State {
            state: FoldState::Fold,
            group: Some(String::new()),
        };
        assert_eq!(
            command_json(&default_group),
            r#"{"cmd":"state","group":"","state":"fold"}"#
        );

        let finish = Command::State {
            state: FoldState::Finish,
            group: Some("gpu".to_string()),
        };
        let parsed: Value = serde_json::from_str(&command_json(&finish)).unwrap();
        assert_eq!(
            parsed,
            serde_json::json!({"cmd": "state", "state": "finish", "group": "gpu"})
        );
    }

    #[test]
    fn the_cause_is_set_like_web_control_does() {
        // Web Control: this.$adapter.send({cmd: 'config', config: {cause}})
        let command = Command::Cause("covid-19".to_string());
        assert_eq!(
            command_json(&command),
            r#"{"cmd":"config","config":{"cause":"covid-19"}}"#
        );
    }

    #[test]
    fn a_client_that_never_answers_does_not_block_forever() {
        // Something listens on a port but never answers the handshake.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let stream = TcpStream::connect(address).unwrap();
        stream.set_read_timeout(Some(STALL_LIMIT)).unwrap();
        let start = Instant::now();
        let result = tungstenite::client("ws://127.0.0.1/api/websocket", stream);
        assert!(result.is_err());
        assert!(start.elapsed() < STALL_LIMIT + Duration::from_secs(2));
        drop(listener);
    }

    /// A pretend connection: each read gets the next answer, then its end.
    struct Reads(Vec<std::io::Result<&'static [u8]>>);

    impl std::io::Read for Reads {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            if self.0.is_empty() {
                return Ok(0);
            }
            let bytes = self.0.remove(0)?;
            buffer[..bytes.len()].copy_from_slice(bytes);
            Ok(bytes.len())
        }
    }

    impl std::io::Write for Reads {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn waking_from_sleep_keeps_the_connection() {
        // Linux ends a read that waits with a time limit when the computer
        // wakes up. The client's next message still arrives.
        let stream = Reads(vec![
            Err(ErrorKind::WouldBlock.into()),
            Err(ErrorKind::Interrupted.into()),
            Ok(b"\x81\x06\"ping\""), // a WebSocket text message
        ]);
        let role = tungstenite::protocol::Role::Client;
        let socket = WebSocket::from_raw_socket(stream, role, None);
        let (events, receiver) = mpsc::channel();
        let (_commands, command_receiver) = mpsc::channel();
        let ended = talk(socket, &events, &command_receiver, &mut HashMap::new());
        assert!(matches!(ended, Ended::ClientWentAway), "only at its end");
        assert!(matches!(receiver.try_recv(), Ok(Event::ClientMessage(_))));
    }

    #[test]
    fn a_stopping_client_is_not_an_error() {
        use std::io;
        use tungstenite::error::ProtocolError;
        // What a stopped or restarted client looks like from here.
        let normal = [
            tungstenite::Error::ConnectionClosed,
            tungstenite::Error::Protocol(ProtocolError::ResetWithoutClosingHandshake),
            tungstenite::Error::Io(io::Error::from(io::ErrorKind::ConnectionReset)),
            tungstenite::Error::Io(io::Error::from(io::ErrorKind::UnexpectedEof)),
        ];
        for error in normal {
            assert!(matches!(ended_by(error), Ended::ClientWentAway));
        }
        // Anything else is printed.
        let odd = tungstenite::Error::Utf8("bad text".to_string());
        assert!(matches!(ended_by(odd), Ended::Error(_)));
    }

    /// Reads events, keeping `state` up to date, until `done` says so or
    /// the time runs out.
    fn wait_for(
        events: &mpsc::Receiver<Event>,
        state: &mut ClientState,
        seconds: u64,
        done: impl Fn(&ClientState) -> bool,
    ) -> bool {
        let deadline = Instant::now() + Duration::from_secs(seconds);
        while Instant::now() < deadline {
            if let Ok(event) = events.recv_timeout(Duration::from_millis(200)) {
                match event {
                    Event::ClientConnected | Event::ClientDisconnected => {
                        *state = ClientState::new()
                    }
                    Event::ClientMessage(message) => state.apply(message),
                    _ => {}
                }
            }
            if done(state) {
                return true;
            }
        }
        false
    }

    /// Talks to a real fah-client. Run with `cargo test -- --ignored` while
    /// fah-client is running.
    #[test]
    #[ignore = "needs a running fah-client on 127.0.0.1:7396"]
    fn live_client_state_fold_and_pause() {
        let (event_sender, events) = mpsc::channel();
        let (commands, command_receiver) = mpsc::channel();
        thread::spawn(move || run(event_sender, command_receiver));

        let mut state = ClientState::new();
        assert!(
            wait_for(&events, &mut state, 10, |s| s.has_data()),
            "no state from the client"
        );
        let start = state.summary().unwrap();
        println!(
            "connected to fah-client {}, all paused: {}",
            start.version,
            start.all_paused()
        );

        // Switch to the other state and back, checking the client follows.
        let order = if start.all_paused() {
            [FoldState::Fold, FoldState::Pause]
        } else {
            [FoldState::Pause, FoldState::Fold]
        };
        for wanted in order {
            commands
                .send(Command::State {
                    state: wanted,
                    group: None,
                })
                .unwrap();
            let paused = wanted == FoldState::Pause;
            let followed = wait_for(&events, &mut state, 10, |s| {
                s.summary().is_some_and(|sum| sum.all_paused() == paused)
            });
            assert!(followed, "client did not {}", wanted.as_str());
            println!(
                "sent {:?}; client now: {:?}",
                wanted,
                state.summary().unwrap().status
            );
        }
    }
}
