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

## Deploy

You can [use a Git session](#use-a-git-session) or set `TAKEOFF_API_TOKEN` to
an API key for the website owner or an authorized superuser. Use your CI
secret store or enter the token in Bash without putting it in your shell
history.

```bash
read -rsp 'Takeoff API token: ' TAKEOFF_API_TOKEN
echo
export TAKEOFF_API_TOKEN
```

If you're upgrading, rename `DASH_API_TOKEN` to `TAKEOFF_API_TOKEN`.
Takeoff no longer reads `~/.config/dash/credentials.toml`. Move any custom
`api_endpoint` to the target's `url` or use `--url`, omitting `/api/v1`.

For a project with built output in `_site/`:

```text
my-project/
└── _site/
    ├── index.html
    └── assets/
        └── app.css
```

Change into `my-project`, preview the changes, then publish:

```bash
cd my-project

takeoff --dry-run   # Preview added, changed and removed paths.
takeoff             # Upload missing content and publish.
takeoff releases    # Inspect retained releases and current selection.
```

Without project configuration, the defaults are:

| Setting | Default | Command-line override |
| --- | --- | --- |
| Takeoff URL | `https://r2ware.dev` | `--url https://dash.example` |
| Website | Current working directory name, such as `my-project` | `--site existing-site` |
| Target / branch | `default` / current Git branch | `--target dev` / `--branch preview` |
| Source directory | `./_site` | `--directory ./dist` or positional `./dist` |
| CDN prefixes | `["assets/"]` | Repeat `--cdn-prefix` to replace the list; `--no-cdn` to disable it |

The site is the directory name as-is; pass `--site` if invalid. Outside Git or
in detached HEAD, supply `--branch` or configure `branch`.

Files under `assets/` go to the CDN by default, not their original site paths.
Use their canonical CDN URLs in your pages. If your pages expect the original
paths, pass `takeoff --no-cdn` for both previews and pushes. Site-local files
cannot exceed 16 MiB.

## Use a Git session

Install `git-credential-r2ware` on your `PATH` and select it on the target in
`project.toml`. For example, to use the existing Git session for `expfly`,
replace the compact `default` URL with this table.

```toml
[takeoff.default]
url = "https://r2ware.dev"
site = "expfly"
credential_helper = "git-credential-r2ware"
```

Run `takeoff releases` to check an existing session. A push can start sign-in.
Takeoff only runs a helper when the selected target names it, even if Git
already uses that helper. The helper receives the server scheme and host,
including any non-default port. A missing helper or session never causes
Takeoff to retry with the global token.

Use a `git-credential-<name>` executable on `PATH` without a path, arguments
or shell commands. The helper must return a bearer token in the `password`
field of its Git `get` response. Read-only commands, including `releases` and
`--dry-run`, and one-time approvals first require the helper's
`whoami --json <origin>` command to succeed.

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

## Prepare a Git deployment

Run `takeoff prepare-deploy --verify-git` before building or calling
`takeoff cdn-url`. Preparation checks the configured site and branch, requires
an enabled default `main`, and creates only a missing `preview`. Other branches
must already exist. A retry reads the target again. Neither `cdn-url` nor
`site-status` provisions a target.

After building and rewriting assets, run `takeoff push --json --verify-git`.
Both Git checks require a clean checkout at the current origin tip. For pFly,
Takeoff also checks `PFLY_REVISION`, `PFLY_BRANCH`, `PFLY_ENVIRONMENT` and the
confirmed live `PFLY_TARGET_URL` when provided. The upload and final activation
each recheck the pFly destination and checkout. Preparation grants no additional
publication permissions.

## Optional overrides

CLI options override the selected target in `project.toml`. Each target uses
built-in defaults for omitted settings and inherits nothing from other targets.

```bash
takeoff --directory ./dist --site existing-site --no-cdn --dry-run
takeoff --directory ./dist --site existing-site --no-cdn
```

To replace the CDN-prefix list:

```bash
takeoff --cdn-prefix assets/rev/ --cdn-prefix media/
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
targets deploy `./_site` to the site `expfly` on the current Git branch.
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
takeoff push --dry-run              # Preview the default target.
takeoff push                        # Deploy to default, just like takeoff.
takeoff push dev                    # Deploy to dev.
takeoff push dev --directory dist   # Deploy dist instead of _site.
takeoff releases --target dev       # Inspect dev releases.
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

**CDNware compatibility.** If CDNware reads this same project file, keep
every target in table form and include the `cdn_base_url` required by CDNware
for preparation. Its shared-project reader rejects `credential_helper` and
string entries such as those created by `target add`. Running
`cdnware --config - _site` bypasses project discovery.

Use `--branch` or the table's `branch` outside Git or in detached HEAD.
`cdn_prefixes` replaces the CDN path list and `[]` disables CDN uploads.
The obsolete `[tool.takeoff]` namespace is rejected.

When using the example dev table, set `DEV_API_TOKEN` to that server's API
key. Takeoff selects credentials in this order.

1. `--api-key-env NAME` requires a token in the named environment variable.
2. The selected target can set either `api_key_env` or
   [`credential_helper`](#use-a-git-session). Setting both is an error.
3. With neither option configured, Takeoff uses `TAKEOFF_API_TOKEN`.

The global token applies to any target without an explicit credential source,
including `--url` overrides and dry runs. Keep secrets out of `project.toml`
and built output.

A successful push prints `published`. Later pushes upload only missing content.
Files you remove disappear from the new release. Everything in the output
directory becomes public, so keep credentials, logs, and private configuration
elsewhere.

## One-time live approval

For a one-time `pfly publish`, set `credential_helper` on the selected target
and use the existing Git session for the same HTTPS Dash origin and
`/git/<site>.git` repository. Unset `TAKEOFF_API_TOKEN` and omit both
`--api-key-env` and `api_key_env` for this flow.
Keep `R2WARE_PUBLISH_INTENT` local to the approved deployment process. pFly
supplies the live branch, target URL and revision for that process.

If the result is uncertain, inspect the original operation with
`takeoff status --publication <operation-id>` before starting another upload.
Within the original approval environment, `takeoff status --upload <upload-id>`
and `takeoff recover --upload <upload-id>` use the same Git session and
transfer. If approval expired or was denied, check the current release before
confirming a fresh `pfly publish` plan.

See [USAGE.md](USAGE.md) for CDN routing, rollback, and recovery.
