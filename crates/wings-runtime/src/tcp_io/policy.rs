use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::str::FromStr;

/// Optional allowlist and IP-scope policy for outbound `io.tcp` connections.
///
/// When configured on a runtime, every outbound connection resolves the target
/// host first and validates each candidate `SocketAddr` before dialing that
/// exact IP address, preventing DNS rebinding or multi-record resolution from
/// bypassing the policy.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OutboundTcpPolicy {
    rules: Vec<AllowRule>,
    deny_private: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct AllowRule {
    matcher: TargetMatcher,
    port: Option<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum TargetMatcher {
    AnyHost,
    ExactHost(String),
    WildcardDomain(String),
    CidrV4 { network: u32, mask: u32 },
    CidrV6 { network: u128, mask: u128 },
}

impl OutboundTcpPolicy {
    pub fn allow_all() -> Self {
        Self::default()
    }

    pub fn deny_private_ips(mut self) -> Self {
        self.deny_private = true;
        self
    }

    pub fn parse_spec(spec: &str) -> Result<Self, String> {
        let mut policy = Self::default();
        for raw in spec.split(',') {
            let entry = raw.trim();
            if entry.is_empty() {
                return Err("--tcp-allow entries must not be empty".into());
            }
            if entry.eq_ignore_ascii_case("public-only") {
                policy.deny_private = true;
                continue;
            }
            policy.rules.push(AllowRule::parse(entry)?);
        }
        if policy.rules.is_empty() && !policy.deny_private {
            return Err("--tcp-allow requires at least one rule or 'public-only'".into());
        }
        Ok(policy)
    }

    pub fn is_unrestricted(&self) -> bool {
        self.rules.is_empty() && !self.deny_private
    }

    /// Checks whether connecting to `(host, port)` at resolved `addr` is permitted.
    pub fn allows(&self, host: &str, port: u16, addr: SocketAddr) -> bool {
        if addr.port() != port {
            return false;
        }
        let ip = canonical_ip(addr.ip());
        if self.deny_private && is_non_public_ip(ip) {
            return false;
        }
        if self.rules.is_empty() {
            return true;
        }
        let normalized_host = normalize_host(host);
        self.rules
            .iter()
            .any(|rule| rule.matches(&normalized_host, port, ip))
    }
}

impl AllowRule {
    fn parse(raw: &str) -> Result<Self, String> {
        let (target, port) = split_target_and_port(raw)?;
        let matcher = if target == "*" {
            TargetMatcher::AnyHost
        } else if let Some((ip_part, prefix_part)) = target.split_once('/') {
            let prefix: u8 = prefix_part
                .parse()
                .map_err(|_| format!("invalid CIDR prefix in '{raw}'"))?;
            match IpAddr::from_str(ip_part)
                .map_err(|_| format!("invalid CIDR address in '{raw}'"))?
            {
                IpAddr::V4(v4) => {
                    if prefix > 32 {
                        return Err(format!("IPv4 CIDR prefix out of range in '{raw}'"));
                    }
                    let mask = if prefix == 0 {
                        0
                    } else {
                        u32::MAX << (32 - prefix)
                    };
                    TargetMatcher::CidrV4 {
                        network: u32::from(v4) & mask,
                        mask,
                    }
                }
                IpAddr::V6(v6) => {
                    if prefix > 128 {
                        return Err(format!("IPv6 CIDR prefix out of range in '{raw}'"));
                    }
                    let mask = if prefix == 0 {
                        0
                    } else {
                        u128::MAX << (128 - prefix)
                    };
                    TargetMatcher::CidrV6 {
                        network: u128::from(v6) & mask,
                        mask,
                    }
                }
            }
        } else if let Ok(ip) = IpAddr::from_str(target) {
            match canonical_ip(ip) {
                IpAddr::V4(v4) => TargetMatcher::CidrV4 {
                    network: u32::from(v4),
                    mask: u32::MAX,
                },
                IpAddr::V6(v6) => TargetMatcher::CidrV6 {
                    network: u128::from(v6),
                    mask: u128::MAX,
                },
            }
        } else if let Some(suffix) = target.strip_prefix("*.") {
            let suffix = normalize_host(suffix);
            if suffix.is_empty() || suffix.contains('*') {
                return Err(format!("invalid wildcard host in '{raw}'"));
            }
            TargetMatcher::WildcardDomain(suffix)
        } else {
            let host = normalize_host(target);
            if host.is_empty() || host.contains('*') {
                return Err(format!("invalid host pattern in '{raw}'"));
            }
            TargetMatcher::ExactHost(host)
        };
        Ok(Self { matcher, port })
    }

    fn matches(&self, normalized_host: &str, port: u16, ip: IpAddr) -> bool {
        if let Some(allowed_port) = self.port
            && allowed_port != port
        {
            return false;
        }
        match &self.matcher {
            TargetMatcher::AnyHost => true,
            TargetMatcher::ExactHost(expected) => normalized_host == expected,
            TargetMatcher::WildcardDomain(suffix) => {
                normalized_host.len() > suffix.len()
                    && normalized_host.ends_with(suffix.as_str())
                    && normalized_host.as_bytes()[normalized_host.len() - suffix.len() - 1] == b'.'
            }
            TargetMatcher::CidrV4 { network, mask } => match ip {
                IpAddr::V4(v4) => (u32::from(v4) & *mask) == *network,
                IpAddr::V6(_) => false,
            },
            TargetMatcher::CidrV6 { network, mask } => match ip {
                IpAddr::V6(v6) => (u128::from(v6) & *mask) == *network,
                IpAddr::V4(_) => false,
            },
        }
    }
}

fn split_target_and_port(raw: &str) -> Result<(&str, Option<u16>), String> {
    if let Some(rest) = raw.strip_prefix('[') {
        let Some((inside, suffix)) = rest.split_once(']') else {
            return Err(format!("unclosed '[' in '{raw}'"));
        };
        if suffix.is_empty() {
            return Ok((inside, None));
        }
        let Some(port_str) = suffix.strip_prefix(':') else {
            return Err(format!("invalid port suffix in '{raw}'"));
        };
        let port = port_str
            .parse::<u16>()
            .ok()
            .filter(|&p| p > 0)
            .ok_or_else(|| format!("invalid port in '{raw}'"))?;
        return Ok((inside, Some(port)));
    }
    if raw.matches(':').count() > 1 {
        return Ok((raw, None));
    }
    if let Some((host, port_str)) = raw.rsplit_once(':') {
        let port = port_str
            .parse::<u16>()
            .ok()
            .filter(|&p| p > 0)
            .ok_or_else(|| format!("invalid port in '{raw}'"))?;
        return Ok((host, Some(port)));
    }
    Ok((raw, None))
}

pub(super) fn split_endpoint(endpoint: &str) -> Result<(&str, u16), String> {
    let (host, port) = split_target_and_port(endpoint)?;
    let port = port.ok_or_else(|| format!("missing port in endpoint '{endpoint}'"))?;
    if host.is_empty() {
        return Err(format!("empty host in endpoint '{endpoint}'"));
    }
    Ok((host, port))
}

fn normalize_host(host: &str) -> String {
    host.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .trim_end_matches('.')
        .to_ascii_lowercase()
}

fn canonical_ip(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => IpAddr::V6(v6),
        },
        v4 => v4,
    }
}

fn is_non_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_non_public_v4(v4),
        IpAddr::V6(v6) => is_non_public_v6(v6),
    }
}

fn is_non_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, _, _] = ip.octets();
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (a == 100 && (64..=127).contains(&b))
        || (a == 198 && (b == 18 || b == 19))
        || a >= 240
}

fn is_non_public_v6(ip: Ipv6Addr) -> bool {
    let seg0 = ip.segments()[0];
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (seg0 & 0xfe00) == 0xfc00
        || (seg0 & 0xffc0) == 0xfe80
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hosts_wildcards_cidrs_and_ports() {
        let policy = OutboundTcpPolicy::parse_spec(
            "api.example.com:443,*.internal.test:8080,127.0.0.0/8:9000,[::1/128]:9001",
        )
        .unwrap();

        let pub_v4: SocketAddr = "93.184.216.34:443".parse().unwrap();
        assert!(policy.allows("api.example.com", 443, pub_v4));
        assert!(policy.allows("API.EXAMPLE.COM.", 443, pub_v4));
        assert!(!policy.allows("api.example.com", 80, "93.184.216.34:80".parse().unwrap()));

        let sub_v4: SocketAddr = "10.0.0.5:8080".parse().unwrap();
        assert!(policy.allows("svc.internal.test", 8080, sub_v4));
        assert!(!policy.allows("internal.test", 8080, sub_v4));

        assert!(policy.allows("127.0.0.42", 9000, "127.0.0.42:9000".parse().unwrap()));
        assert!(!policy.allows("127.0.0.42", 9001, "127.0.0.42:9001".parse().unwrap()));

        assert!(policy.allows("::1", 9001, "[::1]:9001".parse().unwrap()));
        assert!(!policy.allows("::1", 9000, "[::1]:9000".parse().unwrap()));
    }

    #[test]
    fn public_only_blocks_private_loopback_and_ipv4_mapped_ipv6() {
        let policy = OutboundTcpPolicy::parse_spec("public-only,example.com:443").unwrap();
        assert!(policy.allows("example.com", 443, "93.184.216.34:443".parse().unwrap()));
        assert!(!policy.allows("example.com", 443, "127.0.0.1:443".parse().unwrap()));
        assert!(!policy.allows("example.com", 443, "10.0.0.1:443".parse().unwrap()));
        assert!(!policy.allows("example.com", 443, "169.254.169.254:443".parse().unwrap()));
        assert!(!policy.allows(
            "example.com",
            443,
            "[::ffff:127.0.0.1]:443".parse().unwrap()
        ));
        assert!(!policy.allows("example.com", 443, "[::1]:443".parse().unwrap()));
        assert!(!policy.allows("example.com", 443, "[fc00::1]:443".parse().unwrap()));
    }

    #[test]
    fn rejects_malformed_specs() {
        for bad in [
            "",
            " , ",
            "127.0.0.1/33",
            "::1/129",
            "example.com:0",
            "[::1:80",
        ] {
            assert!(
                OutboundTcpPolicy::parse_spec(bad).is_err(),
                "expected err for {bad}"
            );
        }
    }
}
