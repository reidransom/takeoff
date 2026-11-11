#!/bin/sh
# Keep execution at the end so an incomplete piped download cannot install.
takeoff_install() (
    set -eu
    fail() { printf 'takeoff installer: %s\n' "$*" >&2; exit 1; }
    repository=https://github.com/reidransom/takeoff
    version=
    destination=${HOME:?HOME must be set}/.local/bin
    while [ "$#" -gt 0 ]; do
        case "$1" in
            --version|--install-dir)
                [ "$#" -ge 2 ] || fail "$1 requires a value"
                case "$1" in
                    --version) version=$2; [ -n "$version" ] || fail 'empty version' ;;
                    --install-dir) destination=$2 ;;
                esac
                shift 2 ;;
            --help|-h)
                printf '%s\n' 'Usage: sh install.sh [--version vTAG] [--install-dir DIR]'
                exit 0 ;;
            *) fail "unknown option: $1" ;;
        esac
    done
    [ -n "$destination" ] || fail 'empty install directory'
    for tool in curl uname mktemp tar sha256sum mkdir chmod mv rm; do
        command -v "$tool" >/dev/null 2>&1 || fail "$tool is required"
    done
    [ "$(uname -s)" = Linux ] || fail 'only Linux/amd64 packages are available'
    case "$(uname -m)" in x86_64|amd64) ;; *) fail 'only Linux/amd64 packages are available' ;; esac
    # Prevent relative paths starting with a dash from becoming utility options.
    case "$destination" in /*) ;; *) destination=$PWD/$destination ;; esac
    work=$(mktemp -d)
    staging=
    trap 'rm -rf "$work"; if [ -n "$staging" ]; then rm -f "$staging"; fi' 0
    trap 'exit 1' HUP INT TERM
    download() {
        curl --disable --fail --silent --show-error --location \
            --proto '=https' --proto-redir '=https' "$@"
    }
    if [ -z "$version" ]; then
        # GitHub redirects /releases/latest to /releases/tag/vTAG: no JSON parser needed.
        latest=$(download --output /dev/null --write-out '%{url_effective}' "$repository/releases/latest")
        case "$latest" in
            "$repository"/releases/tag/*) version=${latest#"$repository"/releases/tag/} ;;
            *) fail 'could not discover the latest published release' ;;
        esac
    fi
    case "$version" in v[0-9]*) ;; *) fail 'expected a version tag starting with v and a digit' ;; esac
    case "$version" in *[!A-Za-z0-9_.-]*) fail 'invalid version tag' ;; esac
    [ "${#version}" -le 128 ] || fail 'version tag exceeds 128 characters'
    filename=takeoff-$version-linux-amd64.tar.gz
    base=$repository/releases/download/$version
    download --output "$work/archive.tar.gz" "$base/$filename"
    download --output "$work/SHA256SUMS" "$base/SHA256SUMS"
    count=0
    expected=
    while read -r hash name extra || [ -n "$hash$name$extra" ]; do
        case "$name" in
            "$filename"|"*$filename")
                [ -z "$extra" ] || fail 'invalid SHA256SUMS entry'
                case "$hash" in *[!0-9a-fA-F]*) fail 'invalid SHA256SUMS hash' ;; esac
                [ "${#hash}" -eq 64 ] || fail 'invalid SHA256SUMS hash'
                expected=$hash
                count=$((count + 1)) ;;
        esac
    done < "$work/SHA256SUMS"
    [ "$count" -eq 1 ] || fail 'expected exactly one checksum for the client archive'
    (cd "$work" && printf '%s  archive.tar.gz\n' "$expected" | sha256sum -c -) || fail 'SHA-256 verification failed'
    names=$(tar -tzf "$work/archive.tar.gz")
    [ "$names" = takeoff ] || fail 'archive must contain only takeoff'
    details=$(LC_ALL=C tar -tvzf "$work/archive.tar.gz")
    case "$details" in -*) ;; *) fail 'takeoff must be a regular file' ;; esac
    mkdir -p "$destination"
    staging=$(mktemp "$destination/.takeoff-XXXXXXXXXX")
    # Write contents only; never extract archive paths, links, or ownership.
    tar -xOzf "$work/archive.tar.gz" takeoff > "$staging"
    [ -s "$staging" ] || fail 'takeoff executable is empty'
    chmod 0755 "$staging"
    mv -fT "$staging" "$destination/takeoff"
    staging=
    printf 'Installed takeoff %s to %s/takeoff\n' "$version" "$destination"
    case ":${PATH-}:" in
        *:"$destination":*) ;;
        *) printf 'Add %s to PATH to run takeoff.\n' "$destination" ;;
    esac
)
takeoff_install "$@"
