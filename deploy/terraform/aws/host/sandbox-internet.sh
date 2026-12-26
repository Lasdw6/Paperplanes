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
# shellcheck source=deploy/terraform/aws/host/durable_files.sh
source /usr/local/lib/paperplanes/durable_files.sh
exec 9>/run/paperplanes-guest-access.lock
flock 9

policy() {
    local mode=$1
    {
        printf 'add table inet %s\ndelete table inet %s\n' "$table" "$table"
        printf 'table inet %s {\ncomment "Paperplanes managed guest access";\n' "$table"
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
        [.nftables[] | .rule? | select(.) | .expr] as $rules |
        # nftables 1.0.9 on Ubuntu 24.04 lists TCP and UDP by protocol number.
        any([["tcp","udp"],[6,17]][]; . as $protocols | $rules == [
            [$guest,{match:{left:{meta:{key:"nfproto"}},op:"!=",right:"ipv4"}},{drop:null}],
            [$guest,{match:{left:{payload:{protocol:"ip",field:"daddr"}},op:"==",right:{set:$ranges}}},{drop:null}],
            [$guest,{match:{left:{meta:{key:"l4proto"}},op:"==",right:{set:$protocols}}},
                {match:{left:{payload:{protocol:"th",field:"dport"}},op:"==",right:25}},{drop:null}]
        ])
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

save_off() {
    local previous=off
    if [[ -e "$mode_file" ]]; then
        previous="$(cat "$mode_file" 2>/dev/null)" || previous=on
    fi
    if durable_write 0600 "$mode_file" printf 'off\n'; then return 0; fi
    # Unlink a stale On record if the filesystem can remove it but cannot
    # allocate a replacement. Still report the failed write to the caller.
    if ! durable_remove "$mode_file" && [[ "$previous" == on ]]; then
        echo 'Could not durably save Off or remove the previous On record.' >&2
        return 3
    fi
    echo 'Could not save Off.' >&2
    return 1
}

close_access() {
    local status=0 confirmed=false saved=0
    policy off || status=1
    if confirm off; then
        confirmed=true
    else
        status=1
        echo 'Could not confirm that guest forwarding is Off.' >&2
    fi
    # Even if nftables failed, have the next startup apply Off.
    save_off || saved=$?
    if "$confirmed" && (( saved == 3 )); then
        echo 'Guest forwarding is Off now, but a host reboot may restore On.' >&2
        return 3
    fi
    (( status == 0 && saved == 0 ))
}

rollback_commit() {
    local status=1
    close_access || status=$?
    exit "$status"
}

case "${1:-}" in
    boot)
        mode=off
        interrupted_transition=false
        if [[ "$(cat "$mode_file" 2>/dev/null)" == on ]]; then
            # A node restart retains the table. A closed or leased table
            # can mean close or commit was interrupted. A host reboot has
            # no table and restores the durable setting.
            if confirm on 2>/dev/null; then
                mode=on
            else
                tables="$(nft -j list tables)"
                if jq -e --arg table "$table" 'all(.nftables[].table? | select(.family == "inet"); .name != $table)' \
                    <<< "$tables" >/dev/null; then
                    mode=on
                else
                    interrupted_transition=true
                fi
            fi
        fi
        policy "$mode"
        confirm "$mode"
        if "$interrupted_transition"; then save_off || :; fi
        image_protocol="$(cat /var/lib/paperplanes/assets/agent-rootfs.pp-guest)"
        [[ "$image_protocol" =~ ^[0-9]+$ ]] && (( image_protocol >= 7 ))
        if ! jq -e '.egress == {"mode":"internet","allowlist":[]}' "$profile" >/dev/null; then
            durable_write preserve "$profile" jq '.egress = {"mode":"internet","allowlist":[]}' "$profile"
        fi
        ;;
    close|trial)
        if [[ "$1" == trial ]] && committed_on; then exit 0; fi
        close_access
        if [[ "$1" == trial ]]; then
            opening_allowed "${2:-}"
            policy trial
            confirm trial
        fi
        ;;
    commit)
        [[ "${2:-}" == on ]] || exit 1
        if committed_on; then exit 0; fi
        confirm trial
        opening_allowed "${3:-}"
        # Persist approval while the live policy still expires on its own.
        # Promote only while both the kernel lease and approval are valid.
        trap rollback_commit EXIT
        durable_write 0600 "$mode_file" printf 'on\n'
        confirm trial
        opening_allowed "${3:-}"
        policy on
        confirm on
        opening_allowed "${3:-}"
        trap - EXIT
        ;;
    confirm)
        mode="${2:-}"
        [[ "$mode" == on || "$mode" == off || "$mode" == trial || "$mode" == guard ]] || exit 1
        confirm "$mode"
        ;;
    *) exit 2 ;;
esac
