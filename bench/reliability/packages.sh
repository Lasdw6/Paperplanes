#!/usr/bin/env bash
set -euo pipefail

# Use on the dedicated Ubuntu runner and fixture after installing dependencies.
state=/var/lib/paperplanes-soak-packages
config=/etc/needrestart/conf.d/99-paperplanes-soak.conf
units=(apt-daily.timer apt-daily-upgrade.timer apt-daily.service apt-daily-upgrade.service unattended-upgrades.service)
packages=(unattended-upgrades needrestart)

if (( EUID != 0 )); then
    echo "Run the package guard as root" >&2
    exit 2
fi

restore() {
    [[ -f "$state/started" ]]
    if [[ -f "$state/config-owned" ]]; then rm -f -- "$config"; fi
    while read -r package; do apt-mark unhold "$package"; done < "$state/holds"
    while read -r unit; do systemctl unmask "$unit"; done < "$state/masks"
    while read -r unit; do systemctl start "$unit"; done < "$state/active"
    rm -f -- "$state"/{started,active,masks,holds,packages,config-owned}
    rmdir "$state"
}

case "${1:-}" in
    hold)
        [[ ! -e "$config" ]]
        mkdir -m 0700 "$state"
        date +%s > "$state/started"
        touch "$state"/{active,masks,holds,packages}
        trap 'restore >&2' ERR
        for unit in "${units[@]}"; do
            status=$(systemctl is-enabled "$unit" 2>/dev/null || true)
            if [[ "$status" == masked ]]; then continue; fi
            if [[ "$unit" == apt-daily.service || "$unit" == apt-daily-upgrade.service ]] &&
                systemctl is-active --quiet "$unit"; then
                echo "Wait for $unit to finish before applying the package guard" >&2
                false
            fi
            if systemctl is-active --quiet "$unit"; then printf '%s\n' "$unit" >> "$state/active"; fi
            systemctl mask --now "$unit" >&2
            printf '%s\n' "$unit" >> "$state/masks"
        done
        held=$(apt-mark showhold)
        for package in "${packages[@]}"; do
            if dpkg-query -W -f='${db:Status-Status}' "$package" 2>/dev/null | grep -qx installed; then
                printf '%s\n' "$package" >> "$state/packages"
                if ! grep -qx "$package" <<< "$held"; then
                    apt-mark hold "$package" >&2
                    printf '%s\n' "$package" >> "$state/holds"
                fi
            fi
        done
        if [[ -d "$(dirname "$config")" ]]; then
            touch "$state/config-owned"
            printf '%s\n' "\$nrconf{restart} = 'l';" > "$config"
        fi
        date +%s > "$state/started"
        trap - ERR
        ;;
    status)
        [[ -f "$state/started" ]]
        for unit in "${units[@]}"; do
            if [[ "$(systemctl is-enabled "$unit" 2>/dev/null || true)" != masked ]] ||
                systemctl is-active --quiet "$unit"; then
                echo "Automatic package unit is unguarded: $unit" >&2
                exit 1
            fi
        done
        if [[ -f "$state/config-owned" ]]; then
            grep -Fxq "\$nrconf{restart} = 'l';" "$config"
        fi
        held=$(apt-mark showhold)
        while read -r package; do
            if ! grep -qx "$package" <<< "$held"; then
                echo "Package hold was removed: $package" >&2
                exit 1
            fi
        done < "$state/packages"
        since=$(cat "$state/started")
        journal=$(journalctl --since "@$since" --no-pager -q -o cat +            -u apt-daily.service -u apt-daily-upgrade.service -u unattended-upgrades.service)
        # An unattended-upgrades shutdown helper can log during the hold.
        if grep -Eiq 'starting |started |needrestart|reexecut' <<< "$journal"; then
            printf '%s\n' "$journal" >&2
            exit 1
        fi
        # dpkg's on-disk log survives reboots even when the journal is volatile.
        if [[ -r /var/log/dpkg.log ]]; then
            from=$(date -d "@$since" '+%F %T')
            changes=$(awk -v from="$from" '$1 " " $2 > from && $3 ~ /^(install|upgrade|remove)$/ {print}' /var/log/dpkg.log)
            if [[ -n "$changes" ]]; then
                printf '%s\n' "$changes" >&2
                exit 1
            fi
        fi
        printf '{"held_since_unix_seconds":%s}\n' "$since"
        ;;
    restore) restore ;;
    *) echo "Usage: packages.sh hold|status|restore" >&2; exit 2 ;;
esac
