# Deploy an existing project with Takeoff

Takeoff publishes built static files to an existing **external-build** website
in Dash. It does not build your project or create the website. Install the
`takeoff` command, enable the website's target, and generate your public output
before deploying.

## Install

On **Linux/amd64**, install the client from
[Forgejo releases](https://src.r2ware.dev/reid/takeoff/releases).
Requires Bash, curl, Python 3, and trusted system CA certificates:

```bash
curl -fsSL https://src.r2ware.dev/reid/takeoff/raw/branch/main/install.sh | bash
```

The installer selects the latest stable release, verifies the client archive
against the release's `SHA256SUMS`, and installs `takeoff` into `~/.local/bin`
without sudo. Ensure that directory is on `PATH`, then run `takeoff --help`.
It does not install the `takeoffd` daemon.

The repository must have a
published release with binary assets; tags alone are not installable.
You can download and inspect `install.sh` before running it instead of piping
it directly to Bash.

## Deploy

Create `~/.config/dash/credentials.toml` with an API key belonging to the website
owner or an authorized superuser:

```toml
api_endpoint = "https://r2ware.dev/api/v2"
api_key = "your-api-key"
```

Keep this file private (`chmod 600 ~/.config/dash/credentials.toml`) and outside
your project's public output.

For example, a project with generated output in `_site/` looks like:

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

No project configuration file is required. Takeoff defaults to:

| Setting | Default | Command-line override |
| --- | --- | --- |
| Dash URL | Credential `api_endpoint`, or `https://r2ware.dev` if unset | `--url https://dash.example` |
| Website | Current working-directory basename (`my-project` above) | `--site existing-site` |
| Target | `live` | `--target preview` |
| Source directory | `./_site` | `--directory ./dist` (or positional `./dist`) |
| CDN prefixes | `["assets/"]` | Repeat `--cdn-prefix` to replace the list; `--no-cdn` to disable it |

The directory basename is used exactly, without searching Git or parent
directories or normalizing it. If it is not a valid site slug, pass `--site`.
The website and target must already exist in Dash.

Files under `assets/` are CDN assets by default: they are **not** served at their
original site paths. Your project must use their canonical CDN URLs. If your
built pages expect site-local assets, use `takeoff --no-cdn` (also on dry-runs).
Site-local files are limited to 16 MiB each.

## Optional overrides

Command-line values override `[tool.takeoff]` in `project.toml`, which overrides the defaults. For
example, deploy a different output with entirely site-local assets:

```bash
takeoff --directory ./dist --site existing-site --no-cdn --dry-run
takeoff --directory ./dist --site existing-site --no-cdn
```

Or select a replacement CDN-prefix list:

```bash
takeoff --cdn-prefix assets/rev/ --cdn-prefix media/
```

Do not combine `--no-cdn` with `--cdn-prefix`, or `--directory` with a positional
directory. The explicit `takeoff push` command remains supported; put its flags
after `push`. Root deployment flags cannot be mixed with a subcommand.

For persistent overrides, optionally create `project.toml` in the project working
directory, **outside** the generated output. Include only what you want to change:

```toml
[tool.takeoff]
site = "existing-site"
directory = "./dist"
cdn_prefixes = []
```

`url`, `target`, and `cdn_prefixes` can also be overridden there. An explicit
empty prefix list disables CDN routing. Use the Dash root URL, not the published
website URL; explicit private `/v0` URLs are only for local staging.

Success prints `published`. Repeat pushes reuse existing content; removed files
are removed from the newly published site. Only deploy public files—never put
credentials, logs or private configuration in the output directory.

See [USAGE.md](USAGE.md) for CDN details, rollback and recovery commands.
