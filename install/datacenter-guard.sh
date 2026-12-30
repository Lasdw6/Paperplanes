#!/usr/bin/env bash
# Paperplanes data center guest guard v1
set -euo pipefail

# Keeps guest traffic away from the server and every network it can reach locally.
# The AWS guard is not reused because it rewrites the approved profile at boot and
# knows only fixed private ranges. Internet access here is a short kernel lease.
# The root worker renews it only while the approved routes are unchanged.
table=paperplanes_guest_access
lease_seconds=120
blocked=(0.0.0.0/8 10.0.0.0/8 100.64.0.0/10 127.0.0.0/8 169.254.0.0/16 172.16.0.0/12 192.0.0.0/24
    192.0.2.0/24 192.88.99.0/24 192.168.0.0/16 198.18.0.0/15 198.51.100.0/24 203.0.113.0/24 224.0.0.0/3)

exec 9>/run/paperplanes-guest-access.lock
flock 9

policy() {
    local elements=
    if [[ "$1" == open ]]; then elements=" elements = { ipv4 timeout ${lease_seconds}s };"; fi
    # nft applies the whole file or none of it, so there is no moment without a guard.
    nft -f - <<NFT
add table inet $table
delete table inet $table
table inet $table {
    comment "Paperplanes data center guest guard"
    set lease { type nf_proto; flags timeout;$elements }
    set blocked { type ipv4_addr; flags interval; auto-merge; elements = { $(IFS=,; echo "${blocked[*]}") } }
    chain forwarding {
        type filter hook forward priority -40; policy accept;
        meta nfproto ipv4 iifname != "ppv*" oifname != "ppv*" drop
        iifname "ppv*" meta nfproto != ipv4 drop
        iifname "ppv*" ip daddr @blocked drop
        iifname "ppv*" meta l4proto { tcp, udp } th dport 25 drop
        oifname "ppv*" ct state new drop
        iifname "ppv*" meta nfproto @lease return
        oifname "ppv*" meta nfproto @lease return
        iifname "ppv*" drop
        oifname "ppv*" drop
    }
    chain host_input {
        type filter hook input priority -35; policy accept;
        iifname "ppv*" drop
    }
}
NFT
}

case "${1:-}" in
    close)
        [[ $# == 1 ]] || exit 2
        policy closed
        ;;
    open)
        shift
        (( $# > 0 && $# <= 1024 )) || exit 2
        for prefix in "$@"; do
            [[ "$prefix" =~ ^([0-9]{1,3}\.){3}[0-9]{1,3}/[0-9]{1,2}$ ]] || exit 2
        done
        blocked+=("$@")
        policy open
        ;;
    *) exit 2 ;;
esac
