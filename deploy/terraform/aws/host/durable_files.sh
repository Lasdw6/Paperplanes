# Durable publication of installer files on Linux.
# shellcheck shell=bash

durable_replace() {
    local temporary="$1" dest="$2" directory
    directory="$(dirname -- "$dest")" || return 1
    # A symlink has no file contents to flush separately from its directory.
    if [[ ! -L "$temporary" ]]; then sync -- "$temporary" || return 1; fi
    mv -fT -- "$temporary" "$dest" && sync -- "$directory"
}

durable_install() (
    local mode="$1" src="$2" dest="$3" temporary
    shift 3
    temporary="$(mktemp -- "${dest}.XXXXXX")" || exit 1
    trap 'rm -f -- "$temporary"' EXIT
    install -m "$mode" "$@" -- "$src" "$temporary" || exit 1
    durable_replace "$temporary" "$dest"
)

durable_write() (
    local mode="$1" dest="$2" temporary
    shift 2
    temporary="$(mktemp -- "${dest}.XXXXXX")" || exit 1
    trap 'rm -f -- "$temporary"' EXIT
    "$@" >"$temporary" || exit 1
    if [[ "$mode" == preserve ]]; then
        # Former in-place writes kept existing ownership and permissions.
        if [[ -e "$dest" ]]; then
            chown --reference="$dest" "$temporary" && chmod --reference="$dest" "$temporary" || exit 1
        fi
    else
        chmod "$mode" "$temporary" || exit 1
    fi
    durable_replace "$temporary" "$dest"
)

durable_remove() {
    local path="$1" directory
    directory="$(dirname -- "$path")" || return 1
    rm -f -- "$path" || return 1
    if [[ -d "$directory" ]]; then sync -- "$directory"; fi
}
