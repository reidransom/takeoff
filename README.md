# Deploy an existing project with Takeoff

Takeoff deploys built static files to an existing external-build website in
Dash. Build your project, create the website, and enable its target before
deploying.

## Install

With [mise](https://mise.jdx.dev/):

```sh
mise use -g github:reidransom/takeoff
```

On Linux/amd64 with curl and standard Linux utilities:

```sh
curl -fsSL https://raw.githubusercontent.com/reidransom/takeoff/main/install.sh | sh
```

Installs the latest client to `~/.local/bin` after SHA-256 verification.
Add that directory to `PATH`, then run `takeoff --help`.
The script and release assets must be publicly accessible.
See [installation options](USAGE.md#standalone-linuxamd64-downloads) for
version pinning, signed-in manual downloads, or the private transfer service.

## Deploy

Create `~/.config/dash/credentials.toml` with an API key for the website owner
or an authorized superuser:

```toml
api_endpoint = "https://r2ware.dev/api/v2"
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

Save overrides in `./project.toml`, outside built output. For example:

```toml
[takeoff.default]
branch = "live"
[takeoff.dev]
branch = "preview"
api_key_env = "TAKEOFF_DEV_TOKEN"
```

Tables accept `url`, `site`, `branch`, `directory`, `cdn_prefixes` (`[]` disables CDN),
and `api_key_env`: a required token variable name, with no CLI flag or fallback.
Omit it to use `DASH_API_TOKEN`, then credential `api_key`. Missing non-default
environments and obsolete `[tool.takeoff]` fail; see [USAGE.md](USAGE.md#command-options).

A successful push prints `published`. Later pushes upload only missing content.
Files you remove disappear from the new release. Everything in the output
directory becomes public, so keep credentials, logs, and private configuration
elsewhere.

See [USAGE.md](USAGE.md) for CDN routing, rollback, and recovery.
