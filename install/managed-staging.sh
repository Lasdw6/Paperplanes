# shellcheck shell=bash
# Loaded only by the data center staging path. Use the normal file generators.
managed_ownership() {
    python3 "$source_dir/install/managed-ownership.py" "$@"
}

managed_publish() (
    local destination="$1" writer="$2" staging
    shift 2
    staging="$(mktemp -d -- "$(dirname -- "$destination")/.paperplanes-managed.XXXXXX")"
    trap 'rm -f -- "$staging/payload"; rmdir -- "$staging" || :' EXIT
    "$writer" "$staging/payload" "$destination" "$@"
    if [[ ! -L "$staging/payload" ]]; then sync -- "$staging/payload"; fi
    managed_ownership publish "$staging/payload" "$destination"
)

durable_install() {
    local mode="$1" source="$2" destination="$3"
    shift 3
    managed_publish "$destination" stage_install_file "$mode" "$source" "$@"
}

durable_write() {
    local mode="$1" destination="$2"
    shift 2
    managed_publish "$destination" stage_generated_file "$mode" "$@"
}

durable_remove() {
    [[ ! -e "$1" && ! -L "$1" ]] || {
        echo "Managed staging cannot remove an existing file." >&2
        return 1
    }
}

stage_managed_symlink() {
    ln -s -- "$3" "$1"
}


managed_config_profiles() {
    local config="$1"
    # Keep the permissions on the directory containing the customer's certificates.
    [[ ! -L "$config/profiles" ]] || return 1
    install -d -m 0750 -g paperplanes "$config/profiles"
    sync -- "$config/profiles" "$config"
}
