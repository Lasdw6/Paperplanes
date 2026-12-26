#!/usr/bin/env bash
# Paperplanes managed guest access: kernel trial lease v1
set -euo pipefail

# The managed host gives every agent guest the guarded Internet profile. This
# independent host hook controls forwarding for all of its Firecracker links.
# It runs before the node starts, even when the previous host boot failed.
mode_file=/var/lib/paperplanes-bootstrap/sandbox-internet
profile=/etc/paperplanes/profiles/agent.json
table=paperplanes_guest_access
trial_seconds=120
blocked_ipv4="0.0.0.0/8 10.0.0.0/8 100.64.0.0/10 127.0.0.0/8 169.254.0.0/16 172.16.0.0/12 192.0.0.0/24 192.0.2.0/24 192.88.99.0/24 192.168.0.0/16 198.18.0.0/15 198.51.100.0/24 203.0.113.0/24 224.0.0.0/3"
source /usr/local/lib/paperplanes/durable_files.sh
exec 9>/run/paperplanes-guest-access.lock
flock 9

policy() {
    local mode=$1
    {
        printf 'add table inet %s\ndelete table inet %s\n' "$table" "$table"
        printf 'table inet %s {\n' "$table"
        if [[ "$mode" == trial ]]; then
            printf 'set open_trial { type nf_proto; flags timeout; elements = { ipv4 timeout %ss }; }\n' "$trial_seconds"
        fi
        printf 'chain forwarding { type filter hook forward priority -40; policy accept;\n'
        if [[ "$mode" == trial ]]; then
            # Expiration is enforced by the packet lookup in the kernel,
            # including when the controller, SSH session or helper dies.
            printf 'iifname "ppv*" meta nfproto @open_trial return\noifname "ppv*" meta nfproto @open_trial return\n'
        fi
        if [[ "$mode" != on ]]; then
            printf 'iifname "ppv*" counter drop\noifname "ppv*" counter drop\n'
        fi
        printf '}\n'
        # Keep a host-side boundary even when Internet forwarding is enabled.
        # The node also enforces this policy in the sandbox and per-link tables.
        cat <<GUARD
 chain private_networks {
  type filter hook forward priority -35; policy accept;
  iifname "ppv*" meta nfproto != ipv4 drop
  iifname "ppv*" ip daddr { ${blocked_ipv4// /, } } drop
  iifname "ppv*" meta l4proto { tcp, udp } th dport 25 drop
 }
 chain host_input {
  type filter hook input priority -35; policy accept;
  iifname "ppv*" drop
 }
}
GUARD
    } | nft -f -
}

confirm() {
    local mode=$1
    nft -j list table inet "$table" | jq -e '
        [.nftables[] | .chain? | select(.) | select(.type == "filter" and .policy == "accept")
            | [.name,.hook,.prio]] | sort == ([["forwarding","forward",-40],
                ["private_networks","forward",-35],["host_input","input",-35]] | sort)
    ' >/dev/null || return 1
    nft -j list chain inet "$table" private_networks | jq -e --arg blocked "$blocked_ipv4" '
        {match:{left:{meta:{key:"iifname"}},op:"==",right:"ppv*"}} as $guest |
        ($blocked | split(" ") | map(split("/") | {prefix:{addr:.[0],len:(.[1]|tonumber)}})) as $ranges |
        [.nftables[] | .rule? | select(.) | .expr] == [
            [$guest,{match:{left:{meta:{key:"nfproto"}},op:"!=",right:"ipv4"}},{drop:null}],
            [$guest,{match:{left:{payload:{protocol:"ip",field:"daddr"}},op:"==",right:{set:$ranges}}},{drop:null}],
            [$guest,{match:{left:{meta:{key:"l4proto"}},op:"==",right:{set:["tcp","udp"]}}},
                {match:{left:{payload:{protocol:"th",field:"dport"}},op:"==",right:25}},{drop:null}]
        ]
    ' >/dev/null || return 1
    nft -j list chain inet "$table" host_input | jq -e '
        [.nftables[] | .rule? | select(.) | .expr] ==
        [[{match:{left:{meta:{key:"iifname"}},op:"==",right:"ppv*"}},{drop:null}]]
    ' >/dev/null || return 1
    if [[ "$mode" == guard ]]; then return; fi
    nft -j list table inet "$table" | jq -e --arg mode "$mode" --argjson limit "$trial_seconds" '
        def interfaces: ["iifname","oifname"] | map({match:{left:{meta:{key:.}},op:"==",right:"ppv*"}});
        (interfaces | map([.,{drop:null}])) as $closed |
        (interfaces | map([.,{match:{left:{meta:{key:"nfproto"}},op:"==",right:"@open_trial"}},{return:null}])) as $leased |
        [.nftables[] | .rule? | select(.chain == "forwarding") | .expr | map(select(has("counter") | not))] ==
        (if $mode == "off" then $closed elif $mode == "trial" then $leased + $closed else [] end)
        and (if $mode == "trial" then
            [.nftables[] | .set? | select(.name == "open_trial" and .type == "nf_proto" and .flags == ["timeout"])
                | .elem[]?.elem] as $elements |
            ($elements | length == 1) and ($elements[0] | .val == "ipv4" and .timeout > 0 and .timeout <= $limit and .expires > 0)
        else true end)
    ' >/dev/null
}

committed_on() {
    [[ -f "$mode_file" && "$(cat "$mode_file")" == on ]] && confirm on
}

opening_allowed() {
    local expires=${1:-}
    [[ -z "$expires" ]] || { [[ "$expires" =~ ^[0-9]{1,13}$ ]] && (( expires > $(date +%s%3N) )); }
}

case "${1:-}" in
    boot)
        mode="$(cat "$mode_file" 2>/dev/null || printf off)"
        [[ "$mode" == on || "$mode" == off ]] || exit 1
        policy "$mode"
        confirm "$mode"
        image_protocol="$(cat /var/lib/paperplanes/assets/agent-rootfs.pp-guest)"
        [[ "$image_protocol" =~ ^[0-9]+$ ]] && (( image_protocol >= 7 ))
        durable_write preserve "$profile" jq '.egress = {"mode":"internet","allowlist":[]}' "$profile"
        ;;
    close)
        durable_write 0600 "$mode_file" printf 'off\n'
        policy off
        confirm off
        ;;
    trial)
        if committed_on; then exit 0; fi
        durable_write 0600 "$mode_file" printf 'off\n'
        opening_allowed "${2:-}"
        policy trial
        confirm trial
        ;;
    commit)
        [[ "${2:-}" == on ]] || exit 1
        if committed_on; then exit 0; fi
        confirm trial
        opening_allowed "${3:-}"
        # The canary has succeeded. Save the verified mode before replacing
        # the time-limited kernel rule with a permanent rule.
        durable_write 0600 "$mode_file" printf 'on\n'
        if ! opening_allowed "${3:-}"; then
            durable_write 0600 "$mode_file" printf 'off\n'
            exit 1
        fi
        policy on
        confirm on
        ;;
    confirm)
        mode="${2:-}"
        [[ "$mode" == on || "$mode" == off || "$mode" == trial || "$mode" == guard ]] || exit 1
        confirm "$mode"
        ;;
    *) exit 2 ;;
esac
