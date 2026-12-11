#!/bin/sh
# End-to-end test of NymVPN on FreeBSD against the Nym network. Needs a funded test account.
#
# usage, as root:  sh freebsd-e2e.sh [modes]        modes: wireguard mixnet (default: both)
#
# Before the first run:
#   - install nym-vpnd, nym-vpnc and the rc.d script, and start the service (see
#     crates/nym-vpnd/freebsd/README.md);
#   - log in once: put the account mnemonic in a root-only file and run
#       NYM_MNEMONIC_FILE=/root/mnemonic sh freebsd-e2e.sh
#     The mnemonic is passed to nym-vpnc and never written to the log.
#
# Run it on the console or in a detached session (daemon -f -o /root/e2e.out sh freebsd-e2e.sh):
# the kill switch cuts SSH while connected. A watchdog restores the network after WATCHDOG seconds
# (default 1800) unless the run finished. Each check prints PASS or FAIL; the exit code is the
# number of failures. Nothing here needs editing for a new host: the physical interface, gateway
# and resolver are read from the system before connecting.

WATCHDOG=${WATCHDOG:-1800}
MODES=${*:-wireguard mixnet}
DONE=/tmp/nym-e2e.done
FAILURES=0

PHYS=$(netstat -rn -f inet | awk '$1 == "default" { print $NF; exit }')
GW=$(netstat -rn -f inet | awk '$1 == "default" { print $2; exit }')
RESOLVER=$(awk '$1 == "nameserver" { print $2; exit }' /etc/resolv.conf)

pass() { echo "PASS $*"; }
fail() { echo "FAIL $*"; FAILURES=$((FAILURES + 1)); }
check() { name=$1; shift; if "$@" > /dev/null 2>&1; then pass "$name"; else fail "$name"; fi; }
check_not() { name=$1; shift; if "$@" > /dev/null 2>&1; then fail "$name"; else pass "$name"; fi; }

state() { nym-vpnc status 2>/dev/null | awk -F': *' '/^State/ { print $2; exit }'; }
wait_state() { # state seconds
    i=0
    while [ $i -lt "$2" ]; do
        case "$(state)" in "$1"*) return 0 ;; esac
        sleep 2; i=$((i + 2))
    done
    return 1
}
ipv4() { curl -4 -s --max-time 15 https://api.ipify.org; }
ipv6() { curl -6 -s --max-time 15 https://api64.ipify.org; }
tun_routes() { netstat -rn -f inet | grep -Eq '^(0\.0\.0\.0/1|0/1|128\.0\.0\.0/1|128/1) .* tun[0-9]+'; }
anchor_loaded() { [ "$(pfctl -a nym -s rules 2>/dev/null | wc -l)" -gt 0 ]; }
anchor_empty() { [ "$(pfctl -a nym -s rules 2>/dev/null | wc -l)" -eq 0 ]; }
nym_resolver() { resolvconf -l 2>/dev/null | grep -q nameserver && ! diff -q /etc/resolv.conf /tmp/nym-e2e.resolv > /dev/null; }
same_routes() { netstat -rn -f inet | grep -v tun | diff -q - /tmp/nym-e2e.routes > /dev/null; }

restore() {
    service nym_vpnd stop
    pfctl -a nym -F all; pfctl -F all; pfctl -d
    route -n delete -inet 0.0.0.0/1; route -n delete -inet 128.0.0.0/1
    route -n delete default; route -n add default "$GW"
    cp /tmp/nym-e2e.resolv /etc/resolv.conf
    service nym_vpnd start
}

[ "$(id -u)" -eq 0 ] || { echo "run as root"; exit 1; }
for tool in curl host nym-vpnc; do
    command -v $tool > /dev/null || { echo "$tool is missing (pkg install curl bind-tools)"; exit 1; }
done
nym-vpnc status > /dev/null || { echo "nym-vpnd does not answer: service nym_vpnd start"; exit 1; }
if [ -n "$NYM_MNEMONIC_FILE" ]; then
    nym-vpnc account set "$(cat "$NYM_MNEMONIC_FILE")" > /dev/null && echo "account set"
fi

echo "== start $(date), modes: $MODES, uplink $PHYS via $GW, resolver $RESOLVER"
uname -a
nym-vpnc info | head -3
nym-vpnc account get | head -5
rm -f $DONE
cp /etc/resolv.conf /tmp/nym-e2e.resolv
netstat -rn -f inet | grep -v tun > /tmp/nym-e2e.routes
BASE4=$(ipv4); BASE6=$(ipv6)
echo "external addresses before: ${BASE4:-none} ${BASE6:-none}"
[ -n "$BASE4" ] || { echo "no IPv4 connectivity before connecting"; exit 1; }
# The watchdog survives this script and the kill switch.
( sleep "$WATCHDOG"; [ -e $DONE ] || { echo "== watchdog fired $(date)"; restore; } ) < /dev/null > /tmp/nym-e2e.watchdog 2>&1 &

connected_checks() { # mode
    m=$1
    check "$m: tunnel routes" tun_routes
    check "$m: pf anchor loaded" anchor_loaded
    check "$m: IPv4 by address" curl -s --max-time 15 -o /dev/null http://1.1.1.1
    check "$m: ping by address" ping -c 2 -t 10 1.1.1.1
    now4=$(ipv4)
    if [ -n "$now4" ] && [ "$now4" != "$BASE4" ]; then pass "$m: exit IPv4 $now4"; else fail "$m: exit IPv4 '${now4}' (uplink $BASE4)"; fi
    now6=$(ipv6)
    if [ -z "$now6" ]; then
        echo "INFO $m: no IPv6 through the tunnel"
    elif [ "$now6" = "$BASE6" ]; then
        fail "$m: IPv6 leaks the uplink address $now6"
    else
        pass "$m: exit IPv6 $now6"
    fi
    check "$m: DNS through the tunnel" host -W 10 example.com
    check "$m: resolv.conf points into the tunnel" nym_resolver
    if [ -n "$RESOLVER" ]; then
        check_not "$m: the uplink resolver is blocked" host -W 5 example.com "$RESOLVER"
    fi
    check_not "$m: traffic around the tunnel is blocked" curl -s --max-time 8 --interface "$PHYS" https://api.ipify.org
}

for mode in $MODES; do
    case $mode in
        wireguard) nym-vpnc tunnel set --two-hop on --ipv6 on > /dev/null ;;
        mixnet) nym-vpnc tunnel set --two-hop off --ipv6 on > /dev/null ;;
        *) echo "unknown mode $mode"; continue ;;
    esac
    nym-vpnc lan set block > /dev/null
    echo "== $mode: connect $(date +%T)"
    t0=$(date +%s)
    nym-vpnc connect > /dev/null
    if wait_state Connected 180; then
        pass "$mode: connected in $(( $(date +%s) - t0 ))s"
    else
        fail "$mode: not connected after 180s: $(nym-vpnc status | head -3 | tr '\n' ' ')"
        nym-vpnc disconnect > /dev/null; wait_state Disconnected 60
        continue
    fi
    nym-vpnc status | head -8
    ifconfig -l
    connected_checks "$mode"

    echo "== $mode: local network policy"
    check_not "$mode: LAN blocked: gateway unreachable" ping -c 2 -t 5 "$GW"
    nym-vpnc lan set allow > /dev/null; sleep 3
    check "$mode: LAN allowed: gateway reachable" ping -c 2 -t 5 "$GW"
    nym-vpnc lan set block > /dev/null; sleep 3

    echo "== $mode: reconnect $(date +%T)"
    nym-vpnc reconnect > /dev/null
    sleep 2
    if wait_state Connected 180; then pass "$mode: reconnected"; else fail "$mode: reconnect: $(state)"; fi
    check "$mode: IPv4 after reconnect" curl -s --max-time 15 -o /dev/null http://1.1.1.1

    echo "== $mode: network change $(date +%T)"
    route -n delete default > /dev/null; sleep 3; route -n add default "$GW" > /dev/null
    sleep 10
    if wait_state Connected 180; then pass "$mode: connected after the default route changed"; else fail "$mode: after network change: $(state)"; fi
    check "$mode: IPv4 after network change" curl -s --max-time 15 -o /dev/null http://1.1.1.1

    echo "== $mode: disconnect $(date +%T)"
    nym-vpnc disconnect > /dev/null
    if wait_state Disconnected 60; then pass "$mode: disconnected"; else fail "$mode: disconnect: $(state)"; fi
    sleep 3
    check_not "$mode: tunnel routes removed" tun_routes
    check "$mode: pf anchor emptied" anchor_empty
    check "$mode: routes restored" same_routes
    check "$mode: resolv.conf restored" diff -q /etc/resolv.conf /tmp/nym-e2e.resolv
    after4=$(ipv4)
    if [ "$after4" = "$BASE4" ]; then pass "$mode: uplink address back"; else fail "$mode: address after disconnect '$after4'"; fi
done

echo "== crash while connected $(date +%T)"
nym-vpnc tunnel set --two-hop on > /dev/null
nym-vpnc connect > /dev/null
if wait_state Connected 180; then
    pid=$(pgrep -P "$(cat /var/run/nym_vpnd.pid)")
    kill -9 "$pid"
    # rc.d restarts the daemon after 2 s; until then the rules left in the anchor block traffic.
    check_not "crash: no traffic around the dead tunnel" curl -s --max-time 1 --interface "$PHYS" https://api.ipify.org
    sleep 10
    nym-vpnc status > /dev/null 2>&1 && pass "crash: daemon restarted" || fail "crash: daemon did not restart"
    wait_state Disconnected 60 && pass "crash: restarted daemon is disconnected" || fail "crash: state $(state)"
    check_not "crash: no tunnel routes left" tun_routes
    check "crash: pf anchor flushed" anchor_empty
    check "crash: resolv.conf restored" diff -q /etc/resolv.conf /tmp/nym-e2e.resolv
    check "crash: uplink works" curl -s --max-time 15 -o /dev/null https://api.ipify.org
else
    fail "crash: could not connect"
fi

touch $DONE
echo "== daemon log"
grep nym-vpnd /var/log/messages | grep -iE "error|warn|panic" | tail -30 | cut -c1-240
echo "== done $(date): $FAILURES failure(s)"
exit $FAILURES
