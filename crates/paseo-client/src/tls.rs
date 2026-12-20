//! `wss://host[:port][/path][?pin=sha256-…]` endpoints: the daemon over TLS,
//! known by the pin of its own certificate or, without one, by a certificate
//! from a web authority (a proxy in front of it). See [`burrow_tls`].

use burrow_tls::Pin;

/// The port of a `wss://` address that names none, as anywhere on the web.
const DEFAULT_PORT: u16 = 443;

/// Where a `wss://` endpoint leads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub host: String,
    pub port: u16,
    pub pin: Option<Pin>,
    /// The URL the WebSocket handshake asks for, without the pin.
    url: String,
}

impl Target {
    /// The target of a `wss://` endpoint, or why it is not a valid one.
    /// `None` for an endpoint that is not `wss://`, unless it has a pin: whoever
    /// wrote one expects TLS, so it must not be dialled in plain text.
    ///
    /// A query it does not know is an error and not ignored: a misspelled
    /// `pin` must not leave the daemon unpinned.
    pub fn parse(endpoint: &str) -> Option<Result<Self, String>> {
        let endpoint = endpoint.trim();
        let secure = (endpoint.get(..6)).is_some_and(|s| s.eq_ignore_ascii_case("wss://"));
        if secure {
            return Some(Self::parse_rest(&endpoint[6..]));
        }
        let (_, query) = endpoint.split_once('?')?;
        (query.to_ascii_lowercase().contains("pin="))
            .then(|| Err("an address with a pin starts with wss://".into()))
    }

    fn parse_rest(rest: &str) -> Result<Self, String> {
        let (address, query) = match rest.split_once('?') {
            Some((address, query)) => (address, Some(query)),
            None => (rest, None),
        };
        let mut pin = None;
        for pair in query.into_iter().flat_map(|query| query.split('&')) {
            match pair.split_once('=') {
                Some(("pin", value)) if pin.is_none() => pin = Some(value.parse::<Pin>()?),
                _ => return Err("a wss:// address takes one ?pin=sha256-… and nothing else".into()),
            }
        }
        let (authority, path) = match address.split_once('/') {
            Some((authority, path)) => (authority, path.trim_end_matches('/')),
            None => (address, ""),
        };
        let wrong = || "a wss:// address is wss://host[:port][?pin=sha256-…]".to_string();
        let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
            let (host, port) = v6.split_once(']').ok_or_else(wrong)?;
            host.parse::<std::net::Ipv6Addr>().map_err(|_| wrong())?;
            (host, port)
        } else {
            let port = authority.find(':').unwrap_or(authority.len());
            authority.split_at(port)
        };
        if host.is_empty() || host.contains(['@', '[', ']']) || address.contains('#') {
            return Err(wrong());
        }
        let port = match port.strip_prefix(':') {
            Some(port) => port.parse().ok().filter(|port| *port != 0),
            None => port.is_empty().then_some(DEFAULT_PORT),
        };
        let port = port.ok_or("a wss:// address has a wrong port")?;
        let path = match path {
            "" | "ws" => "ws".to_string(),
            path if path.ends_with("/ws") => path.to_string(),
            path => format!("{path}/ws"),
        };
        Ok(Self {
            host: host.to_string(),
            port,
            pin,
            url: format!("wss://{authority}/{path}"),
        })
    }

    pub fn url(&self) -> &str {
        &self.url
    }

    /// TLS to the target. The caller bounds it with what it does next.
    pub async fn open(&self) -> std::io::Result<burrow_tls::Conn> {
        let stream = crate::connection::dial(&self.host, self.port).await?;
        let _ = stream.set_nodelay(true);
        burrow_tls::connect(&self.host, self.pin, stream).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(endpoint: &str) -> Result<Target, String> {
        Target::parse(endpoint).expect("a wss:// endpoint")
    }

    #[test]
    fn an_address_gives_where_to_dial_and_what_to_ask_for() {
        let pin = format!("sha256-{}", "ab".repeat(32));
        let pinned = target(&format!("wss://box.example:6797?pin={pin}")).unwrap();
        assert_eq!((pinned.host.as_str(), pinned.port), ("box.example", 6797));
        assert_eq!(pinned.pin.unwrap().to_string(), pin);
        assert_eq!(pinned.url(), "wss://box.example:6797/ws");

        let proxied = target(" WSS://box.example/burrow/ ").unwrap();
        assert_eq!((proxied.port, proxied.pin), (443, None));
        assert_eq!(proxied.url(), "wss://box.example/burrow/ws");

        let v6 = target("wss://[2001:db8::1]:6797/ws").unwrap();
        assert_eq!((v6.host.as_str(), v6.port), ("2001:db8::1", 6797));
        assert_eq!(v6.url(), "wss://[2001:db8::1]:6797/ws");
        assert!(Target::parse("ws://box").is_none());
        assert!(Target::parse("box:6797").is_none());
    }

    #[test]
    fn a_pin_on_an_address_without_tls_is_refused() {
        let pin = format!("pin=sha256-{}", "ab".repeat(32));
        for plain in [
            "box:6797",
            "ws://box:6797/ws",
            "tcp://box:6797",
            "ssh://box",
        ] {
            assert!(target(&format!("{plain}?{pin}")).is_err(), "{plain}");
            assert!(target(&format!("{plain}?a=b&{}", pin.to_uppercase())).is_err());
        }
    }

    #[test]
    fn a_wrong_address_is_refused_and_never_quietly_unpinned() {
        for wrong in [
            "wss://",
            "wss://box:0",
            "wss://box:port",
            "wss://box:",
            "wss://2001:db8::1",
            "wss://[::1",
            "wss://::1]",
            "wss://[box]:6797",
            "wss://[::1]6797",
            "wss://me:secret@box",
            "wss://box#pin",
            "wss://box?pin=",
            "wss://box?pin=sha256-12",
            "wss://box?Pin=sha256-12",
            "wss://box?password=x",
            "wss://box?",
        ] {
            assert!(target(wrong).is_err(), "{wrong}");
        }
        let pin = format!("sha256-{}", "ab".repeat(32));
        assert!(target(&format!("wss://box?pin={pin}&pin={pin}")).is_err());
    }
}
