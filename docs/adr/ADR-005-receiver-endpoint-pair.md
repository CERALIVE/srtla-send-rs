# ADR-005: Pinned receiver endpoint pairs

## Status

Accepted decision, partially implemented in this source slice. The capability
describes literal destination selection, not deployment or readiness.

## Input and destination selection

Keep `srtla_send <SRT_LISTEN_PORT> <SRTLA_HOST> <SRTLA_PORT> <BIND_IPS_FILE> [OPTIONS]`.
When `--receiver-ipv6 <literal>` is present, the positional host must be a literal
IPv4 address. The option value must be an unbracketed native IPv6 literal with
no zone or port; IPv4-mapped IPv6 is rejected. Both addresses share the positional
receiver port (`1..=65535`). A zero receiver port fails with
`receiver_pair_requires_nonzero_port`. Invalid pairs fail before opening sockets
or reading the bind map. The local listener and legacy receiver port policies
are unchanged.

The pair cannot change during the process. Initial links and links added or
replaced by reload select the matching literal by source family. Reconnect
rebuilds against the existing socket destination. No pair path uses destination
DNS, including reconnect diagnostics and whole-bond re-home. IPv4-mapped
sources are excluded only in pair mode. The device or platform is responsible
for providing both addresses for the same receiver; the sender cannot establish
this from syntax. Without the option, existing DNS, re-home, mapped-IPv4 and
partial startup/reload behavior are unchanged.

Pair dry-run does not bind sockets. With a map, it validates the complete ADR-003
input before excluding any rows, and derives both output lists from the same
validated generation in file order, preserving eligible duplicate sources.
An input with no eligible source returns
`receiver_pair_no_usable_ipv4_or_ipv6_links`. At live startup an empty source
list can still await reload, but a nonempty set that installs no sockets returns
the same typed error. A reload containing only ineligible sources does not
replace the installed sockets.

Mapped reloads and pinned-pair reloads stage each distinct eligible addition or
replacement before retiring any old socket. A failed required bind keeps the
installed pool, its socket generations and its report. A moved `link_id` keeps
its logical connection identity and cumulative bytes, but not packet, timing
or congestion state tied to the old path. Startup reports only installed rows.
Reloads without either option keep legacy partial-apply behavior.

## Capability document

The existing schema version 1 probe (`--capabilities-json`) and JSON-RPC
`get_capabilities` retain all existing keys; RPC still adds only `methods`.
This decision adds `bind_map_schema_version: 1`, `receiver_endpoint_pair: true`
and `receiver_endpoint_pair_version: 1` inside `capabilities`. Pair support by
itself does not claim interface pinning: a caller that requires a mapped pair
must also check `bind_map: true` and the map version. Nonzero exit, timeout,
malformed output, and missing or unsupported capability mean no pair support.
Do not infer support from the binary version or retry with different arguments
after a failed stream spawn.

## Default-route observation

For mapped links, the sender reads the effective source family's default
entries at socket installation, rebuild, and housekeeping. IPv4 and
IPv4-mapped sources use `/proc/net/route`; native IPv6 uses
`/proc/net/ipv6_route` and needs an up, non-reject `::/0` entry on the interface,
with no source restriction or a matching source prefix. The status is
`unknown` when there is no named interface or the selected table is unreadable.
This read-only status does not identify the policy-selected route or prove
reachability, registration, or packet delivery.

## Pair registration

The existing registration manager owns probe selection and the
REG1/REG2/REG3 protocol. Pair mode admits only the first matching reply
published for a successful nonblocking request on the current socket.
An RTT probe, a REG1 awaiting the full receiver-issued group, and a group
REG2 awaiting acceptance are separate phases. Replies are published from
the completed read batch, outside the ordinary data queue. The sender
retires invalid sockets and settles those replies in publication order
before retries or timeout; a REG2 answer keeps its socket for that one
group broadcast. The sockets still accept alternate receiver reply addresses.

The first nonempty installed pool gets the existing five-second startup
grace plus the ten-second whole-bond budget. A current REG3 and fresh
matching keepalive echoes on registered sockets renew receiver liveness;
local writes, retries and ordinary queued packets do not. Wake and housekeeping
apply the same live, clamped receive timeout reported by `get_status`, including
for initial REG1 eligibility and per-link reconnect decisions without encoder
traffic. Ordinary receive bookkeeping can affect those initial per-link decisions
after startup grace; it does not create pair liveness proof. A runtime change
moves the silence deadline relative to the last accepted receipt, not to the
time the setting changed. A known loss
of the entire binding can start recovery sooner. After the receive timeout
and ten-second whole-bond loss budget, the pair exits through normal shutdown
with the typed no-usable-links error. Empty startup has no deadline.

The transactional reload checks order and current bindings before installing
any staged pool, following [ADR-003 §6.2](ADR-003-bind-map-contract.md#62-reload--a-valid-map-was-applied-and-the-new-read-is-degraded).
It then settles timely receiver proof and checks the current deadline again,
even if housekeeping began before expiry. At the original exclusive all-down
deadline, an expired bond may admit a reload resolved before that deadline.
The transaction must
install a usable socket key not in the previous pool. A new logical ID, a
weight or order change, or a fresh socket at the same key cannot buy time.
Diagnostics alone cannot cross the deadline. There is no wait for a future
read or a DNS lookup.

Admission opens one five-second registration window at commit. The sender
retires the silent REG1 owner and pre-window receipts. A new socket joins
with the full existing group or bootstraps if no group exists. Ordinary
reloads leave surviving grants intact. Only timely proof on a current
socket restores the normal liveness budget and makes another handoff
possible. The handoff deadline is exclusive; a second reload cannot
extend it.

## Binding observation

The `get_stats` binding observation is defined by [ADR-004](ADR-004-control-dialect.md).
Once a pair socket's binding is known invalid, the same ifindex appearing
again does not restore that socket's proof. A successful new bind can issue
new proof. The pair capability attests neither a live binding nor route status.

This slice is not shippable. Local REG3 exchange does not establish decoded
media, device/probe, release, or carrier/NAT64 qualification.
