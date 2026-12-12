// Transparent TLS-terminating proxy and prepare transfer to the host

use std::collections::HashMap;
use std::collections::VecDeque;
use std::io::{Read, Write};
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use const_oid::db::rfc5280::ID_KP_SERVER_AUTH;
use der::asn1::Ia5String;
use der::{DecodePem, Encode};
use p256::ecdsa::{DerSignature, SigningKey};
use p256::pkcs8::{DecodePrivateKey, EncodePrivateKey};
use rand_core::{OsRng, RngCore};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;
use rustls::{ClientConfig, RootCertStore, ServerConfig, ServerConnection};
use x509_cert::Certificate;
use x509_cert::builder::{Builder, CertificateBuilder, Profile};
use x509_cert::ext::pkix::name::GeneralName;
use x509_cert::ext::pkix::{ExtendedKeyUsage, SubjectAltName};
use x509_cert::name::Name;
use x509_cert::serial_number::SerialNumber;
use x509_cert::spki::SubjectPublicKeyInfoOwned;
use x509_cert::time::{Time, Validity};

use super::network_policy::HostCheck;
use super::secrets::{SecretBinding, Substitution};
use super::upstream::{Upstream, UpstreamMode, UpstreamStatus};
use crate::trace::HttpObserver;

#[cfg(test)]
mod testutil;

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use testutil::{
    client_config_trusting, spawn_capturing_upstream, spawn_plaintext_host, spawn_test_upstream,
    spawn_test_upstream_rst, spawn_test_upstream_streaming,
};

const CA_KEY_PEM: &str = include_str!("../../../assets/tls/vpod-ca-key.pem");
pub const CA_CERT_PEM: &str = include_str!("../../../assets/tls/vpod-ca-cert.pem");

#[derive(Clone)]
pub struct TlsContext {
    server_config: Arc<ServerConfig>,
    client_config: Arc<ClientConfig>,
    upstream_mode: UpstreamMode,
}

impl TlsContext {
    pub fn new() -> Result<Self, String> {
        let mut provider = rustls_rustcrypto::provider();
        provider
            .cipher_suites
            .sort_by_key(|cs| u8::from(!format!("{:?}", cs.suite()).contains("CHACHA20")));
        let provider = Arc::new(provider);

        let resolver = Arc::new(SniResolver::from_pems(
            provider.clone(),
            CA_KEY_PEM,
            CA_CERT_PEM,
        )?);

        let mut server_config = ServerConfig::builder_with_provider(provider.clone())
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_no_client_auth()
            .with_cert_resolver(resolver);

        server_config.ignore_client_order = true;

        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let client_config = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_root_certificates(roots)
            .with_no_client_auth();

        Ok(Self {
            server_config: Arc::new(server_config),
            client_config: Arc::new(client_config),
            upstream_mode: UpstreamMode::from_env(),
        })
    }

    pub(crate) fn upstream_config(&self) -> Arc<ClientConfig> {
        self.client_config.clone()
    }

    pub(crate) fn upstream_mode(&self) -> UpstreamMode {
        self.upstream_mode
    }

    #[cfg(test)]
    pub(crate) fn with_upstream_mode(mut self, mode: UpstreamMode) -> Self {
        self.upstream_mode = mode;
        self
    }
}

struct SniResolver {
    provider: Arc<CryptoProvider>,
    ca_key: SigningKey,
    ca_issuer: Name,
    cache: Mutex<HashMap<String, Arc<CertifiedKey>>>,
}

impl std::fmt::Debug for SniResolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SniResolver").finish()
    }
}

impl SniResolver {
    fn from_pems(
        provider: Arc<CryptoProvider>,
        ca_key_pem: &str,
        ca_cert_pem: &str,
    ) -> Result<Self, String> {
        let ca_key = SigningKey::from_pkcs8_pem(ca_key_pem).map_err(|e| e.to_string())?;
        let ca_cert = Certificate::from_pem(ca_cert_pem).map_err(|e| e.to_string())?;
        Ok(Self {
            provider,
            ca_key,
            ca_issuer: ca_cert.tbs_certificate.subject,
            cache: Mutex::new(HashMap::new()),
        })
    }

    fn certified_key_for(&self, sni: &str) -> Result<Arc<CertifiedKey>, String> {
        if let Some(hit) = self.cache.lock().unwrap().get(sni) {
            return Ok(hit.clone());
        }

        let (leaf_der, key_der) = self.mint_leaf(sni)?;
        let signing_key = self
            .provider
            .key_provider
            .load_private_key(PrivateKeyDer::try_from(key_der).map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())?;
        let certified = Arc::new(CertifiedKey::new(
            vec![CertificateDer::from(leaf_der)],
            signing_key,
        ));

        self.cache
            .lock()
            .unwrap()
            .insert(sni.to_string(), certified.clone());
        Ok(certified)
    }

    fn mint_leaf(&self, sni: &str) -> Result<(Vec<u8>, Vec<u8>), String> {
        let leaf_key = SigningKey::random(&mut OsRng);
        let spki = SubjectPublicKeyInfoOwned::from_key(*leaf_key.verifying_key())
            .map_err(|e| e.to_string())?;
        let subject = Name::from_str(&format!("CN={sni}")).map_err(|e| e.to_string())?;

        let now = SystemTime::now();
        let not_before = Time::try_from(now - Duration::from_secs(3650 * 24 * 3600))
            .map_err(|e| e.to_string())?;
        let not_after = Time::try_from(now + Duration::from_secs(825 * 24 * 3600))
            .map_err(|e| e.to_string())?;
        let validity = Validity {
            not_before,
            not_after,
        };

        let serial = SerialNumber::from(rand_serial());

        let mut builder = CertificateBuilder::new(
            Profile::Leaf {
                issuer: self.ca_issuer.clone(),
                enable_key_agreement: false,
                enable_key_encipherment: false,
            },
            serial,
            validity,
            subject,
            spki,
            &self.ca_key,
        )
        .map_err(|e| e.to_string())?;

        builder
            .add_extension(&SubjectAltName(vec![GeneralName::DnsName(
                Ia5String::new(sni).map_err(|e| e.to_string())?,
            )]))
            .map_err(|e| e.to_string())?;
        builder
            .add_extension(&ExtendedKeyUsage(vec![ID_KP_SERVER_AUTH]))
            .map_err(|e| e.to_string())?;

        let leaf: Certificate = builder.build::<DerSignature>().map_err(|e| e.to_string())?;
        let leaf_der = leaf.to_der().map_err(|e| e.to_string())?;
        let key_der = leaf_key
            .to_pkcs8_der()
            .map_err(|e| e.to_string())?
            .as_bytes()
            .to_vec();
        Ok((leaf_der, key_der))
    }
}

impl ResolvesServerCert for SniResolver {
    fn resolve(&self, client_hello: ClientHello) -> Option<Arc<CertifiedKey>> {
        let sni = client_hello.server_name()?;
        match self.certified_key_for(sni) {
            Ok(ck) => Some(ck),
            Err(e) => {
                log::warn!("tls_proxy: leaf minting failed for {sni}: {e}");
                None
            }
        }
    }
}

fn rand_serial() -> u64 {
    let mut b = [0u8; 8];
    OsRng.fill_bytes(&mut b);
    (u64::from_be_bytes(b) >> 1) | 1
}

pub struct TlsProxy {
    server: ServerConnection,
    upstream: Option<Upstream>,
    dst_ip: [u8; 4],
    upstream_port: u16,
    client_config: Arc<ClientConfig>,
    upstream_mode: UpstreamMode,
    to_guest: VecDeque<u8>,
    failed: bool,
    upstream_closed: bool,
    close_notified: bool,
    timing: Option<Timing>,
    http: Option<HttpObserver>,
    secrets: Vec<SecretBinding>,
    substitution: Option<Substitution>,
    host_check: HostCheck,
    host_admitted: bool,
}

pub(crate) struct Timing {
    start: Instant,
    first_guest_bytes: bool,
    serverhello_sent: bool,
    guest_hs_done: bool,
    upstream_connected: bool,
    upstream_hs_done: bool,
    first_reply: bool,
}

impl Timing {
    pub(crate) fn new() -> Option<Self> {
        match std::env::var("VPOD_TLS_TIMING") {
            Ok(v) if v != "0" && !v.is_empty() => Some(Self {
                start: Instant::now(),
                first_guest_bytes: false,
                serverhello_sent: false,
                guest_hs_done: false,
                upstream_connected: false,
                upstream_hs_done: false,
                first_reply: false,
            }),
            _ => None,
        }
    }

    pub(crate) fn mark(&self, label: &str) {
        eprintln!(
            "[tls-timing] +{:>6.1}ms {label}",
            self.start.elapsed().as_secs_f64() * 1000.0
        );
    }
}

impl Drop for TlsProxy {
    fn drop(&mut self) {
        if let Some(t) = &self.timing {
            t.mark("connection closed (proxy dropped)");
        }
    }
}

impl TlsProxy {
    pub fn new(ctx: &TlsContext, dst_ip: [u8; 4]) -> Result<Self, String> {
        Self::with_timing(ctx, dst_ip, Timing::new())
    }

    pub(crate) fn with_timing(
        ctx: &TlsContext,
        dst_ip: [u8; 4],
        timing: Option<Timing>,
    ) -> Result<Self, String> {
        let mut server =
            ServerConnection::new(ctx.server_config.clone()).map_err(|e| e.to_string())?;
        server.set_buffer_limit(None);

        Ok(Self {
            server,
            upstream: None,
            dst_ip,
            upstream_port: 443,
            client_config: ctx.client_config.clone(),
            upstream_mode: ctx.upstream_mode,
            to_guest: VecDeque::new(),
            failed: false,
            upstream_closed: false,
            close_notified: false,
            timing,
            http: None,
            secrets: Vec::new(),
            substitution: None,
            host_check: HostCheck::default(),
            host_admitted: false,
        })
    }

    pub(crate) fn carry_secrets(&mut self, secrets: Vec<SecretBinding>) {
        self.secrets = secrets;
    }

    pub(crate) fn check_hosts(&mut self, host_check: HostCheck) {
        self.host_check = host_check;
    }

    pub(crate) fn observe_http(&mut self, http: HttpObserver) {
        self.http = Some(http);
    }

    pub fn server_name(&self) -> Option<&str> {
        self.server.server_name()
    }

    pub fn failed(&self) -> bool {
        self.failed
    }

    pub fn push_from_guest(&mut self, mut bytes: &[u8]) {
        if let Some(t) = &mut self.timing
            && !t.first_guest_bytes
            && !bytes.is_empty()
        {
            t.first_guest_bytes = true;
            t.mark("first guest bytes (ClientHello)");
        }
        while !bytes.is_empty() {
            match self.server.read_tls(&mut bytes) {
                Ok(0) => break,
                Ok(_) => {}
                Err(_) => {
                    self.failed = true;
                    return;
                }
            }
        }
        self.pump();
    }

    pub fn pull_to_guest(&mut self, buf: &mut [u8]) -> Option<usize> {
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

    pub fn has_pending(&self) -> bool {
        !self.to_guest.is_empty() || self.server.wants_write()
    }

    fn pump(&mut self) {
        if self.failed {
            return;
        }

        if let Err(e) = self.server.process_new_packets() {
            log::warn!("tls_proxy: guest-side handshake failed: {e}");
            self.failed = true;
            return;
        }

        if !self.host_admitted
            && let Some(sni) = self.server.server_name()
        {
            if !self.host_check.admits(sni, self.dst_ip, self.upstream_port) {
                self.failed = true;
                return;
            }
            self.host_admitted = true;
        }

        if let Some(t) = &mut self.timing
            && !t.guest_hs_done
            && !self.server.is_handshaking()
        {
            t.guest_hs_done = true;
            t.mark("guest handshake done");
        }

        if self.upstream.is_none()
            && !self.server.is_handshaking()
            && let Some(sni) = self.server.server_name().map(|s| s.to_string())
        {
            if let Some(http) = &mut self.http {
                http.set_default_host(&sni);
            }
            // The upstream handshake validates a real certificate for this name,
            // so a guest that lies about it cannot reach the server it named.
            self.substitution = Substitution::for_host(&self.secrets, &sni);
            self.connect_upstream(&sni);

            if let (Some(t), true) = (&mut self.timing, self.upstream.is_some())
                && !t.upstream_connected
            {
                t.upstream_connected = true;
                t.mark("upstream TCP connected");
            }
        }

        if let Some(upstream) = self.upstream.as_mut() {
            let mut buf = [0u8; 16384];

            loop {
                match self.server.reader().read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => {
                        if let Some(http) = &mut self.http {
                            http.observe(&buf[..n]);
                        }

                        // After the observer, never before: swapping first would
                        // record the real credential in the trace of any API that
                        // takes its key in a query string.
                        let outbound = match &mut self.substitution {
                            None => buf[..n].to_vec(),
                            Some(substitution) => match substitution.feed(&buf[..n]) {
                                Ok(bytes) => bytes,
                                Err(refused) => {
                                    log::warn!(
                                        "secrets: refusing {} for {}, which is not on its allowlist",
                                        if refused.placeholder.is_empty() {
                                            "an oversized request head"
                                        } else {
                                            "a credential"
                                        },
                                        refused.host
                                    );
                                    self.failed = true;
                                    return;
                                }
                            },
                        };

                        if outbound.is_empty() {
                            continue;
                        }

                        if upstream.send_plaintext(&outbound).is_err() {
                            self.failed = true;
                            return;
                        }
                    }
                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                    Err(_) => break,
                }
            }
        }

        self.service_upstream();

        if self.upstream_closed && !self.close_notified {
            self.server.send_close_notify();
            self.close_notified = true;
        }

        let mut wrote_to_guest = false;
        while self.server.wants_write() {
            let mut out = Vec::new();
            match self.server.write_tls(&mut out) {
                Ok(0) => break,
                Ok(_) => {
                    wrote_to_guest = true;
                    self.to_guest.extend(out);
                }
                Err(_) => {
                    self.failed = true;
                    break;
                }
            }
        }

        if let Some(t) = &mut self.timing
            && !t.serverhello_sent
            && wrote_to_guest
            && self.server.is_handshaking()
        {
            t.serverhello_sent = true;
            t.mark("ServerHello flight sent to guest");
        }

        if let Some(t) = &mut self.timing
            && t.upstream_hs_done
            && !t.first_reply
            && !self.to_guest.is_empty()
        {
            t.first_reply = true;
            t.mark("first reply byte to guest");
        }
    }

    fn connect_upstream(&mut self, sni: &str) {
        match Upstream::connect(
            self.upstream_mode,
            self.client_config.clone(),
            self.dst_ip,
            self.upstream_port,
            sni,
        ) {
            Ok(upstream) => self.upstream = Some(upstream),
            Err(e) => {
                log::warn!("tls_proxy: upstream to {sni} failed: {e}");
                self.failed = true;
            }
        }
    }

    fn service_upstream(&mut self) {
        let Some(upstream) = self.upstream.as_mut() else {
            return;
        };

        if !self.upstream_closed {
            match upstream.service() {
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
            let n = upstream.read_plaintext(&mut buf);
            if n == 0 {
                break;
            }
            if self.server.writer().write_all(&buf[..n]).is_err() {
                self.failed = true;
                return;
            }
        }

        let upstream_handshaking = self
            .upstream
            .as_ref()
            .map(|u| u.handshaking())
            .unwrap_or(true);
        if let Some(t) = &mut self.timing
            && t.upstream_connected
            && !t.upstream_hs_done
            && !upstream_handshaking
        {
            t.upstream_hs_done = true;
            t.mark("upstream handshake done");
        }
    }
}

pub fn ca_cert_pem() -> &'static str {
    CA_CERT_PEM
}

#[cfg(test)]
impl TlsProxy {
    fn new_test(
        server_config: Arc<ServerConfig>,
        client_config: Arc<ClientConfig>,
        dst_ip: [u8; 4],
        upstream_port: u16,
    ) -> Self {
        Self::new_test_with_mode(
            server_config,
            client_config,
            dst_ip,
            upstream_port,
            UpstreamMode::TerminateHere,
        )
    }

    fn new_test_with_mode(
        server_config: Arc<ServerConfig>,
        client_config: Arc<ClientConfig>,
        dst_ip: [u8; 4],
        upstream_port: u16,
        upstream_mode: UpstreamMode,
    ) -> Self {
        let mut server = ServerConnection::new(server_config).unwrap();
        server.set_buffer_limit(None);

        Self {
            server,
            upstream: None,
            dst_ip,
            upstream_port,
            client_config,
            upstream_mode,
            to_guest: VecDeque::new(),
            failed: false,
            upstream_closed: false,
            close_notified: false,
            timing: None,
            http: None,
            secrets: Vec::new(),
            substitution: None,
            host_check: HostCheck::default(),
            host_admitted: false,
        }
    }
}
