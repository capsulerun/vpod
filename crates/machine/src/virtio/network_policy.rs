// Which hosts the guest may reach, checked where its traffic leaves the sandbox.

use std::net::Ipv4Addr;
use std::sync::Arc;

use super::secrets::host_matches;
use crate::trace::{Tracer, format_address};

const MAX_HOST_LENGTH: usize = 253;
const MAX_LABEL_LENGTH: usize = 63;

/// `allowed_hosts` of `None` lets the guest reach anything. A list, even an
/// empty one, lets it reach only the hosts on it.
#[derive(Clone, Debug, Default)]
pub struct NetworkPolicy {
    allowed_hosts: Option<Arc<[String]>>,
}

impl NetworkPolicy {
    pub fn unrestricted() -> Self {
        Self::default()
    }

    pub fn from_allow_list(allow: Option<Vec<String>>) -> Result<Self, String> {
        let Some(entries) = allow else {
            return Ok(Self::unrestricted());
        };

        let allowed_hosts = entries
            .iter()
            .map(|entry| normalize_entry(entry))
            .collect::<Result<Vec<_>, _>>()?;

        Ok(Self {
            allowed_hosts: Some(allowed_hosts.into()),
        })
    }

    pub fn is_restricted(&self) -> bool {
        self.allowed_hosts.is_some()
    }

    pub fn allows_host(&self, host: &str) -> bool {
        let Some(allowed_hosts) = &self.allowed_hosts else {
            return true;
        };

        let host = host.strip_suffix('.').unwrap_or(host);
        allowed_hosts
            .iter()
            .any(|pattern| host_matches(pattern, host))
    }

    pub fn allows_address_literal(&self, address: [u8; 4]) -> bool {
        self.allows_host(&Ipv4Addr::from(address).to_string())
    }
}

/// A policy together with the trace a refusal should be recorded in, for the
/// connections that learn which host they are for only after they open.
#[derive(Clone, Default)]
pub struct HostCheck {
    policy: NetworkPolicy,
    tracer: Option<Tracer>,
}

impl HostCheck {
    pub fn new(policy: NetworkPolicy, tracer: Option<Tracer>) -> Self {
        Self { policy, tracer }
    }

    pub fn admits(&self, host: &str, address: [u8; 4], port: u16) -> bool {
        if self.policy.allows_host(host) {
            return true;
        }

        log::debug!("network: refusing {host}:{port}, which is not on the allow list");
        record_blocked(
            self.tracer.as_ref(),
            BlockedStage::Https,
            Some(host),
            Some(address),
            Some(port),
        );
        false
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockedStage {
    /// A lookup for a name that is not on the list, answered NXDOMAIN without asking anyone.
    Dns,
    /// A TCP connection to an address no allowed name resolved to.
    Tcp,
    /// A datagram to an address no allowed name resolved to.
    Udp,
    /// A TLS server name, or a plaintext preamble host, that is not on the list.
    Https,
}

impl BlockedStage {
    fn as_str(self) -> &'static str {
        match self {
            BlockedStage::Dns => "dns",
            BlockedStage::Tcp => "tcp",
            BlockedStage::Udp => "udp",
            BlockedStage::Https => "https",
        }
    }
}

pub fn record_blocked(
    tracer: Option<&Tracer>,
    stage: BlockedStage,
    host: Option<&str>,
    address: Option<[u8; 4]>,
    port: Option<u16>,
) {
    let Some(tracer) = tracer.filter(|tracer| tracer.traces_network()) else {
        return;
    };

    tracer.record(
        "net.blocked",
        &[
            ("stage", stage.as_str().into()),
            ("host", host.into()),
            ("address", address.map(format_address).into()),
            ("port", port.into()),
        ],
    );
}

fn normalize_entry(entry: &str) -> Result<String, String> {
    let lowered = entry.to_ascii_lowercase();
    let without_dot = lowered.strip_suffix('.').unwrap_or(&lowered);
    let name = without_dot.strip_prefix("*.").unwrap_or(without_dot);

    let valid = !name.is_empty()
        && without_dot.len() <= MAX_HOST_LENGTH
        && name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= MAX_LABEL_LENGTH
                && label
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        });

    if !valid {
        return Err(format!(
            "network allow entry {entry:?} is not a host name: use \"example.com\", \
             \"*.example.com\" or an IPv4 address, without a scheme, port or path"
        ));
    }

    Ok(without_dot.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::trace::TraceOptions;

    fn allowing(hosts: &[&str]) -> NetworkPolicy {
        NetworkPolicy::from_allow_list(Some(hosts.iter().map(|host| host.to_string()).collect()))
            .unwrap()
    }

    #[test]
    fn no_list_allows_everything() {
        let policy = NetworkPolicy::from_allow_list(None).unwrap();

        assert!(!policy.is_restricted());
        assert!(policy.allows_host("anything.example"));
        assert!(policy.allows_address_literal([203, 0, 113, 9]));
    }

    #[test]
    fn an_empty_list_allows_nothing() {
        let policy = allowing(&[]);

        assert!(policy.is_restricted());
        assert!(!policy.allows_host("pypi.org"));
        assert!(!policy.allows_address_literal([1, 1, 1, 1]));
    }

    #[test]
    fn exact_names_match_without_case_or_a_trailing_dot() {
        let policy = allowing(&["PyPI.org."]);

        assert!(policy.allows_host("pypi.org"));
        assert!(policy.allows_host("PYPI.ORG."));
        assert!(!policy.allows_host("files.pypi.org"));
        assert!(!policy.allows_host("pypi.org.evil.example"));
    }

    #[test]
    fn a_wildcard_matches_one_label_like_secrets_do() {
        let policy = allowing(&["*.githubusercontent.com"]);

        assert!(policy.allows_host("raw.githubusercontent.com"));
        assert!(!policy.allows_host("githubusercontent.com"));
        assert!(!policy.allows_host("a.b.githubusercontent.com"));
    }

    #[test]
    fn an_ipv4_entry_allows_that_address() {
        let policy = allowing(&["203.0.113.9"]);

        assert!(policy.allows_address_literal([203, 0, 113, 9]));
        assert!(!policy.allows_address_literal([203, 0, 113, 10]));
    }

    #[test]
    fn entries_that_are_not_host_names_are_refused() {
        for entry in [
            "",
            "*.",
            "https://pypi.org",
            "pypi.org:443",
            "pypi.org/simple",
            "pypi .org",
            "pypi..org",
            "*pypi.org",
            "*.*.pypi.org",
            "[::1]",
        ] {
            let refused = NetworkPolicy::from_allow_list(Some(vec![entry.to_string()]));
            assert!(refused.is_err(), "{entry:?} was accepted");
        }
    }

    #[test]
    fn a_refused_host_is_recorded_in_the_trace() {
        let tracer = Tracer::new(TraceOptions::default());
        let check = HostCheck::new(allowing(&["pypi.org"]), Some(tracer.clone()));

        assert!(check.admits("pypi.org", [151, 101, 0, 223], 443));
        assert!(!check.admits("evil.example", [151, 101, 0, 223], 443));

        let line: serde_json::Value = serde_json::from_slice(&tracer.drain(usize::MAX)).unwrap();
        assert_eq!(line["kind"], "net.blocked");
        assert_eq!(line["stage"], "https");
        assert_eq!(line["host"], "evil.example");
        assert_eq!(line["address"], "151.101.0.223");
        assert_eq!(line["port"], 443);
    }
}
