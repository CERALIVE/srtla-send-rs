#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

TIMEOUT_SECONDS="${NETNS_TEST_TIMEOUT_SECONDS:-90}"
# The twin scenarios wait out real sender timers the other targets never touch —
# the 15s ACK liveness timeout and the 30s status-log interval — so they cannot
# share the default budget.
TWIN_TIMEOUT_SECONDS="${NETNS_TWIN_TEST_TIMEOUT_SECONDS:-420}"
for BUDGET in "${TIMEOUT_SECONDS}" "${TWIN_TIMEOUT_SECONDS}"; do
  [[ "${BUDGET}" =~ ^[1-9][0-9]*$ ]] || {
    echo "netns-test-gate: timeout budgets must be positive integers" >&2
    exit 2
  }
done

# Every tests/netns_*.rs target, so a new one cannot be left out of the gate.
ALL_TARGETS=()
for FILE in tests/netns_*.rs; do
  ALL_TARGETS+=("$(basename "${FILE}" .rs)")
done

ONLY=""
while [[ $# -gt 0 ]]; do
  case "$1" in
    --only)
      ONLY="${2:-}"
      [[ -n "${ONLY}" ]] || {
        echo "netns-test-gate: --only requires a target name" >&2
        exit 2
      }
      shift 2
      ;;
    *)
      echo "netns-test-gate: unknown argument '$1'" >&2
      exit 2
      ;;
  esac
done

TARGETS=()
if [[ -n "${ONLY}" ]]; then
  for TARGET in "${ALL_TARGETS[@]}"; do
    [[ "${TARGET}" == "${ONLY}" ]] && TARGETS=("${TARGET}")
  done
  [[ "${#TARGETS[@]}" -gt 0 ]] || {
    echo "netns-test-gate: '${ONLY}' is not a registered target" >&2
    exit 2
  }
else
  TARGETS=("${ALL_TARGETS[@]}")
fi

budget_for() {
  case "$1" in
    netns_twin) echo "${TWIN_TIMEOUT_SECONDS}" ;;
    *) echo "${TIMEOUT_SECONDS}" ;;
  esac
}

warn() {
  echo "netns-test-gate: $*" >&2
}

# The contract test points these at fakes.
CGROUP_ROOT="${NETNS_GATE_CGROUP_ROOT:-/sys/fs/cgroup}"
LOCK_FILE="${NETNS_GATE_LOCK:-/tmp/netns-test-gate.lock}"

# Namespaces are host-wide and the harness's names repeat across runs, so only
# one gate runs at a time on a host: this shell holds the lock until it exits,
# its cleanup included. Processes run under sudo do not keep it (sudo closes
# fd 5), so a run that left some behind is found by its scope instead.
exec 5>"${LOCK_FILE}"
flock -n 5 || {
  echo "netns-test-gate: another netns gate, or a process one left, holds ${LOCK_FILE}" >&2
  exit 2
}

# Each target runs in a `netns-gate-*` scope, which exists while anything of the
# run lives, root processes included. One still there is an earlier run that was
# not cleaned up, and this one would race it for the same names. `systemctl
# --user` sees only this user's scopes.
if ! leftover="$(systemctl --user list-units --plain --no-legend 'netns-gate-*.scope')"; then
  echo "netns-test-gate: could not list the netns-gate scopes with systemctl --user" >&2
  exit 2
fi
if [[ -n "${leftover}" ]]; then
  echo "netns-test-gate: a scope of an earlier run still exists: $(awk '{print $1}' <<<"${leftover}" | tr '\n' ' ')" >&2
  echo "netns-test-gate: stop it first: systemctl --user kill --signal=KILL <scope>" >&2
  exit 2
fi

# Each target runs in its own systemd user scope, so after a failure one write
# to that scope's cgroup.kill stops every process of the run, root or not and
# in whatever namespace, with no process id read first and signalled later.
# Before any target runs, a scope checks that it could do exactly that.
# shellcheck disable=SC2016  # it must expand inside the probe scope's own shell
systemd-run --user --scope --quiet --collect -- \
  bash -c '[[ -w "$1$(sed -n "s/^0:://p" /proc/self/cgroup)/cgroup.kill" ]]' _ "${CGROUP_ROOT}" \
  >/dev/null 2>&1 || {
  echo "netns-test-gate: needs a systemd user session on cgroup v2 whose scopes it may kill (systemd-run --user --scope, cgroup.kill)" >&2
  exit 2
}

# Each run also gets its own record file, named by NETNS_GATE_RECORD:
# Namespace::new (crates/network-sim/src/topology.rs) writes `pending <name>`
# to it before `ip netns add` and `created <name> <inode>` once that add has
# succeeded; add_veth_link writes `linkpending <name>` before `ip link add` and
# `link <name> <ifindex>` once that add has succeeded.
RUN_DIR="$(mktemp -d)"
trap 'rm -rf "${RUN_DIR}"' EXIT

# cgroup.kill only sends the signals; wait, within a bound, until they landed.
wait_until_empty() {
  local _
  for _ in $(seq 1 100); do
    # A scope with nothing left in it is collected, files and all.
    [[ -e "$1/cgroup.events" ]] || return 0
    grep -qx 'populated 0' "$1/cgroup.events" && return 0
    sleep 0.1
  done
  return 1
}

# Check and delete in one privileged call rather than three sudo round trips, so
# the name has the least time to change hands: the namespace must still be the
# one this run made (its inode, which must have been recorded), and empty.
# Status: 10 another namespace holds the name or no inode was recorded, 11
# processes run inside (printed), 12 they cannot be listed.
remove_namespace() {
  # shellcheck disable=SC2016  # it must expand in the privileged shell
  sudo -n bash -c '
    [[ "$2" =~ ^[0-9]+$ ]] || exit 10
    ino="$(stat -c %i "/run/netns/$1")" || exit 10
    [[ -n "${ino}" && "${ino}" == "$2" ]] || exit 10
    pids="$(ip netns pids "$1")" || exit 12
    [[ -z "${pids}" ]] || { echo "${pids}"; exit 11; }
    ip netns delete "$1"
  ' _ "$1" "$2"
}

# Removes each `<name> <inode>` namespace this run made that is still there.
remove_created_namespaces() {
  local listed out entry ns
  # /run/netns can be root-only, and then a plain `ip netns list` prints nothing.
  if ! listed="$(sudo -n ip netns list)"; then
    warn "could not list namespaces; check these by hand: $*"
    return
  fi
  listed="$(awk '{print $1}' <<<"${listed}")"
  # Under the gate unique_ns_name (crates/network-sim/src/test_util.rs) ends a
  # name in `-<pid>-<n>`, which no other harness run makes, and this gate holds
  # the lock. The call still deletes by name, so a namespace someone creates by
  # hand under such a name between its check and its delete is lost.
  for entry in "$@"; do
    ns="${entry%% *}"
    # Already deleted by the run itself.
    grep -qxF -- "${ns}" <<<"${listed}" || continue
    out="$(remove_namespace "${ns}" "${entry#* }")"
    case $? in
      0) warn "removed namespace ${ns} left by this run" ;;
      10) warn "${ns} is not provably the namespace this run created; left it" ;;
      11) warn "${ns} still runs processes: $(tr '\n' ' ' <<<"${out}"); left it, check: sudo ip netns pids ${ns}" ;;
      12) warn "could not list the processes in ${ns}; left it, check: sudo ip netns pids ${ns}" ;;
      *) warn "could not remove namespace ${ns}; run: sudo ip netns delete ${ns}" ;;
    esac
  done
}

# Deletes a veth pair in one privileged call, if it still has the ifindex this
# run asked for when it created it (add_veth_link passes `index N`); status 10
# means another link holds the name, or no ifindex was recorded.
remove_link() {
  # shellcheck disable=SC2016  # it must expand in the privileged shell
  sudo -n bash -c '
    [[ "$2" =~ ^[0-9]+$ ]] || exit 10
    idx="$(ip -o link show "$1")" || exit 10
    idx="${idx%%:*}"
    [[ -n "${idx}" && "${idx}" == "$2" ]] || exit 10
    ip link del "$1"
  ' _ "$1" "$2"
}

# A veth pair is made in the host namespace and then moved into its namespaces,
# where it goes with them; a run killed in between leaves it here. Under the gate
# its names end in `-<n>` (veth_names in crates/network-sim/src/harness.rs).
remove_leftover_links() {
  local entry link
  for entry in "$@"; do
    link="${entry%% *}"
    # Moved into a namespace, where it went with it, or deleted by the run itself.
    ip link show "${link}" >/dev/null 2>&1 || continue
    remove_link "${link}" "${entry#* }"
    case $? in
      0) warn "removed veth ${link} left in the host namespace by this run" ;;
      10) warn "${link} is not provably the veth pair this run created; left it" ;;
      *) warn "could not remove veth ${link}; run: sudo ip link del ${link}" ;;
    esac
  done
}

# `timeout --foreground` stops only cargo, so a failed run can leave its test
# process running, and the namespaces it made under sudo with whatever runs in
# them. A step that fails is reported, and the remaining steps still run.
clean_up_run() {
  local record="$1" scope="$2.scope" cg ns quiet=no
  local -a created unconfirmed links unconfirmed_links
  if ! cg="$(systemctl --user show --property=ControlGroup --value "${scope}")"; then
    warn "could not look up ${scope}; check it with: systemctl --user status ${scope}"
  elif [[ -n "${cg}" && "${cg}" != */"${scope}" ]]; then
    # Writing any other cgroup's kill file, the root's above all, would stop
    # processes that are not this run's.
    warn "${scope} reports cgroup '${cg}'; not killing it"
  elif [[ -z "${cg}" ]]; then
    # A scope with nothing left in it is collected.
    quiet=yes
  elif ! echo 1 > "${CGROUP_ROOT}${cg}/cgroup.kill"; then
    warn "could not kill ${scope}; run: systemctl --user kill --signal=KILL ${scope}"
  elif wait_until_empty "${CGROUP_ROOT}${cg}"; then
    warn "killed every process left in ${scope}"
    quiet=yes
  else
    warn "${scope} still has processes: $(tr '\n' ' ' < "${CGROUP_ROOT}${cg}/cgroup.procs")"
  fi
  [[ -s "${record}" ]] || return 0
  # `created <name> <inode>`, one per namespace this run made; `link <name>`,
  # one per veth pair.
  # Sorted and compared in the C locale: comm needs both lists in one order, and
  # another locale can order a name before its own longer sibling differently.
  mapfile -t created < <(awk '$1 == "created" {print $2 " " $3}' "${record}" | LC_ALL=C sort -u)
  mapfile -t links < <(awk '$1 == "link" {print $2 " " $3}' "${record}" | LC_ALL=C sort -u)
  # Pending but never created: the add failed (another run may hold that name)
  # or was cut short, so whose namespace it is cannot be told.
  mapfile -t unconfirmed < <(awk '$1 == "pending" {print $2}' "${record}" | LC_ALL=C sort -u \
    | LC_ALL=C comm -23 - <(printf '%s\n' "${created[@]%% *}" | LC_ALL=C sort -u))
  for ns in "${unconfirmed[@]}"; do
    warn "this run never saw ${ns} created; if it is this run's, run: sudo ip netns delete ${ns}"
  done
  mapfile -t unconfirmed_links < <(awk '$1 == "linkpending" {print $2}' "${record}" | LC_ALL=C sort -u \
    | LC_ALL=C comm -23 - <(printf '%s\n' "${links[@]%% *}" | LC_ALL=C sort -u))
  for ns in "${unconfirmed_links[@]}"; do
    warn "this run never saw veth ${ns} created; if it is this run's, run: sudo ip link del ${ns}"
  done
  [[ "${#created[@]}" -gt 0 || "${#links[@]}" -gt 0 ]] || return 0
  if [[ "${quiet}" != yes ]]; then
    warn "the run's processes may still be running, so nothing is removed; check: ${created[*]%% *} ${links[*]%% *}"
    return
  fi
  [[ "${#created[@]}" -eq 0 ]] || remove_created_namespaces "${created[@]}"
  remove_leftover_links "${links[@]}"
}

for TARGET in "${TARGETS[@]}"; do
  BUDGET="$(budget_for "${TARGET}")"
  RECORD="${RUN_DIR}/${TARGET}"
  SCOPE="netns-gate-${TARGET}-$(cat /proc/sys/kernel/random/uuid)"
  # No errexit until this target passes: after a failure, every cleanup step
  # must run and the gate must still exit with the target's own status.
  set +e
  # One test at a time, as upstream CI runs them: the harness names veth pairs
  # after the process id, so two tests of one target collide on `ip link add`.
  NETNS_GATE_RECORD="${RECORD}" systemd-run --user --scope --quiet --collect --unit="${SCOPE}" -- \
    timeout --foreground --kill-after=10s "${BUDGET}s" \
    cargo test --all-features --test "${TARGET}" -- --nocapture --test-threads=1
  STATUS=$?
  if [[ "${STATUS}" -ne 0 ]]; then
    case "${STATUS}" in
      124) warn "${TARGET} exceeded ${BUDGET}s" ;;
      # `--kill-after` ends in 137, but so does a cargo killed from outside.
      137) warn "${TARGET} was killed with SIGKILL (by --kill-after after ${BUDGET}s, or from outside)" ;;
    esac
    clean_up_run "${RECORD}" "${SCOPE}"
    exit "${STATUS}"
  fi
  set -e
done

echo "netns-test-gate: OK timeout=${TIMEOUT_SECONDS}s twin-timeout=${TWIN_TIMEOUT_SECONDS}s targets=${#TARGETS[@]}"
