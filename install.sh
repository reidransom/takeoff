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
    for tool in curl uname mktemp tar mkdir chmod mv rm; do
        command -v "$tool" >/dev/null 2>&1 || fail "$tool is required"
    done
    case "$(uname -s)" in
        Linux) os=linux ;;
        Darwin) os=darwin ;;
        *) fail 'installer supports Linux and macOS; see GitHub Releases for Windows ZIPs' ;;
    esac
    case "$os:$(uname -m)" in
        *:x86_64|*:amd64) arch=amd64 ;;
        *:aarch64|*:arm64) arch=arm64 ;;
        linux:armv5*) arch=armv5 ;;
        linux:armv6*) arch=armv6 ;;
        linux:armv7*|linux:armv8l) arch=armv7 ;;
        linux:riscv64) arch=riscv64 ;;
        *) fail "unsupported architecture on $os" ;;
    esac
    if command -v sha256sum >/dev/null 2>&1; then
        verify_sha256() { sha256sum -c -; }
    elif command -v shasum >/dev/null 2>&1; then
        verify_sha256() { shasum -a 256 -c -; }
    else
        fail 'sha256sum or shasum is required'
    fi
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
    filename=takeoff-$version-$os-$arch.tar.gz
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
    (cd "$work" && printf '%s  archive.tar.gz\n' "$expected" | verify_sha256) || fail 'SHA-256 verification failed'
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
    if [ "$os" = darwin ]; then
        # BSD mv -h replaces symlinks instead of moving into their targets.
        [ ! -d "$destination/takeoff" ] || [ -L "$destination/takeoff" ] ||
            fail 'takeoff destination is a directory'
        mv -fh "$staging" "$destination/takeoff"
    else
        mv -fT "$staging" "$destination/takeoff"
    fi
    staging=
    printf 'Installed takeoff %s to %s/takeoff\n' "$version" "$destination"
    case ":${PATH-}:" in
        *:"$destination":*) ;;
        *) printf 'Add %s to PATH to run takeoff.\n' "$destination" ;;
    esac
)
takeoff_install "$@"
