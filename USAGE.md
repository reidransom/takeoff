# Using the Takeoff client

## Website protocol v1

Takeoff is still in testing. Build the core, client, daemon and Dash together
from matching checkouts; there is one current website protocol, v1.
Every request declares `X-Website-Protocol-Version: 1`, including binary PUT and
bodyless requests; JSON bodies also declare integer `version: 1`. Other revisions
and mixed schemas fail closed without downgrade, aliases or replacement retries.
The Dash `/api/v2` URL namespace is independent of this website protocol revision.
Rebuild and restart the daemon as well as the client when changing the protocol.
Preserve unresolved operation IDs and evidence; do not clear testing state or
allocate replacement operations to conceal an unknown outcome.

`--target` still selects the project configuration environment. `--branch`
overrides configured `branch`, then the current Git branch. Git `main` publishes
to external `main` without an override; it does not select a storage environment.
Branches must already exist and be enabled. Obsolete `live`, unknown and disabled
branches are rejected rather than mapped to the site's default branch.
The stored `Site.default_branch` controls the primary website/custom-domain URL;
`main` is only the initial value, not a routing or CLI fallback.
Only Dash `committed` plus `succeeded`, with the original complete identity and
generation `expected_generation + 1`, is publication success. Upload completion
is not success. Inspect the original ID after transport loss, then explicitly
recover that same operation if authorized. Historical reads preserve original
manifests/outcomes and `original_evidence`; they are not new publication inputs
or current edge-health assertions, and historical IDs cannot be recovered.
Legacy upload history may preserve one UUID as both operation and upload ID
when sealed `original_evidence` identifies it; new revision-1 operations still
require distinct identities. Never replace a historical UUID to satisfy a
current-operation constraint.

For example, an existing external site `example` with its initial default `main`
needs only an environment connection in a local Git `main` checkout:

```toml
[takeoff.dev]
url = "https://dash.example.test"
site = "example"
```

Run `takeoff-dev --target dev` after preparing the selected directory (default
`./_site`); no subcommand or publication-branch override is needed. Create
`preview` in Dash first, then use `takeoff-dev --target dev --branch preview`.
Default publication serves the primary URL and configured custom domains; preview serves its distinct branch
URL without changing the default release/generation. A non-main stored default
is not inferred from the environment: configure its exact branch explicitly.

HTTP 426 means incompatible protocol; 422 means malformed/mixed fields;
409 `branch_unavailable` rejects obsolete `live`, missing or disabled branches.
409 `historical_operation` makes a migrated original ID read-only. None is an
instruction to downgrade, alias to main, create a branch, or allocate a new
operation. Deliberate historical selection uses a fresh revision-1 rollback ID
and unchanged retained release ID/current generation. The dashboard provides
list/state/create/disable only; activation, rollback and recovery are API/CLI
operations. Default disable/delete is forbidden.

Package versions do not identify the wire contract. Confirm actual artifact
revision and checksum against the matching Dash build before installation.
Remote publication and deployment require separate authorization.


Takeoff scans your build, hashes site files, and uploads missing content through
takeoffd, and asks Dash to publish. It prints `published` and exits zero only
after Dash returns a matching manifest and durable `committed` / `succeeded`
outcome. Transfer completion alone is not success; takeoffd does not publish.

The final line identifies the site, branch, committed release, authoritative
live URL, and distinct CDN objects uploaded versus reused. Reuse means exact-key
HEAD existence, not remote integrity verification. The URL comes from existing
authenticated website metadata before any upload is created; it is not inferred
from a hostname or checked by extra CDN requests. Takeoff publishes prepared
bytes unchanged: it never runs a builder, cdnware, or an HTML alignment pass.
Rebuild separately after source changes.

New CDN objects are created with a signed `x-amz-acl: public-read` header on
single-object PUT and multipart initiation. This grants anonymous asset delivery
while retaining the owner's full control; private website inputs do not use this
CDN upload path. The provider account must permit this object ACL.
Existing exact-key objects remain HEAD-only reuse: Takeoff neither inspects nor
repairs their ACLs. An existing private object can therefore be reused successfully
while its public URL returns 403. Correcting that object's permissions is a
separately authorized operator action, not a deployment probe or automatic repair.

Happy runs need no status/recovery command. Failures retain upload, manifest and
operation IDs, with shell-quoted inspection and explicit recovery commands using
the invoked executable, selected target, resolved site/branch/URL, and credential
environment name (never its value). `--api-key-env NAME` explicitly retains that
credential selection when replaying a diagnostic. Inspect pending/unknown
outcomes before choosing explicit same-identity recovery; never blindly repeat
publication mutations.

The matching Dash checkout provides `scripts/test_prepared_publication.sh` for
the complete local prepared-site proof. Build this client/daemon and cdnware
first, then select the cdnware executable with `CDNWARE_BIN`. The harness uses
offline Jigyll/cdnware preparation, disposable TestConfig storage/database and
local Caddy/provider services in a loopback-only network namespace. It measures
the full unchanged publication interval separately from legitimate browser
GETs, and isolates the deliberately accepted wrong-existing-byte case. It does
not restart development services or publish a real website.

`cargo build --workspace` builds the client at `target/debug/takeoff` and the
private transfer service at `target/debug/takeoffd`. Use the Cargo package
names `deploy-client` and `deploy-server` for package-specific builds and tests.

Run `just build` to build only the optimized client at `target/release/takeoff`
with the checked-in dependency lockfile. Requires Just and Rust/Cargo.

## Independent Docker images

Build the images from this checkout with Docker, BuildKit/buildx, and a working
Docker daemon. You don't need a Dash checkout, host binaries, Rust on the host,
or a prod runner. The build context contains only `Cargo.toml`, `Cargo.lock`,
`crates/`, `Dockerfile`, and `.dockerignore`. It excludes host `target/`, Git,
scratch files, website output, and credentials.

```sh
docker build --target test --tag takeoff-test:local .
docker build --target takeoff --tag takeoff:local .
docker build --target takeoffd --tag takeoffd:local .
```

The `test` target runs locked workspace tests and strict Clippy for the
workspace and all targets. An explicit musl target keeps host procedural macros
on the builder's native toolchain. It builds the standalone native tooling at
`/out/xtask`, outside compiler cache mounts, for extraction and Unix/TCP probes.
Neither probes nor runtime images need Python.

Docker can reuse a passing test layer when inputs haven't changed. To rerun
the checks while keeping compiler and download caches:

```sh
docker buildx build --load --no-cache-filter test \
  --target test --tag takeoff-test:local .
```

Both runtime targets share one locked release build of `takeoff` and
`takeoffd`. The builder pins Rust 1.90.0 on Debian Bookworm by multi-platform
image digest. It derives the matching musl target from `rustc -vV` and builds
static musl Linux executables with `--target`. Rust's self-contained linker
inputs avoid loading host glibc NSS modules during hostname resolution.
The existing `renameat2` interface is unchanged.

The build strips release symbols. Before packaging either binary, `readelf`
checks that it has no ELF interpreter or dynamic-library dependency. Cargo
registry, Git, and architecture-specific musl caches are build-only
mounts. The `scratch` runtime images have no shell, package manager, source
tree, or compiler.

Builds default to the builder's platform. Use `--platform` to select another
supported Linux platform, with a native builder or suitable emulation.

### Client image

`takeoff:local` runs `/takeoff` as UID/GID `65532:65532` in `/work`. Mount the
project read-only. Use your host UID/GID if the default user can't read it:

```sh
export DASH_API_TOKEN='your-api-token'
docker run --rm --user "$(id -u):$(id -g)" \
  --mount "type=bind,src=$PWD,dst=/work,readonly" \
  --env DASH_API_TOKEN \
  takeoff:local --site existing-site --branch main --dry-run
```

Remove `--dry-run` to publish. The mount includes `project.toml` and `./_site`,
but neither enters the image build. Pass `--site` unless you've set it in
configuration. Otherwise Takeoff uses the container directory name, `work`,
instead of your host project name. Set `--branch` or configure `branch` when
the mounted directory has no usable Git branch.

Docker resolves bind paths on the daemon host, which may differ from the CLI
host. For a remote daemon, put the files there or use a populated Docker
volume. Pass tokens at runtime, never as build arguments.

The client uses Rustls and the image's native CA roots, including
`/etc/ssl/certs/ca-certificates.crt`. It won't trust a development CA just
because the host does. For private HTTPS origins, mount a readable PEM bundle
with the required public and private roots, then select it with `SSL_CERT_FILE`:

```sh
docker run --rm --user "$(id -u):$(id -g)" \
  --mount "type=bind,src=$PWD,dst=/work,readonly" \
  --mount "type=bind,src=$PWD/ca-bundle.pem,dst=/certs/ca-bundle.pem,readonly" \
  --env SSL_CERT_FILE=/certs/ca-bundle.pem --env DASH_API_TOKEN \
  takeoff:local --url https://dash.example.test --site existing-site --branch main --dry-run
```

Keep any public roots needed for CDN or provider HTTPS requests in that bundle.
The client has no TLS-verification bypass, and the image has no
`update-ca-certificates` command.

### Private daemon image

The daemon writes directly into shared website storage through
`--sites-root /sites`, separately from private unfinished-transfer storage at
`--root /transfer`.
Each deployment occupies `<website>/builds/<deploy_id>` in that shared root.
Dash parses and publishes this same public/private build in place and owns its
retention; the daemon never removes a completed build as temporary transfer data.

The image runs `/takeoffd` as UID `1000`, GID `1000`, matching Dash's default
application identity. Compose uses the same `APP_UID:APP_GID` for both processes
so Dash can retire sealed mode `0550` build directories without root or extra
capabilities. Their environments, networks and privileged mounts remain separate.
Dash's
`compose/{prod,stg}/sync.yml` mounts the existing `./sites` at `/sites`, matching
Dash web/worker's `./sites:/srv`, and mounts private `./sync-sessions` at
`/transfer`. There is no separate handoff tree, namespace, retention handshake
or copied publication root.

Runtime configuration requires explicit Dash origin, provider endpoint/bucket/region,
and trusted CA bundles. Dash derives the origin and provider settings from its
existing application and storage configuration. Service authentication uses only the
service secret; authorization policies and persisted session bindings contain no
service identifier or provider profile. Session records from the previous contract
are rejected at startup rather than silently migrated. The daemon reads credentials only from
`TAKEOFF_DASH_SERVICE_SECRET`, `TAKEOFF_PROVIDER_ACCESS_KEY`, and
`TAKEOFF_PROVIDER_SECRET_KEY`; there are no credential-file or secret CLI flags.
Dash supplies these from `DW_WEBSITE_SERVICE_SECRET`, `DW_SPACES_ACCESS_KEY_ID`,
and `DW_SPACES_SECRET_ACCESS_KEY`, respectively. Secrets are supplied only at
runtime, never baked into either image or passed as build arguments.
Missing or untrusted Dash readiness fails startup; there is no unauthenticated
receiver. Generic website API calls use `X-Dash-Service-ID` and
`X-Dash-Service-Authorization`.

Preserve the credential-free TLS-SNI egress boundary: only the configured
Dash/provider names may leave the isolated bridge. PostgreSQL and Caddy
administration have no route, credentials or mount in the daemon. Dash/Caddy
public `/v1/*` routing reaches the authenticated daemon directly; Flask never
proxies upload bytes.

The image opens no TCP port and does not repair host permissions. Provision
`./sync-sessions` and `./sync-run` as private mode `0700` directories owned by
the selected daemon UID. Provision shared sites/build parent directories so
that the daemon can allocate new builds, Dash can parse/retain them, and the
edge can read only public output through the shared application GID; do not
change ownership or recursively chmod unrelated existing sites or keys.
Pass service/provider secrets through the daemon environment, not mounted files.
Keep both transfer and sites storage across container replacement; durable
session identities survive restart. SIGINT and SIGTERM drain active HTTP
requests. A CLI URL is an authenticated HTTP origin, not a Unix path.

The normal native launcher uses ordinary source-built `target/debug` executables;
the scratch container needs the explicit static Linux artifact. Do not substitute
a host-glibc dynamic binary into a scratch image.

To use the binary in another image, copy it from a runtime image of the same
architecture, for example
`COPY --from=takeoff:local /takeoff /usr/local/bin/takeoff`. Supply native CA
roots in the client image too. Copying the binary does not copy its certificate
bundle or runtime user.

### Forgejo image automation

`.forgejo/workflows/docker.yml` tests, builds, and smoke-tests the images on
version-tag pushes or manual runs against an existing version tag. Neither
workflow builds PRs, `main` pushes, or manual branch runs.

The local image tags are `takeoff-test:sha-<full-commit>`,
`takeoff:sha-<full-commit>`, and `takeoffd:sha-<full-commit>`. To run the same
smoke test locally:

```sh
sh tools/run_image_tool.sh takeoff-test:local docker-smoke \
  --test-image takeoff-test:local \
  --client-image takeoff:local --daemon-image takeoffd:local
```

The smoke test requires a ready Docker daemon and all three source-built images
already present on that daemon. The extraction helper copies `/out/xtask` from
a labeled, never-started container and runs it on the native Linux runner;
no host Rust is required. It preserves `DOCKER_HOST`, contexts, and TLS settings.
With host Rust, the equivalent command is
`cargo run --locked -p xtask -- docker-smoke --test-image takeoff-test:local --client-image takeoff:local --daemon-image takeoffd:local`.
Default workspace tests do not invoke Docker.

Image smoke checks nonroot image metadata and executes the real client and daemon
`--help` entrypoints without network access. It does not claim upload or publication
coverage. Authenticated Unix/TCP publication is exercised by the owned local Dash
boundary fixture, not an unauthenticated Docker staging protocol. Failed commands
print owned container logs; cleanup verifies unique ownership labels.

Register an isolated runner with the label in repository variable
`DOCKER_RUNNER`, which defaults to `takeoff-docker`. Its job environment needs
Docker CLI and daemon access, Bash, and Node compatible with the
checkout action's Node 20 runtime. Image smoke, packaging, and publication use
the source-built native tooling; no host Python or Rust is required. A remote
`DOCKER_HOST` works too.
Don't use the generic `docker` label. It can select a shared runner without
Docker installed, or a prod runner. Docker access is privileged, so keep this
runner separate from prod and give it no Dash or deployment access.

Registry publication requires a manual dispatch with `publish=true`. The
default is `false`. Select an existing version tag that starts with `v` and a
digit. Tags can contain ASCII letters, digits, underscores, dots, and hyphens,
up to 128 characters. They don't have to follow strict SemVer.

The registry defaults to `CONTAINER_REGISTRY=docker.r2box.app` and
`CONTAINER_NAMESPACE=reid`. Override them with Forgejo repository variables.
Use a registry host with an optional port, no scheme or path, and a lowercase
namespace.

The current registry allows anonymous publication. Leave `REGISTRY_USERNAME`
and `REGISTRY_PASSWORD` unset. If the registry requires authentication, set
both as repository secrets with push access. Setting only one fails.
Registry login doesn't use the automatic Forgejo token. Publication writes
credentials to a temporary Docker config, not the runner's cached config.

Publication pushes the version tag and `sha-<full-commit>` under
`docker.r2box.app/reid/takeoff` and `docker.r2box.app/reid/takeoffd` by default.
Only the publication step receives registry credentials. Container publication
and standalone binary releases are separate. Neither deploys to Dash, changes
Dash, or uses a prod runtime.

### Standalone Linux/amd64 downloads

With curl and standard Linux utilities, install the latest client without sudo:

```sh
curl -fsSL https://raw.githubusercontent.com/reidransom/takeoff/main/install.sh | sh
```

The POSIX `sh` installer supports Linux/amd64 only and needs `tar` with gzip
support, `sha256sum`, and coreutils; no Python or jq. It follows GitHub's latest
published stable release redirect, downloads over verified HTTPS, verifies the archive
against that release's `SHA256SUMS`, and atomically installs `takeoff` into
`~/.local/bin`. Failed downloads or validation leave an existing client intact.
It does not install the daemon, change shell profiles, or configure services.
Add `~/.local/bin` to `PATH`.

To pin a release or choose another writable directory:

```sh
curl -fsSL https://raw.githubusercontent.com/reidransom/takeoff/main/install.sh | sh -s -- --version v0.2.1 --install-dir "$HOME/.local/bin"
```

Public use requires `install.sh` on the repository's `main` branch and public
access to the latest-release redirect and both download assets. A private repository or
missing release returns HTTP 404; use the signed-in manual downloads below
instead. No repository token is requested or stored by the installer.

#### Manual installation

Download `takeoff-v0.2.1-linux-amd64.tar.gz` and `SHA256SUMS` from
[Forgejo releases](https://src.r2ware.dev/reid/takeoff/releases). Sign in if needed.
The prebuilt client needs no Rust toolchain, Python, or curl.

In the download directory:

```sh
sha256sum --check --ignore-missing SHA256SUMS
tar -xzf takeoff-v0.2.1-linux-amd64.tar.gz
install -Dm0755 takeoff "$HOME/.local/bin/takeoff"
"$HOME/.local/bin/takeoff" --help
```

`--ignore-missing` skips checksums for packages you didn't download.
Add `~/.local/bin` to `PATH`. To publish, the client needs an existing Dash
site and API token.

Releases support Linux/amd64 only. They contain the same static musl binaries
as the runtime images, built with the pinned Rust 1.90.0 Debian Bookworm
builder, not copies from host `target/`. Each archive contains one executable
with mode `0755`, without certificates or service configuration. There are no
macOS, Windows, ARM, or other platform packages.

For the private daemon, download `takeoffd-v0.2.1-linux-amd64.tar.gz` from the
same release. Check its checksum before extracting it:

```sh
sha256sum --check --ignore-missing SHA256SUMS
tar -xzf takeoffd-v0.2.1-linux-amd64.tar.gz
```

A checksum detects corrupted downloads, not a compromised publisher.

Install `takeoffd` only for a private service you've provisioned. Extracting
the archive does not create users, directories, sockets, or a system service.
Follow "Private Linux deployment boundary" below. Get both archives and the
checksums from the trusted repository release.

### Forgejo binary release administration

`.forgejo/workflows/release.yml` runs on version-tag pushes or manual dispatch
against an existing version tag, never PRs or `main`. It runs its own tests
and smoke checks before packaging and publishing, without depending on the
Docker workflow. Container-registry publication is a separate manual dispatch
of `.forgejo/workflows/docker.yml`.

Both workflows accept tags starting with `v` and a digit, followed by ASCII
letters, digits, underscores, dots, or hyphens, up to 128 characters.

The release job checks out the event's exact commit with the pinned checkout
action and does not persist credentials. It builds `test`, `takeoff`, and
`takeoffd` with `--platform linux/amd64`, runs the image smoke test, and copies
binaries from those runtime images into the packages. Its local tags use
`release-sha-<full-commit>-linux-amd64` to avoid collisions with container builds.

Binary releases need no registry credentials. Use an isolated native
Linux/amd64 runner with Docker, Bash, and Node as above.
Cross-architecture emulation is not a supported release build.

Enable Forgejo Actions and the repository Releases unit and API. Register the
isolated runner with `DOCKER_RUNNER`, which defaults to `takeoff-docker`.
Create a token restricted to this repository with the `write:repository` scope
and save it as the Actions secret `RELEASE_TOKEN`.

Only the upload step receives that secret, as `FORGEJO_TOKEN`. Checkout uses
the automatic job token. On Forgejo 15, that automatic token can create a
private draft release but gets HTTP 404 when downloading its attachments for
verification. Keep the release token out of build steps. Rotate it in the
repository secret settings.

The job passes the API URL, repository, tag, and full commit as quoted
environment values, not shell source. The tag must already exist and point
to that commit.

To package locally, build all three targets with `--platform linux/amd64` and
run the image smoke test above. Use a fresh output directory:

```sh
sh tools/run_image_tool.sh takeoff-test:local package-binaries --version v1.2.3 \
  --client-image takeoff:local --daemon-image takeoffd:local \
  --output-dir binary-release-assets
```

The source-built native tool resolves both images to immutable Linux/amd64 IDs
and produces two reproducible archives and `SHA256SUMS`. It validates ELF headers,
preserves executable bytes, and normalizes archive metadata. Reproducibility is
between equivalent inputs to this tool, not the former Python compressor.
It removes only its owned, never-started extraction containers and needs no Dash
access or host Rust. Docker builds exclude `tools/` and the package output directory.

To upload as an administrator, supply the Forgejo origin and API URL,
`owner/repo`, existing tag, full commit, and package directory. Pass an
authorized token through `FORGEJO_TOKEN`, never a command-line argument:

```sh
sh tools/run_image_tool.sh takeoff-test:local publish-release --api-url "$API_URL" --repository "$REPOSITORY" \
  --tag "$RELEASE_TAG" --commit "$COMMIT_SHA" --assets-dir binary-release-assets
```

With host Rust, use `cargo run --locked -p xtask -- publish-release` with the
same arguments. Authentication is accepted only through `FORGEJO_TOKEN`.

`API_URL` must use HTTPS and end in `/api/v1`, after any instance path prefix.
Plain HTTP works only for loopback tests. Before creating a release, the
publisher checks filenames, archive layout, and SHA-256 checksums. It verifies
the Git tag's commit and requires any existing release to match that tag and
commit.

A new release starts as a draft. The publisher downloads every uploaded
asset and checks its bytes before sending `PATCH draft=false`. Upload and
list responses can give different download URLs for the same asset, so the
final identity check compares attachment IDs and UUIDs, not URL text.

If an upload stops halfway through, the release stays a draft. Rerun with
the same packages. The publisher downloads and hashes existing assets,
uploads missing ones, and fails on conflicting bytes without replacing them.
It preserves unrelated assets, titles, and notes.

Rerunning against a complete, identical published release only reads it.
An incomplete published release fails rather than changing it. Run one
publisher per tag at a time. The tool does not retry uploads, delete assets,
create tags, or move tags.

The publisher refuses API redirects. Downloads can follow redirects only
within the same origin. It refuses external or object-store redirects without
sending the token there. Forgejo must serve the attachment bytes on its
authenticated origin. Errors omit response bodies and redirect URLs because
they can contain credentials or storage capabilities.

The API uses Forgejo's
[`swagger.v1.json`](https://forgejo.org/docs/latest/user/api/usage/) release,
tag, and attachment endpoints. Private draft downloads use the restricted
release token described above.

Run the publisher's local API fixture tests and the native packaging tests:

```sh
cargo test --locked -p xtask publish_release::tests
cargo test --locked -p xtask package_binaries::tests
```

They check multipart bytes, draft publication, recovery after partial uploads,
published reruns, conflicting assets, tag and commit checks, and redirects
that must not leak credentials. Passing them does not prove that a Forgejo
runner or remote publication is configured. Test those with a real dispatch.

Packaging tests use synthetic ELF payloads, real archives/checksums, temporary
directories, and an in-memory Docker boundary, without a daemon. They cover
determinism, metadata, validation refusals, and owned-only failure cleanup.

Run the installer regression tests on Linux/amd64:

```sh
cargo test --locked -p xtask --test install
```

These pipe the real root `install.sh` into `sh`, with isolated HOME, TMPDIR,
and PATH. Only curl is a network fixture; tar, gzip, SHA-256 verification,
and installation use real system tools, without Python or jq. They cover
latest and pinned releases, atomic replacement, executable permissions,
cleanup, and preservation of existing clients when downloads, checksums,
archive contents, tags, or release redirects are rejected. The Docker
workspace-test target includes these tests.


## Publish through takeoffd

The real client sends its Dash token and all upload bytes to authenticated
takeoffd, not Flask. Dash authorizes, parses the mixed input and publishes.
Only Dash's validated `committed`/`succeeded` outcome prints `published` and
permits exit zero. Pending, failed and unknown outcomes are not upload success.

```sh
cd my-site
takeoff --url "$TAKEOFF_ORIGIN" --dry-run
takeoff --url "$TAKEOFF_ORIGIN"
```

Defaults are environment `default`, `./_site`, the current directory's exact
basename as the website, the current Git branch, CDN prefix `assets/`, and four
transfer workers. The website and publication branch must already exist in Dash.
Site/config lookup does not search ancestor directories.
Use `--site` for an invalid directory-name slug, `--no-cdn` for site-local
assets, or repeated literal `--cdn-prefix` options to replace the prefix list.
`_emails/` always stays private, even when a CDN prefix would otherwise match.

### Credentials and destinations

Use the same private `~/.config/dash/credentials.toml` as Dash:

```toml
api_endpoint = "https://r2ware.dev/api/v2"
api_key = "your-api-key"
```

Unquoted Dash credential values remain supported. Keep this file mode `600`
and outside the project/output. Unless the selected environment sets
`api_key_env`, `DASH_API_TOKEN` overrides `api_key`; an empty or invalid override
fails rather than falling back. With `api_key_env`, only that named variable
is used: missing, empty, or invalid values fail without falling back to
`DASH_API_TOKEN` or the credentials file. Explicit `api_key_env = "DASH_API_TOKEN"`
also requires the variable. This applies to push, dry-run, and all inspection
and recovery commands. Every daemon request needs the current token, including
status and bytes. No URL suffix bypasses auth.
`/v0` and direct-Flask upload protocols are unsupported.

Endpoint precedence is `--url`, the selected `[takeoff.<environment>].url`,
credential `api_endpoint` (normalized to its origin), then `https://r2ware.dev`.
Push and dry-run require the **takeoffd origin**, without a path. The default
public origin must route `/v1` to the daemon; use `--url` for a separate
listener. Direct Dash inspection, retained releases and rollback instead use
the Dash origin. These may be the same public origin when `/v1` routes to takeoffd.

HTTPS verification stays enabled. Plain HTTP is permitted only for localhost
or literal loopback fixtures. Credentials in URLs, queries/fragments, redirects
and inherited proxies are rejected/disabled. The CLI never sends requests to
provider URLs returned in an inventory: public/private files, single objects
and multipart slices all use authenticated daemon routes. Only takeoffd has
provider credentials and contacts provider storage.

An explicit CLI/project URL and an environment token bypass credential-file lookup.
Malformed/unreadable configuration errors do not print private values.

### Project configuration and dry-run

Only `./project.toml` is read. All Takeoff target fields are optional for publication:

```toml
[takeoff.default]
site = "existing-site"
directory = "./dist"
branch = "main"
cdn_prefixes = ["assets/rev/", "media/"]

[takeoff.dev]
url = "https://dev.example.test"
site = "development-site"
branch = "preview"
api_key_env = "TAKEOFF_DEV_TOKEN"
```

`--target` selects an environment, defaulting to `default`. Environments do not
inherit from `default` or each other: omitted fields use builtins. Missing
`default` uses builtins, including with `--target default`; other unknown
explicit environments fail.
CLI options override the selected environment. `--branch` selects the existing
Dash publication branch; otherwise the configured `branch`, then the current
Git symbolic branch is used verbatim, including slashes. Outside a repository
or in detached HEAD, supply `--branch` or configure `branch`.

Relative output paths resolve from the project file's directory (the working
directory); positional `DIRECTORY` and `--directory` conflict. Unknown Takeoff
or shared cdnware settings, malformed tables, and obsolete `[tool.takeoff]`
fail before network work. Other top-level keys, including `[notifuse]`, and
unrelated `[tool.*]` sections are allowed and are not modified.
API tokens belong only in credentials/environment, never project configuration or output.
`api_key_env` names a process environment variable, not a token; it has no CLI
flag. For the example above, export `TAKEOFF_DEV_TOKEN`, then use
`takeoff --target dev --dry-run` or `takeoff releases --target dev`.
An omitted `api_key_env` uses the default auth lookup, not another table's setting.
`cdn_prefixes = []` disables CDN routing.

#### Shared offline preparation contract

An integrated project keeps transformation settings in `[cdnware]` and
preparation URL hints in each `[takeoff.<target>]`. For example, pfly's contract
keeps dev/prod outputs and namespaces distinct:

```toml
[cdnware]
src = "assets"
dest = "assets-rev"
rev_exclude = ["**/*.map"]
external_hosts = []
google_fonts = false

[takeoff.default]
site = "pfly"
branch = "main"
directory = "./_site"
cdn_base_url = "https://cdn.r2ware.dev/pfly/prod/assets-rev/"

[takeoff.dev]
site = "pfly"
branch = "main"
directory = "./_site-dev"
api_key_env = "PFLY_DEV_TOKEN"
cdn_base_url = "https://cdn.r2ware.dev/pfly/dev/assets-rev/"
```

The selected target's `directory` is the already-prepared site root. Shared
`src` and `dest` are nonempty relative asset directories within that root, not
independent project-root output directories; absolute paths and `..` are
invalid. Leading `./` and trailing `/` are accepted. Their defaults are
`assets` and `assets-rev`. With `[cdnware]`, the default Takeoff routing prefix
is the normalized `dest` plus `/` (`assets-rev/` above). Without that table,
standalone Takeoff retains `assets/`. Explicit `cdn_prefixes` (including `[]`),
`--cdn-prefix`, and `--no-cdn` retain their precedence over this default.

`rev_include`, `rev_exclude`, `rewrite_extensions`, and `external_hosts` are
optional string arrays; `google_fonts` is an optional boolean. Omitted
transformation options retain cdnware's defaults, while explicit empty arrays
remain empty. In particular, omitted `rev_include` selects all assets and
`rev_include = []` selects none. Do not put the standalone cdnware `cdn` field
in this table: integrated preparation uses the selected target's URL hints.

Integrated cdnware preparation requires the selected target's `cdn_base_url`,
with no inheritance or fallback to prod. This is the complete public HTTPS
prefix, including a nonempty path and trailing `/`. Path bytes are encoded
as uppercase UTF-8 percent escapes; only ASCII letters/digits, `-._~`, and
path separators stay literal. Preparation requires no token, credentials
file, Dash lookup, or provider access. Takeoff type-checks the shared hints
but does not require them to publish. The optional `bucket_key_prefix` is
storage-only and does not affect cdnware's output.

Takeoff never forwards the project hints as policy. Dash authorizes the
canonical public URL prefix and the writable bucket namespace. By default
the key prefix is the URL's decoded path without its leading `/`. Dash can
authorize a different decoded `bucket_key_prefix` in the same site's
storage environment; this changes keys but not public URLs.

Each CDN object uses the prepared basename unchanged in its key and
percent-encoded after `cdn_base_url` in its public URL. cdnware resolves
nested references before hashing final emitted bytes into the short-MD5
revision name. Takeoff rejects two sources with the same CDN basename and
keys over 1024 decoded bytes. URL fragments remain reference suffixes, not
object keys. Excluded assets stay same-origin, and private `_emails` inputs
never enter the CDN map. Standalone cdnware naming is unchanged.

Build and prepare the selected output before uploading. Operators maintain
agreement between Dash policy, CDN routing, and the local URL hint. Takeoff
does not invoke cdnware, rewrite files, or check their outgoing links.

```sh
takeoff push ./dist --url "$TAKEOFF_ORIGIN" --branch preview --dry-run
```

Dry-run uses the same source inventory and honors `--checksum`, then calls the
daemon's authenticated, read-only `POST /v1/websites/<site>/plan`. Version-one
JSON contains `added`, `changed`, `removed` and unique `missing_bytes`.
Dash supplies its observational selected manifest; the daemon verifies reusable
site-file bytes and checks provider key existence without creating sessions, reservations,
capabilities, multipart uploads or publication. Discovery errors
fail rather than inventing missing/reused work. Historical/manual releases
without daemon source associations compare their public manifest only.

A push allocates new upload/operation IDs, plans actual missing work, transfers,
then waits for publication. Repeat sync reuses verified daemon payload until
its original TTL and verified provider objects without forcing byte writes.
The cache stays fully quota-charged and scoped to principal/site/branch/policy;
expiry/abort frees it only after safe cleanup. Zero uploads still involves
hashing, authentication and HTTP verification.

See [Inspect and recover publication](#inspect-and-recover-publication) for
same-ID observation/recovery. The obsolete `commit --deployment` command and
unauthenticated staging-only CLI contract are removed.

### Deterministic website fixture

Generate fixtures and run the real CLI's network-free negative preflight:

```sh
cargo build --locked -p deploy-client -p xtask
cargo test --locked -p xtask website::
cargo run --locked -p xtask -- website-generate --revision A \
  --destination .scratch/takeoff-test/local-source \
  --inventory .scratch/takeoff-test/inventories/A.json
cargo run --locked -p xtask -- website-preflight \
  --evidence .scratch/takeoff-test/preflight-evidence.json
```

`--client` selects a source-built executable; evidence stays outside the public
fixture. Fourteen cases reject invalid sources against authenticated daemon
origins and unsupported `/v0` URLs with zero connections. The old staging-only
`website-smoke` command is removed. End-to-end acceptance uses Dash's owning
`testdb/test_takeoff_client_publication.py`, real takeoff/takeoffd, TestConfig
Dash, owned PostgreSQL, Caddy and a loopback provider fixture. It does not
implement SigV4 or prove cloud permissions/signing compatibility.


The historical Python revision-A run had 24 source files totaling 50,344,065 bytes.
Its 19 site paths totaled 16,786,560 bytes and used 18 unique blobs, uploading
16,786,522 bytes. Five CDN source paths resolved to four keys, with three
single PUTs and one multipart object split into 16,777,216 bytes and 1 byte.

The repeat uploaded no blobs or parts and planned no missing blobs or CDN
uploads. Stored inodes and modification times stayed unchanged. All 19 HTTP
paths and `/` returned the expected bytes, including nested pages, the
percent-encoded UTF-8 name, and the size-limit file.


Use only `assets/cdn/` as the fixture's CDN prefix. It replaces `assets/`,
keeping styles and ordinary downloads on the site. The site size-limit
download is 16,777,216 bytes. The CDN limit and multipart files are
16,777,216 and 16,777,217 bytes. Don't use `--no-cdn` for the full fixture,
because the multipart file exceeds the site-file limit.

The fixture displays CDN source paths with sizes and digests rather than
linking to nonexistent site paths. Navigation, styles, and encoded downloads
stay site-local and work without JavaScript.

Prepare revisions before scanning or uploading, not during:

```sh
cargo run --locked -p xtask -- website-generate --revision B \
  --destination .scratch/takeoff-test/local-source \
  --inventory .scratch/takeoff-test/inventories/B.json
cargo run --locked -p xtask -- website-generate --revision rename \
  --destination .scratch/takeoff-test/local-source \
  --inventory .scratch/takeoff-test/inventories/rename.json
# Restore the disposable initial source:
cargo run --locked -p xtask -- website-generate --revision A \
  --destination .scratch/takeoff-test/local-source \
  --inventory .scratch/takeoff-test/inventories/A.json
```

Revision B changes the index, ordinary JSON, and small and multipart CDN
files. It adds `new.html`, removes `obsolete.html`, and updates the download
table's hashes. Revision `rename` starts from B and renames a duplicate site
file without changing its bytes.

Each external inventory records all source paths, sizes, SHA-256 digests,
and routes. CDN files with the same bytes and basename share a key, even at
different source paths. A different basename needs a different key.

The generator refuses modified or unowned trees and symlinks in the
destination or its ancestors. It can fill in missing binaries in a pristine
checkout. Otherwise it replaces only an exact generated A, B, or rename tree.
To keep manual edits, copy them elsewhere and choose a new, nonexistent
`--destination`. Don't force regeneration. Keep ownership markers, deployment
configuration, credentials, tools, inventories, and logs outside
`takeoff-test/`. Every file in that directory becomes public.

#### Reusable publication lifecycle checks

The Takeoff-owned lifecycle and HTTP assertions are a reusable native Rust library.

Dash owns disposable TestConfig HTTP/provider/Caddy hosting and PostgreSQL
fixtures. The native scenario library does not create databases or launch
services: the fixture owner supplies real operations, exact revision-1
publication envelopes and complete measured observations. Its descriptor supplies
the website ID, exact enabled `branch` and stored `default_branch`; every CLI
operation and assertion uses that destination, including preview branches.
The authorized attached workflow below remains separate and never provisions
or adopts a fixture.

The reusable Rust scenario library retains initial A, repeat A, dry-run B, B,
rename, and retained-A rollback. Its comparisons cover exact staged/sealed
inventories and public bytes, generations and selected pointers, historical
bytes/inodes/mtimes, dry-run nonmutation, deduplicated missing bytes, repeat
and rename reuse, and rollback without uploads. Shared HTTP assertions check
length/hash/MIME, `/`, ordinary public `release.json`, canonical CDN URLs,
private/configuration/removed/source-CDN 404s, and site-header isolation.
Measured traces distinguish discovery, uploads, verification and diagnostic
downloads. End-to-end execution is owned by Dash's
`testdb/test_takeoff_client_publication.py` and branch-cutover acceptance tests.

Focused native behavior checks do not require Dash or PostgreSQL:

```sh
cargo test --locked -p xtask website::publication
```

They use real temporary bytes/filesystem identities and a loopback HTTP edge
to exercise exact comparisons, rejection and nonmutation boundaries. They
are not evidence of live Dash publication parity.

These checks do not prove browser appearance, cloud/provider compatibility,
or deployed topology. Dash owns the integrated local acceptance runner described
in [Reproduce local acceptance without cloud access](#reproduce-local-acceptance-without-cloud-access).

#### Negative boundaries and final local acceptance

Run invalid-source tests on disposable full copies. Don't damage the ready
fixture to test rejection:

```sh
cargo run --locked -p xtask -- website-preflight \
  --evidence .scratch/takeoff-test/preflight-evidence.json
cargo test -p deploy-client
```

For each invalid source, preflight runs the CLI against a daemon origin and
an unsupported `/v0` URL, watching for any loopback connection. Cases
include disabled CDN with `--no-cdn` and no fixture prefix, a symlink root,
a nondirectory root, file and directory symlinks, a FIFO, and a literal Unix
backslash filename.

Every call must exit nonzero before connecting or sending a request. That
includes the 16,777,217-byte file with CDN disabled. FIFOs must not hang.
Afterward the test compares the pristine template and removes the copies.
These real-binary cases are explicit commands, not default workspace tests.

Dash-owned negative regressions cover authorization, disabled branches, unsafe or
changed completed builds, provider integrity, rollback scope and stale generations,
and publication racing rollback through Caddy. Run them through Dash's local
acceptance recipe rather than an obsolete staging-only Takeoff command.
The client suite tests post-scan source changes and growth deterministically.
Don't try to reproduce those by editing files during an upload.

The native scenario library generates its own source and inventories. Dash's
owned local fixture supplies the real site, token, daemon origin and public edge
for A, repeat A, dry-run B, B, rename and retained rollback. The attached runner
below instead requires an explicitly owned running fixture; do not invent a production
destination or reuse an expired test origin.

For manual work in an authorized Dash environment, use its URL, site, and
token with this guide's configuration and inspection commands. Keep config
and tokens outside `takeoff-test/`. The CLI never accepts a `/v0` endpoint.

Local smoke and invalid-source checks remove their owned processes and storage.
Their evidence and inventories remain at the supplied paths, outside the public tree.

If you started a transfer server by hand, stop it with Ctrl-C before removing
only the new roots you created for it. Never remove an existing transfer or
CDN store. Restore revision A after trying revisions:

```sh
cargo run --locked -p xtask -- website-generate --revision A \
  --destination .scratch/takeoff-test/local-source \
  --inventory .scratch/takeoff-test/inventories/A.json
```


### Attached native development publication

`website-dev-instance` attaches to an explicitly owned, already running Dash and
authenticated daemon fixture. It does not provision services, reset databases,
purge provider storage or change the committed example source.

Provision schema-3 / protocol-1 ownership/descriptor files with Dash's
`scripts/setup_takeoff_e2e.py setup`, supplying `--daemon-origin` and, when needed,
`--ca-file`. DevConfig uses the existing Overmind environment. Ordinary TestConfig
requires a matching local `dashdb_test_takeoff_boundary_*` database and loopback
Dash, daemon, site and provider endpoints (including reserved `*.localhost`,
resolved directly to loopback without changing HTTP Host or TLS verification);
its validated inspector runs directly
with explicit configuration rather than loading a checkout dotenv.
The descriptor, adjacent `ownership.json` and read-only inspection must agree on
protocol, instance/database/origin, site/owner, exact enabled branch name/ID,
stored `default_branch` and storage environment. Old, mixed or foreign bindings
fail before client/provider work with explicit-recreation guidance; the runner
never upgrades, falls back or recreates them. Setup without `--branch` uses the
stored default; setup `--branch preview` selects only an already enabled owned
branch, never creates it. `--target` remains the CLI configuration environment.
The selected branch's persisted `storage_environment` determines its provider
prefix independently of the branch name, site default and Dash dev/test
configuration; a preview may retain a namespace such as `independent-store`.

From Dash, `just takeoff-e2e /absolute/private/fixture.json [arguments]` now runs
the actual Cargo command from the Takeoff workspace. It preserves arguments,
`TAKEOFF_CLIENT_BINARY`, useful nonzero status and private evidence beside the
descriptor. The equivalent direct command, from Takeoff, is:

```sh
cargo run --locked -p xtask -- website-dev-instance \
  --dash-root /absolute/dash \
  --dash-origin https://dash.example.invalid \
  --descriptor /absolute/private/fixture.json \
  --client /absolute/takeoff/target/debug/takeoff \
  --run-dir /absolute/private/fresh-run \
  --evidence /absolute/private/fresh-evidence.json
```

The descriptor carries separate `dash_origin` and `daemon_origin`, optional
`ca_file`, and the exact Dash-owned observational inspector invocation. Token,
ownership and descriptor are owned regular `0600` files with nonsymlink paths. Evidence is
atomic/fsynced `0600`, run directories `0700`, outside public sources. Tokens
travel only in the authenticated CLI environment/headers; neither diagnostic
redaction nor a process timeout grants retry or publication success.

`--preflight-only` verifies authenticated daemon routing (missing-token `401`),
real inspector identity/retained selection and authenticated CLI release listing.
It creates no source or publication. Full runs exercise A, repeat A, dry-run B,
B, rename and retained rollback through the real client and Dash. Observations
correlate upload/operation UUIDs, manifests, generations, sealed history, HTTP
bytes/digests/MIME and actual CLI transfer counts. There are no invented daemon
plans, legacy server-upload rows or fake publication acknowledgements.

Only committed/succeeded output with bound identity and `expected_generation + 1`
permits push success. Publication/release observations require `original_evidence`
(null for new records); historical manifests and outcomes remain original.
Repeat A must upload zero
blobs/parts; warm runs do not force artificial uploads. Retained rollback creates
no upload/release. Mutations are launched once; unknown outcomes retain original
identities for explicit inspection/recovery. Failure diagnosis remains read-only.
Unobserved provider diagnostics stay explicitly unverified; attached acceptance
does not claim packet-level accounting or real-cloud/SigV4 compatibility from a
local checksum fixture.


Focused native contract tests (no Dash, provider account, or Docker required):

```sh
cargo test --locked -p xtask website::attached::tests
```

These tests cover non-main defaults and previews, incompatible/foreign branch and
default attachment, exact returned identities/errors and nullable historical
evidence, private paths, redaction, immutable history, competing writers,
multipart accounting, durable rollback intent, and nonpublishing preflight/failure
boundaries. Full HTTP byte/MIME/privacy assertions reuse the
shared website helpers. Actual attached execution still depends on the external
Dash prerequisites above.

The checked-in cdnware C3 snapshot and loopback provider exercise the transfer
cutover without cloud credentials:

```sh
cargo test --locked -p deploy-client source::tests
cargo test --locked -p deploy-server authenticated_uploads::tests::transfer_tests
```

The C3 test compares prepared basenames, decoded object keys, and escaped public
URLs with cdnware's manifest and rewritten references. The fixture observes two
conditional PUT attempts for the raced stylesheet (one creation and one reuse),
one PUT for the escaped SVG, and only HEADs during warm publish and default
dry-run. The scanner emits no default asset digests even when the bytes change
under the same basename. Checksum planning and dry-run reject the changed SVG
after HEAD and streamed GET of the original. Companion cases cover part receipts,
multipart completion conflicts, and restart in both verification modes.

These tests confirm Takeoff's requests, not DigitalOcean Spaces behavior. The
[Spaces API reference](https://docs.digitalocean.com/reference/api/spaces/)
lists `If-None-Match` for object reads but not for `PutObject` or
`CompleteMultipartUpload`, and describes `x-amz-content-sha256` as a required
payload hash for SigV4. It does not establish support for atomic conditional
create on either write or Authorization-header `UNSIGNED-PAYLOAD` without asset
checksums on PUT and `UploadPart`. Historical Spaces uploads do not prove these
semantics. Confirm them against the supported provider before release, including
that a losing write cannot replace the winning bytes. No provider operation
was performed in the local proof.

Takeoff always hashes site files and fingerprints both the transfer inventory
and the publication manifest. CDN transfer routes use stable entry IDs derived
from authorized keys, not asset bytes or inventory position. CDN reuse is
existence-only: one authenticated HEAD per unique
authorized key during planning; 200 reuses it, 404 schedules an upload, and
redirects, authorization failures, unexpected statuses and transport errors fail.
It does not GET CDN objects or compare remote size, MIME, hashes or checksum
response headers. By default, Takeoff checks CDN upload lengths without hashing
asset or part bytes. The provider PUT and part requests still use SigV4, with
`UNSIGNED-PAYLOAD`; multipart completion signs the receipt XML.
`--checksum` additionally computes local whole-asset and part SHA-256 digests
and supplies them when sending new assets. Multipart IDs, required ETags, and
HTTP/XML errors apply in either mode. The chosen mode is stored with the
inventory and cannot change during recovery.

Accepted uploads and reuse decisions complete the transfer without a final
readback sweep. Dash validates the namespace locally during Takeoff admission
and activation, without probing CDN assets again. Interrupted PUT/completion
operations may HEAD again to discover an earlier committed object.
Retained-release activation and rollback keep their public availability probes.

Existence is not integrity: wrong, truncated, stale or incorrectly typed objects
at the expected key are reused, and deletion after planning can break references.
Publication success does not prove remote bytes, CDN caches or browser availability.
`--checksum` does not yet verify an object reused by key. The flag changes no
provider authorization.

The first native attempt uploaded real Spaces single-PUT and 16 MiB + 1-byte
multipart content, then failed on the former `storage_checksum_unsupported`
requirement. Spaces omitted `ChecksumSHA256` on authenticated checksum-enabled
HEAD and GET requests. Three completed objects had the expected SHA-256,
length, and MIME through authenticated GET and canonical CDN GET. The fourth
key was absent when the client stopped. That old checksum requirement no
longer applies. The failed run still does not count as a passing lifecycle.

The failed deployment was `dfc4ca82-7440-4d68-bc81-e35b21c51b42`. Task04's
scrubbed native, summary, and provider diagnostic evidence is in
`.scratch/attached-dev/`.

With the current metadata checks, two Spaces-backed native runs passed A,
repeat A, dry-run B, B, rename, and rollback to retained A, including site and
CDN byte checks. The first advanced generations 2 through 6. The second,
warm run advanced 7 through 11 and planned no uploads on any push. Evidence
is in `.scratch/attached-dev/evidence-metadata-native-{02,03}.json`.
The cloud-free lifecycle, 65 regressions, and 30 negative cases also passed,
with no normal whole-object verification GETs.

For recovery, inspect with `takeoff status --upload <upload-id>` against the
daemon origin, or `status --publication <operation-id>` against Dash. Explicit
`recover --upload <upload-id>` delegates the same original operation to Dash.
For rollback, use `status --operation <recorded-uuid>` against Dash and keep
the release, expected generation and operation UUID unchanged.
See [Dash's recovery runbook](../dash/docs/external-releases.md#attached-native-acceptance-and-recovery)
for the exact local commands.

`just down` and `just serve` stop and restart the authorized Overmind group
without deleting transfer-session storage or retained builds. Sessions persist
their original upload/publication identities across restart; inspect those IDs
with fresh authorization before explicit recovery. Restart does not reopen a
sealed build or authorize a replacement publication. Never reset a persistent
database, purge provider content or delete uncertain builds to force a cold run.

## Command options

```sh
./target/debug/takeoff push DIRECTORY \
  --url https://r2ware.dev \
  --site my-site \
  --branch live \
  --cdn-prefix 'assets/' \
  --cdn-prefix 'media/' \
  --concurrency 4
```

| Argument or option | Meaning |
| --- | --- |
| `DIRECTORY` / `--directory` | Source directory, default `./_site`. Overrides the selected environment's `directory`. Supply one form, not both. |
| `--url` | Service origin: takeoffd for push/dry-run and upload-ID commands; Dash for publication-ID commands, releases and rollback. Overrides project/credential origin, then defaults to `https://r2ware.dev`. No `/v0` bypass. |
| `--site` | Site identifier, defaulting to the working directory name as-is. Use 1 to 64 lowercase ASCII letters, digits, or hyphens, starting with a letter or digit. If invalid, set `--site` or the selected environment's `site`. The website must exist in Dash. |
| `--target` | Configuration environment, default `default`. Missing `default` uses builtins even when explicitly selected; other unknown environments fail. Environments never inherit settings from each other. |
| `--branch` | Existing Dash publication target. Overrides configured `branch`, then the current Git symbolic branch (verbatim, without slash normalization). Required outside Git or in detached HEAD unless configured. Dash requires an existing authorized target of 1–64 lowercase ASCII letters, digits, or hyphens, starting alphanumeric. Git names such as `feature/foo` need an explicit supported `--branch` override. |
| `--cdn-prefix` | Literal source-relative prefix, not a glob. Repeat it to form a new list, replacing configured or default prefixes. The default is `["assets/"]`. Matching files go to the CDN. |
| `--no-cdn` | Use an empty prefix list so all files stay site-local. Cannot be combined with `--cdn-prefix`. |
| `--checksum` | Compute whole-asset and multipart SHA-256 for CDN transfers, including when scanning for `--dry-run`. Without it, CDN transfers check lengths but do not hash asset bytes. Site-file digests are always computed. |
| `--concurrency` | Positive integer, default `4`. Bounds file/part transfer workers; provider operations remain daemon-owned. |
| `--dry-run` | Compare against the selected Dash release and print JSON paths and missing bytes. Uploads nothing and creates no deployment. |

Use `/` in prefixes. Add a trailing slash to match a directory: `assets/`
matches files inside it, while `assets` also matches `assets-old/logo.png`.
Matching is case-sensitive. Prefixes must be nonempty, safe relative paths.
Absolute paths, traversal, empty components, backslashes, and NUL fail.

## Inspect and recover publication

These commands need fresh Dash authentication, but no source directory.
Use the daemon origin for upload-ID observation and explicit recovery:

```sh
takeoff status --url "$TAKEOFF_ORIGIN" --site my-site --upload "$UPLOAD_ID"
takeoff recover --url "$TAKEOFF_ORIGIN" --site my-site --upload "$UPLOAD_ID"
```

The printed commands retain origin, website, target and upload ID. GET status
never changes publication. Recovery authorizes a mutation, then delegates to
Dash's existing implementation with the original operation/build/manifest/generation.
It cannot resume unfinished transfers or allocate a replacement publication.
Recovery follows pending results boundedly and succeeds only for Dash success.

Direct Dash inspection/recovery and retained rollback use the Dash origin:

```sh
takeoff status --url "$DASH_ORIGIN" --site my-site --publication "$OPERATION_ID"
takeoff recover --url "$DASH_ORIGIN" --site my-site --publication "$OPERATION_ID" \
  --deploy "$DEPLOY_ID" --manifest "$MANIFEST_ID"
takeoff releases --url "$DASH_ORIGIN" --site my-site
takeoff rollback --url "$DASH_ORIGIN" --site my-site --release 123 --expected-generation 7
takeoff status --url "$DASH_ORIGIN" --site my-site --operation "$ROLLBACK_OPERATION_ID"
```

Direct Dash operations report historical outcome separately from the current,
non-atomic selection snapshot. Historical committed success does not mean
the release remains live. A null selection means inspection was unavailable.
Status exits zero when inspection succeeds, not as a claim of publication.
Push/recovery/rollback exit nonzero for failed or unresolved results.

Finalize/recovery/rollback mutations are sent once. After a lost response,
observe the same identity; never silently repeat a mutation, rebase generation
or start a new upload to hide uncertainty. Pending polls honor `Retry-After`
and stop after a 30-second budget. Unknown results include identity and
inspection instructions. Keep all IDs, and restore missing prerequisites
before explicit recovery. No token/capability/retry record is written to disk.

The daemon's `completed` state means the original
`sites/<website>/builds/<upload_id>` is sealed, not that publication succeeded.
The client validates its separate `manifest_id` (canonical mixed manifest hash),
the original operation/build binding and final committed generation. It accepts
neither transfer completion nor a queued/pending publication as success. Public
and private inputs remain in that same retained build; only `public/` is served.
Status and direct recovery use generic website `publications/<operation_id>`
resources; recovery sends `deploy_id` and `manifest_id`, never transfer receipts
or an upload inventory digest. `--deploy` is that build ID (equal to the daemon's
`upload_id`); `--manifest` is printed before upload work. There is no retention
acknowledgement. Direct recovery requires all three original publication/build/
manifest IDs; daemon recovery needs only the original upload locator.


## File routing and upload counts

- The active CDN-prefix list decides routing, not file size. It comes from
  the command line, configuration, or the `["assets/"]` default. Files outside
  all prefixes stay site-local.
- Site files can be up to 16 MiB, inclusive. A larger site file fails the
  whole push before any network request. Add a matching CDN prefix or shrink
  the file. Takeoff won't move it to the CDN automatically.
- CDN assets up to 16 MiB use one upload. Larger assets use 16 MiB parts,
  with a smaller final part if needed. Retrying a failed part doesn't resend
  accepted parts.
- `--checksum` records whole-asset and per-part SHA-256 digests and binds new
  upload requests to those digests. Default CDN asset inventories omit the
  digests; uploads still enforce lengths and require multipart receipts.
- Identical site-file content uploads once, even at several source paths.
  Each path stays in the inventory.
- Takeoff reuses a CDN object at its exact authorized flat key
  using HEAD existence alone, without downloading it or comparing metadata.
  Incorrect existing bytes or MIME are intentionally not detected. The same
  bytes under different filenames may need separate uploads.

The success summary counts:

| Field | Count |
| --- | --- |
| Site files | Site-file paths in the inventory |
| Blobs uploaded | Unique site-file contents uploaded in this push |
| CDN assets | Resolved CDN asset paths, including reused assets |
| Multipart chunks | Completed multipart parts, not upload attempts |

Takeoff does not rewrite HTML, CSS, or asset references. Sending a file to
the CDN won't fix references to its old path. Dash supplies canonical CDN
URLs for the site's configured storage environment.

A source file called `release.json` is ordinary public content, not metadata.

## Updating your files

Edit, add, rename, or remove source files, then push again. The new publication
contains exactly that push's public/private inventory. Removed files disappear
from the new inventory, while retained builds stay unchanged. Verified files
from eligible daemon sessions can be reused; reuse copies bytes independently,
never writable hard links into retained builds.

## Source requirements

- Use regular files and directories. Takeoff rejects symlinks, sockets,
  FIFOs, and other special files. The source directory cannot be a symlink.
- Use valid UTF-8 filenames and safe relative paths. Literal backslashes,
  traversal components, and other invalid wire paths fail.
- Empty files work. Empty directories, ownership, and original permissions
  are not preserved.
- Don't change files during a push. Changes to upload bytes or sizes fail.
- Every source file is input, including hidden files. There is no ignore-file
  option. Keep secrets and unrelated files elsewhere.

## Handling failures

Push failures print safe errors to stderr and exit nonzero. Only a validated
Dash `committed`/`succeeded` publication with positive release ID, expected
generation and the exact public/private manifest permits success. Transfer
completion, pending and unknown cannot print `published`.
Safe publication `code`, `stage`, `message`, `details` and identity survive
unchanged. Native/private diagnostics do not.

Byte writes retry the same daemon route at most three times, with 250/500 ms
backoff. Source size/digests are rechecked before streaming. Authentication and
other HTTP 4xx/local source errors do not retry. Control calls have 30-second
deadlines; creation/completion/publication mutations do not silently allocate
another identity or restart a provider upload. The daemon owns provider ETags,
checksums, multipart completion and ambiguity reconciliation.

Public/private missing files and multipart slices use bounded workers. Single
assets are streamed through takeoffd, not signed provider URLs. Previously
successful parts are not resent. Keep sources stable for the whole operation;
daemon checksum verification also catches mutation racing the local check.

For a definite prepublication transfer error, fix the cause before a new push.
For ambiguous publication, use the printed status/recover command first,
never a replacement push. A lost creation response cannot grant upload
authority; the client does not blindly retry it.


### Transfer-service restarts

Upload sessions are durable, not process-local capabilities. The daemon reloads
`sessions/<upload_id>/record.json` with original upload/publication identities,
manifest digest, build inode/device, owner, target, policy, deadline and provider evidence.
Restart neither allocates a replacement identity nor revives expired writes.
Dash owns publication records, retained releases and recovery; it does not check
a private plan registry.

Keep the printed upload/operation IDs. Inspect with fresh credentials and use
the same upload's recovery command for an ambiguous publication. Status is
observational: an unavailable service, lost response or unknown outcome is not
permission to start a replacement push or delete evidence. Publication mutations
require fresh user authorization; no bearer token is saved for restart.

Only one service may own a transfer root. It acquires an exclusive root lock
before loading sessions and retains ownership through shutdown. Startup checks
session identities and accounts unfinished build bytes, metadata and provider
spool; it refuses unsafe evidence rather than treating occupied storage as free.
Anonymous temporary inodes do not become accepted partial files. Verified files
are checked before reuse. Provider intent and remote multipart IDs survive
restart; ambiguous provider effects stay unresolved and charged.

Each authorized upload exclusively allocates
`<sites-root>/<website>/builds/<upload_id>/` before accepting files. Public inputs
write below `public/`; private inputs write at the build root. Every write checks
the original directory identity and uses bounded anonymous destination inodes,
without another complete payload tree.

Finalization drains writers, verifies every file/provider result and exact
inventory, writes `release.json`, then durably records `finalizing`. It seals and
syncs that same tree (`0550` directories / `0440` files), persists `completed`,
and submits the generic Dash publication. Restart during sealing only verifies
and seals the original build; it never reopens uploads or overwrites metadata.

Completed trees are Dash-owned for every outcome. Daemon cleanup releases its
spool/reservations without contacting Dash or deleting/unsealing the build.
Expiry, cancellation and restart never permit deletion of completed builds.
Only unfinished owned transfers are daemon cleanup targets. Dash may collect
completed builds independently; daemon restart does not require them to remain.
Provision storage that honors syncs; restart tests do not prove physical power-loss safety.

### Private Linux deployment boundary

Give takeoffd a private transfer-session `--root`, a shared `--sites-root`, and
exactly one listener with its socket directory outside the session root.
Both transports expose authenticated `/v1`, not `/v0`. Dash deployments
use `--socket /run/takeoff/boundary.sock`, mode `0660`, with a provisioned
`SYNC_UID:APP_GID` parent (`2750`). Unsafe/foreign/live socket entries fail;
only a stale owned socket may be removed after acquiring the writer lock.

Dash retains publication, SQL and Caddy control. The daemon receives shared
sites storage, separate private session storage, dedicated service/provider files
and CA material. Its isolated internal bridge has no host gateway; a separate
TLS-SNI passthrough proxy permits the configured Dash/provider destinations while
leaving hostname/CA verification enabled. Native Overmind strips inherited
dotenv/SQL/proxy authority but, unlike the container, shares the host network.

Completed build directories have mode `0550` and regular files `0440`.
Temporary inodes remain private. Caddy serves only the build's `public/`;
metadata and private email inputs remain outside that serving root.
Startup does not repair arbitrary existing trees or import old CAS/plan storage.
Stop writers and follow the coordinated runtime migration before deployment.
Shared build storage grants no authority over branch pointers, SQL or Caddy.

See Dash's [storage ownership guide](../dash/docs/storage-ownership.md)
and [external release operations](../dash/docs/external-releases.md) for
initialization, static binary and image commands, and migration with writers
stopped. These links assume a Dash checkout at `../dash`.

Dash's `testdb/test_takeoff_client_publication.py` exercises the native launcher,
scoped trusted TLS and real isolated Docker daemon. The container publishes
mixed public/private inputs through Dash APIs while PostgreSQL and Caddy admin
are unreachable. Cached local images and owned resources are required; no image
is pulled and no deployed topology or real provider is approved.

### Private transfer resource limits

All daemon limits must be positive. `--max-manifest-bytes` bounds JSON/control
requests (default 2 MiB); `--max-pending-plans` bounds durable active uploads
(default 128); `--max-concurrent-uploads` bounds streams (default 16);
`--max-temporary-bytes` bounds unfinished file/spool/metadata reservations (default 10 GiB);
`--plan-ttl-seconds` bounds upload lifetime (default 3600 seconds).
The existing flag names are retained for operator configuration, not legacy plans.

The service holds an exclusive root lock through shutdown. Startup refuses legacy
mutable trees and recovers durable session identities and physical byte charges.
Expired/cancelled uploads stop writers before removing only unfinished owned builds.
Completed builds remain Dash-owned without acknowledgements or retention polling.
Credentials are never persisted. There is no trusted cleanup or CAS endpoint:
Dash owns completed-build collection; takeoffd owns session/provider cleanup.

### Dash publication restarts

Dash validates and parses the sealed original build before activation.
Under the site lock, it durably records publication intent and prior selection
before changing Caddy or pointers, then records generation and outcome.

Explicit recovery checks the original build, target pointer and loaded Caddy
configuration. It proves and records success, restores the prior edge and permits
the original operation to continue, or leaves the intent unresolved and blocks
unsafe conflicting work. Status reads never perform this repair. Restore an
unavailable edge, disabled target, or corrupt or missing build before recovery;
deleting evidence is not recovery.

A committed result records past success, not current selection. Inspecting or
recovering an old committed operation after a newer publication will not
reactivate it. A lost response proves neither success nor failure. Keep the
printed upload/operation ID and use its status/recover command; retry a rollback
only with its original identity. Inspect current selection separately.

Use the owned local acceptance fixture linked below to exercise the real
authenticated client, daemon, Dash, PostgreSQL, provider fixture and Caddy.
Check exact public/private files, immutable retained history, publication outcome,
restart/recovery and rollback, without substituting transfer completion for
publication success. An unresolved activation or unavailable edge must retain
its evidence and block conflicting work. Local fixtures do not establish physical
power-loss safety, real-provider behavior or deployed topology.

| Error or symptom | Action |
| --- | --- |
| Dash API key required | Set `api_key` in `~/.config/dash/credentials.toml` or export `DASH_API_TOKEN`. No endpoint bypasses authentication. |
| Connection refused | Check the URL and whether the endpoint is available. |
| Site or target rejected | Check the identifier, target configuration, and token authorization. |
| Symlink or special-file error | Replace the unsupported entry with regular files. |
| File exceeds 16 MiB outside every CDN prefix | Add a matching prefix or reduce the file size, then push again. |
| Source changed or integrity check failed | Keep the source stable, then push again. |

## HTTP protocol

### Generic website publication contract

Dash's [website publication contract](../dash/docs/takeoff-boundary.md) is the
normative schema/layout reference. Client, daemon and runtime launchers use generic
Dash APIs and direct per-deploy builds; Dash owns historical-root migration and
completed-build cleanup. Both Unix and TCP retain authenticated `/v1`; there is no
`/v0` fallback, old-protocol alias, selector or feature gate.

`deploy-server`/`deploy-core` own sessions, ordering, bounded writes, file integrity,
provider work and unfinished-transfer cleanup. `deploy-client` sends its current
Dash token on every daemon request. The daemon asks Dash to authorize each new
request and publication, without a positive authorization cache. It never accesses
Dash SQL/ORM/PostgreSQL, user stores, Caddy administration, Git data or site keys.
Existing owner/superuser deploy permissions remain; collaborators gain no new role.

#### Generic Dash operations

All paths are website resources under `/api/v2/websites/<slug>`:

| Request | Contract |
| --- | --- |
| `POST /authorize` | `{version:1,action,branch,deploy_id}`; action is `inspect`, `upload`, `publish` or `recover`. Returns stable user/website identity, canonical website slug, branch/generation, token expiry and non-secret provider policy. No transfer receipt or session is created. |
| `GET /manifest?branch=<name>` | Returns `{version,website_id,branch,generation,manifest,original_evidence}`; nullable selected mixed manifest, observational and fail-closed on degraded selection. |
| `POST /publications` | `{version:1,operation_id,deploy_id,branch,expected_generation,manifest_id,manifest}`; publishes the completed build at its original location. |
| `GET /publications/<operation_id>` | Reads the original recorded outcome only. No repair, reauthorization grant or file-deletion acknowledgement. |
| `POST /publications/<operation_id>/recover` | `{version:1,deploy_id,manifest_id}`; explicitly asks Dash to reconcile the original operation/generation. |

Daemon calls use `Authorization: Bearer <current user token>` plus the separately
configured `X-Dash-Service-Authorization: Bearer <secret>`.
The client cannot supply service headers to the daemon. Direct user status and
recovery use current user authorization; the bound service alone can inspect only
its existing operation, not publish or recover. Keep service-secret validation,
token revocation/expiry and active website/branch policy checks. Do not save user
tokens for restart/retry or forward either credential to providers/redirects.
Configured origins, provider mappings and verified CA roots remain administrator
settings, not client fields. Only owned loopback fixtures use HTTP.

Persist `deploy_id` (UUID v4, also the daemon transfer `upload_id`) and a separate
UUID v4 `operation_id` before publication. Allocate no event UUIDs for Dash.
The immutable binding includes service/user/website/branch, deploy/operation IDs,
manifest digest and original expected generation. Never rebase it on resume.
An identical original request returns its recorded outcome; changed identity or
content conflicts, and cross-website/unknown operation IDs are indistinguishable.
A replay of historical success cannot select that old build again.

The generic manifest has exactly `{version:1,site,branch,deploy_id,files,
private_files,assets}`. File entries are `{path,size,sha256}` sorted by UTF-8 path
bytes; private/empty arrays remain present and assets are distinct sorted scoped
URLs. `manifest_id` is lowercase SHA-256 of RFC 8785 canonical JSON of that manifest
alone, not the daemon's provider inventory or multipart plan. `release.json` in the
completed build contains the same manifest. Dash does not need raw provider plans,
pre/post upload events, per-file approvals, coverage receipts or callback URLs.

#### Direct build writes and completion

Configure a sites-root mount of the same storage Dash uses; mount paths may differ.
Resolve only the canonical authorized website slug and validated deploy UUID:

```text
<configured-sites-root>/<website>/builds/<deploy_id>/
    release.json
    public/index.html
    _emails/receipt.html
```

Create each build exclusively before transfer. An existing directory cannot be
overwritten as a new deploy; original authenticated unfinished-session resume is
not a new allocation. Upload only declared files with bounded, descriptor-relative
no-follow writes, size/checksum checks and no mutable hard links into older builds.
Temporary streaming inodes are allowed, not a second full payload tree that must
be copied at finalization. The second deploy cannot alter the first or live site.

Public entries live below `public/`; private input uses the existing direct
`_emails/<alias>.html`/`.mjml` parser, including UTF-8/template/size/count rules.
Private input is neither public nor CDN content. Keep metadata outside `public/`;
Caddy serves only the original build's `public/`, never the mixed root. Arbitrary
client-selected absolute paths, keys and callback destinations are forbidden.
Exact revisioned asset namespaces, reuse, multipart integrity,
credentials, CA validation and resource limits otherwise retain existing behavior.

Finalize verifies all files/provider results, durably writes the exact manifest,
drains writers, seals the build and persists completion before calling Dash.
No later write/reopen is allowed, even after publication failure or restart.
Dash independently validates/parses and publishes **that same build**. It may store
private revisions and application metadata but does not copy a handoff/admission/
public-only release tree. `release_id` remains a Dash retained-publication record,
not the storage-directory identity.

Dash owns completed-build retention/cleanup and rollback from that boundary.
The daemon can expire/cancel its own unfinished transfer and clean session metadata,
but cannot delete completed builds after success, failure, timeout or restart.
No held/released acknowledgement, retention endpoint or service-status response
authorizes deletion. Dash protects live/loaded/unresolved/rollback references.
It keeps the existing newest-five retained publications per target, plus a separate
newest-five budget for verified completed but unregistered builds; unfinished
transfers never qualify. Existing publication/rollback IDs and private revisions
survive receipt removal. Its stopped-writer migration relocates historical retained
roots to website build folders without changing those identities; runtime readers
then require canonical build paths. Unresolved legacy operations must be resolved
under their original IDs before schema cleanup.

#### Publication results and failures

Finalize/status expose Dash's `publication` separately from transfer progress.
Its exact fields are `version,operation_id,deploy_id,website_id,target,manifest_id,
expected_generation,state,result,release_id,generation,manifest,error,attempt`.
Validate identity/digest/manifest; print `published` and exit zero only for matching
`state: committed`, `result: succeeded`. Upload completion, validated registration,
HTTP `202` or queued work is not success. Pending responses identify the generic
status resource and polling delay; bounded waits may exit nonzero pending/unknown,
never invent a successful result.

Preserve safe `error.{code,stage,message,details}` through CLI output and exit
nonzero on parse, validation, symlink or Caddy failure. Dash confirms prior serving
before claiming a clean failure; uncertain restoration/commit is `unknown`.
Lost responses retain the original IDs for observational status and explicit
recovery, not a replacement upload/publication. GET/list/status cannot repair,
collect or reload Caddy. Dash alone reconciles records, original build files,
pointers, generation and loaded Caddy configuration without overwriting newer work.

The normative contract supplies publication success, private parse rejection,
identity-conflict and unknown-outcome examples, plus the acceptance-suite mapping.
Local acceptance checks direct writes, original build identity, private HTTP
nonexposure, Dash-owned cleanup and real CLI publication outcome propagation.


## Reproduce local acceptance without cloud access

Keep this checkout beside Dash at `../dash`. On Linux x86-64 install the locked
local dependencies, Rust, Just, Goose, native Caddy, curl, Git, tar, PostgreSQL
client tools and agent-browser/Chromium. Local PostgreSQL needs the synthetic
`dashu` / `password` role at `127.0.0.1:5432` with create-database permission.
Prebuild matching protocol-v1 native client/daemon/xtask and Dash dashboard
assets. Native PostgreSQL dump/restore tools must match the local server major.
Alternatively set `TAKEOFF_POSTGRES_TOOLS_IMAGE` to a matching already-cached image
(for example `postgres:16-alpine`); this requires Docker, never pulls, records its
identity and uses ephemeral tools mounting only the owned fixture. Do not ignore
restore SQL errors caused by mismatched client/server versions.

```sh
cd ../dash
agent-browser skills get core
# If required by an installed HOME-dependent launcher, export absolute
# AGENT_BROWSER_BINARY and AGENT_BROWSER_EXECUTABLE_PATH first.
just takeoff-boundary-test "$PWD/.scratch/external-site-branches/acceptance-$(date +%s)"
```

The [Dash runbook](../dash/docs/external-releases.md#final-reproducible-local-acceptance)
owns the exact prerequisites and command. The runner clears inherited
configuration, isolates HOME/XDG/sites/transfers, and migrates only uniquely
owned TestConfig databases using **just migrate**, with identical TEST_DBSTRING
and GOOSE_DBSTRING. It uses the existing compatible native binaries and runs
narrow owning Rust protocol/client/daemon/xtask and Python regression selections,
real Git-main/environment CLI pushes, primary/custom/preview internal-TLS bytes,
strict incompatibility/isolation, persisted restart/lost-response replay and
desktop/narrow SSR dashboard forms. No broad boundary suite, formatting,
Clippy, shared database reset, dependency download or cloud access is included.

The matching-set restore case builds pinned historical Takeoff
`30a9542673c3bb585902ec276d2dbc5d4d83c21b` offline, materializes matching historical
Dash source without changing either checkout, and actually restores DB, complete
sites/transfers, Caddy/CA/configuration/source and executable backup bytes.
Copy-restored original inode bindings must fail closed. Only independently proven
terminal sessions may be archived byte-for-byte outside new empty active roots;
unresolved work may not be discarded or relabeled. The restored old Dash/daemon/
Caddy and old CLI must successfully inspect original IDs and serve original
primary/custom/preview bytes. Archived original sessions are evidence, never
resumed or silently replaced.

Private commands/JUnit, binary hashes, sanitized identities/HTTP/CLI exit codes,
screenshots and architecture metrics remain in the new evidence directory.
Teardown closes owned browser/process sessions and drops only owned databases.
After an uncatchable kill use recorded identities for exact-owned cleanup.
Never delete uncertain completed builds instead of recovering their original IDs.
The runbook includes stopped-writer conflict resolution, migration interruption
and complete matching-backup restore; a schema-only reversal is not rollback.

The loopback provider validates bytes/checksum headers, not SigV4, cloud policy,
real provider permissions or CDN compatibility. Local completion does not claim
live deployment, cloud acceptance or physical power-loss durability.

## Help

```sh
./target/debug/takeoff --help
./target/debug/takeoff push --help
```
