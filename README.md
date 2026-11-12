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

You don't need a project configuration file. The defaults are:

| Setting | Default | Command-line override |
| --- | --- | --- |
| Dash URL | Credential `api_endpoint`, or `https://r2ware.dev` if unset | `--url https://dash.example` |
| Website | Current working directory name, such as `my-project` | `--site existing-site` |
| Target | `live` | `--target preview` |
| Source directory | `./_site` | `--directory ./dist` or positional `./dist` |
| CDN prefixes | `["assets/"]` | Repeat `--cdn-prefix` to replace the list; `--no-cdn` to disable it |

Takeoff uses the directory name as-is. It doesn't search Git or parent
directories. If the name isn't a valid site slug, pass `--site`.

Files under `assets/` go to the CDN by default, not their original site paths.
Use their canonical CDN URLs in your pages. If your pages expect the original
paths, pass `takeoff --no-cdn` for both previews and pushes. Site-local files
cannot exceed 16 MiB.

## Optional overrides

Command-line options take precedence over `[tool.takeoff]` in `project.toml`,
then the defaults. To deploy another directory without CDN routing:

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

To save overrides, create `project.toml` in your working directory, outside the
built output. Include only the settings you want to change:

```toml
[tool.takeoff]
site = "existing-site"
directory = "./dist"
cdn_prefixes = []
```

You can also set `url`, `target`, and `cdn_prefixes` there. An empty prefix list
disables CDN routing. Use the Dash root URL, not the published website URL.
Legacy `/v0` endpoints are unsupported on both TCP and Unix listeners.

A successful push prints `published`. Later pushes upload only missing content.
Files you remove disappear from the new release. Everything in the output
directory becomes public, so keep credentials, logs, and private configuration
elsewhere.

See [USAGE.md](USAGE.md) for CDN routing, rollback, and recovery.
