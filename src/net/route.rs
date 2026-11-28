//! Read-only per-interface default-route observation.
//!
//! The IPv4 device-bound path can silently blackhole traffic while send calls
//! still succeed. Route observation is kept separate from ACK liveness.
//!
//! This module only reads the source family's proc route table. The IPv6 dump
//! can include multiple tables without identifying them; a matching entry is
//! not proof of policy selection, reachability, or packet delivery.

use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr};

/// Whether a default entry was observed for the link's source and interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RouteHealth {
    /// Not observed: no interface is bound, or the host exposes no route table.
    #[default]
    Unknown,
    /// A matching default entry was observed.
    DefaultRoutePresent,
    /// The table was readable but no matching default entry was observed.
    NoDefaultRoute,
}

impl RouteHealth {
    /// The operator-facing token for this state.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::DefaultRoutePresent => "default_route_present",
            Self::NoDefaultRoute => "no_default_route",
        }
    }
}

/// What an operator must be told when the route invariant moves.
///
/// The invariant is re-read every housekeeping tick but only *printed* in the
/// periodic status log; transitions report a change without waiting for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteTransition {
    /// A matching default is no longer observed (historically an IPv4 blackhole warning).
    Blackholed,
    /// The interface just regained it.
    Restored,
    /// Nothing worth an unsolicited line: unchanged, or in or out of
    /// [`RouteHealth::Unknown`], which asserts nothing either way.
    Quiet,
}

/// Classify a change in the route invariant.
///
/// `Unknown` on either side stays [`RouteTransition::Quiet`]: an unreadable
/// route table is not evidence that a route appeared or vanished, and the first
/// observation of every link crosses out of `Unknown`.
#[must_use]
pub const fn classify_route_transition(before: RouteHealth, after: RouteHealth) -> RouteTransition {
    match (before, after) {
        (RouteHealth::DefaultRoutePresent, RouteHealth::NoDefaultRoute) => {
            RouteTransition::Blackholed
        }
        (RouteHealth::NoDefaultRoute, RouteHealth::DefaultRoutePresent) => {
            RouteTransition::Restored
        }
        _ => RouteTransition::Quiet,
    }
}

/// Path of the kernel's IPv4 route table.
const PROC_NET_ROUTE: &str = "/proc/net/route";
const PROC_NET_IPV6_ROUTE: &str = "/proc/net/ipv6_route";

/// Interface names that currently hold an IPv4 default route.
///
/// The table is whitespace-separated with a header line; a default route is the
/// row whose destination *and* genmask are both all-zero. Columns after the mask
/// are ignored, so a kernel that adds fields does not break the parse.
#[must_use]
pub fn parse_default_route_ifaces(table: &str) -> HashSet<String> {
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let iface = fields.next()?;
            let destination = fields.next()?;
            let mask = fields.nth(5)?; // gateway, flags, refcnt, use, metric, mask
            let is_default = destination.trim_start_matches('0').is_empty()
                && mask.trim_start_matches('0').is_empty();
            is_default.then(|| iface.to_string())
        })
        .collect()
}

/// Observe whether `iface` holds an IPv4 default route right now.
///
/// [`RouteHealth::Unknown`] when the route table cannot be read at all (a
/// non-Linux host, a container without `/proc`) — an unreadable table is not
/// evidence of a missing route.
#[must_use]
pub fn observe_default_route(iface: &str) -> RouteHealth {
    observe_default_route_for_source(iface, Ipv4Addr::UNSPECIFIED.into())
}

/// Observe a matching default entry for `iface` in the effective source family.
/// A mapped IPv4 source uses the IPv4 table. An unreadable table is `Unknown`.
#[must_use]
pub fn observe_default_route_for_source(iface: &str, source: IpAddr) -> RouteHealth {
    observe_default_route_for_source_with(iface, source, |path| std::fs::read_to_string(path))
}

fn observe_default_route_for_source_with(
    iface: &str,
    source: IpAddr,
    read: impl FnOnce(&str) -> std::io::Result<String>,
) -> RouteHealth {
    let source = source.to_canonical();
    let path = match source {
        IpAddr::V4(_) => PROC_NET_ROUTE,
        IpAddr::V6(_) => PROC_NET_IPV6_ROUTE,
    };
    let Ok(table) = read(path) else {
        return RouteHealth::Unknown;
    };
    let present = match source {
        IpAddr::V4(_) => parse_default_route_ifaces(&table).contains(iface),
        IpAddr::V6(source) => table
            .lines()
            .any(|line| ipv6_default_matches(line, iface, source.to_bits())),
    };
    if present {
        RouteHealth::DefaultRoutePresent
    } else {
        RouteHealth::NoDefaultRoute
    }
}

fn ipv6_default_matches(line: &str, iface: &str, source: u128) -> bool {
    // Linux net/ipv6/ip6_fib.c: ipv6_route_native_seq_show.
    const ZERO: &str = "00000000000000000000000000000000";
    // Linux UAPI linux/route.h.
    const RTF_UP: u32 = 0x0001;
    const RTF_REJECT: u32 = 0x0200;

    let mut fields = line.split_ascii_whitespace();
    let [
        Some(ZERO),
        Some("00"),
        Some(prefix),
        Some(length),
        Some(gateway),
        Some(metric),
        Some(refcnt),
        Some(uses),
        Some(flags),
        Some(device),
    ] = std::array::from_fn(|_| fields.next())
    else {
        return false;
    };
    let is_hex = |field: &str, width| {
        field.len() == width && field.bytes().all(|byte| byte.is_ascii_hexdigit())
    };
    if device != iface
        || fields.next().is_some()
        || !is_hex(prefix, 32)
        || !is_hex(length, 2)
        || !is_hex(gateway, 32)
        || ![metric, refcnt, uses, flags]
            .into_iter()
            .all(|field| is_hex(field, 8))
    {
        return false;
    }
    let (Ok(flags), Ok(prefix), Ok(length)) = (
        u32::from_str_radix(flags, 16),
        u128::from_str_radix(prefix, 16),
        u32::from_str_radix(length, 16),
    ) else {
        return false;
    };
    flags & (RTF_UP | RTF_REJECT) == RTF_UP
        && match length {
            0 => prefix == 0,
            1..=128 => source & (u128::MAX << (128 - length)) == prefix,
            _ => false,
        }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A real two-interface table: `eth0` carries the default route, `wwan0`
    /// only has its on-link subnet.
    const TABLE: &str = r"Iface	Destination	Gateway 	Flags	RefCnt	Use	Metric	Mask		MTU	Window	IRTT
eth0	00000000	0102A8C0	0003	0	0	100	00000000	0	0	0
eth0	0002A8C0	00000000	0001	0	0	100	00FFFFFF	0	0	0
wwan0	0008A8C0	00000000	0001	0	0	700	00FFFFFF	0	0	0
";

    const IPV6_DEFAULT: &str =
        "00000000000000000000000000000000 00 00000000000000000000000000000000 00 \
         fe800000000000000000000000000001 00000064 00000001 00000000 00000003    wwan0";

    #[test]
    fn default_observation_uses_the_effective_source_family() {
        use RouteHealth::{DefaultRoutePresent as Present, NoDefaultRoute as Missing};

        for (source, eth0, wwan0) in [
            ("192.0.2.1", Present, Missing),
            ("::ffff:192.0.2.1", Present, Missing),
            ("2001:db8::1", Missing, Present),
        ] {
            for (iface, expected) in [("eth0", eth0), ("wwan0", wwan0)] {
                let state =
                    observe_default_route_for_source_with(iface, source.parse().unwrap(), |path| {
                        Ok(match path {
                            "/proc/net/route" => TABLE,
                            "/proc/net/ipv6_route" => IPV6_DEFAULT,
                            _ => panic!("unexpected route table: {path}"),
                        }
                        .to_owned())
                    });
                assert_eq!(state, expected, "{source} on {iface}");
            }
        }
    }

    #[test]
    fn ipv6_default_observation_excludes_unusable_rows() {
        use RouteHealth::{DefaultRoutePresent as Present, NoDefaultRoute as Missing};

        let source = "2001:db8:1:2:8000::42".parse().unwrap();
        let row = |src, len, gateway, flags| {
            format!(
                "00000000000000000000000000000000 00 {src} {len} {gateway} 00000064 00000001 \
                 00000000 {flags} wwan0"
            )
        };
        let zero = "00000000000000000000000000000000";
        let matching = row("20010db8000100028000000000000000", "41", zero, "00200001");
        for (case, table, expected) in [
            ("matching /65, on-link", matching, Present),
            (
                "kernel reject sentinel",
                row(zero, "00", zero, "00200200"),
                Missing,
            ),
            (
                "reject even with UP",
                row(zero, "00", zero, "00200201"),
                Missing,
            ),
            ("not UP", row(zero, "00", zero, "00000002"), Missing),
            (
                "other source /65",
                row("20010db8000100020000000000000000", "41", zero, "00000001"),
                Missing,
            ),
            (
                "matching /128",
                row("20010db8000100028000000000000042", "80", zero, "00000001"),
                Present,
            ),
            (
                "invalid source length",
                row(zero, "81", zero, "00000001"),
                Missing,
            ),
            (
                "malformed source",
                row("not-an-address", "00", zero, "00000001"),
                Missing,
            ),
            (
                "malformed gateway",
                row(zero, "00", "not-a-gateway", "00000003"),
                Missing,
            ),
            (
                "malformed flags",
                row(zero, "00", zero, "0000000z"),
                Missing,
            ),
            (
                "invalid metric",
                IPV6_DEFAULT.replace("00000064", "0000006z"),
                Missing,
            ),
            (
                "wrong interface",
                IPV6_DEFAULT.replace("wwan0", "eth0"),
                Missing,
            ),
            (
                "host-only destination",
                IPV6_DEFAULT.replacen(" 00 ", " 80 ", 1),
                Missing,
            ),
            (
                "nonzero default destination",
                IPV6_DEFAULT.replacen(zero, "00000000000000000000000000000001", 1),
                Missing,
            ),
            (
                "truncated row",
                IPV6_DEFAULT.trim_end_matches("wwan0").to_owned(),
                Missing,
            ),
            ("extra field", format!("{IPV6_DEFAULT} extra"), Missing),
        ] {
            let state = observe_default_route_for_source_with("wwan0", source, |_| Ok(table));
            assert_eq!(state, expected, "{case}");
        }
    }

    #[test]
    fn an_unreadable_selected_table_is_unknown_even_if_the_other_family_has_a_default() {
        for (source, iface, missing, other_table) in [
            ("2001:db8::1", "eth0", "/proc/net/ipv6_route", TABLE),
            ("::ffff:192.0.2.1", "wwan0", "/proc/net/route", IPV6_DEFAULT),
        ] {
            for kind in [
                std::io::ErrorKind::NotFound,
                std::io::ErrorKind::PermissionDenied,
            ] {
                let state =
                    observe_default_route_for_source_with(iface, source.parse().unwrap(), |path| {
                        if path == missing {
                            Err(kind.into())
                        } else {
                            Ok(other_table.to_owned())
                        }
                    });
                assert_eq!(state, RouteHealth::Unknown, "{source}: {kind:?}");
            }
        }
    }

    #[test]
    fn an_interface_with_a_default_route_is_reported_as_healthy() {
        // Given: a route table in which eth0 holds the 0.0.0.0/0 entry.
        // When: the default-route set is parsed.
        let defaults = parse_default_route_ifaces(TABLE);

        // Then: only that interface is named.
        assert!(defaults.contains("eth0"));
        assert_eq!(defaults.len(), 1);
    }

    #[test]
    fn an_interface_with_only_an_on_link_subnet_has_no_default_route() {
        // Given: wwan0 appears in the table but only with a /24.
        // When/Then: it is absent from the default-route set — this is the
        // silent-blackhole case the check exists to name.
        assert!(!parse_default_route_ifaces(TABLE).contains("wwan0"));
    }

    #[test]
    fn a_header_only_table_names_no_interface() {
        // Given: a route table with no routes at all (header line only).
        let header = TABLE.lines().next().unwrap();

        // When/Then: nothing is claimed to have a default route.
        assert!(parse_default_route_ifaces(header).is_empty());
    }

    #[test]
    fn a_truncated_row_is_skipped_rather_than_misread() {
        // Given: a row that ends before the mask column.
        let table = format!(
            "{}\nwwan1\t00000000\t00000000\n",
            TABLE.lines().next().unwrap()
        );

        // When/Then: the short row cannot be proven to be a default route, so
        // it is not reported as one.
        assert!(parse_default_route_ifaces(&table).is_empty());
    }

    #[test]
    fn losing_and_regaining_a_default_route_are_both_announced() {
        // Given: a link whose route invariant moves in each direction.
        // When/Then: both crossings are worth an unsolicited line, because the
        // periodic status log is up to one interval away.
        assert_eq!(
            classify_route_transition(
                RouteHealth::DefaultRoutePresent,
                RouteHealth::NoDefaultRoute
            ),
            RouteTransition::Blackholed
        );
        assert_eq!(
            classify_route_transition(
                RouteHealth::NoDefaultRoute,
                RouteHealth::DefaultRoutePresent
            ),
            RouteTransition::Restored
        );
    }

    #[test]
    fn an_unchanged_invariant_is_never_announced() {
        // Given: the tick that re-reads the same answer it read a second ago.
        // When/Then: silence — otherwise every link would log once per second.
        for health in [
            RouteHealth::Unknown,
            RouteHealth::DefaultRoutePresent,
            RouteHealth::NoDefaultRoute,
        ] {
            assert_eq!(
                classify_route_transition(health, health),
                RouteTransition::Quiet
            );
        }
    }

    #[test]
    fn crossing_into_or_out_of_unknown_claims_nothing() {
        // Given: an unreadable route table on one side of the comparison — the
        // first observation of a link, or a table that stopped being readable.
        // When/Then: neither direction may be reported as a route change; an
        // absent observation is not evidence of an absent route.
        for known in [
            RouteHealth::DefaultRoutePresent,
            RouteHealth::NoDefaultRoute,
        ] {
            assert_eq!(
                classify_route_transition(RouteHealth::Unknown, known),
                RouteTransition::Quiet
            );
            assert_eq!(
                classify_route_transition(known, RouteHealth::Unknown),
                RouteTransition::Quiet
            );
        }
    }

    #[test]
    fn an_unreadable_route_table_reports_unknown_not_missing() {
        // Given: a host whose route table cannot be read (non-Linux, or no
        // /proc). Then: the observation must not claim the route is absent.
        if std::fs::read_to_string(PROC_NET_ROUTE).is_err() {
            assert_eq!(observe_default_route("eth0"), RouteHealth::Unknown);
        }
    }
}
