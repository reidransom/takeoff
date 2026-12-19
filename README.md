# Deploy an existing project with Takeoff

Takeoff deploys built static files to an existing external-build website in
Dash. Create the website and enable its target before deploying. Takeoff can
also prepare a missing `preview` target on the first share.

## Install

With [mise](https://mise.jdx.dev/):

```sh
mise use -g github:reidransom/takeoff
```

On macOS (Intel or Apple Silicon) or Linux (x86-64, ARM64, ARMv5–v7, RISC-V 64):

```sh
curl -fsSL https://raw.githubusercontent.com/reidransom/takeoff/main/install.sh | sh
```

Installs the latest client to `~/.local/bin` after SHA-256 verification.
Add that directory to `PATH`, then run `takeoff --help`.
The script and release assets must be publicly accessible.

On Windows (x86-64 or ARM64), extract `takeoff.exe` from the matching
[release ZIP](https://github.com/reidransom/takeoff/releases) and put it on `PATH`.

## Deploy from a build directory or CI

Takeoff works with built files. It needs a service URL, a website, a deployment
branch and an API token. You can deploy from an extracted archive without a Git
checkout. Set `TAKEOFF_API_TOKEN` through your CI secret store or read it
interactively in Bash.

```bash
read -rsp 'Takeoff API token: ' TAKEOFF_API_TOKEN
echo
export TAKEOFF_API_TOKEN
```

For example, run these commands in a directory named `my-project` containing
`_site/index.html`. The site `my-project` and its `preview` branch must exist.
A dry run contacts the service to compare files. A push transfers missing
content and publishes a release. Removing a file from the build also removes
it from the next release.

```bash
takeoff --branch preview --dry-run
takeoff push --branch preview
takeoff releases --branch preview
```

Running `takeoff --branch preview` also pushes. To publish the live website,
select `--branch main` explicitly or configure that branch on the target.
Each branch-specific command takes `--branch` first and the selected target's
`branch` second. It fails before connecting when both are absent.

| Setting | Default | Command-line override |
| --- | --- | --- |
| Service URL | `https://r2ware.dev` | `--url https://dash.example` |
| Website | Working directory name | `--site existing-site` |
| Target | `default` | `--target dev` |
| Source directory | `./_site` | `--directory ./dist` or positional `./dist` |
| CDN prefixes | `["assets/"]` | Repeat `--cdn-prefix` to replace the list or use `--no-cdn` |

Files under `assets/` go to the CDN by default. Use their canonical CDN URLs
in your pages. For a site using the original paths, supply `--no-cdn` on the
dry run and push. Site-local files have a 16 MiB limit. Keep secrets, logs
and private configuration outside the build directory.

## Publish PIN-protected pages

Place protected output in `private/<group>/` beneath your build directory.
For example, `_site/private/guests/index.html` and
`_site/private/guests/files/schedule.pdf` belong to the same group. Publish
using the usual command and manage PINs in Dash. A group without a PIN stays
locked. The root index and files directly in `private/` have no visitor group.

These files use the existing private transfer role. The daemon stores them
outside `public/` and never sends them to the CDN, even when a CDN prefix
overlaps. The 16 MiB local file limit applies. Exclude private entries from
public discovery files during the site build and keep private files out of
asset preparation. Use matching client, daemon and Dash builds.

## Prepare, upload and finalize separately

Use `push` for a complete standalone deployment. Use separate commands when
the build needs the authorized CDN URL or when an approval must occur after
transfer. Keep the same target, site and branch throughout.

```bash
set -e
cdn_url=$(takeoff prepare-deploy --branch preview)
# Build _site with asset references based on "$cdn_url".
upload_id=$(takeoff upload --branch preview)
takeoff finalize --branch preview --upload "$upload_id" --json
```

- `prepare-deploy` makes one request. Dash checks the enabled default `main`
  and the requested destination. It can create a missing standard `preview`.
  Custom previews must already exist. With `--json`, the reply contains
  `cdn_url`. Use `takeoff cdn-url --branch preview` for a read-only lookup.
- `upload` transfers files and prints the original upload UUID, or a JSON
  object with `upload_id` when given `--json`. It leaves the current release
  selected. Save the UUID before starting another process.
- `finalize` uses the original upload without accessing the build directory.
  A scoped deployment requires confirmation from its authorizing caller
  before this step. A changed destination or expired transfer requires a
  fresh deployment. Successful JSON contains `url`, `branch`, `environment`,
  `upload_id`, `operation_id` and `manifest_id`.

## Read website status

`takeoff site-status --json` reports the standard preview and live website
without requiring a branch. Supply `--branch draft` to prefer that enabled
custom preview. Add `--local-preview -` to include a local preview report
from stdin. For a standalone transfer, use
[`takeoff status --upload`](#inspect-and-recover-a-publication) with the site's
API token.

To inspect a managed publication, the caller supplies a fresh read grant
scoped to the original upload. For example, with the grant in `STATUS_TOKEN`,

```bash
takeoff site-status --json --branch draft --upload "$upload_id" --api-key-env STATUS_TOKEN
```

The optional `--upload` performs a separate read for the original publication.
Its `outcome` contains the upload ID, original branch, nullable operation ID,
state and result. The current preview can belong to a different branch.
Missing evidence or an unknown result leaves the publication unverified.
Status never initiates a deployment or recovery.

## Optional overrides

CLI options override the selected target in `project.toml`. Each target uses
built-in defaults for omitted settings and inherits nothing from other targets.

```bash
takeoff --branch preview --directory ./dist --site existing-site --no-cdn --dry-run
takeoff --branch preview --directory ./dist --site existing-site --no-cdn
```

To replace the CDN-prefix list:

```bash
takeoff --branch preview --cdn-prefix assets/rev/ --cdn-prefix media/
```

Don't combine `--no-cdn` with `--cdn-prefix`, or `--directory` with a positional
directory. You can also use `takeoff push`; put its options after `push`.
Don't mix root deployment options with a subcommand.

## Multiple deployment targets

Keep `./project.toml` in the project root, outside the build output. Add one
line per target under `[takeoff]`.

```toml
[takeoff]
default = "https://r2ware.dev/expfly"
dev = "https://r2ware.smart.r2box.dev:8444/expfly"
```

The URL combines the service origin with a single Dash site slug. Here both
targets deploy `./_site` to the site `expfly` on the branch you specify.
Omit the slug to use the working directory name. Use HTTPS except for local
loopback testing. Keep credentials, query strings and fragments out of URLs.

You can create the same configuration from the CLI. These commands only
manage local settings. They work without Git, credentials or a build.

```bash
takeoff target add default https://r2ware.dev/expfly
takeoff target add dev https://r2ware.smart.r2box.dev:8444/expfly
takeoff target list
```

Once the website and publication branch are enabled in Dash, preview or deploy
from the project root. Even a dry run contacts the selected service.

```bash
takeoff push --branch preview --dry-run
takeoff push --branch preview
takeoff push dev --branch preview
takeoff push dev --branch preview --directory dist
takeoff releases --target dev --branch preview
```

If `dev` names both a target and a directory, `takeoff push dev` stops.
Use `takeoff push --target dev` for the target or `takeoff push ./dev` for the
directory. A bare name matching only a directory still selects that source.
For scripts, prefer `--target dev` so a missing target fails even if a local
`dev` directory exists. Without the `push` subcommand, a positional argument
always selects the source directory.

To rename, redirect or remove a local target, run the corresponding command.

```bash
takeoff target rename dev staging
takeoff target set-url staging https://staging.example.com/expfly
takeoff target remove staging
```

### Per-target settings

Use a table for overrides. Takeoff accepts inline and expanded tables together
with URL strings. In a table, specify the service URL and site separately.
`target set-url` preserves the other fields. Giving it an origin alone clears
the explicit site.

```toml
[takeoff]
default = { url = "https://r2ware.dev", site = "expfly" }

[takeoff.dev]
url = "https://r2ware.smart.r2box.dev:8444"
site = "expfly"
directory = "./dist"
branch = "preview"
api_key_env = "DEV_API_TOKEN"
```

The target's `cdn_prefixes` replaces the CDN path list and `[]` disables
CDN uploads. If CDNware shares the file, use tables with the CDN settings
it requires, or supply the build configuration to `cdnware --config - _site`
on stdin.

## Credentials and site checks

Set `DEV_API_TOKEN` for the example dev target. To use a CI-specific secret
and verify the destination before contacting the service, pass the name of
the variable and the expected site slug.

```bash
takeoff push dev --api-key-env CI_SITE_TOKEN --expect-site expfly
```

`--expect-site` checks the target's site or the working directory name if
the target omits it. A conflicting `--site` fails, even if it would override
a configuration mistake.

Takeoff reads one environment variable, selected in this order.

1. `--api-key-env NAME`
2. The selected target's `api_key_env`
3. `TAKEOFF_API_TOKEN`

A missing selected key never triggers a fallback. A malformed token fails
validation. When a key is unset, `site-status` can still return local status
with a warning. An explicit `--url` also uses the selected key. Only send
it to a service you trust.

## Inspect and recover a publication

Use the original upload UUID and branch when a response is lost. Inspect the
transfer before retrying. Standalone recovery requires a valid API token for
the site and acts on the existing upload.

```bash
takeoff status --branch preview --upload "$upload_id"
takeoff recover --branch preview --upload "$upload_id"
```

The second command asks the daemon to recover the publication. For direct
Dash recovery, supply the original publication operation ID and manifest
digest together with that same upload UUID.

```bash
takeoff recover --branch preview --upload "$upload_id" \
  --publication "$operation_id" --manifest "$manifest_id"
```
