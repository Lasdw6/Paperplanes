# Durable publication of installer files on Linux.
# shellcheck shell=bash

# Regular-file writers replace any destination symlink with a regular file.
# The preserve mode keeps a regular file's owner and mode. These writers do
# not preserve destination ACLs or xattrs.
durable_publish() (
    local dest="$1" writer="$2" directory staging stage_fd pinned temporary
    shift 2
    umask 077
    directory="$(realpath -e -- "$(dirname -- "$dest")")" || exit 1
    dest="$directory/${dest##*/}"
    staging="$(mktemp -d -- "$directory/.paperplanes-write.XXXXXX")" || exit 1
    # A service can rename entries in its state directory. Pin and verify
    # the private directory before opening anything inside it.
    exec {stage_fd}<"$staging/" || exit 1
    pinned="/proc/self/fd/$stage_fd"
    if [[ "$(readlink -- "$pinned")" != "$staging" ||
          "$(stat -Lc '%u:%a' -- "$pinned")" != "$EUID:700" ]]; then
        exit 1
    fi
    temporary="$pinned/payload"
    trap 'rm -f -- "$temporary"; rmdir -- "$staging" 2>/dev/null || :' EXIT

    "$writer" "$temporary" "$dest" "$@" || exit 1
    # A symlink backup has no file contents to flush separately.
    if [[ ! -L "$temporary" ]]; then sync -- "$temporary" || exit 1; fi
    mv -fT -- "$temporary" "$dest" && sync -- "$directory"
)

stage_install_file() {
    local temporary="$1" mode="$3" src="$4"
    shift 4
    install -m "$mode" "$@" -- "$src" "$temporary"
}

durable_install() {
    local mode="$1" src="$2" dest="$3"
    shift 3
    durable_publish "$dest" stage_install_file "$mode" "$src" "$@"
}

stage_generated_file() (
    local temporary="$1" dest="$2" mode="$3" file_fd
    shift 3
    [[ ! -e "$temporary" && ! -L "$temporary" ]] || exit 1
    set -o noclobber
    exec {file_fd}>"$temporary" || exit 1
    [[ ! -L "$temporary" && -f "$temporary" ]] || exit 1
    "$@" >&"$file_fd" || exit 1
    exec {file_fd}>&- || exit 1
    [[ ! -L "$temporary" && -f "$temporary" ]] || exit 1
    if [[ "$mode" == preserve ]]; then
        if [[ ! -L "$dest" && -f "$dest" ]]; then
            chown --no-dereference --reference="$dest" "$temporary" &&
                chmod --reference="$dest" "$temporary" || exit 1
        fi
    else
        chmod "$mode" "$temporary" || exit 1
    fi
)

durable_write() {
    local mode="$1" dest="$2"
    shift 2
    durable_publish "$dest" stage_generated_file "$mode" "$@"
}

durable_remove() {
    local path="$1" directory
    directory="$(dirname -- "$path")" || return 1
    rm -f -- "$path" || return 1
    if [[ -d "$directory" ]]; then sync -- "$directory"; fi
}
