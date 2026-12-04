//! Authenticated localhost transport and type-safe wire protocol for the Photoshop bridge.
use anyhow::{Context, Result, bail};
use eframe::egui;
use moya_gpu::Depth;
use moya_io::SampleDepth;
use serde::{Deserialize, Deserializer, Serialize, Serializer, de};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fmt,
    fs::{self, OpenOptions},
    io::{self, Write},
    net::{TcpListener, TcpStream},
    num::NonZeroU32,
    ops::Deref,
    path::{Path, PathBuf},
    sync::{Arc, atomic::{AtomicBool, Ordering}, mpsc},
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};
use tungstenite::{Message, WebSocket};
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;

const PORT: u16 = 47811;

/// Validated 36-character hyphenated hexadecimal UUID identifying a bridge session.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct SessionId(String);

impl SessionId {
    pub fn parse(id: impl Into<String>) -> Result<Self> {
        let id = id.into();
        if !valid_id(&id) { bail!("session id must be a UUID"); }
        Ok(Self(id))
    }

    pub fn as_str(&self) -> &str { &self.0 }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result { self.as_str().fmt(f) }
}

impl<'de> Deserialize<'de> for SessionId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let s = String::deserialize(deserializer)?;
        Self::parse(s).map_err(de::Error::custom)
    }
}

/// Filesystem path guaranteed at construction/deserialization to be absolute.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(transparent)]
pub struct AbsolutePath(PathBuf);

impl AbsolutePath {
    pub fn new(path: PathBuf) -> Result<Self> {
        if !path.is_absolute() { bail!("path must be an absolute path"); }
        Ok(Self(path))
    }

    pub fn as_path(&self) -> &Path { &self.0 }

    pub fn into_path_buf(self) -> PathBuf { self.0 }

    pub fn with_file_name(&self, file_name: impl AsRef<std::ffi::OsStr>) -> Self {
        let next = self.0.with_file_name(file_name);
        debug_assert!(next.is_absolute());
        Self(next)
    }

    pub fn with_extension(&self, ext: impl AsRef<std::ffi::OsStr>) -> Self {
        let next = self.0.with_extension(ext);
        debug_assert!(next.is_absolute());
        Self(next)
    }
}

impl Deref for AbsolutePath {
    type Target = Path;
    fn deref(&self) -> &Path { &self.0 }
}

impl<'de> Deserialize<'de> for AbsolutePath {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let path = PathBuf::deserialize(deserializer)?;
        Self::new(path).map_err(de::Error::custom)
    }
}

/// Photoshop document bit depth (`8`, `16`, or `32` on the wire; impossible to hold `24`, `0`, etc.).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BitDepth {
    Eight,
    Sixteen,
    ThirtyTwo,
}

impl BitDepth {
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::Eight => 8,
            Self::Sixteen => 16,
            Self::ThirtyTwo => 32,
        }
    }

    pub const fn is_float(self) -> bool {
        matches!(self, Self::ThirtyTwo)
    }
}

impl From<SampleDepth> for BitDepth {
    fn from(depth: SampleDepth) -> Self {
        match depth {
            SampleDepth::U8 => Self::Eight,
            SampleDepth::U16 => Self::Sixteen,
            SampleDepth::F32 => Self::ThirtyTwo,
        }
    }
}

impl From<BitDepth> for SampleDepth {
    fn from(depth: BitDepth) -> Self {
        match depth {
            BitDepth::Eight => Self::U8,
            BitDepth::Sixteen => Self::U16,
            BitDepth::ThirtyTwo => Self::F32,
        }
    }
}

impl From<BitDepth> for Depth {
    fn from(depth: BitDepth) -> Self {
        match depth {
            BitDepth::Eight => Self::Eight,
            BitDepth::Sixteen => Self::Sixteen,
            BitDepth::ThirtyTwo => Self::Float,
        }
    }
}

impl Serialize for BitDepth {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_u8(self.as_u8())
    }
}

impl<'de> Deserialize<'de> for BitDepth {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        match u8::deserialize(deserializer)? {
            8 => Ok(Self::Eight),
            16 => Ok(Self::Sixteen),
            32 => Ok(Self::ThirtyTwo),
            other => Err(de::Error::custom(format!("bit depth must be 8, 16, or 32 (got {other})"))),
        }
    }
}

/// Layer opacity percentage guaranteed finite and within `0.0..=100.0`.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(transparent)]
pub struct PercentOpacity(f32);

impl PercentOpacity {
    pub fn new(percent: f32) -> Result<Self> {
        if !percent.is_finite() || !(0.0..=100.0).contains(&percent) {
            bail!("layer opacity must be between 0 and 100");
        }
        Ok(Self(percent))
    }

    pub fn from_unit(unit: f32) -> Self {
        let clamped = if unit.is_finite() { unit.clamp(0.0, 1.0) } else { 1.0 };
        Self(clamped * 100.0)
    }

    #[cfg(test)]
    pub fn get(self) -> f32 { self.0 }
}

impl<'de> Deserialize<'de> for PercentOpacity {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let value = f32::deserialize(deserializer)?;
        Self::new(value).map_err(de::Error::custom)
    }
}

#[derive(Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Edit {
    pub id: SessionId,
    pub source: AbsolutePath,
    pub project_path: Option<AbsolutePath>,
    pub document: Document,
    pub return_mode: ReturnMode,
}

#[derive(Clone, Deserialize)]
pub struct Document {
    pub name: String,
    pub id: i64,
    pub depth: BitDepth,
    pub width: NonZeroU32,
    pub height: NonZeroU32,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum ReturnMode {
    Layers,
    Composite,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum LayerBlend {
    Screen,
    LinearDodge,
    Lighten,
    Normal,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct ResultLayer {
    pub path: AbsolutePath,
    pub name: String,
    pub blend: LayerBlend,
    pub opacity: PercentOpacity,
    pub visible: bool,
}

/// Mutually exclusive bridge result payload: `Layers` cannot carry a `composite`, and `Composite`
/// cannot carry `layers` or omit its path. Wire serialization emits the exact UXP JSON shape.
#[derive(Clone, Debug, PartialEq)]
pub enum ResultPayload {
    Layers(Vec<ResultLayer>),
    Composite(AbsolutePath),
}

#[derive(Clone, Debug, PartialEq)]
pub struct ResultMessage {
    pub id: SessionId,
    pub depth: BitDepth,
    pub payload: ResultPayload,
    pub project_path: AbsolutePath,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ResultMessageWire {
    id: SessionId,
    depth: BitDepth,
    return_mode: ReturnMode,
    group_name: String,
    layers: Vec<ResultLayer>,
    composite: Option<AbsolutePath>,
    project_path: AbsolutePath,
}

impl Serialize for ResultMessage {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        let (return_mode, layers, composite) = match &self.payload {
            ResultPayload::Layers(layers) => (ReturnMode::Layers, layers.clone(), None),
            ResultPayload::Composite(path) => (ReturnMode::Composite, Vec::new(), Some(path.clone())),
        };
        ResultMessageWire {
            id: self.id.clone(),
            depth: self.depth,
            return_mode,
            group_name: "Moya".into(),
            layers,
            composite,
            project_path: self.project_path.clone(),
        }.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for ResultMessage {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        let wire = ResultMessageWire::deserialize(deserializer)?;
        if wire.group_name != "Moya" {
            return Err(de::Error::custom("result groupName must be Moya"));
        }
        let payload = match (wire.return_mode, wire.composite) {
            (ReturnMode::Layers, None) => ResultPayload::Layers(wire.layers),
            (ReturnMode::Layers, Some(_)) => {
                return Err(de::Error::custom("layers result cannot have a composite"));
            }
            (ReturnMode::Composite, Some(path)) if wire.layers.is_empty() => {
                ResultPayload::Composite(path)
            }
            (ReturnMode::Composite, _) => {
                return Err(de::Error::custom("composite result needs an absolute composite path and no layers"));
            }
        };
        Ok(Self {
            id: wire.id,
            depth: wire.depth,
            payload,
            project_path: wire.project_path,
        })
    }
}

/// Exhaustive set of messages Moya sends over the bridge (no untyped `serde_json::Value` replies).
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum OutboundMessage {
    Opened { id: SessionId },
    Cancelled { id: SessionId },
    Error { id: SessionId, message: String },
    Result(ResultMessage),
}

pub enum Event {
    Edit(Edit),
    Placed(SessionId),
    Error { id: SessionId, message: String },
    Disconnected,
}

pub struct Bridge {
    pub events: mpsc::Receiver<Event>,
    outgoing: mpsc::Sender<OutboundMessage>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    discovery: PathBuf,
    token: String,
}

impl Bridge {
    pub fn start(ctx: egui::Context) -> Result<Self> {
        // Bind before touching discovery: a second app must leave the owner alone.
        let listeners = bind_loopback(PORT)?;
        let mut random = [0u8; 16];
        getrandom::fill(&mut random).map_err(|error| anyhow::anyhow!("Generating bridge token: {error}"))?;
        let token: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let discovery = crate::platform_paths::bridge_discovery_path()?;
        let directory = discovery.parent().context("Discovery path has no directory")?;
        fs::create_dir_all(directory)?;
        let temporary = directory.join(format!(".bridge-{token}.json"));
        let publish = (|| -> Result<()> {
            let mut options = OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            options.mode(0o600);
            // Windows inherits the current user's private APPDATA directory ACL.
            let mut file = options.open(&temporary)?;
            serde_json::to_writer(&mut file, &json!({
                "version": 2, "port": PORT, "token": token, "pid": std::process::id(),
            }))?;
            file.flush()?;
            fs::rename(&temporary, &discovery)?;
            Ok(())
        })();
        if let Err(error) = publish {
            let _ = fs::remove_file(&temporary);
            return Err(error.context("publishing Photoshop bridge discovery"));
        }
        let (event_tx, events) = mpsc::channel();
        let (outgoing, outgoing_rx) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let worker_stop = stop.clone();
        let worker_token = token.clone();
        let worker = thread::Builder::new().name("photoshop-bridge".into()).spawn(move || {
            serve(listeners, &worker_token, worker_stop, event_tx, outgoing_rx, ctx);
        });
        match worker {
            Ok(worker) => Ok(Self {
                events, outgoing, stop, thread: Some(worker), discovery, token,
            }),
            Err(error) => {
                remove_owned_discovery(&discovery, &token);
                Err(error.into())
            }
        }
    }

    pub fn send(&self, message: OutboundMessage) {
        let _ = self.outgoing.send(message);
    }
}

impl Drop for Bridge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(worker) = self.thread.take() {
            let _ = worker.join();
        }
        remove_owned_discovery(&self.discovery, &self.token);
    }
}

fn remove_owned_discovery(path: &Path, token: &str) {
    if fs::read(path).ok().and_then(|bytes| serde_json::from_slice::<Value>(&bytes).ok())
        .is_some_and(|value| value["token"].as_str() == Some(token))
    {
        let _ = fs::remove_file(path);
    }
}

fn bind_loopback(port: u16) -> Result<Vec<TcpListener>> {
    let explain = |error: io::Error| {
        let reason = match error.kind() {
            io::ErrorKind::AddrInUse => format!("port {port} is already used by another program"),
            // Windows reports reserved ("excluded") ports as access denied (WSAEACCES).
            io::ErrorKind::PermissionDenied => format!("port {port} is reserved or blocked on this computer (Windows: see `netsh interface ipv4 show excludedportrange protocol=tcp`)"),
            _ => return anyhow::Error::from(error),
        };
        anyhow::Error::from(error).context(reason)
    };
    let ipv4 = TcpListener::bind(("127.0.0.1", port)).map_err(explain)
        .context("starting IPv4 Photoshop bridge")?;
    let port = ipv4.local_addr()?.port();
    let mut listeners = vec![ipv4];
    match TcpListener::bind(("::1", port)) {
        Ok(listener) => listeners.push(listener),
        Err(error) if matches!(error.kind(), io::ErrorKind::AddrNotAvailable | io::ErrorKind::Unsupported)
            || matches!(error.raw_os_error(), Some(47 | 97 | 10047)) => {
            eprintln!("IPv6 loopback unavailable; Photoshop bridge uses IPv4 only: {error}");
        }
        Err(error) => return Err(explain(error)).context("starting IPv6 Photoshop bridge"),
    }
    for listener in &listeners { listener.set_nonblocking(true)?; }
    Ok(listeners)
}

fn server_proof(token: &str, nonce: &str) -> String {
    let mut hash = Sha256::new();
    hash.update(token.as_bytes());
    hash.update(nonce.as_bytes());
    format!("{:x}", hash.finalize())
}

fn accept_socket(stream: TcpStream) -> Result<WebSocket<TcpStream>> {
    // macOS accepted sockets inherit O_NONBLOCK from their listener.
    stream.set_nonblocking(false)?;
    let timeout = Some(Duration::from_millis(250));
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)?;
    let config = tungstenite::protocol::WebSocketConfig::default()
        .max_message_size(Some(4096))
        .max_frame_size(Some(4096));
    let socket = tungstenite::accept_with_config(stream, Some(config))?;
    socket.get_ref().set_nonblocking(true)?;
    Ok(socket)
}

fn authenticated_nonce<'a>(value: &'a Value, token: &str) -> Option<&'a str> {
    if value["type"] != "hello" || value["version"].as_u64() != Some(2)
        || value["token"].as_str() != Some(token)
        || value["client"] != "moya-bridge"
    {
        return None;
    }
    value["nonce"].as_str().filter(|nonce|
        nonce.len() == 64 && nonce.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn valid_id(id: &str) -> bool {
    id.len() == 36 && id.bytes().enumerate().all(|(index, byte)| {
        if matches!(index, 8 | 13 | 18 | 23) { byte == b'-' } else { byte.is_ascii_hexdigit() }
    })
}

fn parse_event(value: Value) -> Result<Event> {
    match value["type"].as_str() {
        Some("edit") => Ok(Event::Edit(serde_json::from_value(value)?)),
        Some("placed") => {
            let id = SessionId::parse(value["id"].as_str().context("missing message id")?)?;
            Ok(Event::Placed(id))
        }
        Some("error") => {
            let id = SessionId::parse(value["id"].as_str().context("missing message id")?)?;
            let message = value["message"].as_str().context("missing error message")?.into();
            Ok(Event::Error { id, message })
        }
        _ => bail!("unsupported bridge message"),
    }
}

fn pending(error: &tungstenite::Error) -> bool {
    matches!(error, tungstenite::Error::Io(error)
        if matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut))
}

fn send_json(socket: &mut WebSocket<TcpStream>, text: String) -> bool {
    match socket.send(Message::Text(text.into())) {
        Ok(()) => true,
        Err(error) => pending(&error),
    }
}

fn notify(events: &mpsc::Sender<Event>, ctx: &egui::Context, event: Event) {
    let _ = events.send(event);
    ctx.request_repaint();
}

/// Unauthenticated socket bounded to a 4 KiB frame ceiling and 1-second hello deadline.
struct UnauthenticatedSocket {
    socket: WebSocket<TcpStream>,
    started: Instant,
}

enum HandshakePoll {
    Pending(UnauthenticatedSocket),
    Authenticated(AuthenticatedClient),
    Rejected,
}

impl UnauthenticatedSocket {
    fn new(socket: WebSocket<TcpStream>) -> Self {
        Self { socket, started: Instant::now() }
    }

    fn poll(mut self, token: &str) -> HandshakePoll {
        if self.started.elapsed() > Duration::from_secs(1) {
            let _ = self.socket.close(None);
            return HandshakePoll::Rejected;
        }
        let proof = match self.socket.read() {
            Ok(Message::Text(text)) if text.len() <= 4096 => {
                serde_json::from_str::<Value>(&text).ok()
                    .and_then(|value| authenticated_nonce(&value, token).map(|nonce| server_proof(token, nonce)))
            }
            Ok(Message::Ping(_) | Message::Pong(_)) => {
                let _ = self.socket.flush();
                return HandshakePoll::Pending(self);
            }
            Ok(_) => None,
            Err(error) if pending(&error) => return HandshakePoll::Pending(self),
            Err(_) => None,
        };
        let Some(proof) = proof else {
            let _ = self.socket.close(None);
            return HandshakePoll::Rejected;
        };
        self.socket.set_config(|config| {
            config.max_message_size = Some(1024 * 1024);
            config.max_frame_size = Some(1024 * 1024);
        });
        let hello = json!({
            "type": "hello", "app": "moya", "version": 2, "appVersion": env!("CARGO_PKG_VERSION"),
            "proof": proof,
        });
        if send_json(&mut self.socket, hello.to_string()) {
            HandshakePoll::Authenticated(AuthenticatedClient(self.socket))
        } else {
            let _ = self.socket.close(None);
            HandshakePoll::Rejected
        }
    }
}

/// Socket proven to have completed the mutual token+nonce handshake; the only type allowed in
/// `active` or permitted to emit events / receive [`OutboundMessage`]s.
struct AuthenticatedClient(WebSocket<TcpStream>);

enum TurnStatus {
    Connected,
    Disconnected,
}

impl AuthenticatedClient {
    fn poll_turn(
        &mut self,
        events: &mpsc::Sender<Event>,
        outgoing: &mpsc::Receiver<OutboundMessage>,
        ctx: &egui::Context,
    ) -> TurnStatus {
        // Bound each turn so a busy client cannot delay shutdown or a replacement.
        for _ in 0..32 {
            match self.0.read() {
                Ok(Message::Text(text)) => {
                    let value = serde_json::from_str::<Value>(&text);
                    let id = value.as_ref().ok().and_then(|v| v["id"].as_str())
                        .unwrap_or("").to_owned();
                    match value.map_err(anyhow::Error::from).and_then(parse_event) {
                        Ok(event) => notify(events, ctx, event),
                        Err(error) => {
                            let reply = json!({"type":"error", "id":id, "message":error.to_string()});
                            if !send_json(&mut self.0, reply.to_string()) {
                                return TurnStatus::Disconnected;
                            }
                        }
                    }
                }
                Ok(Message::Close(_)) => return TurnStatus::Disconnected,
                Ok(Message::Ping(_) | Message::Pong(_)) => {}
                Ok(_) => return TurnStatus::Disconnected,
                Err(error) if pending(&error) => break,
                Err(_) => return TurnStatus::Disconnected,
            }
        }
        for message in outgoing.try_iter().take(32) {
            let text = serde_json::to_string(&message).expect("OutboundMessage serializes");
            if !send_json(&mut self.0, text) {
                return TurnStatus::Disconnected;
            }
        }
        if let Err(error) = self.0.flush() && !pending(&error) {
            return TurnStatus::Disconnected;
        }
        TurnStatus::Connected
    }

    fn close(mut self) {
        let _ = self.0.close(None);
    }
}

fn serve(
    listeners: Vec<TcpListener>,
    token: &str,
    stop: Arc<AtomicBool>,
    events: mpsc::Sender<Event>,
    outgoing: mpsc::Receiver<OutboundMessage>,
    ctx: egui::Context,
) {
    let mut active: Option<AuthenticatedClient> = None;
    let mut candidates: Vec<UnauthenticatedSocket> = Vec::new();
    while !stop.load(Ordering::Relaxed) {
        // Bound unauthenticated connections and handshake time without disturbing the active client.
        for listener in &listeners {
            for _ in 0..4 {
                let Ok((stream, _)) = listener.accept() else { break };
                if candidates.len() >= 8 {
                    let mut evicted = candidates.remove(0);
                    let _ = evicted.socket.close(None);
                }
                if let Ok(socket) = accept_socket(stream) {
                    candidates.push(UnauthenticatedSocket::new(socket));
                }
            }
        }
        let mut retained = Vec::with_capacity(candidates.len());
        for candidate in candidates {
            match candidate.poll(token) {
                HandshakePoll::Pending(still_waiting) => retained.push(still_waiting),
                HandshakePoll::Authenticated(client) => {
                    if let Some(previous) = active.replace(client) {
                        previous.close();
                        notify(&events, &ctx, Event::Disconnected);
                    }
                }
                HandshakePoll::Rejected => {}
            }
        }
        candidates = retained;
        if let Some(client) = &mut active {
            if matches!(client.poll_turn(&events, &outgoing, &ctx), TurnStatus::Disconnected) {
                active = None;
                notify(&events, &ctx, Event::Disconnected);
            }
        } else {
            // Responses belong to the connection that requested them, never its successor.
            for _ in outgoing.try_iter() {}
        }
        thread::sleep(Duration::from_millis(10));
    }
    if let Some(client) = active { client.close(); }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Server {
        port: u16,
        stop: Arc<AtomicBool>,
        worker: Option<JoinHandle<()>>,
    }

    impl Server {
        fn new() -> Self {
            let listeners = bind_loopback(0).unwrap();
            let port = listeners[0].local_addr().unwrap().port();
            let stop = Arc::new(AtomicBool::new(false));
            let worker_stop = stop.clone();
            let (events, _) = mpsc::channel();
            let (_, outgoing) = mpsc::channel();
            let worker = thread::spawn(move || serve(listeners, "secret", worker_stop,
                events, outgoing, egui::Context::default()));
            Self { port, stop, worker: Some(worker) }
        }

        fn connect(&self, host: &str) -> WebSocket<TcpStream> {
            let stream = TcpStream::connect(format!("{host}:{}", self.port)).unwrap();
            stream.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            tungstenite::client(format!("ws://localhost:{}", self.port), stream).unwrap().0
        }

        fn authenticate(&self, socket: &mut WebSocket<TcpStream>) {
            let nonce = "a".repeat(64);
            socket.send(Message::Text(json!({"type":"hello", "version":2,
                "client":"moya-bridge", "token":"secret", "nonce":nonce}).to_string().into())).unwrap();
            let response: Value = serde_json::from_str(socket.read().unwrap().to_text().unwrap()).unwrap();
            assert_eq!(response["proof"], server_proof("secret", &nonce));
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            self.worker.take().unwrap().join().unwrap();
        }
    }

    #[test]
    fn ipv6_loopback_authenticates() {
        let server = Server::new();
        server.authenticate(&mut server.connect("[::1]"));
    }

    #[test]
    fn ipv6_port_conflict_aborts_both_binds() {
        let reserved = TcpListener::bind("[::1]:0").unwrap();
        let port = reserved.local_addr().unwrap().port();
        assert!(bind_loopback(port).is_err());
        assert!(TcpListener::bind(("127.0.0.1", port)).is_ok());
    }

    #[test]
    fn oldest_idle_candidate_is_evicted_for_plugin() {
        let server = Server::new();
        let _idle: Vec<_> = (0..8).map(|_| server.connect("127.0.0.1")).collect();
        server.authenticate(&mut server.connect("127.0.0.1"));
    }

    #[test]
    fn blocking_upgrade_accepts_slow_handshake() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let worker = thread::spawn(move || loop {
            if let Ok((stream, _)) = listener.accept() {
                return accept_socket(stream).is_ok();
            }
            thread::sleep(Duration::from_millis(1));
        });
        let mut stream = TcpStream::connect(address).unwrap();
        thread::sleep(Duration::from_millis(50));
        stream.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\n").unwrap();
        thread::sleep(Duration::from_millis(50));
        stream.write_all(b"Connection: Upgrade\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n").unwrap();
        assert!(worker.join().unwrap());
    }

    #[test]
    fn oversized_hello_header_rejected_without_payload() {
        let server = Server::new();
        let mut socket = server.connect("127.0.0.1");
        // Masked frame advertising 64 MiB; send only its header, not an allocation.
        socket.get_mut().write_all(&[0x81, 0xff, 0, 0, 0, 0, 4, 0, 0, 0, 1, 2, 3, 4]).unwrap();
        assert!(matches!(socket.read(), Ok(Message::Close(_)) | Err(_)));
    }

    #[test]
    fn authentication_and_edit_validation() {
        let temporary = std::env::temp_dir();
        let hello = json!({"type":"hello", "version":2, "token":"secret", "client":"moya-bridge", "nonce":"0".repeat(64)});
        assert!(authenticated_nonce(&hello, "secret").is_some());
        assert!(authenticated_nonce(&hello, "wrong").is_none());
        for (field, value) in [("type", json!("edit")), ("version", json!(1)), ("client", json!("other"))] {
            let mut invalid = hello.clone();
            invalid[field] = value;
            assert!(authenticated_nonce(&invalid, "secret").is_none());
        }
        let edit = json!({
            "type":"edit", "id":"00112233-4455-6677-8899-aabbccddeeff",
            "source":temporary.join("source.tif"), "projectPath":null, "returnMode":"layers",
            "document":{"name":"Photo", "id":1, "depth":16, "width":20, "height":10},
        });
        assert!(matches!(parse_event(edit.clone()), Ok(Event::Edit(_))));
        for (field, value) in [("id", json!("invalid")), ("source", json!("relative.tif")), ("projectPath", json!("relative.moya")), ("returnMode", json!("glow"))] {
            let mut invalid = edit.clone();
            invalid[field] = value;
            assert!(parse_event(invalid).is_err());
        }
        for (field, value) in [("depth", json!(24)), ("width", json!(0)), ("height", json!(0))] {
            let mut invalid = edit.clone();
            invalid["document"][field] = value;
            assert!(parse_event(invalid).is_err());
        }
        for depth in [8, 16, 32] {
            let mut valid = edit.clone();
            valid["document"]["depth"] = json!(depth);
            valid["returnMode"] = json!("composite");
            assert!(parse_event(valid).is_ok());
        }
        let mut reedit = edit;
        reedit["projectPath"] = json!(temporary.join("session.moya"));
        assert!(matches!(parse_event(reedit), Ok(Event::Edit(Edit { project_path: Some(_), .. }))));
        for kind in ["placed", "error"] {
            assert!(parse_event(json!({"type":kind, "id":"bad", "message":"failed"})).is_err());
        }
    }

    #[test]
    fn result_layers_round_trip_and_validation() {
        let temporary = std::env::temp_dir();
        let id = SessionId::parse("00112233-4455-6677-8899-aabbccddeeff").unwrap();
        let result = ResultMessage {
            id,
            depth: BitDepth::Sixteen,
            payload: ResultPayload::Layers(vec![
                ResultLayer {
                    path: AbsolutePath::new(temporary.join("first.tif")).unwrap(),
                    name: "Bottom".into(),
                    blend: LayerBlend::Screen,
                    opacity: PercentOpacity::new(100.0).unwrap(),
                    visible: true,
                },
                ResultLayer {
                    path: AbsolutePath::new(temporary.join("second.tif")).unwrap(),
                    name: "Top".into(),
                    blend: LayerBlend::LinearDodge,
                    opacity: PercentOpacity::new(37.5).unwrap(),
                    visible: false,
                },
            ]),
            project_path: AbsolutePath::new(temporary.join("session.moya")).unwrap(),
        };
        let value = serde_json::to_value(OutboundMessage::Result(result.clone())).unwrap();
        assert_eq!(value["type"], "result");
        assert_eq!(value["returnMode"], "layers");
        assert_eq!(value["groupName"], "Moya");
        assert!(value["composite"].is_null());
        assert_eq!(value["layers"][1]["blend"], "linearDodge");
        assert_eq!(value["layers"][1]["opacity"], 37.5);
        let decoded: ResultMessage = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(decoded, result);
        if let ResultPayload::Layers(layers) = &decoded.payload {
            assert_eq!(layers[0].name, "Bottom");
            assert!(!layers[1].visible);
            assert_eq!(layers[1].opacity.get(), 37.5);
        } else {
            panic!("expected Layers payload");
        }
        // Invalid values are rejected at parse/construction boundaries:
        assert!(PercentOpacity::new(f32::NAN).is_err());
        assert!(PercentOpacity::new(101.0).is_err());
        assert!(AbsolutePath::new("relative.tif".into()).is_err());
        let mut bad = value.clone();
        bad["layers"][0]["opacity"] = json!(101.0);
        assert!(serde_json::from_value::<ResultMessage>(bad).is_err());
        let mut bad = value.clone();
        bad["layers"][0]["path"] = json!("relative.tif");
        assert!(serde_json::from_value::<ResultMessage>(bad).is_err());
        let mut bad = value.clone();
        bad["composite"] = json!(temporary.join("unexpected.tif"));
        assert!(serde_json::from_value::<ResultMessage>(bad).is_err());
        let mut bad = value.clone();
        bad["returnMode"] = json!("composite");
        assert!(serde_json::from_value::<ResultMessage>(bad).is_err());
        let composite_msg = ResultMessage {
            payload: ResultPayload::Composite(AbsolutePath::new(temporary.join("composite.tif")).unwrap()),
            ..result
        };
        let comp_value = serde_json::to_value(&composite_msg).unwrap();
        assert_eq!(comp_value["returnMode"], "composite");
        assert_eq!(comp_value["layers"], json!([]));
        assert_eq!(serde_json::from_value::<ResultMessage>(comp_value).unwrap(), composite_msg);
        let mut bad_project = value;
        bad_project["projectPath"] = json!("relative.moya");
        assert!(serde_json::from_value::<ResultMessage>(bad_project).is_err());
    }
}
