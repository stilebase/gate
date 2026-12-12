//! The visitor's address (spec/SPEC.md section 4; conformance `client_ips`, `header_addresses`).

use std::net::IpAddr;

use crate::protocol::js_trim;

/// The longest an address can be written (ffff:ffff:ffff:ffff:ffff:ffff:255.255.255.255): longer text is never parsed.
const MAX_ADDRESS: usize = 45;

/// The address as Stilebase expects it: trimmed, IPv4-mapped IPv6 (`::ffff:1.2.3.4`) as plain IPv4; None when empty.
pub fn normalize_ip(ip: Option<&str>) -> Option<String> {
    let trimmed = js_trim(ip.unwrap_or(""));
    if trimmed.is_empty() {
        return None;
    }
    let mapped = trimmed.len() > 7
        && trimmed
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("::ffff:"));
    if mapped {
        let tail = &trimmed[7..];
        let parts: Vec<&str> = tail.split('.').collect();
        if parts.len() == 4
            && parts
                .iter()
                .all(|p| (1..=3).contains(&p.len()) && p.bytes().all(|b| b.is_ascii_digit()))
        {
            return Some(tail.to_string());
        }
    }
    Some(trimmed.to_string())
}

/// An address (IPv4-mapped IPv6 as IPv4), or None when it isn't one.
pub fn parse_ip(text: Option<&str>) -> Option<IpAddr> {
    let ip = normalize_ip(text)?;
    if ip.len() > MAX_ADDRESS || ip.contains('%') {
        return None;
    }
    ip.parse().ok()
}

/// An address or a range of them, for trusted proxies.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Network {
    base: IpAddr,
    bits: u8,
}

impl Network {
    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.base, ip) {
            (IpAddr::V4(base), IpAddr::V4(ip)) => {
                let shift = 32 - u32::from(self.bits);
                shift == 32 || (u32::from(base) >> shift) == (u32::from(ip) >> shift)
            }
            (IpAddr::V6(base), IpAddr::V6(ip)) => {
                let shift = 128 - u32::from(self.bits);
                shift == 128 || (u128::from(base) >> shift) == (u128::from(ip) >> shift)
            }
            _ => false,
        }
    }
}

fn parse_network(entry: &str) -> Option<Network> {
    let mut parts = entry.split('/');
    let address = parts.next()?;
    let length = parts.next();
    if parts.next().is_some() {
        return None;
    }
    let ip = parse_ip(Some(address))?;
    if let Some(length) = length {
        let digits =
            length.len() <= 3 && !length.is_empty() && length.bytes().all(|b| b.is_ascii_digit());
        if !digits || (length.len() > 1 && length.starts_with('0')) {
            return None;
        }
    }
    let width: i64 = if ip.is_ipv4() { 32 } else { 128 };
    // an IPv4-mapped range (::ffff:10.0.0.0/104) is the IPv4 range under it (10.0.0.0/8)
    let mapped = ip.is_ipv4() && address.contains(':');
    let bits = match length {
        None => width,
        Some(l) => l.parse::<i64>().ok()? - if mapped { 96 } else { 0 },
    };
    if !(0..=width).contains(&bits) {
        return None;
    }
    // Too wide would trust what the visitor writes: IPv4 /8 at most; IPv6 /32, or /8 inside its private fc00::/7.
    let private = match ip {
        IpAddr::V6(v6) => bits >= 7 && (u128::from(v6) >> 121) == 0x7e,
        IpAddr::V4(_) => false,
    };
    let floor = if ip.is_ipv4() || private { 8 } else { 32 };
    if bits < floor {
        return None;
    }
    Some(Network {
        base: ip,
        bits: bits as u8,
    })
}

/// Trusted proxies from one string (entries separated by commas or spaces) or a list; entries that aren't an address
/// or a range, or are too wide, are left out and returned in `ignored`.
pub fn parse_networks<S: AsRef<str>>(entries: &[S], ignored: &mut Vec<String>) -> Vec<Network> {
    let mut networks = vec![];
    for entry in entries.iter().flat_map(|e| {
        e.as_ref()
            .split(|c: char| c == ',' || c.is_whitespace())
            .map(str::to_string)
            .collect::<Vec<_>>()
    }) {
        if entry.is_empty() {
            continue;
        }
        match parse_network(&entry) {
            Some(network) => networks.push(network),
            None => ignored.push(entry),
        }
    }
    networks
}

fn trusted(entry: &str, networks: &[Network]) -> bool {
    parse_ip(Some(entry)).is_some_and(|ip| networks.iter().any(|n| n.contains(ip)))
}

/// CloudFront-Viewer-Address: ip:port (IPv6 too, without brackets; [ip]:port accepted), the port dropped.
fn without_port(value: &str) -> Option<&str> {
    let v = js_trim(value);
    if let Some(rest) = v.strip_prefix('[') {
        let (inside, after) = rest.split_once(']')?;
        let port_ok = after.is_empty()
            || after
                .strip_prefix(':')
                .is_some_and(|p| !p.is_empty() && p.bytes().all(|b| b.is_ascii_digit()));
        return (!inside.is_empty() && port_ok).then_some(inside);
    }
    let (address, port) = v.rsplit_once(':')?;
    (!address.is_empty() && !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit()))
        .then_some(address)
}

fn address(text: Option<&str>) -> Option<String> {
    parse_ip(text).and(normalize_ip(text))
}

/// The visitor's address from a header the owner's proxy or CDN sets (its lines joined with ", ", in order):
/// CloudFront-Viewer-Address without its port; from a list (X-Forwarded-For), walking from the right, the first entry
/// not among the trusted proxies, the leftmost when every one is. Not an address: None.
pub fn header_address(
    value: Option<&str>,
    name: &str,
    trusted_proxies: &[Network],
) -> Option<String> {
    let value = value?;
    if js_trim(name).eq_ignore_ascii_case("cloudfront-viewer-address") {
        return if value.contains(',') {
            None
        } else {
            address(without_port(value))
        };
    }
    let entries: Vec<&str> = value.split(',').map(js_trim).collect();
    let mut i = entries.len() - 1;
    while i > 0 && trusted(entries[i], trusted_proxies) {
        i -= 1;
    }
    address(Some(entries[i]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::conformance::vectors;
    use serde_json::Value;

    #[test]
    fn text_that_isnt_ascii_is_never_an_address() {
        assert_eq!(parse_ip(Some("123456é")), None);
        assert_eq!(
            normalize_ip(Some("::ffffé1.2.3.4")).as_deref(),
            Some("::ffffé1.2.3.4")
        );
        assert_eq!(
            header_address(Some("123456é, 10.0.0.1"), "x-forwarded-for", &[]),
            Some("10.0.0.1".into())
        );
    }

    #[test]
    fn client_ips() {
        for case in vectors()["client_ips"]["cases"].as_array().unwrap() {
            assert_eq!(
                normalize_ip(case["ip"].as_str()).as_deref(),
                case["normalized"].as_str(),
                "{}",
                case["ip"]
            );
        }
    }

    #[test]
    fn header_addresses() {
        for case in vectors()["header_addresses"]["cases"].as_array().unwrap() {
            let lines: Vec<&str> = case["lines"]
                .as_array()
                .unwrap()
                .iter()
                .map(|l| l.as_str().unwrap())
                .collect();
            let value = (!lines.is_empty()).then(|| lines.join(", "));
            let entries: Vec<String> = match &case["trusted_proxies"] {
                Value::String(s) => vec![s.clone()],
                Value::Array(items) => items
                    .iter()
                    .map(|i| i.as_str().unwrap().to_string())
                    .collect(),
                _ => vec![],
            };
            let networks = parse_networks(&entries, &mut vec![]);
            let got = header_address(
                value.as_deref(),
                case["header"].as_str().unwrap(),
                &networks,
            );
            assert_eq!(got.as_deref(), case["address"].as_str(), "{}", case["why"]);
        }
    }
}
