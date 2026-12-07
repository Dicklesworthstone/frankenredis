//! Nonblocking RESP links used by Sentinel's monitoring and failover traffic.
//!
//! Authentication and partial writes stay on the same connection across ticks.
//! Each advance has byte and frame budgets, so a silent or continuously readable
//! peer cannot keep the server from answering clients or other sentinels.

use std::io::{self, ErrorKind, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};

use fr_protocol::{ParserConfig, RespFrame, RespParseError};

const CONNECT_TIMEOUT_MS: u64 = 200;
pub(super) const RESPONSE_TIMEOUT_MS: u64 = 1_000;
const MAX_BYTES_PER_TICK: usize = 64 * 1024;
const MAX_FRAMES_PER_TICK: usize = 64;

#[derive(Clone, PartialEq, Eq)]
pub(super) struct Endpoint {
    pub ip: String,
    pub port: u16,
    pub auth: Option<(Option<String>, String)>,
}

impl Endpoint {
    pub fn socket_addr(&self) -> io::Result<SocketAddr> {
        self.ip
            .parse::<IpAddr>()
            .map(|ip| SocketAddr::new(ip, self.port))
            .map_err(|_| io::Error::new(ErrorKind::InvalidInput, "invalid Sentinel IP address"))
    }
}

pub(super) struct Link {
    stream: TcpStream,
    connecting: bool,
    authenticating: bool,
    auth_buf: Vec<u8>,
    auth_pos: usize,
    write_buf: Vec<u8>,
    write_pos: usize,
    read_buf: Vec<u8>,
    pub last_progress_ms: u64,
}

impl Link {
    pub fn connect(endpoint: &Endpoint, now_ms: u64) -> io::Result<Self> {
        Self::connect_with_auth_cmd(endpoint, "AUTH", now_ms)
    }

    pub fn connect_with_auth_cmd(
        endpoint: &Endpoint,
        auth_cmd: &str,
        now_ms: u64,
    ) -> io::Result<Self> {
        let stream: TcpStream = mio::net::TcpStream::connect(endpoint.socket_addr()?)?.into();
        stream.set_nodelay(true)?;
        let mut auth_buf = Vec::new();
        if let Some((user, pass)) = endpoint.auth.as_ref() {
            let mut args = vec![auth_cmd.as_bytes()];
            if let Some(user) = user {
                args.push(user.as_bytes());
            }
            args.push(pass.as_bytes());
            super::replica_handshake_frame(&args).encode_into(&mut auth_buf);
        }
        Ok(Self {
            stream,
            connecting: true,
            authenticating: endpoint.auth.is_some(),
            auth_buf,
            auth_pos: 0,
            write_buf: Vec::new(),
            write_pos: 0,
            read_buf: Vec::new(),
            last_progress_ms: now_ms,
        })
    }

    pub fn queue(&mut self, args: &[&[u8]]) {
        super::replica_handshake_frame(args).encode_into(&mut self.write_buf);
    }

    pub fn has_pending_output(&self) -> bool {
        self.connecting || self.authenticating || self.write_pos < self.write_buf.len()
    }

    pub fn response_timed_out(&self, now_ms: u64) -> bool {
        now_ms.saturating_sub(self.last_progress_ms) >= RESPONSE_TIMEOUT_MS
    }

    pub fn advance(
        &mut self,
        parser: &ParserConfig,
        query_buffer_limit: usize,
        now_ms: u64,
    ) -> io::Result<Vec<RespFrame>> {
        if self.connecting {
            if let Some(error) = self.stream.take_error()? {
                return Err(error);
            }
            match self.stream.peer_addr() {
                Ok(_) => {
                    self.connecting = false;
                    self.last_progress_ms = now_ms;
                }
                Err(error)
                    if matches!(
                        error.kind(),
                        ErrorKind::NotConnected | ErrorKind::WouldBlock
                    ) =>
                {
                    if now_ms.saturating_sub(self.last_progress_ms) >= CONNECT_TIMEOUT_MS {
                        return Err(io::Error::new(
                            ErrorKind::TimedOut,
                            "Sentinel connect timed out",
                        ));
                    }
                    return Ok(Vec::new());
                }
                Err(error) => return Err(error),
            }
        }

        let mut write_budget = MAX_BYTES_PER_TICK;
        if self.authenticating {
            flush_bytes(
                &mut self.stream,
                &mut self.auth_buf,
                &mut self.auth_pos,
                &mut write_budget,
                &mut self.last_progress_ms,
                now_ms,
            )?;
        } else {
            flush_bytes(
                &mut self.stream,
                &mut self.write_buf,
                &mut self.write_pos,
                &mut write_budget,
                &mut self.last_progress_ms,
                now_ms,
            )?;
        }

        let mut frames = Vec::new();
        let mut read_budget = MAX_BYTES_PER_TICK;
        let mut consumed = 0;
        let mut chunk = [0u8; 8192];
        loop {
            while consumed < self.read_buf.len() && frames.len() < MAX_FRAMES_PER_TICK {
                let parsed = match fr_protocol::parse_frame_with_config(
                    &self.read_buf[consumed..],
                    parser,
                ) {
                    Ok(parsed) => parsed,
                    Err(RespParseError::Incomplete) => break,
                    Err(error) => {
                        return Err(io::Error::new(
                            ErrorKind::InvalidData,
                            format!("invalid Sentinel reply: {error}"),
                        ));
                    }
                };
                consumed += parsed.consumed;
                if self.authenticating {
                    if !self.auth_buf.is_empty()
                        || !matches!(&parsed.frame, RespFrame::SimpleString(reply) if reply.eq_ignore_ascii_case("OK"))
                    {
                        return Err(io::Error::new(
                            ErrorKind::PermissionDenied,
                            "Sentinel outbound AUTH rejected",
                        ));
                    }
                    self.authenticating = false;
                    flush_bytes(
                        &mut self.stream,
                        &mut self.write_buf,
                        &mut self.write_pos,
                        &mut write_budget,
                        &mut self.last_progress_ms,
                        now_ms,
                    )?;
                } else {
                    frames.push(parsed.frame);
                }
            }
            if consumed != 0 {
                self.read_buf.drain(..consumed);
                consumed = 0;
            }
            if read_budget == 0 || frames.len() == MAX_FRAMES_PER_TICK {
                break;
            }
            let read_len = query_buffer_limit
                .saturating_sub(self.read_buf.len())
                .clamp(1, chunk.len())
                .min(read_budget);
            match self.stream.read(&mut chunk[..read_len]) {
                Ok(0) if frames.is_empty() => {
                    return Err(io::Error::new(
                        ErrorKind::UnexpectedEof,
                        "Sentinel peer closed connection",
                    ));
                }
                // Deliver a final complete reply even when the peer closes immediately.
                Ok(0) => break,
                Ok(length) => {
                    if self.read_buf.len().saturating_add(length) > query_buffer_limit {
                        return Err(io::Error::new(
                            ErrorKind::InvalidData,
                            "Sentinel reply exceeds query buffer limit",
                        ));
                    }
                    self.read_buf.extend_from_slice(&chunk[..length]);
                    read_budget -= length;
                    self.last_progress_ms = now_ms;
                }
                Err(error) if error.kind() == ErrorKind::WouldBlock => break,
                // Yield on interruption too; repeated signals must not defeat the budget.
                Err(error) if error.kind() == ErrorKind::Interrupted => break,
                Err(error) => return Err(error),
            }
        }
        if self.has_pending_output() && self.response_timed_out(now_ms) {
            return Err(io::Error::new(
                ErrorKind::TimedOut,
                "Sentinel authentication or write timed out",
            ));
        }
        Ok(frames)
    }

    #[cfg(test)]
    pub fn from_connected(stream: TcpStream, read_buf: Vec<u8>, now_ms: u64) -> Self {
        Self {
            stream,
            connecting: false,
            authenticating: false,
            auth_buf: Vec::new(),
            auth_pos: 0,
            write_buf: Vec::new(),
            write_pos: 0,
            read_buf,
            last_progress_ms: now_ms,
        }
    }
}

fn flush_bytes(
    stream: &mut TcpStream,
    buffer: &mut Vec<u8>,
    position: &mut usize,
    budget: &mut usize,
    last_progress_ms: &mut u64,
    now_ms: u64,
) -> io::Result<()> {
    while *position < buffer.len() && *budget > 0 {
        let end = buffer.len().min(position.saturating_add(*budget));
        match stream.write(&buffer[*position..end]) {
            Ok(0) => {
                return Err(io::Error::new(
                    ErrorKind::WriteZero,
                    "Sentinel write returned zero",
                ));
            }
            Ok(length) => {
                *position += length;
                *budget -= length;
                *last_progress_ms = now_ms;
            }
            Err(error)
                if matches!(error.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) =>
            {
                break;
            }
            Err(error) => return Err(error),
        }
    }
    if *position == buffer.len() {
        buffer.clear();
        *position = 0;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::time::{Duration, Instant};

    fn endpoint(listener: &TcpListener, auth: Option<(Option<String>, String)>) -> Endpoint {
        let address = listener.local_addr().unwrap();
        Endpoint {
            ip: address.ip().to_string(),
            port: address.port(),
            auth,
        }
    }

    fn pump(link: &mut Link, mut done: impl FnMut(&Link, &[RespFrame]) -> bool) -> Vec<RespFrame> {
        let started = Instant::now();
        loop {
            let frames = link.advance(&ParserConfig::default(), 1 << 20, 1).unwrap();
            if done(link, &frames) {
                return frames;
            }
            assert!(
                started.elapsed() < Duration::from_secs(3),
                "Sentinel link did not advance"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn sentinel_endpoints_support_ipv4_and_ipv6_without_host_port_ambiguity() {
        for (ip, expected) in [
            ("127.0.0.1", "127.0.0.1:26379"),
            ("::1", "[::1]:26379"),
            ("2001:db8::1234", "[2001:db8::1234]:26379"),
        ] {
            let endpoint = Endpoint {
                ip: ip.to_string(),
                port: 26379,
                auth: None,
            };
            assert_eq!(endpoint.socket_addr().unwrap().to_string(), expected);
        }
        assert!(
            Endpoint {
                ip: "not-an-ip".to_string(),
                port: 26379,
                auth: None
            }
            .socket_addr()
            .is_err()
        );
    }

    #[test]
    fn sentinel_auth_is_retained_and_commands_wait_for_complete_success() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut link = Link::connect(
            &endpoint(
                &listener,
                Some((Some("sentinel".to_string()), "secret".to_string())),
            ),
            1,
        )
        .unwrap();
        link.queue(&[b"PING"]);
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_nodelay(true).unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        pump(&mut link, |link, _| link.auth_buf.is_empty());
        let mut read_buf = Vec::new();
        assert_eq!(
            super::super::read_frame_from_stream(
                &mut peer,
                &mut read_buf,
                &ParserConfig::default(),
                1 << 20
            )
            .unwrap(),
            super::super::replica_handshake_frame(&[b"AUTH", b"sentinel", b"secret"])
        );
        assert!(read_buf.is_empty(), "PING must not precede the AUTH reply");

        peer.write_all(b"+O").unwrap();
        for _ in 0..4 {
            assert!(
                link.advance(&ParserConfig::default(), 1 << 20, 1)
                    .unwrap()
                    .is_empty()
            );
        }
        assert!(link.authenticating);
        assert_eq!(
            link.write_pos, 0,
            "partial AUTH success cannot authorize a command"
        );
        peer.write_all(b"K\r\n").unwrap();
        pump(&mut link, |link, _| !link.has_pending_output());
        assert_eq!(
            super::super::read_frame_from_stream(
                &mut peer,
                &mut read_buf,
                &ParserConfig::default(),
                1 << 20
            )
            .unwrap(),
            super::super::replica_handshake_frame(&[b"PING"])
        );

        peer.write_all(b"+PON").unwrap();
        assert!(
            link.advance(&ParserConfig::default(), 1 << 20, 1)
                .unwrap()
                .is_empty()
        );
        peer.write_all(b"G\r\n").unwrap();
        let frames = pump(&mut link, |_, frames| !frames.is_empty());
        assert_eq!(frames, vec![RespFrame::SimpleString("PONG".to_string())]);
    }

    #[test]
    fn silent_sentinel_auth_times_out_without_sending_the_protected_command() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut link =
            Link::connect(&endpoint(&listener, Some((None, "secret".to_string()))), 1).unwrap();
        link.queue(&[b"SLAVEOF", b"NO", b"ONE"]);
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        pump(&mut link, |link, _| link.auth_buf.is_empty());
        let mut read_buf = Vec::new();
        let auth = super::super::read_frame_from_stream(
            &mut peer,
            &mut read_buf,
            &ParserConfig::default(),
            1 << 20,
        )
        .unwrap();
        assert_eq!(
            auth,
            super::super::replica_handshake_frame(&[b"AUTH", b"secret"])
        );
        let started = Instant::now();
        let error = link
            .advance(&ParserConfig::default(), 1 << 20, 1 + RESPONSE_TIMEOUT_MS)
            .unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert!(
            started.elapsed() < Duration::from_millis(100),
            "timeout must not perform a blocking read"
        );
        assert!(read_buf.is_empty());
        peer.set_nonblocking(true).unwrap();
        assert_eq!(
            peer.read(&mut [0; 1]).unwrap_err().kind(),
            ErrorKind::WouldBlock
        );
    }

    #[test]
    fn sentinel_link_preserves_buffered_frames_across_the_fairness_budget() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let stream = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (_peer, _) = listener.accept().unwrap();
        stream.set_nonblocking(true).unwrap();
        let buffered: Vec<_> = (0..150)
            .flat_map(|n| RespFrame::Integer(n).to_bytes())
            .collect();
        let mut link = Link::from_connected(stream, buffered, 1);
        let first = link.advance(&ParserConfig::default(), 1 << 20, 1).unwrap();
        assert!(
            !first.is_empty() && first.len() < 150,
            "a chatty peer must yield to other clients"
        );
        let mut all = first;
        while all.len() < 150 {
            all.extend(link.advance(&ParserConfig::default(), 1 << 20, 1).unwrap());
        }
        assert_eq!(all, (0..150).map(RespFrame::Integer).collect::<Vec<_>>());
    }

    #[test]
    fn sentinel_partial_writes_preserve_every_byte() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut link = Link::connect(&endpoint(&listener, None), 1).unwrap();
        let payload = vec![b'x'; 512 * 1024];
        let frame = super::super::replica_handshake_frame(&[b"PUBLISH", b"channel", &payload]);
        link.queue(&[b"PUBLISH", b"channel", &payload]);
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        link.advance(&ParserConfig::default(), 1 << 20, 1).unwrap();
        assert!(
            link.has_pending_output(),
            "large writes must retain their unfinished suffix"
        );
        let expected = frame.to_bytes();
        let reader = std::thread::spawn(move || {
            let mut actual = vec![0; expected.len()];
            peer.read_exact(&mut actual).unwrap();
            assert_eq!(actual, expected);
            peer.write_all(b":1\r\n").unwrap();
        });
        let frames = pump(&mut link, |_, frames| !frames.is_empty());
        assert_eq!(frames, vec![RespFrame::Integer(1)]);
        reader.join().unwrap();
    }
}
