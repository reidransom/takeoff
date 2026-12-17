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

Create `~/.config/dash/credentials.toml` with an API key for the website owner
or an authorized superuser:

```toml
api_endpoint = "https://r2ware.dev/api/v1"
api_key = "your-api-key"
```

Keep credentials outside your project's public output. Restrict access with
`chmod 600 ~/.config/dash/credentials.toml`.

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
| Dash URL | Credential `api_endpoint`, or `https://r2ware.dev` if unset | `--url https://dash.example` |
| Website | Current working directory name, such as `my-project` | `--site existing-site` |
| Environment / branch | `default` / current Git branch | `--target dev` / `--branch preview` |
| Source directory | `./_site` | `--directory ./dist` or positional `./dist` |
| CDN prefixes | `["assets/"]` | Repeat `--cdn-prefix` to replace the list; `--no-cdn` to disable it |

The site is the directory name as-is; pass `--site` if invalid. Outside Git or
in detached HEAD, supply `--branch` or configure `branch`.

Files under `assets/` go to the CDN by default, not their original site paths.
Use their canonical CDN URLs in your pages. If your pages expect the original
paths, pass `takeoff --no-cdn` for both previews and pushes. Site-local files
cannot exceed 16 MiB.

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

CLI options override the selected `[takeoff.<environment>]` in `project.toml`,
then builtins. `--target` defaults to `default`; environments never inherit.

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

Define named environments in `./project.toml`, outside built output:

```toml
[takeoff.default]
url = "https://prod.example.com/"
site = "my-project"
branch = "live"

[takeoff.dev]
url = "https://dev.example.com/"
site = "my-project"
branch = "preview"
api_key_env = "DEV_API_TOKEN"
```

`takeoff` selects `default`; `--target dev` selects `dev`. Each environment is
independent: omitted settings use builtins, not values from `default`.
The website and publication branch must already exist and be enabled in Dash.

```bash
takeoff --dry-run                # Preview default/prod.
takeoff                         # Publish default/prod.
takeoff --target dev --dry-run   # Preview dev.
takeoff --target dev             # Publish dev.
takeoff releases --target dev    # Inspect dev releases.
```

Set `DEV_API_TOKEN` to the dev instance's API key before using `dev`.
Configured `api_key_env` variables are required: missing, empty, or invalid
values fail without fallback. Without `api_key_env`, Takeoff uses
`DASH_API_TOKEN`, then `api_key` from the credentials file. Keep secrets out
of `project.toml` and built output; store only the variable name there.

`--target` selects the environment; `--branch` selects the publication branch
within that environment. CLI flags override its settings. Omit `branch` to
use the current Git branch; outside Git or in detached HEAD, set it explicitly.

Tables accept `url`, `site`, `branch`, `directory`, `cdn_prefixes` (`[]` disables
CDN), and `api_key_env`. Missing non-default environments and obsolete
`[tool.takeoff]` fail; see [USAGE.md](USAGE.md#command-options) for branch limits.

A successful push prints `published`. Later pushes upload only missing content.
Files you remove disappear from the new release. Everything in the output
directory becomes public, so keep credentials, logs, and private configuration
elsewhere.

## One-time live approval

For a one-time `pfly publish`, Takeoff uses the existing Git session for the
same HTTPS Dash origin and `/git/<site>.git` repository. An API key selected
by `api_key_env`, `DASH_API_TOKEN` or the credentials file blocks this flow.
Keep `R2WARE_PUBLISH_INTENT` local to the approved deployment process. pFly
supplies the live branch, target URL and revision for that process.

If the result is uncertain, inspect the original operation with
`takeoff status --publication <operation-id>` before starting another upload.
Within the original approval environment, `takeoff status --upload <upload-id>`
and `takeoff recover --upload <upload-id>` use the same Git session and
transfer. If approval expired or was denied, check the current release before
confirming a fresh `pfly publish` plan.

See [USAGE.md](USAGE.md) for CDN routing, rollback, and recovery.
