//! Where the server listens, and the URL its own MCP children use to reach it.
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

/// The address to bind. Default is loopback; a wildcard address needs
/// `allow_any` so a typo cannot put the server on every interface.
pub fn resolve_host(host: Option<&str>, allow_any: bool) -> Result<IpAddr, String> {
    let Some(host) = host.map(str::trim).filter(|h| !h.is_empty()) else {
        return Ok(IpAddr::V4(Ipv4Addr::LOCALHOST));
    };
    let ip: IpAddr = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse()
        .map_err(|_| format!("--host needs an IP address, got {host:?}"))?;
    if ip.is_unspecified() && !allow_any {
        return Err(format!("--host {host} listens on every interface; add --allow-any-host to confirm"));
    }
    Ok(ip)
}

/// A URL for a child process on this machine. A wildcard bind is reached
/// through loopback; a specific address is reached at that address.
pub fn child_url(addr: SocketAddr) -> String {
    let ip = match addr.ip() {
        IpAddr::V4(a) if a.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(a) if a.is_unspecified() => IpAddr::V6(std::net::Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    format!("http://{}", SocketAddr::new(ip, addr.port()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_is_loopback() {
        assert_eq!(resolve_host(None, false).unwrap().to_string(), "127.0.0.1");
        assert_eq!(resolve_host(Some(" "), false).unwrap().to_string(), "127.0.0.1");
    }

    #[test]
    fn specific_addresses_are_accepted() {
        assert_eq!(resolve_host(Some("192.0.2.5"), false).unwrap().to_string(), "192.0.2.5");
        assert_eq!(resolve_host(Some("[::1]"), false).unwrap().to_string(), "::1");
        assert_eq!(resolve_host(Some("fd7a::1"), false).unwrap().to_string(), "fd7a::1");
    }

    #[test]
    fn wildcards_need_the_flag() {
        assert!(resolve_host(Some("0.0.0.0"), false).is_err());
        assert!(resolve_host(Some("::"), false).is_err());
        assert!(resolve_host(Some("[::]"), false).is_err());
        assert_eq!(resolve_host(Some("0.0.0.0"), true).unwrap().to_string(), "0.0.0.0");
        assert_eq!(resolve_host(Some("::"), true).unwrap().to_string(), "::");
    }

    #[test]
    fn names_are_refused() {
        assert!(resolve_host(Some("localhost"), false).is_err());
        assert!(resolve_host(Some("example.com"), true).is_err());
    }

    #[test]
    fn children_reach_the_server() {
        assert_eq!(child_url("127.0.0.1:47100".parse().unwrap()), "http://127.0.0.1:47100");
        assert_eq!(child_url("0.0.0.0:47100".parse().unwrap()), "http://127.0.0.1:47100");
        assert_eq!(child_url("[::]:47100".parse().unwrap()), "http://[::1]:47100");
        assert_eq!(child_url("192.0.2.5:47100".parse().unwrap()), "http://192.0.2.5:47100");
        assert_eq!(child_url("[fd7a::1]:47100".parse().unwrap()), "http://[fd7a::1]:47100");
    }
}
