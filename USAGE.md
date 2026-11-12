# Using the Takeoff client

Takeoff scans and hashes your built files, uploads missing content, and asks
Dash to publish a release. It prints `published` only after the returned
manifest matches the files it planned to deploy. The private local transfer
service stages files but does not publish them.

`cargo build --workspace` builds the client at `target/debug/takeoff` and the
private transfer service at `target/debug/takeoffd`. Use the Cargo package
names `deploy-client` and `deploy-server` for package-specific builds and tests.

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
workspace and all targets. An explicit native target keeps static-linking
flags off host procedural macros. It builds the standalone native tooling at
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
image digest. It reads the native target from `rustc -vV` and builds static
glibc Linux executables with `--target` and
`RUSTFLAGS="-C target-feature=+crt-static"`. This keeps the existing
`renameat2` interface without application changes.

The build strips release symbols. Before packaging either binary, `readelf`
checks that it has no ELF interpreter or dynamic-library dependency. Cargo
registry, Git, and architecture-specific static glibc caches are build-only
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
  takeoff:local --site existing-site --dry-run
```

Remove `--dry-run` to publish. The mount includes `project.toml` and `./_site`,
but neither enters the image build. Pass `--site` unless you've set it in
configuration. Otherwise Takeoff uses the container directory name, `work`,
instead of your host project name.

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
  takeoff:local --url https://dash.example.test --site existing-site --dry-run
```

Keep any public roots needed for CDN or provider HTTPS requests in that bundle.
The client has no TLS-verification bypass, and the image has no
`update-ca-certificates` command.

### Private daemon image

`takeoffd:local` runs `/takeoffd` as UID `1001`, GID `1000`, with these default
arguments:

```text
--socket /run/takeoff/transfer.sock --root /transfer --cdn-root /cdn
```

`/transfer` and `/cdn` are separate writable directories owned by `1001:1000`,
with mode `0750`. The same user owns `/run/takeoff`, with mode `0700`.
The image declares no anonymous volumes and opens no TCP port. Use separate
named volumes to retain transfer data, CDN data, and the private Unix socket:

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

New empty volumes inherit the image directories' ownership and modes.
Existing volumes and bind mounts keep their permissions. Before starting,
provision separate directories for UID `1001`, GID `1000`; the image won't fix
permissions for you. Don't nest transfer, CDN, or socket directories inside
one another. Keep the volumes when removing a container or recovering from
a restart.

`docker stop` sends `SIGINT`, which the daemon handles for graceful shutdown.
The socket has mode `0660`, but its default `0700` parent allows only the
owner to traverse it. Sharing GID `1000` is not enough. To share socket access,
provision a group-readable parent as described under "Private Linux deployment
boundary". These images don't change Dash services or deployment configuration.

The client does not accept a Unix socket as a public push URL. This daemon
handles private transfers; it cannot publish a Dash website by itself.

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

Smoke uses named volumes and `docker cp`, never host bind mounts, socket mounts,
or published ports. Native probes check real Unix/TCP HTTP readiness; two real
pushes check exact manifests, public payloads, CAS/CDN bytes, deduplication,
and original-candidate immutability. On failure it prints owned container logs.
Cleanup checks each resource's unique ownership label before removal and keeps
the images. The printed ownership label can be used to inspect failure cleanup.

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

Local Linux/amd64 checks built all three targets and passed 116 Rust tests
and strict Clippy. Runtime smoke tests exercised Unix HTTP, graceful SIGINT
shutdown, and two transfers. They checked the stored bytes and confirmed that
the second transfer uploaded no blobs.

Publication smoke tests also pushed and pulled both images with version and
commit tags through isolated anonymous and authenticated registries. They
checked image IDs and credential cleanup. Those local checks did not exercise
Forgejo dispatch or pushes to an external registry; those need the runner and
settings above.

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
curl -fsSL https://raw.githubusercontent.com/reidransom/takeoff/main/install.sh | sh -s -- --version v0.1.1 --install-dir "$HOME/.local/bin"
```

Public use requires `install.sh` on the repository's `main` branch and public
access to the latest-release redirect and both download assets. A private repository or
missing release returns HTTP 404; use the signed-in manual downloads below
instead. No repository token is requested or stored by the installer.

#### Manual installation

Download `takeoff-v0.1.1-linux-amd64.tar.gz` and `SHA256SUMS` from
[Releases](https://github.com/reidransom/takeoff/releases). Sign in if needed.
The prebuilt client needs no Rust toolchain, Python, or curl.

In the download directory:

```sh
sha256sum --check --ignore-missing SHA256SUMS
tar -xzf takeoff-v0.1.1-linux-amd64.tar.gz
install -Dm0755 takeoff "$HOME/.local/bin/takeoff"
"$HOME/.local/bin/takeoff" --help
```

`--ignore-missing` skips checksums for packages you didn't download.
Add `~/.local/bin` to `PATH`. To publish, the client needs an existing Dash
site and API token.

Releases support Linux/amd64 only. They contain the same static glibc binaries
as the runtime images, built with the pinned Rust 1.90.0 Debian Bookworm
builder, not copies from host `target/`. Each archive contains one executable
with mode `0755`, without certificates or service configuration. There are no
macOS, Windows, ARM, or other platform packages.

For the private daemon, download `takeoffd-v0.1.1-linux-amd64.tar.gz` from the
same release. Check its checksum before extracting it:

```sh
sha256sum --check --ignore-missing SHA256SUMS
tar -xzf takeoffd-v0.1.1-linux-amd64.tar.gz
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


## Push a directory to Dash

Put Dash credentials in `~/.config/dash/credentials.toml`. From the project
directory, with built files in `./_site` and an API key for the existing
website, preview the changes or publish:

```sh
cd my-site
takeoff --dry-run
takeoff
```

Takeoff uses the working directory's name as the website, `live` as the
target, and `./_site` as the source. It uses the directory name as-is, without
searching Git or parent directories. Pass `--site` if the name isn't a valid
site slug. The website and target must already exist.

Files under `assets/` go to the CDN by default. Use `--no-cdn` if your pages
expect those files at their original site paths.

### Dash credentials

Use the same private credential file as Dash:

```toml
api_endpoint = "https://r2ware.dev/api/v2"
api_key = "your-api-key"
```

Older credential files with unquoted `api_endpoint = https://…` and
`api_key = …` values still work. Restrict access to the file with mode `600`.
Keep it out of the project and built output.

Takeoff chooses the endpoint in this order: `--url`, `tool.takeoff.url`,
credential `api_endpoint`, then `https://r2ware.dev`. You can supply either
the Dash root URL or its `/api/v2` endpoint. Takeoff appends the website sync
route without duplicating `/api/v2`.

For authentication, `DASH_API_TOKEN` takes precedence over credential
`api_key`. Use the environment variable in CI or containers. Push, dry-run,
releases, status, commit, and rollback all read credentials the same way.
Private `/v0` staging URLs neither read nor send Dash credentials.

You don't need a credential file if overrides supply the required settings.
Malformed or unreadable credentials fail without printing their contents.
Setting both a command-line or project URL and `DASH_API_TOKEN` skips the
credential file entirely.

To override project settings:

```sh
takeoff --directory ./site --site existing-site --target preview --no-cdn
```

To use another Dash instance, set `tool.takeoff.url` or pass `--url`. Dash URLs
must use HTTPS to encrypt bearer credentials. Plain HTTP is allowed only for
`localhost` or literal loopback IP addresses in local checks. Configured HTTPS
development origins are used as-is.

A successful push with one new site file prints:

```text
published 1 site files (1 blobs uploaded), 0 cdn assets (0 multipart chunks)
```

Push the same directory again. If the content is already stored, nothing uploads:

```text
published 1 site files (0 blobs uploaded), 0 cdn assets (0 multipart chunks)
```

Every push gets a new upload ID and scans and hashes the source again.
Zero uploads does not mean zero local work or zero HTTP requests.

### Project configuration and read-only planning

You don't need configuration. To save overrides, put `project.toml` in the
directory where you run Takeoff:

```toml
[tool.takeoff]
site = "existing-site"
directory = "./dist"
cdn_prefixes = ["assets/rev/", "media/"]
```

Command-line options take precedence over `[tool.takeoff]` in `project.toml`,
then defaults. The URL default first checks Dash credentials:

| Setting | Default | CLI override |
| --- | --- | --- |
| `url` | Credential `api_endpoint`, then `https://r2ware.dev` | `--url` |
| `site` | Current working-directory basename, used verbatim | `--site` |
| `target` | `live` | `--target` |
| `directory` | `./_site` | `--directory` or positional `DIRECTORY` |
| `cdn_prefixes` | `["assets/"]` | Repeated `--cdn-prefix`, or `--no-cdn` |

Takeoff reads only `./project.toml`. It doesn't search parent directories or
the output directory. Relative directory paths, whether configured or passed
on the command line, resolve against the working directory. Don't supply both
`--directory` and positional `DIRECTORY`. Inspection and recovery commands
use the same URL, site, and target settings.

Repeated `--cdn-prefix` options form a new list, replacing configured or
default prefixes. `--no-cdn` empties the list and conflicts with `--cdn-prefix`.
Setting `cdn_prefixes = []` also disables CDN routing; omitting it keeps
`["assets/"]`. You can set `url` and `target` in `[tool.takeoff]` too.
Concurrency is command-line only, defaulting to 4.

Unrelated top-level keys and other `[tool.*]` sections are allowed. Missing
`project.toml`, `tool`, or `tool.takeoff` uses defaults. Within
`[tool.takeoff]`, Takeoff accepts only supported fields. Unknown fields,
wrong table types, malformed TOML, and invalid settings fail before any
network requests. Errors don't print configuration contents.

Keep API keys in `~/.config/dash/credentials.toml` or `DASH_API_TOKEN`, not
`project.toml`. Keep configuration outside the output directory. Files there
are ordinary input and will become public.

```sh
takeoff
takeoff --dry-run
takeoff --directory ./other-output --target preview --dry-run
takeoff push ./other-output --target preview --dry-run
```

Bare `takeoff` and root deployment options run a push. `takeoff push` does
the same thing. Other subcommands are `releases`, `status`, `commit`, and
`rollback`. Put subcommand options after the subcommand name. Mixing them
with root deployment options fails.

`--dry-run` and `push --dry-run` scan, hash, classify, and validate files just
like a push, then call Dash's authenticated, read-only `POST /plan`. The JSON
output lists `added`, `changed`, and `removed` source-relative paths against
the selected release. `missing_bytes` counts unique missing site blobs and
CDN objects, not the sum of all changed path sizes.

The comparison includes CDN source paths for releases published through HTTP
sync. Older manual releases have no CDN source-path inventory. A dry run
creates no deployment, private plan, upload capability, or multipart upload,
and changes no publication. A later push makes a fresh plan. Dry runs reject
`/v0` URLs without calling their mutating `/plan`.

### Local transfer service

A URL ending in `/v0` selects the private local transfer API instead of Dash.
Build the Linux binaries. In another terminal, start the loopback service
with new, separate transfer and CDN directories:

```sh
cargo build --workspace
./target/debug/takeoffd --listen 127.0.0.1:8788 \
  --root .scratch/local-transfer --cdn-root .scratch/local-cdn
```

From the Takeoff checkout, push an existing source directory. Local pushes
don't need `DASH_API_TOKEN` and won't send it, even if you've set it:

```sh
./target/debug/takeoff push ./site \
  --url http://127.0.0.1:8788/v0 \
  --site my-site --no-cdn
```

A successful local push prints `staged`, not `published`. It creates a
complete candidate under the service's transfer root but does not activate a
website. Keep `/v0` in the URL. Without it, the client selects Dash's protocol,
not a local compatibility mode.

### Deterministic website fixture

`takeoff-test/` is a deployable test website with no framework dependencies.
The small revision-A pages and assets are committed. Native fixture tooling
needs Rust, not Python or Dash. Keep generated downloads, inventories, and
evidence in disposable `.scratch/` paths when checking the tooling:

```sh
cargo build --locked --workspace
cargo test --locked -p xtask website::
cargo run --locked -p xtask -- website-generate --revision A \
  --destination .scratch/takeoff-test/local-source \
  --inventory .scratch/takeoff-test/inventories/A.json
cargo run --locked -p xtask -- website-smoke \
  --source .scratch/takeoff-test/local-source \
  --evidence .scratch/takeoff-test/staging-evidence.json
cargo run --locked -p xtask -- website-preflight \
  --evidence .scratch/takeoff-test/preflight-evidence.json
```

The smoke test starts Rust on loopback with temporary transfer and CDN roots,
runs the client twice, and checks the envelopes and canonical CDN URLs. It
fetches pages and downloads over local HTTP, checking full lengths and SHA-256
digests, separate internal and public `release.json` files, alias keys, and
two multipart parts. The repeat must plan no uploads and leave CAS and CDN
inodes and modification times unchanged.

The test removes its processes and storage but keeps evidence at the path
you supply. This checks staging, not Dash publication. It doesn't open a
browser or check appearance.

Generation defaults to revision `A` and the repository's `takeoff-test/`
destination; `--inventory` is required and must stay outside the public tree.
Smoke defaults to that source plus the actual `target/debug/takeoff` and
`target/debug/takeoffd`; override them with `--source`, `--client`, and
`--server`. Preflight accepts `--client`. Both scenarios require `--evidence`
outside the public fixture. Build the real binaries first: deterministic
workspace tests do not launch either scenario or assume prebuilt executables.
Neither command needs Docker, Dash, provider credentials, or public network.

The historical Python revision-A run had 24 source files totaling 50,344,065 bytes.
Its 19 site paths totaled 16,786,560 bytes and used 18 unique blobs, uploading
16,786,522 bytes. Five CDN source paths resolved to four keys, with three
single PUTs and one multipart object split into 16,777,216 bytes and 1 byte.

The repeat uploaded no blobs or parts and planned no missing blobs or CDN
uploads. Stored inodes and modification times stayed unchanged. All 19 HTTP
paths and `/` returned the expected bytes, including nested pages, the
percent-encoded UTF-8 name, and the size-limit file.

To try staging by hand, start the local transfer service above with new roots:

```sh
./target/debug/takeoff push .scratch/takeoff-test/local-source \
  --url http://127.0.0.1:8788/v0 --site takeoff-fixture \
  --cdn-prefix assets/cdn/
# Repeat exactly to reuse content; expect staged and zero blobs/parts uploaded.
```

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

Isolated Dash hosting is **deferred**: Dash's existing development
`setup`/`inspect` helper does not host the disposable TestConfig
HTTP/provider/Caddy fixture. No fixture-host bridge or embedded Python is
supplied. The reusable native scenario library does not create databases or
launch isolated Dash services. It requires a real fixture owner to supply
operations and complete measured observations; it does not simulate success.
The authorized attached workflow below remains separate and is not a
disposable-fixture substitute.

The reusable Rust scenario library retains initial A, repeat A, dry-run B, B,
rename, and retained-A rollback. Its comparisons cover exact staged/sealed
inventories and public bytes, generations and selected pointers, historical
bytes/inodes/mtimes, dry-run nonmutation, deduplicated missing bytes, repeat
and rename reuse, and rollback without uploads. Shared HTTP assertions check
length/hash/MIME, `/`, ordinary public `release.json`, canonical CDN URLs,
private/configuration/removed/source-CDN 404s, and site-header isolation.
Measured traces distinguish discovery, uploads, verification and diagnostic
downloads. Connecting those scenarios to an isolated Dash fixture requires the
user's later Dash integration work; it has not been verified here.

Focused native behavior checks do not require Dash or PostgreSQL:

```sh
cargo test --locked -p xtask website::publication
```

They use real temporary bytes/filesystem identities and a loopback HTTP edge
to exercise exact comparisons, rejection and nonmutation boundaries. They
are not evidence of live Dash publication parity.

These checks do not prove browser appearance, cloud/provider compatibility,
or deployed topology. Dash-owned regression suites remain external and unchanged;
Takeoff no longer provides an isolated command to invoke them.

The historical Python local run passed one website test and 65 Dash regressions with
Caddy 2.11.7. Initial A uploaded 18 site blobs totaling 16,786,522 bytes, plus
33,556,481 CDN bytes in three single PUTs and two multipart parts. Repeat A
uploaded nothing. Dry-run B reported 16,784,104 missing bytes without changing
selection, sessions, private storage, or provider objects.

B uploaded four site blobs totaling 4,839 bytes, plus 16,779,265 CDN bytes in
two single PUTs and two multipart parts. Rename uploaded only the 2,818-byte
download page and reused the renamed content. Four publications advanced
generations 1 through 4. Rollback to retained A advanced generation to 5
without uploads or private-service calls.

That historical run performed discovery on every push, kept verification and
diagnostic downloads separate, and checked no whole-object verification GETs.
It is not evidence that the native isolated lifecycle has run.

#### Negative boundaries and final local acceptance

Run invalid-source tests on disposable full copies. Don't damage the ready
fixture to test rejection:

```sh
cargo run --locked -p xtask -- website-preflight \
  --evidence .scratch/takeoff-test/preflight-evidence.json
cargo test -p deploy-client
```

For each invalid-source case, the test runs the CLI once through Dash and
once through private `/v0` routing, watching for loopback connections. Cases
include disabled CDN with `--no-cdn` and no fixture prefix, a symlink root,
a nondirectory root, file and directory symlinks, a FIFO, and a literal Unix
backslash filename.

Every call must exit nonzero before connecting or sending a request. That
includes the 16,777,217-byte file with CDN disabled. FIFOs must not hang.
Afterward the test compares the pristine template and removes the copies.
These real-binary cases are explicit commands, not default workspace tests.

Existing Dash-owned negative regression suites remain unchanged and are not
invoked by Takeoff. They cover owner, foreign, and absent tokens; disabled targets; finalized
source symlinks and byte changes; reused CDN deletion before commit and
admission while preserving the prior selection and pointer; multipart
metadata on admitted retries; rollback authorization, target scope, and
stale generations; and publication racing rollback through Caddy.
Storage cases check bad single and multipart checksums, wrong size, metadata,
or type, and metadata-only publication and reuse without native checksum
responses or body verification. Historical evidence retains the exact test IDs and commands.
The client suite tests post-scan source changes and growth deterministically.
Don't try to reproduce those by editing files during an upload.

The native scenario library generates its own source and inventories and
expects a disposable Dash host to supply the site, token, service observations
and public edge. Once that deferred dependency is connected, its sequence is:

```sh
# Illustrative fixture-owner configuration; no isolated Takeoff runner supplies it:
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

This example explains the retained scenario contract, not a currently verified
isolated launch. The future Dash-owned fixture dependency must supply real
origins and inspected IDs. Don't invent a live target or reuse an expired
test origin.

For manual work in an authorized Dash environment, use its URL, site, and
token with this guide's configuration and inspection commands. Keep config
and tokens outside `takeoff-test/`. A local `/v0` service cannot publish,
run a Dash dry-run, inspect releases, or roll back.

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

Commit only the small revision-A assets, generators, tests, runners, and
this guide. The six generated `.bin` paths are ignored. Keep plans,
inventories, config, tokens, and evidence local and outside the public tree.
All source files deploy, including hidden files. There is no ignore file.

The historical Python final local checks passed six fixture tests, 40 client tests
with 36 library and four CLI configuration cases, the private staging and
HTTP smoke test, one website lifecycle test, 65 publication regressions,
and 16 negative regressions. The scoped Ruff check passed too.
All 14 invalid-source CLI calls exited 1 without network connections.

The lifecycle reproduced the byte counts and generations above, then
restored A to 24 files totaling 50,344,065 bytes. Botocore, pytest rewrite,
and multi-threaded-fork deprecation warnings were left visible.
These commands made no browser, cloud, public, or prod requests.
They check local behavior, not appearance, real-provider permissions or
compatibility, public CDN behavior, or deployed topology.

### Attached native development publication

`website-dev-instance` attaches to an authorized Dash Overmind instance that is
already running. It doesn't start or stop services, create or drop databases,
import destructive test fixtures, purge provider objects, or change the
committed website.

Provision the private fixture separately with Dash's existing
`scripts/setup_takeoff_e2e.py`, following its ownership/descriptor requirements.
The runner needs an already-running authorized development checkout, Overmind,
the existing Dash virtualenv/inspector dependencies, a current native `takeoff`
executable, and the development CA installed in the system trust store.
Provisioning is never part of this command; do not provision against a
persistent test or production database.

Dash integration is explicitly deferred: its sibling `just takeoff-e2e`
launcher still names the removed Python runner and must be updated separately.
Do not use that launcher for this native command. Dash-internal
runtime/provider readiness imports and model/provider failure diagnostics have
no replacement external command here; evidence records them as deferred and
**not verified**, not as successful observations. No live attached-Dash run of
this Rust replacement has been verified.

Use the fixture's exact Dash root origin (not `/v0`), checkout and client.
From Takeoff:

```sh
cargo run --locked -p xtask -- website-dev-instance \
  --dash-root /home/reid/src/dash \
  --dash-origin https://r2ware.127.0.0.1.nip.io:8444 \
  --descriptor /home/reid/src/dash/scratch/takeoff/e2e/fixture.json \
  --client /home/reid/src/takeoff/target/debug/takeoff \
  --run-dir /home/reid/src/takeoff/.scratch/attached-dev/run-unique \
  --evidence /home/reid/src/takeoff/.scratch/attached-dev/evidence-unique.json
```

Choose new absolute output paths for every run, including warm reruns. Add
`--preflight-only` to perform only native read-only checks: descriptor identity,
the existing inspector's owned configuration/retained-selection/served-pointer
observations, and authenticated `releases` selection correlation. It generates
no source revision and launches no push or rollback. `preflight-passed` means
these scoped checks passed, not that deferred provider readiness or upload
compatibility was proven. Missing or incompatible inspector/native prerequisites
fail rather than producing substitute observations.

The descriptor and token file must be owned regular files with mode `0600` and
no symlinks in their paths. The fresh run directory is private (`0700`), and
evidence is atomically replaced and fsynced with mode `0600` outside public source.

The runner reads the token from the descriptor's token file or
`DASH_API_TOKEN` and passes it only in the CLI environment. It never writes
the token to public source, configuration, or evidence. HTTP uses verified
HTTPS with system CA roots and hostname verification; subprocess CA variables
name `/etc/ssl/certs/ca-certificates.crt`. The CLI uses Rustls native roots,
including the installed development CA. Neither bypasses TLS checks. Proxy
inheritance is disabled for HTTP and subprocesses. The existing external Dash
inspector runs through `overmind run` from the supplied checkout; it remains
Dash-owned Python, not an embedded Takeoff implementation.

The sequence is A, repeat A, dry-run B, B, same-content rename, and rollback
to retained A. Each successful push must print `published`. The read-only,
versioned fixture inspector supplies current generations, admitted release
and deployment IDs, canonical source associations, and missing-work plans.
The manifest's `upload_id` identifies the client candidate and must match
the sealed release's `candidate_id`. The inspector's deployment and release
`upload_id` fields identify the server upload row and are matched separately.

The runner compares manifests and sealed envelopes, then fetches public
site and CDN files to check full lengths, SHA-256, and MIME. It covers encoded,
nested, empty, and size-limit files, aliases, removed-path 404s, and separation
of public and internal `release.json`. Normal server publication and reuse
do not require those full-body reads.

Before rollback, the runner fsyncs the generation-bound operation UUID to
evidence. The CLI handles ambiguous outcomes with its bounded recovery
policy. The runner launches each mutation only once, including after ambiguous
timeouts; it does not retry pushes or add another retry policy.

You can rerun against warm CAS and provider storage without deleting content.
Repeat A must plan no site or CDN bytes and upload no blobs or parts.
B and rename may upload only missing content.

Evidence distinguishes planned bytes from measured network bytes. It matches
CLI completion counts and separates this run's single and multipart coverage
from earlier committed plans for the same fixture. A cold run must test a
single PUT and the 16 MiB + 1-byte two-part upload. A warm run doesn't force
uploads just to exercise them. Use the isolated accounting suites to check
request and byte-count rules; the attached run doesn't replace them.

Only one writer may use the fixture target during a run. The runner compares
generations, deployments, and immutable history before and after, and checks
inspection results around HTTP downloads. A competing selection fails the
test. These checks detect races; they aren't a global lock or an atomic
snapshot across HTTP requests.

The JSON evidence keeps scrubbed commands, inventories, inspections, and
per-path status, digest, and MIME results. If a step fails, it records that
step. It excludes signed upload URLs, headers, and provider credentials.
Keep failure evidence and the shared runtime intact. An ambiguous result
doesn't prove failure. Inspect the recorded deployment or rollback ID and
recover with the same identity before changing anything else.

After a failure, the runner attempts one final read-only inspection and records
whether exactly one new owned deployment can be correlated. It never retries
mutations, completes/aborts multipart work, or activates a release during
diagnosis. Authenticated provider HEAD/GET and model-based diagnosis remain
Dash-side deferred evidence; no successful or simulated provider diagnostic is
substituted when that interface is unavailable.

Focused native contract tests (no Dash, provider account, or Docker required):

```sh
cargo test --locked -p xtask website::attached::tests
```

These tests cover private paths, redaction, immutable history, competing
writers, candidate/server identity correlation, exact manifests and namespaces,
multipart/planned accounting, durable rollback intent, and nonpublishing
preflight/failure boundaries. Full HTTP byte/MIME/privacy assertions reuse the
shared website helpers. Actual attached execution still depends on the external
Dash prerequisites above.

For completion, admission, and reuse, Dash treats SHA-256 as the producer's
content identity. It compares provider size, MIME, and SHA-256 metadata
against the authorized producer's content-addressed inventory. It doesn't
require a provider-native checksum HEAD response or full-object GET.

Rollback keeps its public CDN HEAD availability checks. Retained manifests
contain asset URLs, not provider size or SHA-256 metadata, so rollback adds
no metadata checks or schema. Upload checksum headers still apply where
supported. This changes no bucket policy, provider backend, or namespace.
Only diagnostics and end-to-end checks read and hash full response bodies.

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

For recovery, first inspect the fixture using its descriptor, then run
`takeoff status --deployment <recorded-id>` with that site's origin, target,
and private `DASH_API_TOKEN`. Recover a lost commit response with the same
deployment ID. For rollback, use `status --operation <recorded-uuid>` and
keep the release, expected generation, and operation UUID unchanged.
Commit only when the inspected state and prerequisites allow it.
See [Dash's recovery runbook](../dash/docs/external-releases.md#attached-native-acceptance-and-recovery)
for the exact local commands.

`just down` and `just serve` stop and restart the authorized Overmind group
without deleting `scratch/takeoff/{transfer,cdn,e2e}` or admitted site state.
Private receiver plans live in process memory. After restart, status can
record HTTP 409 `transfer_lost` even when verified CAS bytes survive.
This does not resume an upload session. Inspect the old session and keep
cloud and failure evidence before creating a new deployment that can reuse
stored content. Never reset the persistent database or purge a provider
prefix to force a cold run.

Task05 tested that restart without another push. All 18 CAS files and three
private ownership, descriptor, and token files kept their bytes, modes, and
inodes. The recorded deployment became `transfer_lost`, at generation 0
with no selected release.

The Caddy startup fix uses its configuration directory so the loaded and
API-adapted configurations match before reload. Receiver inspection and
trusted Dash HTTPS returned 200. At the end of that run, the five-process
`DashNativeTask05Final` group was running and system Caddy was untouched.

The former cloud-free isolated publication/regression entrypoint has been removed.
Its historical Task05 observations below are retained as history, not new native
verification. The reusable native checks do not launch that fixture or prove
Spaces upload compatibility, public CDN publication, or deployed topology.
Container entrypoints, artifact names, and Cargo package names are unchanged.

Task05 passed 96 Rust tests, strict Clippy, a workspace build, nine
attached-runner tests, five generator tests, one cloud-free website lifecycle,
65 publication regressions, 16 negative cases, and 178 Dash native, Unix,
Caddy, bootstrap, and restart cases. The startup fix added one passing
real-Caddy regression. Both temporary regression databases were migrated
and dropped. The persistent database was neither migrated nor reset.

Exact commands, results, and native recipe observations are in
`.scratch/dash-dev-takeoffd/task05-{summary,scoped,recipe,native,publication}.json`.
Those results cover the listed regressions, not full native provider-backed
acceptance.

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
| `DIRECTORY` / `--directory` | Source directory, default `./_site`. Overrides `tool.takeoff.directory`. Supply one form, not both. |
| `--url` | Dash root or `/api/v2` URL. Overrides project and credential URLs, then defaults to `https://r2ware.dev`. A URL ending in `/v0` selects local staging. |
| `--site` | Site identifier, defaulting to the working directory name as-is. Use 1 to 64 lowercase ASCII letters, digits, or hyphens, starting with a letter or digit. If the directory name is invalid, set `--site` or `tool.takeoff.site`. The website must exist in Dash. |
| `--target` | Target identifier, default `live`. Dash checks the target's existence, name, and authorization. Local target names follow the same general slug rules as sites. |
| `--cdn-prefix` | Literal source-relative prefix, not a glob. Repeat it to form a new list, replacing configured or default prefixes. The default is `["assets/"]`. Matching files go to the CDN. |
| `--no-cdn` | Use an empty prefix list so all files stay site-local. Cannot be combined with `--cdn-prefix`. |
| `--concurrency` | Positive integer, default `4`. Limits concurrent multipart part uploads, not all site-file uploads. |
| `--dry-run` | Compare against the selected Dash release and print JSON paths and missing bytes. Uploads nothing and creates no deployment. |

Use `/` in prefixes. Add a trailing slash to match a directory: `assets/`
matches files inside it, while `assets` also matches `assets-old/logo.png`.
Matching is case-sensitive. Prefixes must be nonempty, safe relative paths.
Absolute paths, traversal, empty components, backslashes, and NUL fail.

## Inspect and recover publication

These commands require Dash authentication but no source directory. They use
the same URL, site, and target settings from `project.toml` `[tool.takeoff]`
as push. Results go to stdout as JSON. Before commit or rollback changes
anything, the client prints IDs and recovery commands to stderr:

```sh
./target/debug/takeoff releases --site my-site
./target/debug/takeoff status --deployment "$DEPLOYMENT_ID"
./target/debug/takeoff commit --deployment "$DEPLOYMENT_ID"
./target/debug/takeoff rollback --release 123 --expected-generation 7
./target/debug/takeoff status --operation "$ROLLBACK_OPERATION_ID"
./target/debug/takeoff rollback --release 123 --expected-generation 7 \
  --operation-id "$ROLLBACK_OPERATION_ID"
```

All but the first example assume you've configured the URL, site, and
target. Set `DEPLOYMENT_ID` and `ROLLBACK_OPERATION_ID` to the UUIDs printed
for that operation. Replace example release `123` and generation `7` with
values from inspection. They are not defaults.

`releases` lists retained IDs, presence and selection flags, and the current
selection and generation. For rollback, choose a retained release and the
generation you inspected. The client generates an operation UUID unless you
set `--operation-id`, and prints the identical retry command before sending
it. Never change the target, release, or generation when retrying.

`commit` retries an existing deployment without scanning or uploading.
It cannot resume unfinished uploads.

`status`, `commit`, and `rollback` report `historical_outcome` separately from
`current_selection`. A committed outcome means the operation succeeded then,
even if a newer release is selected now. Current selection is a separate,
non-atomic snapshot. A `null` value means inspection was unavailable.
Status can report planned, admitted, or prepared work without claiming success.

Status exits zero when the query succeeds. Commit and rollback exit zero
only for a recorded committed success. Rejection, expired or conflicted
state, and unknown or unresolved outcomes exit nonzero. Revoked credentials
still prevent access.

After an ambiguous commit or rollback response, the client queries status
once. If status proves that work is planned, admitted, or prepared, or that
rollback hasn't been created, it allows one retry with the same identity.
It queries status once more if needed. The limit is two mutation attempts
and two status queries, with 30 seconds per request.

Recovery never creates a replacement deployment or rollback or repeats
uploads. If status is unavailable or unresolved, the error includes the ID
and a complete status command. Rollback also prints its identical retry
command. Restore the missing prerequisite, inspect, and retry that operation.
A failed connection does not prove the site is unchanged. The client writes
no token, capability, or recovery record to disk.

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
- The scan computes whole-file SHA-256 digests and per-part digests for
  multipart assets. Dash supplies checksum-locked storage headers, so storage
  rejects changed upload bytes.
- Identical site-file content uploads once, even at several source paths.
  Each path stays in the inventory.
- Dash can reuse CDN assets when the content-addressed key, size, SHA-256
  metadata, and MIME match, without downloading the bodies. This trusts
  authorized producers' content identity; it is not an independent integrity
  check. The same bytes under different filenames may need separate uploads.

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

Edit, add, rename, or remove source files, then push again. The new release
or local candidate contains exactly that push's site-file inventory. Removed
files disappear from the new inventory, while older releases and candidates
stay unchanged. Renaming a site file without changing its bytes can reuse
stored content. Only missing content uploads.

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

Push failures print an error to stderr and exit `1`. Argument errors also
exit nonzero. Dash success requires a `committed` response, a positive release
ID, and a manifest matching the source inventory, client upload ID, and
server-resolved CDN assets. Local success means only that the candidate was
staged and its manifest matched the plan.

Site blobs, single CDN PUTs, and individual multipart parts retry HTTP 5xx,
connection resets, and interrupted request-body transport failures. Each
upload gets three attempts total. The client waits 250 ms before attempt 2
and 500 ms before attempt 3, a 500 ms cap and 750 ms total wait per failed
upload. It closes bodies and responses before waiting.

Before retrying, the client reopens the source, checks its size and the
whole-file or slice SHA-256 against the scan, then seeks back and streams
that slice. A changed or shortened source fails without another request.
Keep files unchanged throughout. Storage checks the streamed checksum too,
catching changes that race the local recheck.

Site blobs and single PUTs upload sequentially. Multipart retries keep
their existing worker slot. The client never resends successful parts or
starts another multipart upload for a failed part.

HTTP 4xx responses, including authentication, checksum, and validation errors,
do not retry. Neither do local source or validation errors or missing part
ETags. Deployment creation and multipart completion do not retry
automatically. Commit and rollback use the status-based recovery above.
Discovery SDK retries are separate.

For a definite upload or source failure before publication, fix the cause
and start a new push to reuse verified content. For an ambiguous publication,
use the printed status, commit, or identical rollback command first.
Don't start a replacement push. If deployment creation loses its response,
the client doesn't retry. Without a deployment ID, it won't upload or commit.

### Transfer-service restarts

Private transfer plans and capabilities live in process memory. They don't
resume after restart. Dash checks the stored deployment binding against the
private plan registry. Confirmed plan loss closes a still-planned deployment
with HTTP `409` and `transfer_lost`. A timeout or unavailable service does not
prove plan loss. Start a new push to reuse verified blobs.

Files on disk cannot restore old blob URLs, local CDN tokens, or multipart
capabilities. Admitted, activating, and committed Dash work keeps its stored
publication state when Rust restarts.

Only one private service may own a transfer root. Startup removes abandoned
`work/` contents without following links. Blob streams use anonymous temporary
inodes, so a crash leaves no reusable partial blob. Startup preserves verified
CAS and every visible `staging/` envelope. Those files can be evidence for an
unresolved publication even when the private plan is gone. Rust neither
chooses the active release nor collects these roots.

To install a blob, Rust checks its size and SHA-256, syncs the inode,
creates an immutable CAS link without replacement, and syncs its parent.
It also syncs any new ancestor directories.

Finalization copies verified CAS content into a separate work envelope.
It installs and syncs the exact `public/` files, then internal `release.json`.
It validates the envelope again, syncs files and directories bottom-up,
renames without replacement into `staging/`, and syncs both source and
destination directories. Only then does it record completion in memory or
return success.

If a directory sync fails after the envelope becomes visible, a retry in
the same process validates and syncs it again rather than replacing it.
A visible rename alone does not guarantee survival after power loss.
Provision the roots durably before startup and use storage that honors syncs.
Local SIGKILL and restart tests do not prove power-loss safety.

### Private Linux deployment boundary

Give `takeoffd` separate `--root` and `--cdn-root` directories and exactly
one listener. Use `--listen 127.0.0.1:8788` for local `/v0` staging, or
`--socket /run/takeoff/transfer.sock` for Dash deployments. TCP is loopback-only.

Unix HTTP creates a `0660` socket in a real directory you provision and
assign to the runtime UID. Unrelated users must have no access; deployments
use mode `2750`. The daemon rejects foreign entries, nonsockets, and live
sockets. It removes a stale socket it owns only after locking the transfer
root. Unix mode opens no TCP listener. This transport is internal to Dash,
not a CLI URL.

Dash runs Rust under a dedicated non-root UID without network namespace
connectivity. It has three writable mounts: transfer storage, local CDN
cache, and the socket directory. Dash web and worker mount transfer and
socket directories read-only and use `DW_EXTERNAL_SYNC_TRANSFER_SOCKET`.
They keep admission, database, and Caddy control.

Completed candidates give the admission group directory mode `0750` and
file mode `0640`. Incomplete temporary and CAS inodes stay `0600`.
Startup doesn't repair permissions recursively. Migrate existing storage
with writers stopped before using it.

Caddy has a separate non-root UID, read-only site mounts, and group-readable
sealed public files. Internal `release.json` stays owner-only at `0400`;
website `public/release.json` stays public. Dash staging is masked from
Caddy. Existing restricted-rsync ACLs stay intact, and private email bodies
never enter sealed public roots. Rust has no mount for admitted releases,
target pointers, or Caddy administration.

See Dash's [storage ownership guide](../dash/docs/storage-ownership.md)
and [external release operations](../dash/docs/external-releases.md) for
initialization, static binary and image commands, and migration with writers
stopped. These links assume a Dash checkout at `../dash`.

The local Docker and CLI test, `testdb/test_external_sync_topology.py`, uses
local images you select, disposable mounts and database, ordinary Unix and
loopback endpoints, and the existing S3 fixture. It does not approve deployed
topology or a real provider. Those rollout checks are still required.

### Private transfer resource limits

All `takeoffd` limit flags require positive values:

| Flag | Default | Scope |
| --- | ---: | --- |
| `--max-manifest-bytes` | `2097152`, 2 MiB | JSON and control-body bytes, limited before deserialization |
| `--max-pending-plans` | `128` | Registered plans, including finalized plans awaiting explicit cleanup |
| `--max-concurrent-uploads` | `16` | Active site/single/part body streams and local multipart assembly |
| `--max-temporary-bytes` | `10737418240`, 10 GiB | Reserved temporary and candidate file bytes |
| `--plan-ttl-seconds` | `3600` | Maximum private plan lifetime |

Admission is atomic and does not wait for capacity. Exhausted plan or upload
counts return `429`; exhausted bytes return `413`. These checks happen before
file creation or request-body reads. Each root's exclusive Linux `flock`
prevents a second service process, including during startup recovery.

The byte limit counts new file contents, not logical CAS references:

- A site-blob or local single-object stream reserves its full declared size
  before opening the anonymous inode. Failed, disconnected, or cancelled
  streams release the reservation only after closing that inode. Verified
  CAS and installed CDN objects are durable caches outside the temporary
  quota. Provision their storage separately. Shared CAS hashes aren't charged
  once per reference.
- Each distinct missing local multipart object reserves twice its declared
  size before creating the directory or capability. Reused objects and
  duplicate references reserve nothing extra. The reservation covers accepted
  parts plus replacement parts, or accepted parts plus one assembled output
  under the exclusive multipart gate. It stays reserved until plan cleanup,
  even after completion.
- Finalization reserves copied site-file bytes plus serialized internal
  metadata and its newline before creating candidate work. Aliased CAS
  content copied into separate files counts once per copy. When publication
  makes a candidate visible, its reservation moves to retained state, even
  if the following sync fails. Failed candidate cleanup leaves those bytes
  charged until restart rather than claiming occupied space is free.
- Before accepting allocations, startup measures all regular files in every
  retained visible candidate, including truncated metadata. It doesn't trust
  the manifest's sizes or rebuild capabilities from it. If a lower quota
  leaves startup over capacity, no new positive-byte reservation is allowed.
  Unknown candidates stay as evidence, not automatic deletion targets.

The quota counts file contents, not allocated filesystem blocks or inode and
directory overhead. Use filesystem capacity controls for a total-disk limit.
Dash accounts separately for staging and admission copies and provider work.
Presigned Spaces uploads bypass Rust, so these stream limits do not limit
provider network concurrency.

At expiry, the service revokes capabilities and interrupts stalled body
reads. One reaper runs every 30 seconds. It waits for expired operations to
finish, removes their private multipart work and registry and capability
metadata, then releases reservations. Failed removal stays revoked and
charged for another cleanup attempt. Visible candidates stay charged and
preserved while publication is unresolved.

Dash can shorten a private plan's deadline with the internal
`x-deploy-expires-at` Unix-seconds header on `POST /v0/plan`. It cannot extend
the configured maximum. New and continuing operations fail with `410` after
expiry.

Trusted Dash uses `DELETE /v0/plans/{uuid}` for final cleanup. Rust revokes
authorization, interrupts streams, waits for writes and finalization to
close, then removes that candidate and its multipart work before releasing
reservations. Unknown or closed IDs return `204`, including repeat calls.
After restart, it can remove a retained UUID without restoring authorization.

Cleanup continues if the caller disconnects. Storage failures return an error
and retain ownership and charges for retry. Dash must first resolve whether
it still needs the candidate. Rust never selects, evicts, or deletes an
active Dash release.

Startup clears only abandoned `work/`, including accepted local multipart
parts. It never deletes visible `staging/` envelopes by age. Dash's five-minute
cleanup closes known private and provider IDs. Confirmed terminal, unadmitted
session metadata expires one day after its original deadline. Admitted
mappings and historical outcomes remain.

If a provider UploadId is lost before persistence, cleanup doesn't infer it
from a prefix, key, or age. It can outlast application expiry under the
operator's one-day multipart lifecycle policy. Local emulation doesn't prove
that Spaces has that policy or that it works with other producers.

### Retained releases and private CAS collection

Dash's five-minute cleanup keeps the newest five releases per target, plus
older selected releases, prepared rollback pins, unresolved activation
candidates and prior roots, and immutable roots referenced by loaded Caddy
configuration. Unavailable or unrecognized edge state stops collection.
Inspect retained IDs before rollback. A historical success does not keep
the old release forever.

Collection holds preparation, ordered site-publication, and shared edge
locks while marking, deleting, and taking the CAS snapshot. A durable
journal records exact release deletions across interruptions. Unknown
numeric envelopes remain as evidence. Collected uploads cannot be admitted
again, but committed operation outcomes remain queryable.

Cleanup removes only known obsolete candidates, staging envelopes, and
releases. Retained releases and live pending sessions keep shared blobs
from collection.

Trusted Dash sends `POST /v0/gc` with `{"blobs":["<sha256>", ...]}` and gets
`{"deleted_blobs":[...]}`. Rust combines those roots with open plans and
validated visible candidates. It blocks preparation, blob installation,
and finalization while marking and deleting its CAS files relative to
directory descriptors, then syncs their parents.

Invalid candidate evidence stops collection until exact-ID cleanup resolves
it. Restart never recreates a private capability. Read-only inspection is
a snapshot and does not pin a GC root.

Like `/v0/plan`, this endpoint is private and trusted-only. It neither
decides publication nor deletes CDN objects. Control-body limits apply to
GC too. An oversized root snapshot fails without deleting CAS content.
It isn't split into partial root sets, which would be unsafe.
The collector changes neither provider multipart lifecycle nor prod bucket
policy.

### Dash publication restarts

Dash installs and syncs staged and admitted envelopes before activation.
Under the site lock, it saves activation intent and prior selection before
changing Caddy or pointers, then records generation and outcome.

After restart, before accepting conflicting publication work, Dash checks
the candidate, target pointer, and loaded Caddy configuration again. It
either proves and records success, restores the prior edge and permits the
same admitted commit, or keeps the intent unresolved and blocks unsafe work.
Restore an unavailable edge, disabled target, or corrupt or missing candidate.
Deleting the evidence is not recovery.

A committed result records past success, not current selection. Repeating
an old commit after a newer publication won't reactivate it. A lost response
proves neither success nor failure. Keep the printed ID and use status,
commit, or the identical rollback command. Inspect current selection
separately to find what is live.

Dash's Linux failure tests are in `testdb/test_external_sync_client.py`.
They use the CLI, Rust, Dash HTTP, disposable PostgreSQL, loopback S3, and
Caddy fixtures from the repeat-publication tests. They interrupt CAS,
candidate creation, admission, activation, and outcome recording. Cases
cover separate and combined process restarts, cleanup ownership after lost
acknowledgements, competing publication, rollback, and retention, and exact
file deletions in the next served release.

Caddy validation or load rejection keeps the previous selection until the
same deployment can finish. These tests need no cloud credentials.
They check process restarts, not physical power loss, real providers, or
deployed topology.

| Error or symptom | Action |
| --- | --- |
| Dash API key required | Set `api_key` in `~/.config/dash/credentials.toml` or export `DASH_API_TOKEN`, or use the explicit `/v0` URL for a local service. |
| Connection refused | Check the URL and whether the endpoint is available. |
| Site or target rejected | Check the identifier, target configuration, and token authorization. |
| Symlink or special-file error | Replace the unsupported entry with regular files. |
| File exceeds 16 MiB outside every CDN prefix | Add a matching prefix or reduce the file size, then push again. |
| Source changed or integrity check failed | Keep the source stable, then push again. |

## HTTP protocol

### Coordinated upload/publication boundary v1

The replacement protocol is specified in Dash's
[Takeoff boundary v1](../dash/docs/takeoff-boundary.md). Dash publication,
authenticated durable sessions, provider transfers, automatic daemon hook
enforcement and publication outcome forwarding are implemented. The CLI/runtime
cutover remains scheduled. Do not deploy intermediate task states.
Earlier local TCP `/v0` examples describe the pre-cutover receiver and no longer
work with the updated daemon: TCP exposes only `/v1`. Trusted `/v0` remains on
the private Unix socket until its scheduled caller/state removal, never as an
authentication fallback.

`deploy-server`/`deploy-core` own transfers, provider operations, durable upload
sessions, resource limits and temporary cleanup. `deploy-client` sends its Dash
token in `Authorization: Bearer` on each authenticated daemon request; the daemon
asks the configured Dash origin to authorize each new request and again before
publication, with no positive auth cache. It cannot use PostgreSQL, Dash models,
database locks or Caddy. Existing owner/superuser deployment permissions remain;
collaborator roles do not gain deployment permission.

Dash calls use the client's current Authorization header plus a separate
configured `X-Takeoff-Service-ID` and
`X-Takeoff-Service-Authorization: Bearer <service-secret>`. Never accept those
service headers from clients. Hook destinations are fixed configuration, not
client callback URLs. Do not forward either credential to providers, follow
credential-bearing redirects, disable TLS checks, or persist tokens for retries.
After restart the daemon may read its bound recorded Dash outcome with service
authentication alone, but publication/recovery mutations require fresh user
authorization. Missing Dash authorization fails closed, not back to `/v0`.

Persist an upload UUID and a separate publication `operation_id` UUID before
finalization, one fixed site-ready event UUID, and the canonical inventory
SHA-256 identity. Dash returns stable user/website IDs, enabled target/generation,
an opaque provider profile, persisted storage environment, exact asset namespace,
CDN base and opaque handoff-root namespace. It returns no database details,
provider secret or arbitrary server path. Preserve that binding across retries;
an ID with changed content/site/target/principal is a conflict, not a new plan.
The full canonical inventory and digest rules are in the normative contract.

The implemented daemon session API is:

- `POST /v1/websites/<slug>/uploads`: body `{version:1,target,files,cdn_blobs?}`,
  with each file `{role,path,size,sha256}` and role `public` or `private`.
  Optional CDN entries are `{path,size,sha256,content_type,parts_sha256}`, without
  client-selected provider keys/URLs. The daemon allocates upload/operation/event
  UUIDs and reserves capacity; `201` is transfer admission, not publication.
- `PUT /v1/websites/<slug>/uploads/<upload_id>/files/<role>/<path>`: stream only
  the declared entry with fresh Dash upload authorization; size and checksum
  must verify before atomic installation. This URL is not a bearer capability.
- `GET /v1/websites/<slug>/uploads/<upload_id>`: fresh Dash inspection and verified
  progress, without cleanup or recovery. Resume uses this same ID and newly
  supplied credentials after restart.
- `DELETE /v1/websites/<slug>/uploads/<upload_id>`: fresh upload authorization,
  durable cancellation, writer interruption/drain and exact temporary cleanup.
  Quota is released only after deletion is durable. Expired/closed uploads cannot
  write, even after restart. Failed cleanup retains its reservation.
- `POST .../uploads/<upload_id>/plan`: reuse exact verified content from the same
  owner/site/target/policy and perform exact provider HEAD/streaming GET discovery.
  Return canonical inventory, missing files and saved provider operations.
  Renames/deletions produce a new exact tree; reused content is independently
  copied, not hard-linked. Provider aliases share one key/operation.
- `PUT .../uploads/<upload_id>/assets/<asset>/single` and
  `PUT .../uploads/<upload_id>/assets/<asset>/parts/<number>`: `<asset>` is the
  zero-based canonical CDN-inventory index; parts are one-based exact 16 MiB
  slices (short final slice). Spool/verify bytes before a signed provider write.
- `POST .../uploads/<upload_id>/assets/<asset>/complete`: complete only saved
  ordered parts/ETags/checksums, then prove the stored full-object digest.
  Retry ambiguous completion under the same saved operation and remote ID.
- `POST .../uploads/<upload_id>/finalize`: verify all mixed inputs/assets, deliver
  the post-file batch, install/seal the immutable handoff, freshly authorize
  `publish` and automatically submit the original site-ready event. The response
  embeds Dash's validated `publication`; held/accepted/pending is not success.
- `POST .../uploads/<upload_id>/recover`: freshly authorize `recover`, then ask
  Dash to reconcile the same submitted operation. No daemon recovery algorithm.

Creation durably allocates fixed site/pre-file/post-file event identities before
callbacks. Pre-site and whole-inventory pre-file batches must allow before any
payload spooling, local reuse or provider initiation/write. Post-file runs only
after every declared mixed input and provider object is verified; reused entries
are covered too. A failed hook stops writes or publication and retries retain its
exact identity/content. Only live request headers reach callbacks.

Upload mutations freshly authorize `upload`; final submission separately checks
`publish`. GET freshly authorizes `inspect`, then service-reads the exact original
publication without saving, cleaning or repairing anything. Recovery authorizes
the principal and delegates original-generation reconciliation to Dash rather
than rejecting an operation's own already-selected generation locally.
Transfer errors use the safe boundary envelope. Provider discovery failures are errors,
not fabricated misses or successful plans. Assets at or below 16 MiB use a single
PUT with an empty part list; larger assets declare exactly their ordered slice
digests (maximum 10,000 parts). Private inputs cannot use CDN storage; private
paths rooted at internal `public` or `release.json` names are reserved.

Provider configuration is separate and mandatory: `--provider-endpoint`,
`--provider-bucket`, `--provider-region`, `--provider-credentials-file`; optional
`--provider-ca-file` adds a nonempty PEM CA bundle. The credentials file is an
owned private no-follow JSON file with only `access_key` and `secret_key`.
The configured opaque profile maps to this one administrator-selected S3 backend.
Only loopback fixtures may use HTTP; HTTPS verification, redirect rejection and
proxy isolation remain enabled. Path-style SigV4 provider requests carry only
provider credentials. All bytes pass through bounded authenticated daemon
spooling; no provider secret or presigned capability is given to the client.

Start the daemon with `--dash-origin`, `--dash-service-id`,
`--dash-service-secret-file`, `--provider-profile` and `--handoff-namespace` in
addition to its existing roots/listener/limits. The secret file must be owned and
private (`0600` or `0400`), not a symlink. Optional `--dash-ca-file` supplies a
nonempty PEM trust bundle; TLS verification stays enabled. Only loopback fixtures
may use HTTP. The origin cannot contain a path, query or credentials. Unknown
profile/namespace, malformed/denied authorization or an unavailable Dash fails
closed; redirects and inherited HTTP proxies are disabled.

`sessions/<upload_id>/record.json` stores the immutable service/user/site/target,
generation/policy, inventory, identities, deadline and reservation, never a bearer
or a credential cache. Mutable files live under separate `payload/public/` and
`payload/private/` directories within that session, not the served tree or final
handoff. Reserve twice all declared input bytes (including CDN assets); reserve
exact handoff metadata before construction. Configured pending, byte, stream and
TTL limits apply. Provider intent UUIDs precede initiation/PUT/completion effects;
returned remote multipart IDs are durable before part writes. Failed/ambiguous
effects keep evidence and occupied quota. Known IDs resume without initiation.
An initiation with no received remote ID stays unresolved and charged rather
than inventing a replacement or pretending abort succeeded. Cancellation is
durable before provider abort/cleanup. Never delete completed provider objects:
Dash may retain publication references.

Finalization pins `finalizing` work under the session's `handoff-work`, then
installs exact mixed `staging/<upload_id>` with files `0440` and directories
`0550` before recording `held`. Its root is temporarily owner-only during
cross-parent rename; it is sealed/synced before any Dash consumption. Public
files live below `public/`; private bodies retain their paths beside it.
Held trees are never rewritten, expired or aborted. Only an exact bound Dash
`handoff.state: released` acknowledgement permits durable release then deletion.
The cleanup worker uses service-only, observational publication-status reads;
404, unknown/held, mismatched or unavailable results never authorize removal.
Deletion failures stay charged and retry from durable `released` after restart.
There is no client acknowledgement/deletion override. Saved submission intent
survives restarts without a bearer; service-only inspection reconciles release.


Daemon-to-Dash calls use `/api/v2/websites/<slug>/takeoff`:

1. `POST /authorize` with action `inspect`, `upload`, `publish` or `recover`;
   receive only that authorized scope and storage policy.
2. `POST /events` with versioned `site.pre_upload`, `files.pre_upload` and
   `files.post_upload` messages. A pre-hook rejects before writes; post-file
   acknowledges verified transfer, including reused content, not public serving.
   Batch by inventory entries, not chunks. Persist event IDs/decisions without
   Authorization headers.
3. Finalize the complete public/private envelope at the configured shared root's
   `staging/<upload_id>`, sync it, drain writers and make it immutable. Private
   `_emails` inputs are not public files or CDN assets. Call `POST /site-ready`
   with the exact binding, canonical inventory and handoff namespace; never
   send an absolute path or a client-chosen URL.
4. Dash validates/copies/parses the whole tree, admits private revisions and a
   public-only release, and runs existing symlink/Caddy publication synchronously.
   If the response is lost, or an identical request is still running (`202`),
   read `GET /publications/<operation_id>`. It only inspects; it cannot repair.
   Explicit `POST /publications/<operation_id>/recover` uses fresh authorization
   and the same upload/digest. Duplicate site-ready never implicitly retries a
   failed attempt or reactivates an old committed release.
5. Delete only that temporary handoff after Dash durably reports its matching
   `handoff.state: released`. Admission may release temporary input before
   activation succeeds. Hold inputs across cleanup, expiry and restart when an
   attempted callback's result/acknowledgement is unknown. Retained Dash releases,
   private revisions and rollback pins are not daemon cleanup targets.

Finalize/status responses embed Dash's outcome as `publication`, separately
from upload progress. Validate returned IDs, digest and manifest. Print `published`
and exit zero **only** for `state: committed`, `result: succeeded`; staged,
admitted, acknowledged or pending is never success. Preserve safe
`error.{code,stage,message,details}` through CLI output, with nonzero exit for
definite publication failure. A timeout is `unknown`, not fabricated failure,
and includes the original ID and status/recover command. Each control call is
bounded to 30 seconds; pending polls honor `Retry-After` and stop after 30 seconds
with a nonzero pending/unknown result. Do not create another upload/publication
to resolve uncertainty. A historical committed response must not reselect itself
after a newer publication. Dash continues to own recovery and retained rollback.

The canonical contract includes the behavioral cases tasks 02–07 must implement:
invalid/revoked credentials and cross-site binding, private input rejection and
unserved bodies, hook ordering, duplicates/conflicts, delayed publication,
parse/real-Caddy rejection, unknown outcomes, restarts, explicit recovery and
acknowledgement-safe cleanup. Task 01's local fixture checks trace only the
existing path; they do not prove the new protocol or provider/cloud compatibility.

### Current pre-cutover HTTP protocol

Normal pushes use the Dash root's `/api/v2/websites/{site}/sync` API:

1. The client generates an upload ID and sends `POST /deployments` with
   `{manifest: {version, site, target, upload_id, files, assets: [], cdn_blobs}}`.
   Site files include path, size, and SHA-256. CDN blobs also include content
   type and, above 16 MiB, ordered per-part SHA-256 hex digests.
2. The plan returns a deployment ID, missing site blobs, resolved assets,
   and single or multipart upload descriptors. Storage PUTs use the
   descriptor's signed headers, including the SHA-256 checksum. Dash bearer
   credentials go only to Dash API requests, never storage PUTs.
3. `PUT /deployments/{id}/blobs/{sha256}` streams missing site content.
   `POST /deployments/{id}/multipart/complete` sends the plan ID, storage
   upload ID, key, whole-file SHA-256, and ordered part numbers and ETags.
4. `POST /deployments/{id}/commit` returns
   `{manifest, release_id, state: "committed"}`. The six-field manifest keeps
   the client upload ID. The positive integer release ID identifies Dash's
   admitted release separately. The client checks the returned manifest
   against the source inventory and planned canonical asset URLs.

Before uploading, the client checks every upload descriptor, the full
resolved CDN inventory including reused objects, and missing site blobs
against scanned sources. If it rejects the plan, nothing transfers.

Local `/v0` plans keep site, target, and file roles, with plan-scoped blobs,
a filesystem CDN stand-in, multipart completion, and staging finalization.
One service can hold independent site and target plans. Blob writes must
match that plan's inventory.

For read-only planning, Dash calls `POST /v0/inspect` with the same site and
target inventory but only `SiteFile` entries. After validating the inventory
and checking cached content, it returns `{missing_blobs: [{sha256, size}]}`.
Inspection creates no saved plan, staging root, multipart work, or CDN objects.
Corrupt cache content fails rather than being reused or treated as missing.

`GET /v0/plans/{id}` returns `204` for an unexpired open plan in the current
process, `410` for a registered closed or expired plan, and `404` otherwise.
Candidate files cannot recreate a lost plan, token, accepted part, or
completed operation.

## Reproduce local acceptance without cloud access

From the Takeoff checkout:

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

The [Dash local acceptance recipe](../dash/docs/external-releases.md#final-reproducible-local-acceptance)
runs unit, filesystem, and database tests, plus a real-process sequence of
publish, unchanged repeat, rollback, restart, and recovery. It creates only
its own `dashdb_test_*` database and uses existing fixtures, real binaries,
loopback services, and inert storage credentials.

The crash tests need Linux x86-64, GDB with Python support, and local
PostgreSQL and Caddy. The separate topology test also needs local Docker
images already present; it never pulls them. You don't need a temporary
verification script, prod hostname, public debug endpoint, runtime gate,
or cloud credential.

The [phase-1 evidence](.scratch/takeoff-phase-1/tasks.md#task-12-observed-implementation-and-evidence--2026-11-01)
records commands, results, fixture sizes, request categories, crash outcomes,
and permissions. Local failure tests check process restarts and sync order,
not physical power cuts, atomic transactions across systems, real Spaces,
public CDN behavior, or deployed topology.
The [remaining rollout checks](.scratch/takeoff-phase-1/plan.md#remaining-rollout-gates)
are still open. Phase 2 is separate.

## Help

```sh
./target/debug/takeoff --help
./target/debug/takeoff push --help
```
