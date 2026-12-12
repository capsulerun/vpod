//Gateway for guest connections to :443

use std::collections::VecDeque;

use rustls::ClientConfig;
use std::sync::Arc;

use super::network_policy::HostCheck;
use super::secrets::{SecretBinding, Substitution};
use super::tls_proxy::{Timing, TlsContext, TlsProxy};
use super::upstream::{PREAMBLE_PREFIX, Upstream, UpstreamMode, UpstreamStatus};
use crate::trace::{HttpObserver, Tracer};

const PREAMBLE_MAX: usize = 280;

enum GatewayState {
    Sniffing(Vec<u8>),
    Tls(Box<TlsProxy>),
    Plain(Box<PlainBridge>),
    Failed,
}

pub struct HttpsGateway {
    state: GatewayState,
    ctx: TlsContext,
    upstream_config: Arc<ClientConfig>,
    dst_ip: [u8; 4],
    timing: Option<Timing>,
    tracer: Option<Tracer>,
    secrets: Vec<SecretBinding>,
    host_check: HostCheck,
}

impl HttpsGateway {
    pub fn new(ctx: &TlsContext, dst_ip: [u8; 4]) -> Self {
        Self {
            state: GatewayState::Sniffing(Vec::new()),
            ctx: ctx.clone(),
            upstream_config: ctx.upstream_config(),
            dst_ip,
            timing: Timing::new(),
            tracer: None,
            secrets: Vec::new(),
            host_check: HostCheck::default(),
        }
    }

    pub fn carry_secrets(&mut self, secrets: Vec<SecretBinding>) {
        self.secrets = secrets;
    }

    pub fn check_hosts(&mut self, host_check: HostCheck) {
        self.host_check = host_check;
    }

    pub fn observe_http(&mut self, tracer: Tracer) {
        self.tracer = Some(tracer);
    }

    pub fn server_name(&self) -> Option<&str> {
        match &self.state {
            GatewayState::Tls(proxy) => proxy.server_name(),
            GatewayState::Plain(bridge) => Some(&bridge.host),
            _ => None,
        }
    }

    #[cfg(test)]
    fn new_test(ctx: &TlsContext, dst_ip: [u8; 4], upstream_config: Arc<ClientConfig>) -> Self {
        Self {
            state: GatewayState::Sniffing(Vec::new()),
            ctx: ctx.clone(),
            upstream_config,
            dst_ip,
            timing: None,
            tracer: None,
            secrets: Vec::new(),
            host_check: HostCheck::default(),
        }
    }

    pub fn failed(&self) -> bool {
        match &self.state {
            GatewayState::Failed => true,
            GatewayState::Tls(p) => p.failed(),
            GatewayState::Plain(b) => b.failed,
            GatewayState::Sniffing(_) => false,
        }
    }

    pub fn eof(&self) -> bool {
        match &self.state {
            GatewayState::Plain(b) => b.upstream_closed && b.to_guest.is_empty(),
            _ => false,
        }
    }

    pub fn has_pending(&self) -> bool {
        match &self.state {
            GatewayState::Tls(p) => p.has_pending(),
            GatewayState::Plain(b) => !b.to_guest.is_empty(),
            _ => false,
        }
    }

    pub fn push_from_guest(&mut self, bytes: &[u8]) {
        match &mut self.state {
            GatewayState::Sniffing(buffered) => {
                buffered.extend_from_slice(bytes);
                self.decide_dialect();
            }
            GatewayState::Tls(p) => p.push_from_guest(bytes),
            GatewayState::Plain(b) => b.push_from_guest(bytes),
            GatewayState::Failed => {}
        }
    }

    pub fn pull_to_guest(&mut self, buf: &mut [u8]) -> Option<usize> {
        match &mut self.state {
            GatewayState::Tls(p) => p.pull_to_guest(buf),
            GatewayState::Plain(b) => b.pull_to_guest(buf),
            _ => None,
        }
    }

    // Deliberately does nothing (see docs)
    pub fn shutdown_write(&mut self) {}

    fn decide_dialect(&mut self) {
        let GatewayState::Sniffing(buffered) = &self.state else {
            return;
        };
        if buffered.is_empty() {
            return;
        }

        let could_be_preamble = PREAMBLE_PREFIX
            .starts_with(&buffered[..buffered.len().min(PREAMBLE_PREFIX.len())])
            || buffered.starts_with(PREAMBLE_PREFIX);

        if !could_be_preamble {
            let GatewayState::Sniffing(buffered) =
                std::mem::replace(&mut self.state, GatewayState::Failed)
            else {
                unreachable!();
            };

            match TlsProxy::with_timing(&self.ctx, self.dst_ip, self.timing.take()) {
                Ok(mut proxy) => {
                    if let Some(tracer) = self.tracer.take() {
                        proxy.observe_http(HttpObserver::new(tracer, "https", self.dst_ip, 443));
                    }

                    proxy.carry_secrets(std::mem::take(&mut self.secrets));
                    proxy.check_hosts(std::mem::take(&mut self.host_check));
                    proxy.push_from_guest(&buffered);
                    self.state = GatewayState::Tls(Box::new(proxy));
                }
                Err(e) => {
                    log::warn!("https_gateway: TLS proxy init failed: {e}");
                }
            }

            return;
        }

        let Some(newline) = buffered.iter().position(|&b| b == b'\n') else {
            if buffered.len() > PREAMBLE_MAX {
                self.state = GatewayState::Failed;
            }

            return;
        };

        let GatewayState::Sniffing(buffered) =
            std::mem::replace(&mut self.state, GatewayState::Failed)
        else {
            unreachable!();
        };

        let (line, remainder) = buffered.split_at(newline + 1);

        let Some((host, port)) = parse_preamble(line) else {
            log::warn!("https_gateway: malformed preamble line");
            return;
        };

        if !self.host_check.admits(&host, self.dst_ip, port) {
            return;
        }

        if let Some(t) = &mut self.timing {
            t.mark(&format!(
                "preamble received (plaintext bridge to {host}:{port})"
            ));
        }

        match PlainBridge::connect(
            self.ctx.upstream_mode(),
            self.upstream_config.clone(),
            self.dst_ip,
            port,
            &host,
            self.timing.take(),
            &self.secrets,
        ) {
            Ok(mut bridge) => {
                if let Some(tracer) = self.tracer.take() {
                    let mut http = HttpObserver::new(tracer, "https", self.dst_ip, port);
                    http.set_default_host(&host);
                    bridge.http = Some(http);
                }

                if !remainder.is_empty() {
                    bridge.push_from_guest(remainder);
                }

                self.state = GatewayState::Plain(Box::new(bridge));
            }
            Err(e) => {
                log::warn!("https_gateway: plaintext bridge to {host}:{port} failed: {e}");
            }
        }
    }
}

fn parse_preamble(line: &[u8]) -> Option<(String, u16)> {
    let line = std::str::from_utf8(line).ok()?;
    let rest = line.strip_prefix(std::str::from_utf8(PREAMBLE_PREFIX).unwrap())?;
    let mut parts = rest.trim_end().split(' ');
    let host = parts.next()?.to_string();
    let port: u16 = parts.next()?.parse().ok()?;
    if host.is_empty() || parts.next().is_some() {
        return None;
    }
    Some((host, port))
}

struct PlainBridge {
    upstream: Upstream,
    host: String,
    http: Option<HttpObserver>,
    to_guest: VecDeque<u8>,
    failed: bool,
    upstream_closed: bool,
    timing: Option<Timing>,
    upstream_hs_done: bool,
    marked_upstream_hs: bool,
    first_reply: bool,
    substitution: Option<Substitution>,
}

impl PlainBridge {
    fn connect(
        mode: UpstreamMode,
        client_config: Arc<ClientConfig>,
        dst_ip: [u8; 4],
        port: u16,
        host: &str,
        timing: Option<Timing>,
        secrets: &[SecretBinding],
    ) -> Result<Self, String> {
        let upstream = Upstream::connect(mode, client_config, dst_ip, port, host)?;

        let bridge = Self {
            upstream,
            host: host.to_string(),
            http: None,
            to_guest: VecDeque::new(),
            failed: false,
            upstream_closed: false,
            timing,
            upstream_hs_done: false,
            marked_upstream_hs: false,
            first_reply: false,
            substitution: Substitution::for_host(secrets, host),
        };
        if let Some(t) = &bridge.timing {
            t.mark("upstream TCP connected");
        }
        Ok(bridge)
    }

    fn push_from_guest(&mut self, bytes: &[u8]) {
        if let Some(http) = &mut self.http {
            http.observe(bytes);
        }

        let outbound = match &mut self.substitution {
            None => bytes.to_vec(),
            Some(substitution) => match substitution.feed(bytes) {
                Ok(bytes) => bytes,
                Err(refused) => {
                    log::warn!(
                        "secrets: refusing a credential for {}, which is not on its allowlist",
                        refused.host
                    );
                    self.failed = true;
                    return;
                }
            },
        };

        if outbound.is_empty() {
            self.pump();
            return;
        }

        if self.upstream.send_plaintext(&outbound).is_err() {
            self.failed = true;
            return;
        }

        self.pump();
    }

    fn pull_to_guest(&mut self, buf: &mut [u8]) -> Option<usize> {
        self.pump();
        if self.to_guest.is_empty() {
            return None;
        }

        let n = self.to_guest.len().min(buf.len());
        for slot in buf.iter_mut().take(n) {
            *slot = self.to_guest.pop_front().unwrap();
        }

        Some(n)
    }

    fn pump(&mut self) {
        if self.failed {
            return;
        }

        if !self.upstream.handshaking() {
            self.upstream_hs_done = true;
        }

        if !self.upstream_closed {
            match self.upstream.service() {
                UpstreamStatus::Open => {}
                UpstreamStatus::Closed => self.upstream_closed = true,
                UpstreamStatus::Failed => {
                    self.failed = true;
                    return;
                }
            }
        }

        let mut buf = [0u8; 16384];
        loop {
            let n = self.upstream.read_plaintext(&mut buf);
            if n == 0 {
                break;
            }
            self.to_guest.extend(&buf[..n]);
        }

        if let Some(t) = &mut self.timing
            && self.upstream_hs_done
            && !self.marked_upstream_hs
        {
            self.marked_upstream_hs = true;
            t.mark("upstream handshake done");
        }

        if let Some(t) = &mut self.timing
            && self.upstream_hs_done
            && !self.first_reply
            && !self.to_guest.is_empty()
        {
            self.first_reply = true;
            t.mark("first reply byte to guest (plaintext)");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::tls_proxy::{
        ca_cert_pem, client_config_trusting, spawn_capturing_upstream, spawn_plaintext_host,
        spawn_test_upstream, spawn_test_upstream_rst, spawn_test_upstream_streaming,
    };
    use super::*;
    use crate::trace::TraceOptions;
    use crate::virtio::network_policy::NetworkPolicy;
    use std::time::Duration;

    const UPSTREAM_REPLY: &[u8] = b"HTTP/1.0 200 OK\r\nContent-Length: 5\r\n\r\nhello";

    fn checking(hosts: &[&str], tracer: Option<Tracer>) -> HostCheck {
        let policy = NetworkPolicy::from_allow_list(Some(
            hosts.iter().map(|host| host.to_string()).collect(),
        ))
        .unwrap();
        HostCheck::new(policy, tracer)
    }

    fn drain(gateway: &mut HttpsGateway, into: &mut Vec<u8>) {
        let mut buf = [0u8; 16384];
        while let Some(n) = gateway.pull_to_guest(&mut buf) {
            into.extend_from_slice(&buf[..n]);
        }
    }

    fn secret_for(hosts: &[&str]) -> Vec<SecretBinding> {
        vec![SecretBinding {
            placeholder: "vpod-secret-key-a1b2c3d4".to_string(),
            value: "sk-ant-the-real-thing".to_string(),
            hosts: hosts.iter().map(|host| host.to_string()).collect(),
        }]
    }

    #[test]
    fn the_preamble_path_swaps_a_credential_too() {
        let (port, up_ca, seen, up) = spawn_capturing_upstream(UPSTREAM_REPLY);
        let ctx = TlsContext::new().unwrap();
        let mut gateway =
            HttpsGateway::new_test(&ctx, [127, 0, 0, 1], client_config_trusting(&up_ca));
        gateway.carry_secrets(secret_for(&["localhost"]));

        let wire = format!(
            "VPOD-CONNECT localhost {port}\nGET / HTTP/1.1\r\nHost: localhost\r\n\
             x-api-key: vpod-secret-key-a1b2c3d4\r\nContent-Length: 0\r\n\r\n"
        );
        gateway.push_from_guest(wire.as_bytes());

        let mut got = Vec::new();
        for _ in 0..2000 {
            drain(&mut gateway, &mut got);
            if gateway.eof() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let _ = up.join();

        let received =
            String::from_utf8_lossy(&seen.recv().expect("upstream saw no request")).into_owned();

        assert!(
            received.contains("sk-ant-the-real-thing"),
            "the preamble path sent the stand-in: {received}"
        );
        assert!(!received.contains("vpod-secret-key-a1b2c3d4"));
    }

    #[test]
    fn the_preamble_path_refuses_a_credential_bound_elsewhere() {
        let (port, up_ca, seen, up) = spawn_capturing_upstream(UPSTREAM_REPLY);
        let ctx = TlsContext::new().unwrap();
        let mut gateway =
            HttpsGateway::new_test(&ctx, [127, 0, 0, 1], client_config_trusting(&up_ca));
        gateway.carry_secrets(secret_for(&["api.anthropic.com"]));

        let wire = format!(
            "VPOD-CONNECT localhost {port}\nGET / HTTP/1.1\r\nHost: api.anthropic.com\r\n\
             x-api-key: vpod-secret-key-a1b2c3d4\r\nContent-Length: 0\r\n\r\n"
        );
        gateway.push_from_guest(wire.as_bytes());

        let mut got = Vec::new();
        for _ in 0..200 {
            drain(&mut gateway, &mut got);
            if gateway.failed() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        drop(up);

        assert!(gateway.failed(), "the connection survived the refusal");
        assert!(
            seen.try_recv().is_err(),
            "a request reached a host outside the allowlist"
        );
    }

    #[test]
    fn preamble_bridges_plaintext_to_real_tls_upstream() {
        let (port, up_ca, up) = spawn_test_upstream(UPSTREAM_REPLY);
        let ctx = TlsContext::new().unwrap();
        let mut gateway =
            HttpsGateway::new_test(&ctx, [127, 0, 0, 1], client_config_trusting(&up_ca));

        let wire = format!("VPOD-CONNECT localhost {port}\nGET / HTTP/1.0\r\n\r\n");
        for byte in wire.as_bytes() {
            gateway.push_from_guest(std::slice::from_ref(byte));
            assert!(!gateway.failed(), "gateway failed mid-preamble");
        }

        let mut got = Vec::new();
        for _ in 0..2000 {
            drain(&mut gateway, &mut got);
            if gateway.eof() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let _ = up.join();

        assert!(
            got.windows(5).any(|w| w == b"hello"),
            "expected upstream reply, got {got:?}"
        );
        assert!(gateway.eof(), "upstream close must surface as EOF");
    }

    #[test]
    fn host_terminated_upstream_announces_the_target_and_sends_no_tls() {
        let (port, announced, host) = spawn_plaintext_host(UPSTREAM_REPLY);
        let ctx = TlsContext::new()
            .unwrap()
            .with_upstream_mode(UpstreamMode::HostTerminates);
        let mut gateway =
            HttpsGateway::new_test(&ctx, [127, 0, 0, 1], client_config_trusting(ca_cert_pem()));

        let wire = format!("VPOD-CONNECT localhost {port}\nGET / HTTP/1.0\r\n\r\n");
        gateway.push_from_guest(wire.as_bytes());

        let mut got = Vec::new();
        for _ in 0..2000 {
            drain(&mut gateway, &mut got);
            if gateway.eof() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        drain(&mut gateway, &mut got);
        let _ = host.join();

        assert_eq!(
            announced.recv().unwrap(),
            format!("VPOD-CONNECT localhost {port}"),
            "the host must be told which name to dial"
        );
        assert!(!gateway.failed(), "plaintext upstream failed");
        assert!(
            got.windows(5).any(|w| w == b"hello"),
            "expected the host's plaintext reply, got {got:?}"
        );
    }

    #[test]
    fn abrupt_upstream_rst_still_delivers_full_reply() {
        const BODY_LEN: usize = 8000;
        static BIG_REPLY: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
        let reply: &'static [u8] = BIG_REPLY.get_or_init(|| {
            let mut v =
                format!("HTTP/1.0 200 OK\r\nContent-Length: {BODY_LEN}\r\n\r\n").into_bytes();

            v.extend(std::iter::repeat_n(b'x', BODY_LEN));
            v
        });

        let (port, up_ca, up) = spawn_test_upstream_rst(reply);
        let ctx = TlsContext::new().unwrap();
        let mut gateway =
            HttpsGateway::new_test(&ctx, [127, 0, 0, 1], client_config_trusting(&up_ca));

        let wire = format!("VPOD-CONNECT localhost {port}\nGET / HTTP/1.0\r\n\r\n");
        gateway.push_from_guest(wire.as_bytes());

        let mut got = Vec::new();
        for _ in 0..5000 {
            drain(&mut gateway, &mut got);
            if gateway.eof() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        drain(&mut gateway, &mut got);
        let _ = up.join();

        assert!(!gateway.failed(), "RST after data must not fail the bridge");
        assert_eq!(
            got.len(),
            reply.len(),
            "reply truncated: got {} of {} bytes",
            got.len(),
            reply.len()
        );
    }

    #[test]
    fn large_response_delivered_in_full_without_truncation() {
        const BODY: usize = 1_000_000;
        let (port, up_ca, up) = spawn_test_upstream_streaming(BODY);
        let ctx = TlsContext::new().unwrap();
        let mut gateway =
            HttpsGateway::new_test(&ctx, [127, 0, 0, 1], client_config_trusting(&up_ca));

        gateway.push_from_guest(
            format!("VPOD-CONNECT localhost {port}\nGET / HTTP/1.0\r\n\r\n").as_bytes(),
        );

        let mut got = Vec::new();
        for _ in 0..20000 {
            drain(&mut gateway, &mut got);
            if gateway.eof() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        drain(&mut gateway, &mut got);
        let _ = up.join();

        assert!(!gateway.failed(), "bridge failed on large response");
        let body = got
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .map(|i| got.len() - (i + 4));
        assert_eq!(body, Some(BODY), "large body truncated: {body:?} of {BODY}");
    }

    #[test]
    fn client_hello_promotes_to_terminating_proxy() {
        use rustls::ClientConnection;
        use rustls::pki_types::ServerName;

        let ctx = TlsContext::new().unwrap();
        let mut gateway =
            HttpsGateway::new_test(&ctx, [127, 0, 0, 1], client_config_trusting(ca_cert_pem()));

        let guest_cfg = client_config_trusting(ca_cert_pem());
        let mut guest =
            ClientConnection::new(guest_cfg, ServerName::try_from("localhost").unwrap()).unwrap();

        let mut handshaken = false;
        for _ in 0..200 {
            let mut out = Vec::new();
            while guest.wants_write() {
                guest.write_tls(&mut out).unwrap();
            }

            for chunk in out.chunks(7) {
                gateway.push_from_guest(chunk);
            }

            let mut buf = [0u8; 16384];
            while let Some(n) = gateway.pull_to_guest(&mut buf) {
                let mut slice = &buf[..n];
                while !slice.is_empty() {
                    guest.read_tls(&mut slice).unwrap();
                }
                guest.process_new_packets().unwrap();
            }

            if !guest.is_handshaking() {
                handshaken = true;
                break;
            }
        }
        assert!(
            handshaken,
            "guest handshake did not complete through gateway"
        );
    }

    #[test]
    fn garbage_first_bytes_fail_like_a_bad_client_hello() {
        let ctx = TlsContext::new().unwrap();
        let mut gateway =
            HttpsGateway::new_test(&ctx, [127, 0, 0, 1], client_config_trusting(ca_cert_pem()));
        gateway.push_from_guest(b"GET / HTTP/1.0\r\n\r\n");
        assert!(gateway.failed(), "plaintext HTTP on :443 must be rejected");
    }

    #[test]
    fn malformed_preamble_fails_connection() {
        let ctx = TlsContext::new().unwrap();
        let mut gateway =
            HttpsGateway::new_test(&ctx, [127, 0, 0, 1], client_config_trusting(ca_cert_pem()));
        gateway.push_from_guest(b"VPOD-CONNECT missing-port\n");
        assert!(gateway.failed());
    }

    #[test]
    fn parse_preamble_accepts_host_and_port() {
        assert_eq!(
            parse_preamble(b"VPOD-CONNECT example.com 443\n"),
            Some(("example.com".to_string(), 443))
        );
        assert_eq!(
            parse_preamble(b"VPOD-CONNECT example.com 443\r\n"),
            Some(("example.com".to_string(), 443))
        );
    }

    #[test]
    fn parse_preamble_rejects_malformed_lines() {
        assert_eq!(parse_preamble(b"VPOD-CONNECT example.com\n"), None);
        assert_eq!(parse_preamble(b"VPOD-CONNECT  443\n"), None);
        assert_eq!(parse_preamble(b"VPOD-CONNECT a b c\n"), None);
        assert_eq!(parse_preamble(b"GET / HTTP/1.0\n"), None);
    }

    #[test]
    fn a_preamble_host_off_the_allow_list_never_reaches_an_upstream() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();

        let ctx = TlsContext::new().unwrap();
        let tracer = Tracer::new(TraceOptions::default());
        let mut gateway =
            HttpsGateway::new_test(&ctx, [127, 0, 0, 1], client_config_trusting(ca_cert_pem()));
        gateway.check_hosts(checking(&["pypi.org"], Some(tracer.clone())));

        let wire = format!("VPOD-CONNECT localhost {port}\nGET / HTTP/1.0\r\n\r\n");
        gateway.push_from_guest(wire.as_bytes());

        assert!(
            gateway.failed(),
            "the refused preamble left the gateway open"
        );
        assert!(
            listener.accept().is_err(),
            "a refused host was still dialled"
        );

        let event: serde_json::Value = serde_json::from_slice(&tracer.drain(usize::MAX)).unwrap();
        assert_eq!(event["kind"], "net.blocked");
        assert_eq!(event["stage"], "https");
        assert_eq!(event["host"], "localhost");
        assert_eq!(event["port"], port);
    }

    #[test]
    fn a_preamble_host_on_the_allow_list_is_bridged() {
        let (port, up_ca, up) = spawn_test_upstream(UPSTREAM_REPLY);
        let ctx = TlsContext::new().unwrap();
        let mut gateway =
            HttpsGateway::new_test(&ctx, [127, 0, 0, 1], client_config_trusting(&up_ca));
        gateway.check_hosts(checking(&["localhost"], None));

        let wire = format!("VPOD-CONNECT localhost {port}\nGET / HTTP/1.0\r\n\r\n");
        gateway.push_from_guest(wire.as_bytes());

        let mut got = Vec::new();
        for _ in 0..2000 {
            drain(&mut gateway, &mut got);
            if gateway.eof() {
                break;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        let _ = up.join();

        assert!(!gateway.failed());
        assert!(
            got.windows(5).any(|w| w == b"hello"),
            "expected upstream reply, got {got:?}"
        );
    }
}

#[cfg(test)]
mod native_probe {
    use super::*;
    use rustls::ClientConnection;
    use rustls::pki_types::ServerName;
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::time::{Duration, Instant};

    #[test]
    #[ignore]
    fn plain_bridge_loop_against_real_host() {
        let ctx = TlsContext::new().unwrap();
        let stream = TcpStream::connect_timeout(
            &"172.66.147.243:443".parse().unwrap(),
            Duration::from_secs(5),
        )
        .unwrap();
        stream.set_nonblocking(true).unwrap();
        stream.set_nodelay(true).ok();
        let mut upstream = stream;
        let mut client = ClientConnection::new(
            ctx.upstream_config(),
            ServerName::try_from("example.com".to_string()).unwrap(),
        )
        .unwrap();
        client
            .writer()
            .write_all(b"GET / HTTP/1.0\r\nHost: example.com\r\n\r\n")
            .unwrap();

        let start = Instant::now();
        let mut got = Vec::new();
        while start.elapsed() < Duration::from_secs(8) {
            while client.wants_write() {
                match client.write_tls(&mut upstream) {
                    Ok(0) => break,
                    Ok(n) => println!("wrote {n}"),
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(e) => panic!("write err {e}"),
                }
            }
            match client.read_tls(&mut upstream) {
                Ok(0) => break,
                Ok(n) => {
                    println!("read {n}");
                    client.process_new_packets().unwrap();
                }
                Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                Err(e) => panic!("read err {e}"),
            }
            let mut buf = [0u8; 4096];
            if let Ok(n) = client.reader().read(&mut buf) {
                got.extend_from_slice(&buf[..n]);
                if n > 0 {
                    println!("plaintext {n}");
                }
            }
            if got.len() > 100 {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        println!(
            "got {} plaintext bytes: {:?}",
            got.len(),
            String::from_utf8_lossy(&got[..got.len().min(60)])
        );
        assert!(!got.is_empty());
    }
}
