#!/usr/bin/env bash
# Runs scripts/netns_test_gate.sh against stubs, with no sudo needed, and checks that
# it runs every tests/netns_*.rs target exactly once, one test at a time, and that
# after a failed run it removes only what that run left behind.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
STUB="$(mktemp -d)"
TSTUB="$(mktemp -d)"
# Every fake process below inherits TSTUB, so this stops exactly those, even
# when an assertion fails.
stop_fakes() {
  local -a pids
  export -n TSTUB
  mapfile -t pids < <(grep -lsxzF -- "TSTUB=${TSTUB}" /proc/[0-9]*/environ | cut -d/ -f3)
  [[ "${#pids[@]}" -eq 0 ]] || kill -KILL "${pids[@]}" 2>/dev/null || true
  rm -rf "${STUB}" "${TSTUB}"
}
trap stop_fakes EXIT
export NETNS_GATE_LOCK="${STUB}/gate.lock"
# The gate's preflight probe runs in this shell's own cgroup here, so a fake
# tree gives that cgroup a cgroup.kill the probe can find.
PROBE_CG="${STUB}/cgroup$(sed -n 's/^0:://p' /proc/self/cgroup)"
mkdir -p "${PROBE_CG}"
: > "${PROBE_CG}/cgroup.kill"
export NETNS_GATE_CGROUP_ROOT="${STUB}/cgroup"
printf '#!/usr/bin/env bash\nprintf "%%s\\n" "$*" >> "%s/calls"\n' "${STUB}" > "${STUB}/cargo"
cat > "${STUB}/systemd-run" <<'EOF'
#!/usr/bin/env bash
unit=""
while [[ "$1" != -- ]]; do
  [[ "$1" != --unit=* ]] || unit=yes
  shift
done
shift
# The gate's preflight probe runs as it would in a new scope; FAKE_NO_SCOPES
# fails it instead, as on a host without a usable systemd user session.
[[ -n "${unit}" || -z "${FAKE_NO_SCOPES:-}" ]] || exit 1
exec "$@"
EOF
cat > "${STUB}/systemctl" <<'EOF'
#!/usr/bin/env bash
# The gate's look for a scope an earlier run left; FAKE_LEFTOVER_SCOPE is one.
[[ "$*" == "--user list-units --plain --no-legend netns-gate-*.scope" ]] || exit 1
[[ -z "${FAKE_LEFTOVER_SCOPE:-}" ]] || echo "${FAKE_LEFTOVER_SCOPE} loaded active running"
EOF
chmod +x "${STUB}/cargo" "${STUB}/systemd-run" "${STUB}/systemctl"

# Fails unless the recorded calls ran exactly the targets on stdin, each once, serially.
check_calls() {
  local expected actual
  expected="$(sort)"
  actual="$(sed -nE 's/.* --test ([^ ]+).*/\1/p' "${STUB}/calls" | sort)"
  [[ "${actual}" == "${expected}" ]] || {
    echo "netns-test-gate-contract: ran these targets instead of each expected one once:" >&2
    diff <(echo "${expected}") <(echo "${actual}") >&2 || true
    exit 1
  }
  if grep -v -E -- '(^| )--test-threads=1( |$)' "${STUB}/calls" >&2; then
    echo "netns-test-gate-contract: the calls above do not run one test at a time" >&2
    exit 1
  fi
  rm "${STUB}/calls"
}

PATH="${STUB}:${PATH}" bash "${REPO_ROOT}/scripts/netns_test_gate.sh" >/dev/null
TARGETS="$(for FILE in "${REPO_ROOT}"/tests/netns_*.rs; do basename "${FILE}" .rs; done)"
check_calls <<<"${TARGETS}"

PATH="${STUB}:${PATH}" bash "${REPO_ROOT}/scripts/netns_test_gate.sh" --only netns_arrival_reports >/dev/null
check_calls <<<"netns_arrival_reports"

# A host where no scope can start, one whose scopes start but have no writable
# cgroup.kill, a scope an earlier run left, and a second gate while one holds
# the lock: each must refuse with 2 before running any target.
for CASE in no-scopes unkillable leftover locked; do
  set +e
  case "${CASE}" in
    locked)
      flock -n "${NETNS_GATE_LOCK}" env PATH="${STUB}:${PATH}" \
        bash "${REPO_ROOT}/scripts/netns_test_gate.sh" >/dev/null 2>&1
      ;;
    unkillable)
      rm "${PROBE_CG}/cgroup.kill"
      PATH="${STUB}:${PATH}" bash "${REPO_ROOT}/scripts/netns_test_gate.sh" >/dev/null 2>&1
      ;;
    leftover)
      FAKE_LEFTOVER_SCOPE=netns-gate-netns_basic-0.scope PATH="${STUB}:${PATH}" \
        bash "${REPO_ROOT}/scripts/netns_test_gate.sh" >/dev/null 2>&1
      ;;
    *)
      FAKE_NO_SCOPES=1 PATH="${STUB}:${PATH}" bash "${REPO_ROOT}/scripts/netns_test_gate.sh" >/dev/null 2>&1
      ;;
  esac
  STATUS=$?
  set -e
  [[ "${CASE}" != unkillable ]] || : > "${PROBE_CG}/cgroup.kill"
  [[ "${STATUS}" -eq 2 && ! -e "${STUB}/calls" ]] || {
    echo "netns-test-gate-contract: with ${CASE}, the gate exited ${STATUS} and ran: $(cat "${STUB}/calls" 2>/dev/null)" >&2
    exit 1
  }
done

# A failed run, with no clock involved. The stub `timeout` does what
# `timeout --foreground` does when the budget runs out: once the fake test has
# made its namespaces, it kills only cargo and exits with FAKE_STATUS. Stub
# `systemd-run` and `systemctl` give the run a fake scope, and stub `ip` and
# `sudo` keep the namespace list, `<name> <inode>` per line, in a file and log
# every privileged call.
export TSTUB
mkdir -p "${TSTUB}/bin" "${TSTUB}/cgroup/run"
cat > "${TSTUB}/bin/systemd-run" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "${TSTUB}/systemd-run.calls"
unit=""
while [[ "$1" != -- ]]; do
  [[ "$1" != --unit=* ]] || unit="${1#--unit=}"
  shift
done
shift
[[ -n "${unit}" ]] || exit 0
# A fake scope that acts as the kernel's does: every member holds fd 8 on
# `members`, and a write of 1 to cgroup.kill SIGKILLs each pid in cgroup.procs,
# then reports the scope empty once all of them have exited. FAKE_KILL_FAILS
# makes cgroup.kill a directory, which no write can reach.
scope="${TSTUB}/cgroup/run/${unit}.scope"
mkdir "${scope}"
mkfifo "${scope}/members"
echo 'populated 1' > "${scope}/cgroup.events"
: > "${scope}/cgroup.procs"
if [[ -n "${FAKE_KILL_FAILS}" ]]; then
  mkdir "${scope}/cgroup.kill"
else
  mkfifo "${scope}/cgroup.kill"
  (
    shopt -s nullglob
    exec 9>&- 5>&- 7<"${scope}/members"
    read -r value < "${scope}/cgroup.kill"
    [[ "${value:-}" == 1 ]] || exit 0
    mapfile -t pids < "${scope}/cgroup.procs"
    kill -KILL "${pids[@]}"
    cat <&7 >/dev/null
    for f in "${TSTUB}"/pids.*; do
      grep -vxF -f "${scope}/cgroup.procs" "${f}" > "${f}.next"
      mv "${f}.next" "${f}"
    done
    echo 'populated 0' > "${scope}/cgroup.events"
  ) &
fi
exec 8<>"${scope}/members"
export FAKE_SCOPE="${scope}"
exec "$@"
EOF
cat > "${TSTUB}/bin/systemctl" <<'EOF'
#!/usr/bin/env bash
[[ "$*" != "--user list-units --plain --no-legend netns-gate-*.scope" ]] || exit 0
[[ "$1 $2 $3 $4" == "--user show --property=ControlGroup --value" ]] || exit 1
if [[ -n "${FAKE_CGROUP}" ]]; then
  echo "${FAKE_CGROUP}"
elif [[ -d "${TSTUB}/cgroup/run/$5" ]]; then
  echo "/run/$5"
fi
EOF
cat > "${TSTUB}/bin/timeout" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "${TSTUB}/timeout.calls"
exec 3<>"${TSTUB}/ready"
while [[ "$1" == -* ]]; do shift; done
shift
"$@" 3<&- &
read -r -t 30 _ <&3 || exit 99
kill -KILL "$!"
exit "${FAKE_STATUS}"
EOF
cat > "${TSTUB}/bin/cargo" <<'EOF'
#!/usr/bin/env bash
"${TSTUB}/netns_basic-0123456789abcdef" &
wait
EOF
# What a hung test leaves: five namespaces it made, a name whose creation it
# never saw finish, a name whose add failed because another run holds exactly
# that name, a process of its own inside basic_s-1-0, and itself. basic_t_1_4
# also holds a process that is not part of this run, and basic_q_1_5 has since
# been deleted and taken again by another namespace (another inode). Of its two
# veth pairs, vs-1-0 is still in the host namespace and vs-1-1 went with a
# namespace, as did vs-1-10, whose name has vs-1-1 as a prefix. Its add of vs-1-3
# failed because another actor holds that name, another actor has replaced vs-1-4
# since (another ifindex), and vs-1-5 and basic_u were recorded without any identity
# at all, while the host has them without one either: empty must not equal empty.
# The privileged lookups of vs-1-6 and basic_v print the recorded identity and then
# fail: that is not an answer to delete on.
cat > "${TSTUB}/netns_basic-0123456789abcdef" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' 'pending basic_r_1_1' 'created basic_r_1_1 101' 'pending basic_s-1-0' \
  'created basic_s-1-0 100' 'pending basic_t_1_4' 'created basic_t_1_4 104' \
  'pending basic_q_1_5' 'created basic_q_1_5 105' 'pending basic_e-1-6' \
  'created basic_e-1-6 106' 'pending basic_g_1_2' 'pending basic_s_1_3' \
  'linkpending vs-1-0' 'link vs-1-0 10' 'linkpending vs-1-1' 'link vs-1-1 11' \
  'linkpending vs-1-10' 'link vs-1-10 110' 'linkpending vs-1-3' 'linkpending vs-1-4' \
  'link vs-1-4 41' 'linkpending vs-1-5' 'link vs-1-5 ' 'pending basic_u' 'created basic_u ' \
  'linkpending vs-1-6' 'link vs-1-6 61' 'pending basic_v' 'created basic_v 107' >> "${NETNS_GATE_RECORD}"
printf '%s\n' 'basic_r_1_1 101' 'basic_s-1-0 100' 'basic_t_1_4 104' 'basic_q_1_5 999' \
  'basic_e-1-6 106' basic_u 'basic_v 107' >> "${TSTUB}/netns"
echo 'vs-1-0 10' >> "${TSTUB}/links"
sleep infinity &
printf '%s\n' "$$" "$!" >> "${FAKE_SCOPE}/cgroup.procs"
echo "$!" > "${TSTUB}/pids.basic_s-1-0"
echo "${OTHER_PID}" > "${TSTUB}/pids.basic_t_1_4"
echo ready > "${TSTUB}/ready"
exec sleep infinity
EOF
cat > "${TSTUB}/bin/ip" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "${TSTUB}/ip.calls"
o=""
[[ "$1" != -o ]] || { o=1; shift; }
case "$1 $2" in
  "netns list")
    # As on a host whose /run/netns is root-only: listed only through sudo.
    [[ -z "${FAKE_ROOT:-}" ]] || awk '{print $1 " (id: 0)"}' "${TSTUB}/netns"
    ;;
  "netns pids")
    [[ "$3" != "${FAKE_PIDS_FAIL}" ]] || exit 1
    cat "${TSTUB}/pids.$3" 2>/dev/null || true
    ;;
  "netns delete")
    awk -v name="$3" '$1 != name' "${TSTUB}/netns" > "${TSTUB}/netns.next"
    mv "${TSTUB}/netns.next" "${TSTUB}/netns"
    ;;
  "link show")
    awk -v n="$3" '$1 == n {print $2 ": " n "@peer: <UP>"; f = 1} END {exit !f}' "${TSTUB}/links" || exit 1
    # The privileged lookup fails after printing, as a half-failed query could.
    [[ -z "${o}" || "$3" != "${FAKE_O_SHOW_FAILS:-}" ]]
    ;;
  "link del")
    awk -v n="$3" '$1 != n' "${TSTUB}/links" > "${TSTUB}/links.next"
    mv "${TSTUB}/links.next" "${TSTUB}/links"
    ;;
  *) exit 1 ;;
esac
EOF
cat > "${TSTUB}/bin/stat" <<'EOF'
#!/usr/bin/env bash
[[ "$1 $2" == "-c %i" ]] || exit 1
awk -v name="${3##*/}" '$1 == name {print $2}' "${TSTUB}/netns"
[[ "${3##*/}" != "${FAKE_STAT_FAILS:-}" ]]
EOF
cat > "${TSTUB}/bin/sudo" <<'EOF'
#!/usr/bin/env bash
printf '%s\n' "$*" >> "${TSTUB}/sudo.calls"
[[ "$1" == -n ]] || exit 1
shift
case "$1 $2 $3" in
  "ip netns list") FAKE_ROOT=1 exec ip netns list ;;
  bash\ -c\ *) exec "$@" ;;
  *) exit 1 ;;
esac
EOF
chmod +x "${TSTUB}/bin/"* "${TSTUB}/netns_basic-0123456789abcdef"

fail() {
  echo "netns-test-gate-contract: after a failed run, $*" >&2
  [[ ! -s "${TSTUB}/gate.err" ]] || sed 's/^/  gate: /' "${TSTUB}/gate.err" >&2
  exit 1
}
namespaces_left() {
  awk '{printf "%s ", $1}' "${TSTUB}/netns"
}

# Another run of the same target, started from the same path, which must
# survive: it is not in this run's scope, though it runs inside basic_t_1_4.
NETNS_GATE_RECORD="${TSTUB}/other-run" \
  bash -c 'exec -a "$0" sleep infinity' "${TSTUB}/netns_basic-0123456789abcdef" &
export OTHER_PID=$!

# $1: the status the stub timeout reports (124 for a timeout, 137 for SIGKILL);
# $2: a cgroup for systemctl to report instead of the scope's own; $3: non-empty
# to make the scope's cgroup.kill unwritable. Leaves the gate's status in STATUS
# and the pid of the fd-9 reader in READER.
run_failed_gate() {
  # Another run's namespace, with exactly the name this run's add failed on.
  printf 'basic_s_1_3 103\n' > "${TSTUB}/netns"
  # Another run's veth pair, the one a failed add collided with, and the one that
  # replaced vs-1-4.
  printf 'vs-1-2 12\nvs-1-3 13\nvs-1-4 42\nvs-1-5\nvs-1-6 61\n' > "${TSTUB}/links"
  rm -rf "${TSTUB}/"{sudo.calls,ip.calls,timeout.calls,systemd-run.calls,ready,alive} \
    "${TSTUB}/pids."* "${TSTUB}/cgroup/run/"*
  mkfifo "${TSTUB}/ready" "${TSTUB}/alive"
  # Reaches EOF once every process holding the gate's fd 9, so every process
  # of the run, has exited.
  timeout 30 cat "${TSTUB}/alive" >/dev/null &
  READER=$!
  set +e
  # The process lookup in basic_r_1_1 fails: cleanup must leave that namespace
  # in place and go on to the next.
  PATH="${TSTUB}/bin:${PATH}" FAKE_STATUS="$1" FAKE_CGROUP="${2:-}" FAKE_KILL_FAILS="${3:-}" \
    FAKE_PIDS_FAIL=basic_r_1_1 NETNS_GATE_CGROUP_ROOT="${TSTUB}/cgroup" LC_ALL="${TEST_LOCALE}" \
    FAKE_O_SHOW_FAILS=vs-1-6 FAKE_STAT_FAILS=basic_v \
    bash "${REPO_ROOT}/scripts/netns_test_gate.sh" --only netns_basic \
    9>"${TSTUB}/alive" >/dev/null 2>"${TSTUB}/gate.err"
  STATUS=$?
  set -e
}

# A UTF-8 locale where the host has one: it orders a name before its longer
# sibling (vs-1-1, vs-1-10) differently from the C locale.
TEST_LOCALE=C
if locale -a 2>/dev/null | grep -qix 'en_US.utf-\?8'; then TEST_LOCALE=en_US.UTF-8; fi

check_failed_run() {
  run_failed_gate "$1"
  [[ "${STATUS}" -eq "$1" ]] || fail "the gate exited ${STATUS}, expected $1"
  wait "${READER}" || fail "a process of the failed run is still running"
  [[ "$(namespaces_left)" == "basic_s_1_3 basic_r_1_1 basic_t_1_4 basic_q_1_5 basic_u basic_v " ]] \
    || fail "the namespaces left are: $(namespaces_left)"
  ! grep -E -- 'basic_s_1_3|basic_g_1_2' "${TSTUB}/sudo.calls" >&2 \
    || fail "the gate ran the calls above on a namespace this run did not make"
  [[ "$(awk '{printf "%s ", $1}' "${TSTUB}/links")" == "vs-1-2 vs-1-3 vs-1-4 vs-1-5 vs-1-6 " ]] \
    || fail "the veth pairs left are: $(awk '{printf "%s ", $1}' "${TSTUB}/links")"
  ! grep -q -- 'vs-1-1' "${TSTUB}/gate.err" \
    || fail "the gate reported a veth pair that had gone with its namespace"
  ! grep -E -- '^link del (vs-1-1|vs-1-3|vs-1-4)$' "${TSTUB}/ip.calls" >&2 \
    || fail "the gate removed a veth pair that was gone, never seen created, or no longer this run's"
  ! grep -E -- '^-n kill' "${TSTUB}/sudo.calls" >&2 \
    || fail "the gate signalled the processes above by id"
  grep -qE -- '^--user --scope --quiet --collect --unit=netns-gate-netns_basic-[0-9a-f-]{36} -- timeout ' \
    "${TSTUB}/systemd-run.calls" || fail "the gate did not run the target in its own systemd user scope"
  grep -qx -- "--foreground --kill-after=10s 90s cargo test --all-features --test netns_basic -- --nocapture --test-threads=1" \
    "${TSTUB}/timeout.calls" || fail "the gate did not run cargo under timeout --foreground with its budget"
}
check_failed_run 124
check_failed_run 137

# While the run's processes may still be running, no namespace is removed, not
# even an empty one of its own: here because the scope cannot be killed, then
# because systemctl reports the root cgroup, whose cgroup.kill would stop every
# process on the host. Like any unprivileged process the run leaves, the fakes
# hold the gate's lock, so each case ends them before the next gate starts.
: > "${TSTUB}/cgroup/cgroup.kill"
for CASE in kill-fails root-cgroup; do
  if [[ "${CASE}" == kill-fails ]]; then
    run_failed_gate 124 "" yes
  else
    run_failed_gate 124 /
  fi
  [[ "${STATUS}" -eq 124 ]] || fail "with ${CASE}, the gate exited ${STATUS}, expected 124"
  [[ ! -s "${TSTUB}/cgroup/cgroup.kill" ]] || fail "with ${CASE}, the gate wrote to the root cgroup's cgroup.kill"
  ! grep -sE -- '^(netns delete|link del)' "${TSTUB}/ip.calls" >&2 \
    || fail "with ${CASE}, the gate removed the things above while the run may still be running"
  ! grep -sq -- 'bash -c' "${TSTUB}/sudo.calls" \
    || fail "with ${CASE}, the gate ran a privileged shell while the run may still be running"
  mapfile -t LEFT < <(cat "${TSTUB}"/cgroup/run/*/cgroup.procs)
  kill -KILL "${LEFT[@]}"
  wait "${READER}" || fail "with ${CASE}, the run's fakes did not exit"
done

kill -TERM "${OTHER_PID}"
OTHER_STATUS=0
wait "${OTHER_PID}" || OTHER_STATUS=$?
[[ "${OTHER_STATUS}" -eq 143 ]] \
  || fail "another run's process of the same target did not survive (status ${OTHER_STATUS})"

# The same gate on the real systemd, with no sudo and no namespaces. The fake
# cargo starts a process and is then killed from outside, so that process
# outlives its cargo as a hung test's does; the gate must stop it through its
# scope. Skipped where no systemd user scope can be killed.
real_systemd_case() {
  local dir gate cargo_pid sleep_pid cgpath scope status=0
  # shellcheck disable=SC2016  # it must expand in the probe scope's own shell
  if ! systemd-run --user --scope --quiet --collect -- bash -c \
    '[[ -w "/sys/fs/cgroup$(sed -n "s/^0:://p" /proc/self/cgroup)/cgroup.kill" ]]' >/dev/null 2>&1; then
    echo "netns-test-gate-contract: skipped the real-systemd case: no systemd user scope that may be killed here"
    return 0
  fi
  # The gate refuses to start beside another scope of this user's.
  if [[ -n "$(systemctl --user list-units --plain --no-legend 'netns-gate-*.scope')" ]]; then
    echo "netns-test-gate-contract: skipped the real-systemd case: a netns-gate scope already exists"
    return 0
  fi
  dir="$(mktemp -d -p "${TSTUB}")"
  mkfifo "${dir}/ready"
  cat > "${dir}/cargo" <<'EOF'
#!/usr/bin/env bash
sleep infinity &
echo "$$ $! $(sed -n 's/^0:://p' /proc/self/cgroup)" > "${REAL_DIR}/pids"
echo ready > "${REAL_DIR}/ready"
wait
EOF
  chmod +x "${dir}/cargo"
  env -u NETNS_GATE_CGROUP_ROOT PATH="${dir}:${PATH}" REAL_DIR="${dir}" NETNS_GATE_LOCK="${dir}/lock" \
    bash "${REPO_ROOT}/scripts/netns_test_gate.sh" --only netns_basic >/dev/null 2>"${dir}/gate.err" &
  gate=$!
  timeout 30 cat "${dir}/ready" >/dev/null || fail "the real-systemd run never started its fake cargo"
  read -r cargo_pid sleep_pid cgpath < "${dir}/pids"
  scope="${cgpath##*/}"
  kill -KILL "${cargo_pid}"
  wait "${gate}" || status=$?
  [[ "${status}" -eq 137 ]] || fail "the real-systemd gate exited ${status}, expected 137"
  timeout 30 tail --pid="${sleep_pid}" -f /dev/null \
    || fail "the real-systemd gate left the process of the killed cargo running"
  # systemd collects the empty scope; wait for that one scope, within a bound.
  # shellcheck disable=SC2016  # it must expand in the waiting shell
  timeout 30 bash -c 'until [[ -z "$(systemctl --user list-units --plain --no-legend "$1")" ]]; do sleep 0.1; done' _ "${scope}" \
    || fail "the real-systemd gate left ${scope} behind"
  rm -rf "${dir}"
  echo "netns-test-gate-contract: real-systemd case OK"
}
real_systemd_case

echo "netns-test-gate-contract: OK targets=$(grep -c . <<<"${TARGETS}") timeout-cleanup=scoped"
