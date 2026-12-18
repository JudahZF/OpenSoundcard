use std::collections::HashMap;
use std::io::Read;
use std::net::{TcpListener, TcpStream, ToSocketAddrs};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rtsp_types::{
    headers, Message, Method, ParseError, Request, Response, StatusCode, Url, Version,
};

use crate::sdp::{AudioStream, SdpError};

const SERVER_POLL: Duration = Duration::from_millis(100);
const READ_TIMEOUT: Duration = Duration::from_secs(5);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Total time a DESCRIBE may take, however the response trickles in.
const RESPONSE_TIMEOUT: Duration = Duration::from_secs(5);
const HANDLER_POLL: Duration = Duration::from_millis(250);
const MAX_IDLE: Duration = Duration::from_secs(5);
const MAX_MESSAGE_BUFFER: usize = 64 * 1024;
const MAX_CONNECTIONS: usize = 16;
const MAX_WATCHES: usize = 64;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(3);
const DEFAULT_PORT: u16 = 554;

#[derive(Debug, Clone, Eq, PartialEq, Hash)]
pub enum SessionTarget {
    ById(u32),
    ByName(String),
}

impl SessionTarget {
    pub fn from_path(path: &str) -> Option<Self> {
        let path = percent_decode(path.trim_start_matches('/'));
        if let Some(id) = path.strip_prefix("by-id/") {
            return id.trim_end_matches('/').parse().ok().map(Self::ById);
        }
        if let Some(name) = path.strip_prefix("by-name/") {
            let name = name.trim_end_matches('/');
            if !name.is_empty() {
                return Some(Self::ByName(name.to_string()));
            }
        }
        None
    }

    pub fn to_path(&self) -> String {
        match self {
            Self::ById(id) => format!("/by-id/{id}"),
            Self::ByName(name) => format!("/by-name/{name}"),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RtspError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("serialising RTSP message: {0}")]
    Write(#[from] rtsp_types::WriteError),
    #[error("malformed RTSP message")]
    Protocol,
    #[error("invalid RTSP URL '{0}'")]
    Url(String),
    #[error("server replied {0}")]
    Status(String),
    #[error("session not found")]
    NotFound,
    #[error("response carried no SDP body")]
    NoSdp,
    #[error("invalid SDP: {0}")]
    Sdp(#[from] SdpError),
    #[error("connection closed")]
    Closed,
    #[error("RTSP message exceeds 64 KiB")]
    MessageTooLarge,
}

pub trait Sessions: Send + Sync {
    fn describe(&self, target: &SessionTarget) -> Option<String>;
}

pub fn serve(listener: TcpListener, sessions: Arc<dyn Sessions>) {
    serve_until(listener, sessions, Arc::new(AtomicBool::new(false)));
}

pub fn serve_until(listener: TcpListener, sessions: Arc<dyn Sessions>, stop: Arc<AtomicBool>) {
    let _ = listener.set_nonblocking(true);
    let mut handlers: Vec<std::thread::JoinHandle<()>> = Vec::new();
    // Set when this server ends, even if the caller's `stop` stays clear.
    let closed = Arc::new(AtomicBool::new(false));
    while !stop.load(Ordering::Relaxed) {
        let mut active = Vec::with_capacity(handlers.len());
        for handler in handlers.drain(..) {
            if handler.is_finished() {
                let _ = handler.join();
            } else {
                active.push(handler);
            }
        }
        handlers = active;
        match listener.accept() {
            Ok((stream, _)) => {
                if handlers.len() >= MAX_CONNECTIONS {
                    drop(stream);
                    continue;
                }
                let sessions = Arc::clone(&sessions);
                let stop = Arc::clone(&stop);
                let closed = Arc::clone(&closed);
                handlers.push(std::thread::spawn(move || {
                    let ended = || stop.load(Ordering::Relaxed) || closed.load(Ordering::Relaxed);
                    if let Err(error) = handle(stream, sessions, ended) {
                        if !matches!(error, RtspError::Closed) {
                            eprintln!("opensoundcard aes67 rtsp: connection ended: {error}");
                        }
                    }
                }));
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(SERVER_POLL);
            }
            Err(error) => {
                eprintln!("opensoundcard aes67 rtsp: accept error: {error}");
                break;
            }
        }
    }
    closed.store(true, Ordering::Relaxed);
    for handler in handlers {
        let _ = handler.join();
    }
}

pub fn describe(url: &str) -> Result<AudioStream, RtspError> {
    Subscription::connect(url)?.describe()
}

pub struct Subscription {
    stream: TcpStream,
    url: Url,
    buffer: Vec<u8>,
    cseq: u32,
}

impl Subscription {
    pub fn connect(url: &str) -> Result<Self, RtspError> {
        let parsed = Url::parse(url).map_err(|_| RtspError::Url(url.into()))?;
        if parsed.scheme() != "rtsp" {
            return Err(RtspError::Url(format!("{url} (not rtsp://)")));
        }
        let host = parsed
            .host_str()
            .ok_or_else(|| RtspError::Url(url.into()))?
            .to_string();
        let port = parsed.port().unwrap_or(DEFAULT_PORT);
        let addr = (host.as_str(), port)
            .to_socket_addrs()?
            .next()
            .ok_or_else(|| RtspError::Url(format!("{url} (cannot resolve {host})")))?;
        let stream = TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT)?;
        stream.set_read_timeout(Some(READ_TIMEOUT))?;
        stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
        Ok(Self {
            stream,
            url: parsed,
            buffer: Vec::new(),
            cseq: 0,
        })
    }

    pub fn describe(&mut self) -> Result<AudioStream, RtspError> {
        self.cseq += 1;
        Request::builder(Method::Describe, Version::V1_0)
            .request_uri(self.url.clone())
            .header(headers::CSEQ, self.cseq.to_string())
            .header(headers::ACCEPT, "application/sdp")
            .empty()
            .write(&mut self.stream)?;

        let response = self.read_response()?;
        match response.status() {
            StatusCode::Ok => sdp_from_body(response.body()),
            StatusCode::NotFound => Err(RtspError::NotFound),
            other => Err(RtspError::Status(format!("{other:?}"))),
        }
    }

    pub fn next_update(&mut self) -> Result<AudioStream, RtspError> {
        loop {
            if let Message::Request(request) = self.read_message(None)? {
                if *request.method() == Method::Announce {
                    if let Some(cseq) = request.header(&headers::CSEQ).cloned() {
                        Response::builder(Version::V1_0, StatusCode::Ok)
                            .header(headers::CSEQ, cseq)
                            .empty()
                            .write(&mut self.stream)?;
                    }
                    return sdp_from_body(request.body());
                }
            }
        }
    }

    fn read_response(&mut self) -> Result<Response<Vec<u8>>, RtspError> {
        let deadline = Instant::now() + RESPONSE_TIMEOUT;
        let cseq = self.cseq.to_string();
        loop {
            if let Message::Response(response) = self.read_message(Some(deadline))? {
                // A late reply to an earlier request must not answer this one.
                if response
                    .header(&headers::CSEQ)
                    .is_none_or(|value| value.as_str().trim() == cseq)
                {
                    return Ok(response);
                }
            }
        }
    }

    /// Reads one message. Without a deadline it waits as long as the
    /// connection stays open.
    fn read_message(&mut self, deadline: Option<Instant>) -> Result<Message<Vec<u8>>, RtspError> {
        let mut tmp = [0; 4096];
        loop {
            match Message::<Vec<u8>>::parse(&self.buffer) {
                Ok((message, consumed)) => {
                    self.buffer.drain(..consumed);
                    return Ok(message);
                }
                Err(ParseError::Incomplete(_)) => {}
                Err(ParseError::Error) => return Err(RtspError::Protocol),
            }
            let timeout = match deadline {
                Some(deadline) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(RtspError::Io(std::io::ErrorKind::TimedOut.into()));
                    }
                    remaining
                }
                None => READ_TIMEOUT,
            };
            self.stream.set_read_timeout(Some(timeout))?;
            match self.stream.read(&mut tmp) {
                Ok(0) => return Err(RtspError::Closed),
                Ok(len) => {
                    if self.buffer.len().saturating_add(len) > MAX_MESSAGE_BUFFER {
                        return Err(RtspError::MessageTooLarge);
                    }
                    self.buffer.extend_from_slice(&tmp[..len]);
                }
                Err(error) if would_block(&error) => {}
                Err(error) => return Err(RtspError::Io(error)),
            }
        }
    }
}

struct Watch {
    uri: Url,
    last: Option<String>,
}

fn handle(
    mut stream: TcpStream,
    sessions: Arc<dyn Sessions>,
    ended: impl Fn() -> bool,
) -> Result<(), RtspError> {
    // macOS hands out accepted sockets with the listener's non-blocking flag.
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(HANDLER_POLL))?;
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let mut buffer = Vec::new();
    let mut tmp = [0; 4096];
    let mut watched: HashMap<SessionTarget, Watch> = HashMap::new();
    let mut server_cseq = 0_u32;
    let mut last_activity = Instant::now();

    while !ended() {
        loop {
            match Message::<Vec<u8>>::parse(&buffer) {
                Ok((message, consumed)) => {
                    buffer.drain(..consumed);
                    if let Message::Request(request) = message {
                        handle_request(&request, &sessions, &mut stream, &mut watched)?;
                    }
                }
                Err(ParseError::Incomplete(_)) => break,
                Err(ParseError::Error) => return Err(RtspError::Protocol),
            }
        }
        push_updates(&sessions, &mut stream, &mut watched, &mut server_cseq)?;
        match stream.read(&mut tmp) {
            Ok(0) => return Err(RtspError::Closed),
            Ok(len) => {
                if buffer.len().saturating_add(len) > MAX_MESSAGE_BUFFER {
                    return Err(RtspError::MessageTooLarge);
                }
                buffer.extend_from_slice(&tmp[..len]);
                last_activity = Instant::now();
            }
            Err(error) if would_block(&error) => {
                // Subscribers wait silently for ANNOUNCE updates. A watch on a
                // missing session does not hold the connection open.
                let subscribed = watched.values().any(|watch| watch.last.is_some());
                if !subscribed && last_activity.elapsed() >= MAX_IDLE {
                    return Err(RtspError::Closed);
                }
            }
            Err(error) => return Err(RtspError::Io(error)),
        }
    }
    Ok(())
}

fn handle_request(
    request: &Request<Vec<u8>>,
    sessions: &Arc<dyn Sessions>,
    stream: &mut TcpStream,
    watched: &mut HashMap<SessionTarget, Watch>,
) -> Result<(), RtspError> {
    let cseq = request.header(&headers::CSEQ).cloned();
    let response = |status| {
        let mut builder = Response::builder(Version::V1_0, status);
        if let Some(cseq) = &cseq {
            builder = builder.header(headers::CSEQ, cseq.clone());
        }
        builder
    };

    match request.method() {
        Method::Options => {
            response(StatusCode::Ok)
                .header(headers::PUBLIC, "OPTIONS, DESCRIBE")
                .empty()
                .write(stream)?;
        }
        Method::Describe => {
            let uri = request.request_uri().cloned();
            let target = uri
                .as_ref()
                .and_then(|uri| SessionTarget::from_path(uri.path()));
            match target {
                Some(target) if !watched.contains_key(&target) && watched.len() >= MAX_WATCHES => {
                    response(StatusCode::ServiceUnavailable)
                        .empty()
                        .write(stream)?;
                }
                Some(target) => match sessions.describe(&target) {
                    Some(sdp) => {
                        response(StatusCode::Ok)
                            .header(headers::CONTENT_TYPE, "application/sdp")
                            .build(sdp.clone().into_bytes())
                            .write(stream)?;
                        if let Some(uri) = uri {
                            watched.insert(
                                target,
                                Watch {
                                    uri,
                                    last: Some(sdp),
                                },
                            );
                        }
                    }
                    None => {
                        response(StatusCode::NotFound).empty().write(stream)?;
                        if let Some(uri) = uri {
                            watched.entry(target).or_insert(Watch { uri, last: None });
                        }
                    }
                },
                None => response(StatusCode::BadRequest).empty().write(stream)?,
            }
        }
        _ => response(StatusCode::MethodNotAllowed)
            .empty()
            .write(stream)?,
    }

    Ok(())
}

fn push_updates(
    sessions: &Arc<dyn Sessions>,
    stream: &mut TcpStream,
    watched: &mut HashMap<SessionTarget, Watch>,
    server_cseq: &mut u32,
) -> Result<(), RtspError> {
    for (target, watch) in watched.iter_mut() {
        let current = sessions.describe(target);
        if current == watch.last {
            continue;
        }
        if let Some(sdp) = &current {
            *server_cseq += 1;
            Request::builder(Method::Announce, Version::V1_0)
                .request_uri(watch.uri.clone())
                .header(headers::CSEQ, server_cseq.to_string())
                .header(headers::CONTENT_TYPE, "application/sdp")
                .build(sdp.clone().into_bytes())
                .write(stream)?;
        }
        watch.last = current;
    }
    Ok(())
}

fn sdp_from_body(body: &[u8]) -> Result<AudioStream, RtspError> {
    if body.is_empty() {
        return Err(RtspError::NoSdp);
    }
    let sdp = std::str::from_utf8(body).map_err(|_| RtspError::Protocol)?;
    Ok(AudioStream::from_sdp(sdp)?)
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut output = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            if let (Some(high), Some(low)) = (hex(bytes[index + 1]), hex(bytes[index + 2])) {
                output.push(high * 16 + low);
                index += 3;
                continue;
            }
        }
        output.push(bytes[index]);
        index += 1;
    }
    String::from_utf8_lossy(&output).into_owned()
}

fn hex(value: u8) -> Option<u8> {
    match value {
        b'0'..=b'9' => Some(value - b'0'),
        b'a'..=b'f' => Some(value - b'a' + 10),
        b'A'..=b'F' => Some(value - b'A' + 10),
        _ => None,
    }
}

fn would_block(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::Ipv4Addr;
    use std::sync::Mutex;

    struct Fixed(String);

    impl Sessions for Fixed {
        fn describe(&self, target: &SessionTarget) -> Option<String> {
            matches!(target, SessionTarget::ById(0)).then(|| self.0.clone())
        }
    }

    struct Changing(Mutex<String>);

    impl Sessions for Changing {
        fn describe(&self, target: &SessionTarget) -> Option<String> {
            matches!(target, SessionTarget::ById(0)).then(|| self.0.lock().unwrap().clone())
        }
    }

    fn sample_sdp(name: &str) -> String {
        AudioStream::new(name, Ipv4Addr::LOCALHOST, Ipv4Addr::new(239, 69, 0, 2)).to_sdp()
    }

    fn spawn_server(sessions: Arc<dyn Sessions>) -> u16 {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        std::thread::spawn(move || serve(listener, sessions));
        port
    }

    fn spawn_stoppable_server(
        sessions: Arc<dyn Sessions>,
    ) -> (u16, Arc<AtomicBool>, std::thread::JoinHandle<()>) {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let stop = Arc::new(AtomicBool::new(false));
        let server_stop = Arc::clone(&stop);
        let thread = std::thread::spawn(move || serve_until(listener, sessions, server_stop));
        (port, stop, thread)
    }

    #[test]
    fn parses_ravenna_paths() {
        assert_eq!(
            SessionTarget::from_path("/by-id/7"),
            Some(SessionTarget::ById(7))
        );
        assert_eq!(
            SessionTarget::from_path("/by-name/Stage%20Left"),
            Some(SessionTarget::ByName("Stage Left".into()))
        );
    }

    #[test]
    fn describe_returns_success_and_404() {
        let port = spawn_server(Arc::new(Fixed(sample_sdp("Line"))));
        let stream = describe(&format!("rtsp://127.0.0.1:{port}/by-id/0")).unwrap();
        assert_eq!(stream.session_name, "Line");
        assert!(matches!(
            describe(&format!("rtsp://127.0.0.1:{port}/by-id/9")),
            Err(RtspError::NotFound)
        ));
    }

    #[test]
    fn rejects_oversized_incomplete_message() {
        use std::io::Write;

        let (port, stop, server) = spawn_stoppable_server(Arc::new(Fixed(sample_sdp("Line"))));
        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        client
            .write_all(&vec![b'X'; MAX_MESSAGE_BUFFER + 1])
            .unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let mut byte = [0];
        assert!(matches!(client.read(&mut byte), Ok(0) | Err(_)));
        stop.store(true, Ordering::Relaxed);
        server.join().unwrap();
    }

    #[test]
    fn stop_joins_active_handlers() {
        let (port, stop, server) = spawn_stoppable_server(Arc::new(Fixed(sample_sdp("Line"))));
        let _client = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        std::thread::sleep(Duration::from_millis(150));
        stop.store(true, Ordering::Relaxed);
        server.join().unwrap();
    }

    #[test]
    fn idle_slow_client_is_disconnected() {
        let (port, stop, server) = spawn_stoppable_server(Arc::new(Fixed(sample_sdp("Line"))));
        let mut client = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        std::thread::sleep(MAX_IDLE + Duration::from_millis(500));
        let mut byte = [0];
        assert!(matches!(client.read(&mut byte), Ok(0)));
        stop.store(true, Ordering::Relaxed);
        server.join().unwrap();
    }

    #[test]
    fn idle_watch_on_a_missing_session_is_disconnected() {
        let (port, stop, server) = spawn_stoppable_server(Arc::new(Fixed(sample_sdp("Line"))));
        let mut subscription =
            Subscription::connect(&format!("rtsp://127.0.0.1:{port}/by-id/9")).unwrap();
        assert!(matches!(subscription.describe(), Err(RtspError::NotFound)));
        std::thread::sleep(MAX_IDLE + Duration::from_millis(500));
        assert!(matches!(subscription.next_update(), Err(RtspError::Closed)));
        stop.store(true, Ordering::Relaxed);
        server.join().unwrap();
    }

    #[test]
    fn describe_skips_a_reply_to_an_earlier_request() {
        use std::io::Write;

        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut chunk = [0; 1024];
            while !request.windows(4).any(|end| end == b"\r\n\r\n") {
                let len = stream.read(&mut chunk).unwrap();
                request.extend_from_slice(&chunk[..len]);
            }
            for (cseq, name) in [(7, "Stale"), (1, "Current")] {
                let sdp = sample_sdp(name);
                let reply = format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nContent-Type: application/sdp\r\n\
                     Content-Length: {}\r\n\r\n{sdp}",
                    sdp.len()
                );
                stream.write_all(reply.as_bytes()).unwrap();
            }
            // Hold the socket open until the client has read both replies.
            let _ = stream.read(&mut chunk);
        });
        let stream = describe(&format!("rtsp://127.0.0.1:{port}/by-id/0")).unwrap();
        assert_eq!(stream.session_name, "Current");
        server.join().unwrap();
    }

    #[test]
    fn rejects_connections_above_limit() {
        let (port, stop, server) = spawn_stoppable_server(Arc::new(Fixed(sample_sdp("Line"))));
        let mut clients: Vec<_> = (0..=MAX_CONNECTIONS)
            .map(|_| TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap())
            .collect();
        let rejected = clients.last_mut().unwrap();
        rejected
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        std::thread::sleep(Duration::from_millis(250));
        let mut byte = [0];
        assert!(matches!(rejected.read(&mut byte), Ok(0)));
        stop.store(true, Ordering::Relaxed);
        server.join().unwrap();
    }

    #[test]
    fn describe_times_out_on_silent_server() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let started = Instant::now();
        let result = describe(&format!("rtsp://127.0.0.1:{port}/by-id/0"));
        assert!(
            matches!(result, Err(RtspError::Io(error)) if error.kind() == std::io::ErrorKind::TimedOut)
        );
        assert!(started.elapsed() < RESPONSE_TIMEOUT + Duration::from_secs(1));
        drop(listener);
    }

    #[test]
    fn idle_watcher_receives_later_announce() {
        let sessions = Arc::new(Changing(Mutex::new(sample_sdp("Line"))));
        let (port, stop, server) = spawn_stoppable_server(sessions.clone());
        let mut subscription =
            Subscription::connect(&format!("rtsp://127.0.0.1:{port}/by-id/0")).unwrap();
        assert_eq!(subscription.describe().unwrap().session_name, "Line");
        std::thread::sleep(MAX_IDLE + Duration::from_millis(500));
        *sessions.0.lock().unwrap() = sample_sdp("Renamed");
        assert_eq!(subscription.next_update().unwrap().session_name, "Renamed");
        stop.store(true, Ordering::Relaxed);
        server.join().unwrap();
    }

    #[test]
    fn caps_watches_per_connection() {
        let (port, stop, server) = spawn_stoppable_server(Arc::new(Fixed(sample_sdp("Line"))));
        let mut subscription =
            Subscription::connect(&format!("rtsp://127.0.0.1:{port}/by-id/0")).unwrap();
        for index in 0..=MAX_WATCHES {
            subscription
                .url
                .set_path(&format!("/by-name/missing-{index}"));
            let result = subscription.describe();
            if index < MAX_WATCHES {
                assert!(matches!(result, Err(RtspError::NotFound)));
            } else {
                assert!(
                    matches!(result, Err(RtspError::Status(status)) if status == "ServiceUnavailable")
                );
            }
        }
        stop.store(true, Ordering::Relaxed);
        server.join().unwrap();
    }
}
