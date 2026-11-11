# Using the Takeoff client

Takeoff scans and hashes a directory, uploads missing content, and deploys it through Dash. A normal Dash push authenticates, commits the release, and reports `published` only after its returned manifest matches the planned inventory. Explicit local transfer-service pushes stage a candidate without publishing.

`cargo build --workspace` produces `target/debug/takeoff` (client) and
`target/debug/takeoffd` (private transfer service). Cargo package names remain
`deploy-client` and `deploy-server` for package-specific build/test commands.

## Independent Docker images

Build from this Takeoff checkout using Docker with BuildKit/buildx and a working
Docker daemon. No Dash checkout, prebuilt host binaries, host Rust installation,
or production runner is needed. The context allowlists only `Cargo.toml`,
`Cargo.lock`, `crates/`, `Dockerfile`, and `.dockerignore`; host `target/`, Git,
scratch files, website output, and credentials are not build inputs.

```sh
docker build --target test --tag takeoff-test:local .
docker build --target takeoff --tag takeoff:local .
docker build --target takeoffd --tag takeoffd:local .
```

The independently buildable `test` target runs locked workspace tests and strict
workspace/all-target Clippy with an explicit native target, so static target
flags do not apply to host procedural macros. It also contains Python 3 for
the Unix-socket image smoke helper; Python is not included in either runtime
image. Docker may reuse a successful test layer for unchanged inputs. To execute
the checks again while retaining the compiler/download caches:

```sh
docker buildx build --load --no-cache-filter test \
  --target test --tag takeoff-test:local .
```

Both runtime targets share one locked release compilation of `takeoff` and
`takeoffd`. The builder is pinned to Rust 1.90.0 on Debian Bookworm by its
multi-platform image digest. It obtains the native target from `rustc -vV`
and builds with `--target` and `RUSTFLAGS="-C target-feature=+crt-static"` for
static glibc Linux executables, retaining the existing `renameat2` interface
without application changes. Release symbols are stripped, and `readelf`
rejects an ELF interpreter or dynamic-library dependency before either binary
enters a runtime image. Cargo registry, Git, and architecture-specific static
glibc target caches are build-only mounts. The `scratch` runtime images contain
no shell, package manager, source tree, or compiler. The default platform is
the builder's platform; select a supported Linux platform explicitly with
`--platform` when needed, with a suitable native builder or emulation.

### Client image

`takeoff:local` runs `/takeoff` as UID/GID `65532:65532` with working directory
`/work`. Bind the project read-only and override the identity when its files
require your host UID/GID:

```sh
export DASH_API_TOKEN='your-api-token'
docker run --rm --user "$(id -u):$(id -g)" \
  --mount "type=bind,src=$PWD,dst=/work,readonly" \
  --env DASH_API_TOKEN \
  takeoff:local --site existing-site --dry-run
```

Remove `--dry-run` to publish. The mount includes `project.toml` and `./_site`,
but these runtime project files never enter the image build. Pass `--site`
explicitly unless configuration supplies it: inside this container the default
working-directory basename is `work`, not the host project's basename.
Docker bind paths refer to the **daemon host**, not necessarily the CLI host.
With a remote daemon, arrange project files there or use a populated Docker
volume instead. Tokens are runtime environment values, never build arguments.

The client uses Rustls with native system roots, including the image's
`/etc/ssl/certs/ca-certificates.crt`. A host-installed development CA is **not**
automatically trusted inside the container. For private HTTPS origins, prepare
a readable PEM CA bundle containing the required public and private roots,
mount it, and select it with `SSL_CERT_FILE`:

```sh
docker run --rm --user "$(id -u):$(id -g)" \
  --mount "type=bind,src=$PWD,dst=/work,readonly" \
  --mount "type=bind,src=$PWD/ca-bundle.pem,dst=/certs/ca-bundle.pem,readonly" \
  --env SSL_CERT_FILE=/certs/ca-bundle.pem --env DASH_API_TOKEN \
  takeoff:local --url https://dash.example.test --site existing-site --dry-run
```

The override bundle must retain any public roots needed for CDN/provider HTTPS
requests. There is no TLS-verification bypass and no in-image
`update-ca-certificates` command.

### Private daemon image

`takeoffd:local` runs `/takeoffd` as UID `1001`, GID `1000`, with these default
arguments:

```text
--socket /run/takeoff/transfer.sock --root /transfer --cdn-root /cdn
```

`/transfer` and `/cdn` are distinct writable directories owned by `1001:1000`
with mode `0750`; `/run/takeoff` is owned by the same identity with mode `0700`.
The image declares no anonymous volumes, exposes no port, and starts no TCP
listener. Use explicit, distinct named volumes for persistent transfer/CDN
state and the private Unix socket:

```sh
docker volume create takeoff-transfer
docker volume create takeoff-cdn
docker volume create takeoff-run
docker run --detach --name takeoffd --network none \
  --mount type=volume,src=takeoff-transfer,dst=/transfer \
  --mount type=volume,src=takeoff-cdn,dst=/cdn \
  --mount type=volume,src=takeoff-run,dst=/run/takeoff \
  takeoffd:local
docker logs takeoffd
docker stop takeoffd
docker rm takeoffd
```

Fresh empty named volumes inherit the image directories' ownership and modes.
Existing named volumes and bind mounts retain their existing permissions:
provision their real, disjoint directories for UID `1001`, GID `1000` before
starting; the image does not repair ownership on startup. Do not mount transfer
or CDN storage inside one another or inside the socket directory. The volumes
survive container removal; retain them as needed rather than deleting storage
to recover from a restart.

`docker stop` sends `SIGINT` because the daemon currently handles Ctrl-C for
graceful shutdown. Its Unix socket is `0660`, but the default `0700` parent
requires the same UID to traverse it; sharing GID `1000` alone does not grant
access. A reviewed deployment can explicitly provision a private group-readable
parent as described under “Private Linux deployment boundary”; no Dash service
or deployment configuration is changed by these images. The client does not
accept a Unix socket as a public push URL. This isolated daemon is a private
transfer component, not a standalone Dash publication service.

For a later consumer image, copy the required same-architecture Linux binary
directly from the image, for example
`COPY --from=takeoff:local /takeoff /usr/local/bin/takeoff`. A client consumer
must also supply native CA roots; do not assume copying the executable carries
the source image's certificate bundle or runtime identity.

### Forgejo image automation

`.forgejo/workflows/docker.yml` tests, builds, and runs the real-image smoke on
version-tag pushes and manual dispatch selecting an existing version tag.
Neither workflow runs builds for PRs, `main` pushes, or manual branch dispatches.
Local image tags are `takeoff-test:sha-<full-commit>`,
`takeoff:sha-<full-commit>`, and `takeoffd:sha-<full-commit>`. To run that same
smoke against local builds:

```sh
python3 tools/docker_smoke.py \
  --test-image takeoff-test:local \
  --client-image takeoff:local --daemon-image takeoffd:local
```

Smoke uses named volumes and `docker cp`, not checkout bind mounts or published
ports. It cleans up its own containers and volumes, retaining images.

Provision an isolated Docker-capable runner labelled by repository variable
`DOCKER_RUNNER` (default `takeoff-docker`), with Docker CLI/daemon access,
Python 3, Bash, and Node compatible with the pinned checkout action (Node 20).
The generic `docker` label is not sufficient: it may select a shared runner
whose job image lacks Docker, or a prod runner. A remote daemon via
`DOCKER_HOST` is supported. Docker authority is privileged: do not use a prod
runner or grant this runner Dash/deployment access.

Container-registry publication is optional and **manual only**: dispatch with
`publish=true` (default `false`) selecting a version tag beginning with `v` and a digit.
Version tags are at most 128 characters and may otherwise contain only ASCII
letters, digits, underscores, dots, and hyphens; strict SemVer is not required.
The defaults are `CONTAINER_REGISTRY=docker.r2box.app` and
`CONTAINER_NAMESPACE=reid`. Optional Forgejo repository variables override the
registry authority (`host[:port]`, no scheme/path) and lowercase namespace.
The current registry does not require authentication: leave
`REGISTRY_USERNAME` and `REGISTRY_PASSWORD` unset for anonymous publication.
For an authenticated registry, set both as repository secrets with push
authority; setting only one is an error. The automatic Forgejo token is not
used for registry login. Publication uses a temporary Docker config rather than
the runner's cached registry credentials.

Publishing adds `sha-<full-commit>` plus the version tag under
`docker.r2box.app/reid/takeoff` and `docker.r2box.app/reid/takeoffd` by default.
Only the explicitly authorized publication step receives optional registry
credentials. Container publication remains separate from the standalone
Forgejo binary releases below. Neither path deploys, modifies Dash, or uses a
production runtime.

Local Linux/amd64 verification built all three targets, passed 116 containerized
Rust tests and strict Clippy, and exercised the actual runtime images through
Unix HTTP, graceful SIGINT shutdown, and two transfers with exact stored bytes
and zero repeated blob uploads. Publication smoke also pushed and pulled both
images with version/commit tags through isolated anonymous and authenticated
registries, verifying exact image IDs and temporary credential cleanup.
Forgejo dispatch and external registry pushing require the runner/settings
above and were not exercised locally.

### Standalone Linux/amd64 downloads

The client can be installed with the repository's `install.sh`:

```sh
curl -fsSL https://src.r2ware.dev/reid/takeoff/raw/branch/main/install.sh | bash
```

Requirements: Linux/amd64, Bash, curl, Python 3, and trusted CA certificates.
The installer resolves the latest stable Forgejo release, downloads only the
client archive and `SHA256SUMS` over verified HTTPS, checks its SHA-256 digest,
and atomically installs the executable to `~/.local/bin/takeoff`. It does not
use sudo or install the daemon. Failed downloads, checksum mismatches, or
invalid archives leave an existing client unchanged.

Pin a release and optionally select another destination:

```sh
curl -fsSL https://src.r2ware.dev/reid/takeoff/raw/branch/main/install.sh \
  | bash -s -- --version v1.2.3 --install-dir "$HOME/.local/bin"
```

Use a published tag in place of `v1.2.3`. Ensure the selected directory is on
`PATH`, then run `takeoff --help`. Checksums detect corruption, not a compromised
release publisher; trust the repository and inspect the script before execution
if desired. The raw script URL becomes available when `install.sh` is published
on `main`; a complete release with binary assets is also required.

Installer regression checks use isolated release fixtures:

```sh
python3 -m unittest discover -s tools -p test_install.py -v
```

For manual installation instead:

Open the **Releases** page of the Forgejo repository hosting this checkout and
select the desired version tag. Download these three assets for that same tag
(replace `v1.2.3` below with the selected tag):

- `takeoff-v1.2.3-linux-amd64.tar.gz`
- `takeoffd-v1.2.3-linux-amd64.tar.gz`
- `SHA256SUMS`

These are the same static glibc executables built from source for the Docker
runtime images, not host `target/` output. The fixed release baseline is
**Linux/amd64**, built with the pinned Rust 1.90.0 Debian Bookworm builder.
There are no macOS, Windows, ARM, or other platform packages. Each archive
contains just its root executable (`takeoff` or `takeoffd`), mode `0755`;
certificate bundles and service configuration are not included.

On Linux/amd64, verify both downloaded archives before extracting or installing:

```sh
sha256sum --check SHA256SUMS
tar -xzf takeoff-v1.2.3-linux-amd64.tar.gz
tar -xzf takeoffd-v1.2.3-linux-amd64.tar.gz
install -Dm0755 takeoff "$HOME/.local/bin/takeoff"
"$HOME/.local/bin/takeoff" --help
```

Ensure `~/.local/bin` is on `PATH`. The client still requires host native CA
roots to authenticate HTTPS, and an existing Dash site/API token to publish.
Install `takeoffd` only as part of an explicitly provisioned private service;
the archive does not create directories, users, sockets, or a system service.
The private Linux deployment boundary and daemon options elsewhere in this
guide still apply. SHA-256 checks detect download corruption; obtain both
archives and checksums from the trusted repository release.

### Forgejo binary release administration

The independent `.forgejo/workflows/release.yml` workflow runs only for
version-tag pushes or a manual dispatch **selecting an existing version tag**,
not PRs or `main`. It performs its own tests and smoke checks before packaging
and publishing; it does not depend on the Docker workflow. Container-registry
publication uses a separate tagged manual dispatch of
`.forgejo/workflows/docker.yml`. The version tag policy is the same `v` plus a
digit, ASCII letters/digits/underscore/dot/dash, at most 128 characters.

Every release job checks out the exact event commit using the pinned checkout
action without persisted credentials. It builds `test`, `takeoff`, and
`takeoffd` with `--platform linux/amd64`, runs the actual-image smoke, then
packages binaries copied from those tested runtime images. Its local image
tags use `release-sha-<full-commit>-linux-amd64` to avoid collisions with
concurrent container builds. No registry login or registry secrets
are needed. Use a native Linux/amd64 isolated runner with the Docker/Python/
Bash/Node requirements above; cross-architecture emulation is not a separately
supported release baseline.

Enable Forgejo Actions and the repository Releases unit/API, and register the
isolated runner (`DOCKER_RUNNER`, default `takeoff-docker`). Create an access
token restricted to this repository with the `write:repository` scope and store
it as the repository Actions secret `RELEASE_TOKEN`. The upload step passes it
as `FORGEJO_TOKEN`; the automatic job token is used only for checkout. On
Forgejo 15, the automatic token can create a private draft release but cannot
download its attachments for byte verification (HTTP 404). Keep the release
token out of build steps and rotate it through the repository secret settings.
API URL, repository, tag, and full commit are passed as quoted environment
values, not interpolated shell source.
The selected Git tag must already exist and resolve to that exact commit.

For local packaging, first build all three targets with `--platform linux/amd64`
and run the real-image smoke shown above. Then use a **fresh** output directory:

```sh
python3 tools/package_binaries.py --version v1.2.3 \
  --client-image takeoff:local --daemon-image takeoffd:local \
  --output-dir binary-release-assets
```

Packaging inspects image platforms and deterministically emits only the two
archives and `SHA256SUMS`; it owns and cleans up only its temporary extraction
containers. It never needs Dash, host build artifacts, or a running runtime
container. `tools/` and the output directory are excluded from Docker inputs.

For an administrator-initiated upload, explicitly select the actual Forgejo
origin/API URL, `owner/repo`, existing version tag, full checked-out commit,
and package directory. Supply a repository-authorized token securely through
`FORGEJO_TOKEN` (never a CLI argument), then invoke:

```sh
python3 tools/publish_release.py --api-url "$API_URL" --repository "$REPOSITORY" \
  --tag "$RELEASE_TAG" --commit "$COMMIT_SHA" --assets-dir binary-release-assets
```

`API_URL` must be HTTPS and end in `/api/v1` (including any instance path prefix);
plain HTTP is accepted only for loopback API tests. The publisher validates the
exact filenames, archive layout, and SHA-256 checksums **before** creating a
release. It verifies the existing Git tag's commit and requires an existing
release's tag/target commit to match exactly. A new release is created as a
draft and published with `PATCH draft=false` only after every uploaded asset
has been downloaded and verified against the local bytes.
Upload and list responses can use different download URLs for the same asset;
the final identity check uses attachment IDs and UUIDs, not URL text.

An interrupted upload leaves the new release draft. Rerun the same command
with the same immutable packages: identical existing assets are downloaded
and hashed, missing draft assets are uploaded, and conflicting bytes fail
without deletion or replacement. Unrelated release assets and existing titles/
notes are preserved. An already published, complete identical release is a
read-only rerun; an incomplete published release is refused rather than changed.
Run one publisher per tag at a time. There are no automatic upload retries,
asset deletions, tag creations, or tag moves.

Authenticated API redirects are refused. Downloads may follow only same-origin
redirects; an external/object-store download redirect is refused without sending
the token to that destination. The Forgejo instance must serve attachment
readback on its own authenticated origin. Response bodies and redirect URLs
are not printed because they can contain credentials or storage capabilities.
The API contract follows the instance's
[`swagger.v1.json`](https://forgejo.org/docs/latest/user/api/usage/) release/tag/
attachment endpoints. Private draft readback uses the repository-restricted
release token described above.

Controlled local API tests (no real release/tag or external requests) are:

```sh
python3 -m unittest discover -s tools -p 'test_*release.py'
python3 -m unittest discover -s tools -p 'test_package_binaries.py'
```

They exercise actual multipart payload storage/readback, draft finalization,
partial-upload recovery, published reruns, conflicting assets, tag/commit
boundaries, and credential-safe redirects. Running these local tests does not
establish that the repository's Forgejo runner or remote publication is
configured; an actual dispatch/publication remains a separate administrator
operation.


## Push a directory to Dash

Takeoff reads Dash credentials from `~/.config/dash/credentials.toml`. From your
project working directory, with built output in `./_site` and an API key
authorized for the existing website, preview or publish:

```sh
cd my-site
takeoff --dry-run
takeoff
```

The website defaults to the current working-directory basename (`my-site`
above), the target to `live`, and the source to `./_site`. The basename is used
exactly: no Git lookup, parent search, or silent normalization. If it is not a
valid site slug, pass `--site`. This command does not create a website or target.
By default, files under `assets/` are CDN assets, not site-local paths; use
`--no-cdn` if your pages expect all assets at their original site paths.

### Dash credentials

Use the same private credential file as Dash:

```toml
api_endpoint = "https://r2ware.dev/api/v2"
api_key = "your-api-key"
```

Existing files with unquoted `api_endpoint = https://…` and `api_key = …`
values are also supported. Keep this file private (for example, mode `600`);
do not copy credentials into the project or source output.

The endpoint precedence is **`--url` → `tool.takeoff.url` →
credential `api_endpoint` → `https://r2ware.dev`**. Both a Dash root URL and
its `/api/v2` endpoint are accepted; Takeoff appends the website sync route
without duplicating `/api/v2`.

Authentication uses **`DASH_API_TOKEN` → credential `api_key`**. Exporting
`DASH_API_TOKEN` remains supported for CI and containers. Push, dry-run,
releases, status, commit, and rollback use the same credential resolution.
Explicit local `/v0` staging URLs do not read or send Dash credentials.

A missing credential file is optional when overrides supply the required
settings. Malformed or unreadable credentials fail without echoing their
contents. Supplying both an explicit/project URL and `DASH_API_TOKEN` bypasses
the credential file entirely.

For explicit overrides, for example:

```sh
takeoff --directory ./site --site existing-site --target preview --no-cdn
```

To use another Dash instance, configure `tool.takeoff.url` or pass `--url`. Dash URLs
must use HTTPS so bearer credentials are encrypted; plain HTTP is accepted only
for `localhost` or literal loopback IP addresses used in local verification.
Explicit configured HTTPS development origins are used unchanged.

For a directory containing one new site file, a successful Dash push prints:

```text
published 1 site files (1 blobs uploaded), 0 cdn assets (0 multipart chunks)
```

Push the same directory again. When its content is already available, no file content needs uploading:

```text
published 1 site files (0 blobs uploaded), 0 cdn assets (0 multipart chunks)
```

Each push has a fresh upload identity. The client still scans and hashes the source on every push; zero uploads does not mean zero local work or zero HTTP requests.

### Project configuration and read-only planning

No configuration file is required. Optionally put `project.toml` in the directory
from which you run the client, specifying only overrides:

```toml
[tool.takeoff]
site = "existing-site"
directory = "./dist"
cdn_prefixes = ["assets/rev/", "media/"]
```

For project settings, precedence is **CLI → `project.toml` `[tool.takeoff]`
→ default**. The URL default first consults Dash credentials:

| Setting | Default | CLI override |
| --- | --- | --- |
| `url` | Credential `api_endpoint`, then `https://r2ware.dev` | `--url` |
| `site` | Current working-directory basename, used verbatim | `--site` |
| `target` | `live` | `--target` |
| `directory` | `./_site` | `--directory` or positional `DIRECTORY` |
| `cdn_prefixes` | `["assets/"]` | Repeated `--cdn-prefix`, or `--no-cdn` |

Only `./project.toml` is discovered: no parent-directory search and no search
inside the output directory. Relative configured and explicit directories resolve
against the working directory. Supplying both `--directory` and positional
`DIRECTORY` is an error. URL/site/target resolution also applies to inspection
and recovery commands.

One or more explicit `--cdn-prefix` values replace the entire configured or
default list; they are never concatenated. `--no-cdn` replaces it with an empty
list and conflicts with `--cdn-prefix`. Configuring `cdn_prefixes = []` also
disables CDN routing; omitting the field retains the `["assets/"]` default.
`url` and `target` may also appear in `[tool.takeoff]`. Concurrency remains a CLI
option, defaulting to 4.

The file may contain unrelated top-level keys and sibling `[tool.*]` sections.
Missing `project.toml`, `tool`, or `tool.takeoff` means defaults; only the supported
fields inside `[tool.takeoff]` are accepted. Unknown Takeoff fields, invalid relevant
table types, malformed TOML, and invalid effective values fail before network
requests. Credentials are not Takeoff configuration fields: keep the API key
in `~/.config/dash/credentials.toml` or `DASH_API_TOKEN`, never in this file.
Parsing errors do not echo configuration contents. Configuration files inside
the output directory are still ordinary input; keep project configuration outside output.

```sh
takeoff
takeoff --dry-run
takeoff --directory ./other-output --target preview --dry-run
takeoff push ./other-output --target preview --dry-run
```

Bare `takeoff` and root deployment flags execute a push. `takeoff push` remains
an equivalent explicit subcommand, alongside `releases`, `status`, `commit`,
and `rollback`. Put a subcommand's options after its name; mixing root
deployment flags with a subcommand is rejected, not silently ignored.

`--dry-run` (also `push --dry-run`) scans, hashes, classifies, and validates exactly like push,
then calls Dash's authenticated read-only `POST /plan`. It prints JSON with
`added`, `changed`, and `removed` source-relative paths compared with the
selected release, plus `missing_bytes` (unique missing site blobs and CDN
objects, not all changed path bytes). The comparison includes CDN source
paths for releases published through HTTP sync; historical manual releases
have no CDN source-path inventory. This snapshot creates no deployment,
private plan, upload capabilities, multipart uploads, or publication changes.
A subsequent push always plans afresh. `--dry-run` rejects `/v0` endpoints
without invoking their mutating `/plan`.

### Local transfer service

An explicit URL ending in `/v0` selects the private local transfer API instead of Dash. Build the Linux binaries and start a loopback-only service in another terminal with fresh, disjoint roots:

```sh
cargo build --workspace
./target/debug/takeoffd --listen 127.0.0.1:8788 \
  --root .scratch/local-transfer --cdn-root .scratch/local-cdn
```

Run the client from the Takeoff checkout with an existing source directory. Local pushes do not require `DASH_API_TOKEN` and do not send it, even when it is set:

```sh
./target/debug/takeoff push ./site \
  --url http://127.0.0.1:8788/v0 \
  --site my-site --no-cdn
```

A successful local push prints `staged`, not `published`. It creates a separate complete candidate under the local service's transfer root. It does not activate a website. A local service URL without `/v0` is not supported: it selects the Dash protocol, not an old-root compatibility path.

### Deterministic website fixture

`takeoff-test/` is a deployable, framework-free fixture, not application code.
Its small revision-A pages/assets are committed; generate its binary downloads
before deploying. Generation and expected inventories stay **outside** the
public tree. Python 3.11+ standard library is sufficient:

```sh
python3 tools/website_fixture/generate.py --revision A \
  --inventory .scratch/takeoff-test/inventories/A.json
cargo build --workspace
python3 -m unittest discover -s tools/website_fixture -p 'test_*.py' -v
python3 tools/website_fixture/smoke.py \
  --evidence .scratch/takeoff-test/staging-evidence.json
```

The smoke starts the actual Rust service on loopback with fresh temporary
transfer/CDN roots, runs the actual client twice, inspects exact envelopes and
returned canonical CDN URLs, and previews ordinary pages/downloads over local
HTTP. It checks full payload lengths/SHA-256, distinct internal/public
`release.json`, alias keys, two multipart parts, and zero repeat upload plans
with unchanged CAS/CDN inodes/mtimes. It cleans up processes/storage; evidence
remains at the supplied local path. This is **staging**, not Dash publication.
No browser is opened: visual appearance remains unverified.

Observed local revision-A baseline: **24 source files / 50,344,065 bytes**;
19 site paths / 16,786,560 bytes, with 18 unique site blobs / 16,786,522
uploaded bytes. Five CDN source associations resolve to four keys: three
single PUTs and one multipart object with parts of 16,777,216 and 1 byte.
The repeat reported zero blobs/parts uploaded and its real plan contained
zero missing blobs and zero CDN uploads; durable content inodes/mtimes stayed
unchanged. All 19 ordinary HTTP paths plus `/` returned expected bytes,
including nested pages, the percent-encoded UTF-8 name and the boundary file.

For a manual staging session, use the local transfer-service command above
with fresh roots, then:

```sh
./target/debug/takeoff push ./takeoff-test \
  --url http://127.0.0.1:8788/v0 --site takeoff-fixture \
  --cdn-prefix assets/cdn/
# Repeat exactly to reuse content; expect staged and zero blobs/parts uploaded.
```

Use **only** `assets/cdn/` as this fixture's CDN prefix; the explicit option
replaces the broader `assets/` default, keeping styles and ordinary downloads
site-local. The site boundary download is exactly 16,777,216 bytes; CDN
exact-limit and multipart files are 16,777,216 and 16,777,217 bytes. Do not use
`--no-cdn` for the full fixture: the multipart file exceeds the site-file limit.
CDN source paths are displayed with sizes/digests, not linked as nonexistent
site downloads; essential navigation, styling, and encoded downloads remain
site-local without JavaScript.

To prepare revision changes (not during a scan/upload):

```sh
python3 tools/website_fixture/generate.py --revision B \
  --inventory .scratch/takeoff-test/inventories/B.json
python3 tools/website_fixture/generate.py --revision rename \
  --inventory .scratch/takeoff-test/inventories/rename.json
# Restore the ready-to-deploy initial source:
python3 tools/website_fixture/generate.py --revision A \
  --inventory .scratch/takeoff-test/inventories/A.json
```

B updates the index, ordinary JSON and small/multipart CDN content, adds
`new.html`, and removes `obsolete.html`; the download table tracks new hashes.
`rename` derives from B and renames a site duplicate without changing its bytes.
Each external inventory records every source path, size, SHA-256 and route.
Same bytes/basename at two CDN source paths share a key; a different basename
requires a distinct key.

The generator refuses modified/unowned existing trees and symlinks in the
destination or its ancestors. A pristine checkout with all committed small
files but no binaries can be completed; otherwise only an exact generated
A/B/rename tree can be replaced. To preserve manual edits, copy them elsewhere
and use a **new, nonexistent** `--destination` instead of forcing regeneration.
Do not put ownership markers, deployment configuration, credentials, tools,
inventories or logs inside `takeoff-test/`: every source file becomes public.

#### Full local Dash publication lifecycle

With Dash's existing `.venv` dependencies, PostgreSQL on loopback (inert
`dashu`/`password` role with `CREATEDB`), `just`, and native `caddy` available:

```sh
cargo build --workspace
python3 tools/website_fixture/publication.py --dash-root ../dash \
  --caddy-directory /usr/local/bin \
  --evidence .scratch/takeoff-test/publication-evidence.json --regressions
```

Set `--caddy-directory` to your native binary's directory, or omit it when
`caddy` is directly executable on `PATH`; inactive version-manager shims do
not suffice. Temporary paths are deliberately short for Caddy's Unix socket.

This Takeoff-owned runner imports Dash's existing DB/sandbox, real-service,
S3 and Caddy fixtures **read-only**. Missing dependencies fail explicitly. It
creates a unique `dashdb_test_takeoff_website_*`, sets identical explicit
`TEST_DBSTRING`/`GOOSE_DBSTRING` and `DW_CONFIG_CLS=app.config.TestConfig`,
creates schema `app`, runs Dash's `just migrate`, and drops only its database
in `finally`. It uses offline/no-sync dependency execution, disables bytecode
and pytest cache writes, strips inherited credentials/proxies/configuration,
and cleans temporary filesystem/process resources. It never uses a live site.

The durable integration test generates isolated A/B/rename trees (leaving root
`takeoff-test/` at A), invokes the actual CLI through disposable Dash HTTP,
private Rust, PostgreSQL, loopback S3 and native Caddy, and checks initial A,
unchanged A, read-only dry-run B, B, rename, and explicit retained-A rollback
using the inspected current generation. It compares exact staged/sealed
inventories and bytes, every ordinary HTTP path plus `/`, encoded/nested/empty
and boundary downloads, MIME types, authoritative CDN URLs and diagnostic
SHA-256 readbacks, alias associations, absent CDN source paths, immutable
historical envelopes, and selection/pointer/generation. Private metadata is
checked separately from ordinary public `release.json`.

Evidence categorizes discovery LIST/targeted HEAD separately from upload
PUT/parts, SDK retries, verification HEAD and diagnostic CDN probes, with exact
site/CDN upload bytes. Normal server publication/reuse must issue zero
whole-object verification GETs; full public readbacks belong to this explicit
E2E runner. Repeat and rollback reuse content without upload; renaming reuses
the duplicate's CAS blob but updates `downloads.html`.
Multipart changes send complete parts, not binary deltas. `--regressions`
also runs Dash's existing actual-client repeat/configuration-dry-run tests and
admission, activation and release-contract modules; omit it for the focused
website test alone. No browser is opened; visual appearance, real-provider
compatibility and deployed topology remain unverified.

Observed local lifecycle: **1 website test + 65 existing Dash regressions
passed**, using Caddy 2.11.7. Initial A uploaded 18 site blobs / 16,786,522 bytes
and 33,556,481 CDN bytes (three single PUTs, two multipart parts). Repeat A
uploaded zero bytes. Dry-run B reported exactly 16,784,104 missing bytes and
left selection, sessions, private storage and provider objects unchanged.
B uploaded four site blobs / 4,839 bytes and 16,779,265 CDN bytes (two single
PUTs, two whole multipart parts). Rename uploaded only the 2,818-byte download
page, reusing renamed duplicate content. Four publications advanced generation
1 → 2 → 3 → 4; explicit retained-A rollback advanced it to 5 without upload or
private-service calls. Discovery still ran on each push; the historical
verification/readback and CDN traffic are recorded separately. The current
runner additionally asserts zero server-side whole-object verification GETs
while preserving the explicit public CDN diagnostic readbacks.

#### Negative boundaries and final local acceptance

Run the preflight matrix on **disposable full copies**, never by adding invalid
files to the ready root:

```sh
python3 tools/website_fixture/test_preflight.py \
  --evidence .scratch/takeoff-test/preflight-evidence.json
cargo test -p deploy-client
python3 tools/website_fixture/publication.py --dash-root ../dash \
  --caddy-directory /usr/local/bin \
  --evidence .scratch/takeoff-test/final-publication-evidence.json \
  --regressions --negative-regressions
```

The actual CLI is invoked against an observable loopback network boundary,
once with Dash routing and once with explicit private `/v0` routing for each
case: explicitly disabled CDN (`--no-cdn`, omitting the fixture prefix), symlink root, nondirectory root, file symlink,
directory symlink, FIFO and literal Unix backslash filename. Every invocation
must exit nonzero before any connection/request, including the oversized
16,777,217-byte file with CDN disabled; FIFOs must not hang. The pristine
template is compared afterward, and every disposable copy is removed.
The same behavioral matrix is included in the unittest command above.

`--negative-regressions` reuses existing Dash tests, without changing Dash:
owner/foreign/absent-token and disabled-target checks on session routes;
finalized-source symlink/byte mutation; reused CDN deletion before commit and
at admission (prior selection/pointer preserved); multipart metadata identity
checks on admitted retry; rollback authorization/target scope and stale generation;
real CLI publication racing rollback through Caddy; bad single/multipart
upload checksum rejection, wrong object size/metadata/type, and metadata-only
publication/reuse without native checksum responses or body verification.
The exact node IDs and executed commands are recorded in evidence.
The client suite supplies deterministic post-scan source mutation/growth
checks; do not try to race-edit the website by hand during upload.

The full local runner owns its temporary `project.toml`, generated source,
inert owner token and fresh Dash site/target. Its real client/config sequence
is equivalent to the following **inside that runner's disposable directory**:

```sh
# The runner generates A and supplies DASH_API_TOKEN plus this external config:
# [tool.takeoff]
# url = "<actual ephemeral loopback Dash origin>"
# site = "<run-owned existing external site>"
# directory = "<isolated generated source, not this config directory>"
# cdn_prefixes = ["assets/cdn/"]
takeoff push
takeoff push                         # unchanged A; zero uploads
# Generate B in that same source, with inventory outside it:
takeoff push --dry-run               # A remains selected
takeoff push                         # publish B using fresh discovery
# Generate rename revision, then:
takeoff push
takeoff releases                    # inspect retained A ID/current generation
takeoff rollback --release "$A_ID" --expected-generation "$GENERATION"
```

These are explanatory client subcommands, not instructions to invent a live
target or reuse an expired ephemeral origin. The runnable publication command
above executes the complete sequence with the actual binary and inspected IDs,
performs diagnostic HTTP/full-body checksum assertions, and requires no cloud credentials.
For a separately authorized manual Dash environment, use the configuration and
inspection commands in this guide with that environment's supplied URL, site
and token; keep the config and token outside `takeoff-test/`. A local `/v0`
service cannot publish, dry-run against Dash, inspect releases or roll back.


Cleanup is automatic for both smoke runners and the preflight matrix, including
failure paths: terminate owned processes, remove owned temporary storage, and
drop only the unique run-owned DB. Evidence/inventories intentionally remain at
the supplied paths, outside the public tree. For the separately started manual
transfer server, stop it with Ctrl-C before removing **only its fresh roots**;
never remove an existing user's transfer/CDN store. Restore the committed
revision-A pages and generated payloads after manual revision experiments:

```sh
python3 tools/website_fixture/generate.py --revision A \
  --inventory .scratch/takeoff-test/inventories/A.json
```

Only small revision-A assets, generator/tests/runners and this usage guide are
committed. The six generated `.bin` paths are ignored; plans, inventories,
configs, tokens and evidence are local and must never enter the public tree
or a commit. Every file in the public source, including hidden files, deploys;
there is no source ignore-file mechanism.

Final local acceptance observed **6 fixture tests**, **40 client tests**
(36 library + 4 CLI configuration), the real private staging/HTTP smoke,
**1 website lifecycle test**, **65 existing publication regressions**, and
**16 focused negative regressions** passing; focused Ruff passed as well.
All **14 preflight invocations** exited 1 with zero network connections.
The final lifecycle reproduced the byte counts and generations above; root
A was regenerated as 24 files / 50,344,065 bytes. Existing botocore/pytest
rewrite and multi-threaded-fork deprecation warnings remain visible, not
suppressed. These results establish local functional behavior, not the
separate visual/provider/deployed acceptance below.

No browser windows or cloud/public/production requests are part of these
commands. Visual appearance, real-provider permissions/compatibility, public
CDN behavior and deployed topology remain separate, unverified acceptance.

### Attached native development publication

`dev_instance.py` attaches to an **already-running** authorized native Dash
Overmind instance. It never starts/stops services, creates/drops a database,
imports destructive test fixtures, purges provider objects, or changes the
committed website tree. First provision the private fixture using Dash's
`scripts/setup_takeoff_e2e.py` and its documented descriptor/inspector contract.
From Takeoff run `cargo build --workspace`; from Dash start `just serve`, then
explicitly provision using `overmind run uv run -- python scripts/setup_takeoff_e2e.py
setup --instance dash --database dashdb` (with the system CA bundle in
`REQUESTS_CA_BUNDLE`/`AWS_CA_BUNDLE`). Use the actual instance/database when
different; never run setup against a persistent test/production database.
The Dash entrypoint is:

```sh
cd /home/reid/src/dash
descriptor=/home/reid/src/dash/scratch/takeoff/e2e/fixture.json
just takeoff-e2e "$descriptor" --help
just takeoff-e2e "$descriptor" --preflight-only
just takeoff-e2e "$descriptor"
just takeoff-e2e "$descriptor"  # second complete run, safely reusing warm content
```

The recipe consumes the explicit descriptor and creates fresh private
`scratch/takeoff/e2e/run-*/{work,evidence.json}` paths for every invocation.
It never implicitly sets up resources, migrates/resets a DB or publishes during
ordinary `just serve`. Read-only `--preflight-only` checks readiness and
authenticated selection; it does not prove provider upload compatibility
or create a deployment. `TAKEOFF_CLIENT_BINARY` overrides its default sibling
`target/debug/takeoff` with an absolute current executable.

Use that fixture's exact Dash root origin (not `/v0`), checkout and current
`takeoff` executable:

```sh
/home/reid/src/dash/.venv/bin/python tools/website_fixture/dev_instance.py \
  --dash-root /home/reid/src/dash \
  --dash-origin https://r2ware.127.0.0.1.nip.io:8444 \
  --descriptor /home/reid/src/dash/scratch/takeoff/e2e/fixture.json \
  --client /home/reid/src/takeoff/target/debug/takeoff \
  --run-dir /home/reid/src/takeoff/.scratch/attached-dev/run-unique \
  --evidence /home/reid/src/takeoff/.scratch/attached-dev/evidence-unique.json
```

Both output paths must be fresh and absolute; choose a new pair for each run.
Python requires `requests` (the Dash virtualenv already supplies it). The
descriptor and token file must be owned mode `0600`, without symlinked path
components. The token is read privately from the descriptor's token file or
`DASH_API_TOKEN`, passed only in the CLI environment, and never placed in public
source/config/evidence. Requests use the system CA bundle with normal hostname
verification; the current CLI uses Rustls native system roots (including the
installed local development CA). There is no TLS bypass. Inspector and readiness
checks run through `overmind run` from the explicit Dash checkout.

The scenario is A → repeat A → dry-run B → B → same-content rename → retained-A
rollback. Each successful push must say `published`. The runner obtains current
generations, admitted release/deployment IDs, canonical source associations and
missing-work plans from the versioned, fixture-scoped read-only inspector.
The manifest's `upload_id` is the client candidate identity, matched to the sealed
release's `candidate_id`; inspector deployment/release `upload_id` fields
identify the server upload row and are correlated separately.
It compares exact manifests and sealed-envelope snapshots. Explicit diagnostic
E2E readbacks check full public site/CDN lengths, SHA-256 and MIME, including
encoded/nested/empty/boundary files, aliases, removed-path 404s and
public/internal `release.json` separation. These body reads are runner checks,
not a normal server publication/reuse requirement.
Before rollback it fsyncs the generation-bound operation UUID into evidence.
Only the existing CLI implements bounded ambiguous-outcome recovery; the runner
does not retry pushes or invent another retry policy.

Warm shared CAS/provider reruns are supported without deleting content.
Repeat A must plan zero site/CDN payload and the CLI must complete with zero
blob/part uploads; B and rename may upload only genuinely missing content.
Evidence labels stored-plan byte sums **planned, not measured wire bytes**,
correlates CLI completion counts, and separates this run's single/multipart
coverage from earlier committed plans for the same owned fixture. A cold run
must establish single PUT and the 16 MiB + 1-byte two-part upload; a fully warm
run does not force artificial uploads. The existing isolated accounting suites
remain the proof of internal wire/request invariants, not this attached run.

The fixture target is single-writer during a run. Before/after generation,
deployment and immutable-history observations fail on a competing selection;
HTTP readback is bracketed by matching inspections. This detects races, not a
global lock or an atomic multi-request HTTP snapshot. JSON retains scrubbed
commands, inventories, inspections, per-path status/digest/MIME observations and
the failed phase if a prerequisite or operation fails. It contains no signed
upload URLs/headers or provider credentials. Keep failure evidence and the shared
runtime intact; an ambiguous outcome is not proof of failure. Use the recorded
deployment/rollback ID with `status`/same-identity recovery before more mutations.

On a failed upload, the runner takes a final read-only fixture inspection and,
when exactly one new deployment is correlated, diagnoses only its canonical
owned keys with authenticated checksum-enabled HEAD/GET and public CDN GET.
These diagnostics never retry uploads, complete/abort multipart work, or activate
a release. They record native checksum responses when present and independently
hash bodies for diagnostic E2E evidence; missing native checksum headers do not
establish a publication blocker.

Normal Dash completion, admission and reuse treat SHA-256 as content identity
for deduplication, comparing provider size, MIME and SHA-256 metadata against the
authorized producer's content-addressed inventory. They do not require a
provider-native checksum HEAD response or a whole-object verification GET.
Rollback retains its existing public CDN HEAD availability probes: retained
manifests have asset URLs, not provider size/SHA-256 metadata, so rollback adds
no metadata comparisons or schema. Existing upload checksum headers/protocol
remain in use where supported; this does not change the bucket policy, provider
backend or namespace. Full-body digest checks remain confined to explicitly
invoked diagnostics and E2E readbacks.

The first authorized native attempt reached real Spaces single PUT and
16 MiB + 1-byte multipart bytes, then failed under the former
`storage_checksum_unsupported` requirement: the endpoint omitted native
`ChecksumSHA256` on authenticated checksum-enabled HEAD and GET. Three completed
objects had exact full SHA-256/length and MIME through authenticated GET and
canonical CDN GET; the fourth key was absent when the client stopped. This
historical failure is not a current provider prerequisite under the metadata
identity contract, nor is it a passing native publication lifecycle.

The recorded failed deployment is `dfc4ca82-7440-4d68-bc81-e35b21c51b42`;
Task04's scrubbed native/summary/provider-diagnostic/provider-readback evidence
is under `.scratch/attached-dev/`. Under the current metadata-identity contract,
two actual Spaces-backed native runs passed A, repeat A, dry-run B, B, rename
and retained-A rollback, including exact site/CDN consumer readbacks. The first
completed run advanced generations 2–6; the second warm run advanced 7–11 and
planned zero site/CDN uploads for every push. Evidence:
`.scratch/attached-dev/evidence-metadata-native-{02,03}.json`.
The cloud-free lifecycle plus 65 regressions and 30 negative cases also passed,
with zero normal whole-object verification GETs.

For recovery, read the descriptor-scoped inspector first, then use `takeoff
status --deployment <recorded-id>` with that site's exact origin/target and
private `DASH_API_TOKEN`. A lost commit response must be recovered with the same
deployment ID; rollback uses `status --operation <recorded-uuid>` and the same
release/expected-generation/operation identity, not a newly invented UUID.
Only attempt commit when its prerequisites and persisted state permit it.
The exact local commands are in [Dash's recovery runbook](../dash/docs/external-releases.md#attached-native-acceptance-and-recovery).

`just down` / `just serve` stops/restarts the authorized Overmind group without
deleting `scratch/takeoff/{transfer,cdn,e2e}` or admitted site state. Private
receiver plans are process-local: status can persist `transfer_lost` (HTTP 409)
after restart, even though verified CAS bytes survive. This is not resumable
upload-session recovery. Inspect the old session and preserve cloud/failure
evidence before creating a fresh deployment that can reuse durable content.
Never reset the persistent DB or purge the provider
prefix to make a cold run pass.

Task05 exercised this real native lifecycle without another push: all 18 CAS
files and the three private ownership/descriptor/token files survived with
identical bytes/modes/inodes. The recorded deployment then became
`transfer_lost` on client status, still generation 0/no selected release.
Native Caddy startup was corrected to use its configuration directory so exact
loaded-vs-API-adapted equality holds immediately, before any reload. Receiver
inspect and trusted Dash HTTPS both returned 200; the final five-process
`DashNativeTask05Final` group remains running and system Caddy was untouched.

Cloud-free publication/regression remains a separate exact command from Takeoff:

```sh
python3 tools/website_fixture/publication.py --dash-root /home/reid/src/dash \
  --evidence .scratch/dash-dev-takeoffd/task05-publication.json \
  --regressions --negative-regressions
```

It creates/migrates/drops its own unique disposable DB and explicitly selects
current native binaries. It cannot establish real Spaces upload compatibility, public
CDN publication or deployed topology. Container entrypoint/artifact names are
outside this native migration; Cargo package names remain unchanged.

Task05 closure passed 96 Rust tests plus strict Clippy/workspace build, 9
attached-runner + 5 generator tests, 1 cloud-free website lifecycle + 65 existing
publication regressions + 16 negatives, and 178 scoped Dash native/Unix/Caddy/
bootstrap/restart cases. The exposed startup fix added 1 passing real-Caddy
regression. Both uniquely owned regression DBs were migrated/dropped; the
persistent DB was not migrated/reset. Exact commands/results and recipe/native
observations are retained in
`.scratch/dash-dev-takeoffd/task05-{summary,scoped,recipe,native,publication}.json`.
This is implemented regression/documentation closure, not full native
provider-backed acceptance.




## Command options

```sh
./target/debug/takeoff push DIRECTORY \
  --url https://r2ware.dev \
  --site my-site \
  --target live \
  --cdn-prefix 'assets/' \
  --cdn-prefix 'media/' \
  --concurrency 4
```

| Argument or option | Meaning |
| --- | --- |
| `DIRECTORY` / `--directory` | Existing source directory, default `./_site`. Either explicit form overrides `tool.takeoff.directory`; supplying both is an error. |
| `--url` | Dash root or `/api/v2` URL; overrides project and credential endpoints, then falls back to `https://r2ware.dev`. An explicit URL ending in `/v0` selects local staging. |
| `--site` | Site identifier, default current working-directory basename without normalization: 1–64 lowercase ASCII letters, digits, or hyphens; the first character must be a letter or digit. An invalid basename requires `--site` (or `tool.takeoff.site`). The website must already exist in Dash. |
| `--target` | Target identifier, default `live`. Dash enforces target existence, naming, and authorization. Local identifiers use the same general slug syntax as sites. |
| `--cdn-prefix` | Repeatable literal source-relative prefix, replacing the entire configured/default list. Default list: `["assets/"]`. Matching files become CDN assets. This is not a glob. |
| `--no-cdn` | Override configured/default prefixes with `[]`, keeping every file site-local. Conflicts with `--cdn-prefix`. |
| `--concurrency` | Positive integer, default `4`. Bounds concurrent multipart part uploads; it does not make all site-file uploads parallel. |
| `--dry-run` | Read-only Dash comparison; prints JSON paths and missing byte count, without uploads or deployment creation. |

Use `/` in prefixes and include a trailing slash when you mean a directory: `assets/` matches files inside that directory; `assets` also matches names such as `assets-old/logo.png`. Prefix matching is case-sensitive. Prefixes must be nonempty safe relative-path prefixes; absolute paths, traversal, empty components, backslashes, and NUL are rejected.

## Inspect and recover publication

These authenticated Dash-only commands share `project.toml` `[tool.takeoff]`
URL/site/target resolution with push, but need no source directory. They print JSON to stdout.
IDs and recovery commands go to stderr before commit/rollback effects:

```sh
./target/debug/takeoff releases --site my-site
./target/debug/takeoff status --deployment "$DEPLOYMENT_ID"
./target/debug/takeoff commit --deployment "$DEPLOYMENT_ID"
./target/debug/takeoff rollback --release 123 --expected-generation 7
./target/debug/takeoff status --operation "$ROLLBACK_OPERATION_ID"
./target/debug/takeoff rollback --release 123 --expected-generation 7 \
  --operation-id "$ROLLBACK_OPERATION_ID"
```

Except for the first example, these examples assume configured URL/site/target.
Set `DEPLOYMENT_ID` and `ROLLBACK_OPERATION_ID` to the UUIDs emitted by that
specific operation; release `123` and generation `7` are illustrative values
to replace with inspected values, not defaults.
`releases` reports retained IDs, presence/selection flags and the current
selection/generation snapshot. Rollback requires an explicit retained release
and the expected generation from inspection. The client generates a UUID unless
`--operation-id` is supplied; it prints the complete identical retry command
before submission. Never change its target/release/generation on retry.
`commit` retries only that existing deployment, without scanning or uploading.
It does not resume incomplete upload work.

`status`, `commit` and `rollback` separate `historical_outcome` from
`current_selection`. A committed outcome records success at the time of the
operation, even if a newer release is now selected. `current_selection` is a
separate snapshot, not an atomic promise; `null` means inspection was unavailable.
Status can report planned/admitted/prepared work without claiming success.
Status exits zero on a successful query; commit/rollback exit zero only for
recorded committed success. Rejection, expired/conflicted state, and unknown/
unresolved outcomes exit nonzero. Credential revocation remains authoritative.

After an ambiguous commit/rollback response, automatic recovery performs one
status query. Proven planned/admitted/prepared state (or an uncreated rollback)
permits one same-identity retry, followed by one final status query if needed:
at most two mutation attempts and two status queries, 30 seconds per request.
It never creates a replacement deployment/rollback or repeats upload work.
If status is unavailable/unresolved, the error retains the ID and a complete
status command; rollback also printed its identical retry command. Restore the
prerequisite and inspect/retry that operation. A failed connection does not prove
the site is unchanged. No token, capability or recovery record is written to disk.

## File routing and upload counts

- Routing depends only on the effective CDN-prefix list (CLI, config, or default `["assets/"]`), never file size. Files outside every CDN prefix are site files.
- Site files may be **up to and including 16 MiB**. Larger files outside every CDN prefix fail the entire push before any network requests or uploads. Add a matching prefix or reduce the file size; there is no automatic CDN fallback.
- CDN assets up to 16 MiB use a single upload. Larger assets use 16 MiB multipart parts, with a smaller final part when needed. Transient failed parts can be retried without resending accepted parts.
- The streaming scan computes whole-file SHA-256 values and, for multipart assets, per-part SHA-256 values. Dash supplies checksum-locked storage upload headers; modified upload bytes are rejected by storage.
- Identical site-file bytes are uploaded once even when several source paths contain them. Each path remains in the inventory.
- Existing CDN assets matching the content-addressed key, size, SHA-256 metadata and MIME can also be reused without downloading their bodies. This trusts authorized producers' content identity, not independent integrity verification. Identical bytes under different filenames can require separate uploads.

The success summary reports:

- **Site files:** the number of site-file paths in your inventory.
- **Blobs uploaded:** the number of unique site-file contents uploaded during this push.
- **CDN assets:** the number of resolved CDN asset paths, including reused assets.
- **Multipart chunks:** the number of completed multipart parts, not upload attempts.

**Takeoff does not rewrite HTML, CSS, or asset references.** Classifying a file as a CDN asset does not automatically update references to that file in your site. Dash resolves canonical CDN URLs for the selected site's server-configured storage environment.

A source file named `release.json` is allowed and is treated as ordinary public content, not release metadata.

## Updating your files

Edit, add, rename, or remove files in your source directory, then push again. Each release or local candidate contains exactly that push's site-file inventory. Removed files are absent from the new inventory; older releases or candidates remain unchanged. Renaming a site file with unchanged bytes can reuse its existing content. Only missing content is uploaded.

## Source requirements

- Use regular files and directories only. Symlinks, sockets, FIFOs, and other special files are rejected. The source directory itself cannot be a symlink.
- Filenames must be valid UTF-8 and produce safe relative paths. Literal backslashes, traversal components, and other invalid wire paths are rejected.
- Empty files are supported. Empty directories, file ownership, and original permissions are not preserved.
- Keep source files unchanged during a push; changed upload bytes or sizes cause failure.
- Everything under the source directory is input, including hidden files. There is no ignore-file option. Do not include secrets or unrelated files.

## Handling failures

The client writes errors to standard error and exits with status `1` on a failed push. Argument errors also exit nonzero. A successful Dash exit requires a `committed` response with a positive release ID and a manifest matching the source inventory, client upload ID, and server-resolved CDN assets. A successful explicit local exit means only that a candidate was staged and its manifest matched the plan.

Site-blob, single CDN PUT, and individual multipart-part uploads retry only
HTTP 5xx, connection-reset, or interrupted request-body transport failures,
with **three total attempts**.
Backoff is 250 ms before attempt 2 and 500 ms before attempt 3 (500 ms cap;
750 ms total deliberate waiting per failed upload). Bodies/responses are
closed before waiting. Each retry reopens the source, verifies its size and
the intended whole-file/slice SHA-256 against the scan, then seeks back to
stream exactly that slice. Changed or shortened sources fail without another
request. Keep sources unchanged throughout; storage still verifies the streamed
checksum, including changes racing the local recheck.

Site blobs and single PUTs remain sequential; multipart retries occupy their
existing bounded worker slot. Successful parts are never resent and a failed
part does not initialize another multipart upload. HTTP 4xx (including auth,
checksum, and validation failures), local source/validation errors, and missing
part ETags are terminal. Deployment creation and multipart completion are **not**
automatically retried. Commit/rollback use the bounded status-aware same-identity
recovery above, not upload retries. Discovery SDK attempts remain separate.

For a definite pre-publication upload/source failure, fix the cause and start a
fresh push to reuse verified content. For an ambiguous publication, first use
the emitted status/commit or identical rollback command, not a replacement push.
Lost deployment-creation responses are not retried; without a received deployment
ID that invocation never advances to uploads or commit.

### Transfer-service restarts

Private transfer plans and capabilities are process-local, not resumable.
After a private service restart, Dash checks the persisted deployment binding
against the private plan registry. Authoritative plan loss closes a still-planned
deployment with HTTP `409` / `transfer_lost`; a timeout or unavailable service
does **not** establish loss. Start a fresh push to reuse durable verified blobs.
Old blob URLs, local CDN tokens, and multipart capabilities are not resurrected
from files on disk. Already admitted/activating/committed Dash work retains its
persisted publication state and is not invalidated just because Rust restarted.

One private service exclusively owns each transfer root. Startup removes only
abandoned `work/` contents without following links. In-progress blob streams use
anonymous temporary inodes and leave no reusable partial blob after a crash.
Verified CAS and all visible `staging/` envelopes are preserved: an envelope can
be evidence needed for unresolved Dash publication, even when no private plan
survives. Rust does not decide which release is active or collect these roots.

Blob installation verifies size/SHA-256, syncs the inode, creates its immutable
no-replacement CAS link, then syncs its containing directory; newly created
ancestor directories are synced too. Finalization copies verified CAS content
into an isolated work envelope, installs/syncs the exact `public/` files, then
installs/syncs internal `release.json`. It revalidates the envelope, syncs all
files and directories bottom-up, renames without replacement into `staging/`,
and syncs both destination and source directories before recording in-memory
completion or returning success. A visible envelope left by a failed directory
sync is revalidated and synced on a same-process retry, never blindly replaced.
Rename visibility alone is not a power-loss guarantee. Roots must already be
durably provisioned by the operator, and the underlying filesystem/storage must
honor syncs. Local SIGKILL/restart tests do not prove physical power-loss safety.

### Private Linux deployment boundary

`takeoffd` requires disjoint `--root` / `--cdn-root` directories and
exactly one listener: `--listen 127.0.0.1:8788` for explicit local `/v0`
staging, or `--socket /run/takeoff/transfer.sock` for Dash deployments.
TCP remains loopback-only. Unix HTTP creates a `0660` socket in an
operator-provisioned real directory owned by its runtime UID with no access
for other users (deployment uses `2750`). It refuses foreign/non-socket/live
entries and recovers a stale owned socket only after locking its transfer root. It opens
no TCP listener. The Unix transport is internal to Dash, not another CLI URL.

Dash's existing service definitions run Rust as a dedicated non-root UID with
no network namespace connectivity and only three writable mounts: transfer,
local-CDN cache, and private socket directory. Dash web/worker mount transfer
and socket directories read-only and use `DW_EXTERNAL_SYNC_TRANSFER_SOCKET`;
they retain admission, database and Caddy authority. Newly completed candidates
grant the admission group directory `0750` / file `0640` access; incomplete
temporary/CAS file inodes remain `0600`. No recursive startup permission repair
is performed. Existing storage must pass the explicit writers-stopped migration.

Caddy has a distinct non-root UID, read-only site mounts and group-readable
sealed public files. Internal envelope `release.json` is owner-only `0400`;
ordinary website `public/release.json` remains public content. Caddy's view of
Dash staging is masked, preserving unrelated restricted-rsync ACLs without
exposing private email bodies; those bodies never enter sealed public roots.
Rust has no admitted-release, target-pointer or Caddy-admin mount.

See Dash's existing [storage ownership guide](../dash/docs/storage-ownership.md)
and [external release operations](../dash/docs/external-releases.md)
for initialization, static artifact/image commands and stopped-writer migration.
These sibling-checkout links assume Dash is checked out at `../dash`.
The durable local Docker/CLI acceptance is
`testdb/test_external_sync_topology.py`; it uses only explicit local images,
disposable mounts/database, normal Unix/loopback endpoint configuration and the
existing S3 fixture. Local acceptance is not deployed-topology or real-provider
approval; those rollout gates remain open.

### Private transfer resource limits

`takeoffd` accepts normal deployment configuration flags (all positive):

| Flag | Default | Scope |
| --- | ---: | --- |
| `--max-manifest-bytes` | `2097152` (2 MiB) | JSON/control-body bytes, bounded before deserialization |
| `--max-pending-plans` | `128` | Registered plans, including finalized plans awaiting explicit cleanup |
| `--max-concurrent-uploads` | `16` | Active site/single/part body streams and local multipart assembly |
| `--max-temporary-bytes` | `10737418240` (10 GiB) | Reserved private temporary/candidate payload bytes |
| `--plan-ttl-seconds` | `3600` | Maximum private plan lifetime |

Admissions are atomic and nonblocking: plan/upload count exhaustion returns
`429`, and byte exhaustion returns `413`, before creating the bounded files or
reading their request bodies. Each transfer root's exclusive Linux `flock`
excludes a second service process, including during startup recovery.

The byte model counts actual new file payloads, not logical CAS references:

- Each site-blob or local single-object stream reserves its entire declared
  size before opening its anonymous inode. Failed/disconnected/cancelled streams
  release only after that inode closes. Verified CAS and installed CDN objects
  are durable caches, outside this **temporary** quota; provision their durable
  storage separately. Shared CAS hashes are not charged once per reference.
- Each distinct missing local multipart object reserves twice its declared
  whole-object bytes before its multipart directory or capability is created.
  Reused objects and duplicate logical references do not add reservations. This
  conservative reservation covers accepted parts plus simultaneous replacement
  parts, or accepted parts plus one assembled output under the exclusive
  multipart gate.
  It remains reserved until plan cleanup, including after successful completion.
- Finalization reserves the sum of copied site-file sizes plus exact serialized
  internal metadata and its newline before creating candidate work. Copies of
  an aliased CAS blob really allocate separate files and are counted separately.
  A charged candidate owner transfers this reservation to retained state when
  publication makes the candidate visible, even if a
  post-rename sync reports failure. Failed candidate cleanup keeps its charge
  unavailable until restart rather than advertising potentially occupied bytes.
- Startup scans every retained visible candidate's regular-file lengths,
  including truncated metadata, before admitting new allocations. It never
  trusts a manifest to determine size or reconstructs capabilities from it.
  A lower configured quota may start already over capacity; no additional
  positive-byte reservation is then accepted. Unknown candidates remain evidence,
  not automatic garbage-collection targets.

These are reserved file-content bytes, not filesystem block/inode/directory
overhead or a total-disk quota. Use filesystem capacity controls in addition.
Dash separately accounts its own staging/admission copies and provider work;
direct presigned Spaces traffic does not traverse Rust, and these private
stream slots are not a claim to limit provider wire concurrency.

Expiry revokes capabilities and interrupts stalled body reads at the deadline.
A single service-owned reaper runs every 30 seconds, drains expired lifecycle
operations, removes their private multipart work and registry/capability metadata,
then releases pending reservations. Failed removal remains revoked and charged
for retry; it cannot advertise potentially occupied bytes as free capacity.
Visible candidates remain charged and preserved for unresolved publication.
Dash can shorten a private plan deadline with the internal
`x-deploy-expires-at` Unix-seconds header on `POST /v0/plan`; it cannot extend the
configured maximum. New/continuing operations reject expiry with `410`.

`DELETE /v0/plans/{uuid}` is the trusted private terminal-cleanup boundary:
it first closes authorization, interrupts pending streams, waits for outstanding
writes/finalization to close, then removes that exact candidate and multipart work
before releasing reservations. It returns `204` idempotently for unknown/closed
IDs, and can clean that exact retained UUID after restart without resurrecting
authorization. Cleanup continues if the DELETE caller disconnects; storage
failure returns an error and retains ownership/charges for retry. Dash must use
this only after resolving whether its candidate is still required; Rust never
selects, evicts, or deletes an active Dash release.

Private startup still clears only abandoned `work/` (including accepted local
multipart parts); it never sweeps visible `staging/` envelopes by age. Dash's
five-minute cleanup closes exact known private/provider IDs. Confirmed terminal
unadmitted session metadata expires one day after its original deadline; admitted
mappings and historical publication outcomes are preserved. Unknown provider
UploadIds lost before persistence are **not** inferred from prefix/key/age:
they can outlast application expiry under the operator-managed one-day multipart
lifecycle policy. Local lifecycle emulation does not establish live Spaces policy
configuration or its compatibility with other producers.

### Retained releases and private CAS collection

Dash's existing five-minute cleanup also retains the newest **five releases per
target**, plus older selections, prepared rollback pins, unresolved activation
candidates/prior roots, and immutable roots referenced by the actual loaded
Caddy configuration. Unavailable or unrecognized edge state prevents collection.
Inspect retained IDs before rollback; recorded historical success does not pin
its old release forever.

Collection holds preparation, ordered site-publication and shared edge locks
through mark/delete and the CAS snapshot. A durable exact-release deletion
journal survives interruption; unknown numeric envelopes remain evidence.
Collected uploads cannot be admitted again, while committed operation outcomes
remain queryable. Only exact known obsolete candidates/staging/releases are
removed; shared blobs remain rooted by retained releases and live pending sessions.

Trusted Dash calls `POST /v0/gc` with `{"blobs":["<sha256>", ...]}` and receives
`{"deleted_blobs":[...]}`. Rust merges those roots with open private plans and
validated visible candidates, excluding preparation, blob installation and
finalization while it marks/deletes descriptor-relative owned CAS files and syncs
their parents. Invalid candidate evidence fails closed; exact-ID cleanup must
resolve it before collection. After a restart no private capability is recreated.
Read-only inspection is only a snapshot and creates no GC root.

This endpoint has the same **private, trusted-only** boundary as `/v0/plan`;
it neither decides publication nor deletes CDN objects. Existing control-body
limits also bound a GC request: an oversized root snapshot is rejected without
CAS deletion, not split into independently unsafe partial root sets. The collector
does not change provider multipart lifecycle or production bucket policy.

### Dash publication restarts

Dash durably installs its own staged/admitted envelopes before activation.
Under the site lock it persists activation intent and prior selection before
changing Caddy/pointers, then records generation and outcome. Before accepting
conflicting publication work after restart, Dash revalidates the candidate,
actual target pointer and loaded Caddy configuration. It either proves and
records success, restores the prior edge and permits the same admitted commit,
or retains an explicitly unresolved intent that blocks unsafe progress.
Unavailable edge, disabled target, or corrupt/missing candidate needs its real
prerequisite restored; deleting evidence is not recovery.

A committed result records historical success, not a promise that the release
is still selected. Repeating that commit after a newer publication never
reactivates it. A lost response alone proves neither success nor failure;
retain the emitted ID and use the status/commit or identical rollback commands
above. Only a separate current-selection snapshot identifies what is live.

The durable local Linux failure matrix lives in Dash
`testdb/test_external_sync_client.py`, using the same actual CLI/private Rust,
Dash HTTP, disposable PostgreSQL, loopback S3 and real Caddy fixtures as repeat
publication. It covers CAS/candidate/admission/activation/outcome interruption,
independent and combined process restart, maintenance ownership after lost
acknowledgements, competing publication/rollback/retention and exact deletions
from the next served release. Real Caddy validation/load rejection preserves
the previous selection until the same deployment can complete safely.
These checks require no cloud credentials and establish process-restart behavior,
not physical power-loss durability or live-provider/deployed-topology acceptance.

| Error or symptom | Action |
| --- | --- |
| Dash API key required | Set `api_key` in `~/.config/dash/credentials.toml` or export `DASH_API_TOKEN`, or use the explicit `/v0` URL for a local service. |
| Connection refused | Check the URL and whether the endpoint is available. |
| Site or target rejected | Check the identifier, target configuration, and token authorization. |
| Symlink or special-file error | Replace the unsupported entry with regular files. |
| File exceeds 16 MiB outside every CDN prefix | Add a matching prefix or reduce the file size, then push again. |
| Source changed or integrity check failed | Keep the source stable, then push again. |

## HTTP protocol

Normal pushes use the Dash root's `/api/v2/websites/{site}/sync` API:

1. `POST /deployments` sends `{manifest: {version, site, target, upload_id, files, assets: [], cdn_blobs}}`. Site files carry path, size, and SHA-256; CDN blobs also carry content type and, above 16 MiB, the ordered per-part SHA-256 hex digests. The upload ID is client-generated.
2. The plan returns a deployment ID, missing site blobs, resolved assets, and single/multipart upload descriptors. Every storage PUT uses its descriptor's signed headers, including the SHA-256 checksum. Dash bearer credentials are attached only to Dash API requests, never to storage PUTs.
3. `PUT /deployments/{id}/blobs/{sha256}` streams missing site content. `POST /deployments/{id}/multipart/complete` sends the existing plan ID, storage upload ID, key, whole-file SHA-256, and ordered part numbers/ETags.
4. `POST /deployments/{id}/commit` returns `{manifest, release_id, state: "committed"}`. The six-field returned manifest retains the client upload ID; the positive integer release ID is Dash's independent admitted-release identifier. The client checks the manifest against the source inventory and planned canonical asset URLs.

Before any upload, the client's plan-acceptance boundary checks upload descriptors,
the complete resolved CDN inventory (including reused objects), and missing site
blobs against the scanned sources. A rejected plan starts no transfer.

The local `/v0` API retains its site/target/file-role plan request, plan-scoped blobs, filesystem-backed CDN stand-in, multipart completion, and staging finalization semantics. A single private service can hold independent site and target plans; blob writes remain bound to each plan's inventory.

Dash's read-only planning uses `POST /v0/inspect` internally with the same site/target inventory but only `SiteFile` entries. It returns `{missing_blobs: [{sha256, size}]}` after validating the inventory and verifying cached content. Inspection creates no saved plan, staging root, multipart work, or CDN objects; corrupt cached bytes are errors, not reusable content or silent misses.

`GET /v0/plans/{id}` returns `204` only for an unexpired open plan registered
in the current process, `410` when still registered but closed/expired, otherwise
`404`. Candidate files are never treated as authority to recreate a lost plan,
token, accepted part, or completed operation.

## Reproduce local acceptance without cloud access

From the Takeoff checkout, after implementation is complete:

```sh
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo build --workspace
./target/debug/takeoff --help
./target/debug/takeoff push --help
./target/debug/takeoff releases --help
./target/debug/takeoff status --help
./target/debug/takeoff commit --help
./target/debug/takeoff rollback --help
./target/debug/takeoffd --help
```

Use the [Dash local acceptance recipe](../dash/docs/external-releases.md#final-reproducible-local-acceptance)
for the explicit unit/filesystem/database suites and the durable real-process
publish → unchanged repeat → rollback → restart/recovery smoke. It provisions
only an owned `dashdb_test_*` database and uses existing fixtures, actual binaries,
loopback services and explicit inert storage credentials. Linux x86-64, GDB with
Python support and local PostgreSQL/Caddy are required for the crash matrix.
The separate topology case additionally requires preexisting local Docker images;
it never pulls them. No temporary verification script, production hostname,
public debug endpoint, runtime gate or cloud credential is required.

The [phase-1 evidence](.scratch/takeoff-phase-1/tasks.md#task-12-observed-implementation-and-evidence--2026-11-01)
records exact commands/results, fixture sizes and categorized requests, crash
outcomes and permissions. Local fault tests observe process restart and honest
sync ordering, not a physical power cut, a cross-system atomic transaction, or
real Spaces/public-CDN/deployed-topology acceptance. The
[remaining rollout gates](.scratch/takeoff-phase-1/plan.md#remaining-rollout-gates)
stay open; phase 2 is separate.

## Help

```sh
./target/debug/takeoff --help
./target/debug/takeoff push --help
```
