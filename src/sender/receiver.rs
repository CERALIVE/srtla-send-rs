use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::num::NonZeroU16;

/// The receiver is selected once, before starting the sender.
#[derive(Debug, Clone, Copy)]
pub enum ReceiverEndpoint<'a> {
    Legacy { host: &'a str, port: u16 },
    Pair(ReceiverPair<'a>),
}

/// A validated literal pair at one shared port.
#[derive(Debug, Clone, Copy)]
pub struct ReceiverPair<'a> {
    host: &'a str,
    ipv4: Ipv4Addr,
    ipv6: Ipv6Addr,
    port: NonZeroU16,
}

#[derive(Debug, PartialEq, Eq)]
pub enum ReceiverEndpointError {
    Ipv4LiteralRequired,
    NativeIpv6LiteralRequired,
    NonzeroPortRequired,
    NativeIpv6SourceRequired,
    NoUsableLinks,
}

impl std::fmt::Display for ReceiverEndpointError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Ipv4LiteralRequired => "receiver_pair_requires_ipv4_literal",
            Self::NativeIpv6LiteralRequired => "receiver_pair_requires_native_ipv6_literal",
            Self::NonzeroPortRequired => "receiver_pair_requires_nonzero_port",
            Self::NativeIpv6SourceRequired => "receiver_pair_requires_native_ipv6_source",
            Self::NoUsableLinks => "receiver_pair_no_usable_ipv4_or_ipv6_links",
        })
    }
}

impl std::error::Error for ReceiverEndpointError {}

impl<'a> ReceiverEndpoint<'a> {
    /// A missing flag leaves the positional host opaque to the legacy resolver.
    pub fn parse(
        host: &'a str,
        port: u16,
        alternate: Option<&str>,
    ) -> Result<Self, ReceiverEndpointError> {
        let Some(alternate) = alternate else {
            return Ok(Self::Legacy { host, port });
        };
        let ipv4 = host
            .parse()
            .map_err(|_| ReceiverEndpointError::Ipv4LiteralRequired)?;
        let ipv6 = alternate
            .parse::<Ipv6Addr>()
            .map_err(|_| ReceiverEndpointError::NativeIpv6LiteralRequired)?;
        if ipv6.to_ipv4_mapped().is_some() {
            return Err(ReceiverEndpointError::NativeIpv6LiteralRequired);
        }
        let port = NonZeroU16::new(port).ok_or(ReceiverEndpointError::NonzeroPortRequired)?;
        Ok(Self::Pair(ReceiverPair {
            host,
            ipv4,
            ipv6,
            port,
        }))
    }

    pub(super) fn host_port(self) -> (&'a str, u16) {
        match self {
            Self::Legacy { host, port } => (host, port),
            Self::Pair(pair) => (pair.host, pair.port.get()),
        }
    }

    pub(super) fn legacy_host(self) -> Option<&'a str> {
        match self {
            Self::Legacy { host, .. } => Some(host),
            Self::Pair(_) => None,
        }
    }
}

impl ReceiverPair<'_> {
    #[must_use]
    pub fn addresses(self) -> [SocketAddr; 2] {
        [
            SocketAddr::new(self.ipv4.into(), self.port.get()),
            SocketAddr::new(self.ipv6.into(), self.port.get()),
        ]
    }

    #[must_use]
    pub fn accepts_source(self, source: IpAddr) -> bool {
        self.destination(source).is_ok()
    }

    pub(super) fn destination(self, source: IpAddr) -> Result<SocketAddr, ReceiverEndpointError> {
        let ip = match source {
            IpAddr::V4(_) => IpAddr::V4(self.ipv4),
            IpAddr::V6(ip) if ip.to_ipv4_mapped().is_none() => IpAddr::V6(self.ipv6),
            IpAddr::V6(_) => return Err(ReceiverEndpointError::NativeIpv6SourceRequired),
        };
        Ok(SocketAddr::new(ip, self.port.get()))
    }
}
