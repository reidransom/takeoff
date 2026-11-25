# Build the optimized Takeoff client at target/release/takeoff.
build:
    cargo build --locked --release -p deploy-client

# Atomically install the optimized Takeoff client to ~/.local/bin/takeoff.
install dir=(env_var("HOME") / ".local/bin"): build
    #!/usr/bin/env sh
    set -eu
    mkdir -p "{{dir}}"
    staging=$(mktemp "{{dir}}/.takeoff-XXXXXXXXXX")
    trap 'rm -f "$staging"' EXIT HUP INT TERM
    cp target/release/takeoff "$staging"
    chmod 0755 "$staging"
    mv -fT "$staging" "{{dir}}/takeoff"
    trap - EXIT HUP INT TERM
    printf 'Installed %s/takeoff\n' "{{dir}}"
