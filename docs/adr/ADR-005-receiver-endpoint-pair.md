# ADR-005: Pinned IPv4 and IPv6 Receiver Pair (`--receiver-ipv6`)

## Status

Accepted. Implements the sender unit of the CeraLive dual-stack SRTLA endpoint
contract (IPv4, IPv6 and mixed bonds to one receiver).

## Context

Each uplink already dials the receiver address in its own family, so a hostname
that answers with both A and AAAA can carry a mixed bond. That is not enough for
the device:

- The platform hands the device one coherent endpoint set: an IPv4 literal and
  an optional IPv6 literal for the same receiver, on one port. DNS must never
  move one link of a live bond to another receiver.
- A positional IPv4 literal supplies no IPv6 destination, so an IPv6-only modem
  has nothing to dial.
- A hostname is looked up again on a reload that adds a family, on every
  reconnect (detect-only drift diagnostics) and before a whole-bond re-home. Each
  lookup can answer with a different receiver.

## Decision

1. **CLI.** `srtla_send <SRT_LISTEN_PORT> <SRTLA_HOST> <SRTLA_PORT> <BIND_IPS_FILE>
   --receiver-ipv6 <IPV6_LITERAL> [OPTIONS]`. The positional order is unchanged.
   With the flag, `SRTLA_HOST` must be an IPv4 address literal, the flag value
   must be one native IPv6 address literal (no brackets, zone or port, and not
   IPv4-mapped), and `SRTLA_PORT` must be nonzero; both addresses share it.
   A value that is not such a literal, or port 0, exits 1 with an error naming
   `--receiver-ipv6`, before the local listener is bound, the control socket or
   stats file is created, or any uplink is opened. Argument syntax errors (a
   missing value, a port outside the CLI's range) stay usage errors with exit 2,
   as for every flag. Without the flag nothing changes.
2. **Destination.** Each uplink dials the literal in its own source family. An
   IPv4-mapped source is IPv4, as before.
3. **Route health per family.** A mapped link's default-route health is read
   from its own family's table: `/proc/net/ipv6_route` for a native IPv6 source,
   where a reject (`unreachable`) default counts as no route, and
   `/proc/net/route` otherwise. This holds with or without the flag.
4. **No lookup.** The receiver is never looked up: not at startup, not when a
   reload adds a family, not by the reconnect drift check, not by `--dry-run`.
   Whole-bond re-home never runs, because there is no hostname to follow;
   `--no-rehome` changes nothing in this mode.
5. **Fixed for the process.** The pair comes from the command line only.
   `SIGHUP` reloads the uplink set and bind map, never the pair, and the TOML
   config has no receiver key.
6. **Start and outage.** An empty or unreadable uplink list starts and waits
   for `SIGHUP`, as without the flag. If the list names uplinks and none of them
   can be opened, the start exits with status 69 (sysexits `EX_UNAVAILABLE`)
   after logging each source's own error and `receiver pair: no uplink could be
   opened (N IPv4, M IPv6 configured)`. Status 69 is the sender's carrier for
   the endpoint contract's "typed family-specific reason" (row 71 contract,
   section 4, Destination): a supervisor reads the status, never the text, and
   already knows which families it listed. On 2026-12-16, the owner confirmed
   status 69 for this startup failure. The status does not depend on the log
   or this report being written: with the flag, a log line that cannot be
   written is dropped instead of reported on stderr. Every other error the
   sender returns still exits 1, argument syntax errors are still usage
   errors with exit 2 (see 1), and without the flag such a start keeps
   waiting, as before. Once running,
   registration, timeouts, reconnect pacing and the mapped-reload handoff behave
   exactly as for a positional address. A bond whose links all stay down past
   the all-links-failed window logs `Failed to re-establish any connections`
   (`Failed to establish any initial connections` before its first registration)
   on every housekeeping tick and keeps retrying the same pair; it does not exit,
   with or without the flag. A supervisor that wants a fresh pair restarts the
   process.
7. **Labels.** A link's label names the literal it dials:
   `[2001:db8::5]:5000 via 2001:db8::2`. Hostname labels are byte-identical to
   before.
8. **Capabilities.** The `--capabilities-json` document and `get_capabilities`
   gain `bind_map_schema_version: 1`, `receiver_endpoint_pair: true` and
   `receiver_endpoint_pair_version: 1`. The document's `schema_version` stays 1.
   A supervisor passes `--receiver-ipv6` only when the probe reports pair
   version 1; any other answer means no support. The keys describe the binary,
   not a live binding, a reachable receiver or delivered media. They are not
   fields of the Rust `Capabilities` struct, so callers that build or match it
   keep compiling.
9. **Unchanged.** Packet layouts, registration, the stats file, the control
   dialect and the ADR-003 bind map.

## Consequences

- The sender cannot check that both literals reach one receiver group. The
  caller guarantees it, as the endpoint contract requires.
- An IPv6-only bond still needs the IPv4 literal on the command line; the
  endpoint contract keeps IPv4 in every set for older devices.
- There is no NAT64 synthesis. An IPv4 literal on an IPv6-only network without
  CLAT has no route.
- Whether a running pair bond that stays down should exit instead of retrying
  is an open owner decision; nothing pair-specific is implemented for it.

## Tests

`tests/receiver_pair_cli.rs` (CLI boundary and dry-run). `tests/receiver_pair.rs`
on Linux loopback: one group with DATA on both families, IPv6-only DATA, a
reload that adds IPv6, a link switching from IPv4 to IPv6 under its link id
while another link keeps its socket, a start that opens no uplink, an empty
start, and a rebuilt socket without a drift lookup. `tests/capabilities_probe.rs`
(including a caller of the earlier struct), and the unit tests in
`src/net/receiver.rs`, `src/net/route.rs` and `src/sender/housekeeping.rs`.
None of these qualify a deployed receiver, carrier or decoded media.
