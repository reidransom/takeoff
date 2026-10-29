# Using the Takeoff client

Takeoff transfers a directory, hashes your files, uploads missing content, and stages a separate, complete candidate for each successful push.

**A successful push does not publish a website.** Publishing, activation, rollback, and release management are not available in the current client. Client usage has been verified locally on Linux, not macOS or Windows.

## Push a directory

Use an existing directory of files and the endpoint URL supplied to you:

```sh
./target/debug/deploy-client push ./site \
  --url http://127.0.0.1:8788 \
  --site my-site
```

Replace `./site`, the URL, and `my-site` with your directory, endpoint, and site identifier.

For a directory containing one new site file, a successful push prints:

```text
staged 1 site files (1 blobs uploaded), 0 cdn assets (0 multipart chunks)
```

Push the same directory again with the same command. When its content is already available, no file content needs uploading:

```text
staged 1 site files (0 blobs uploaded), 0 cdn assets (0 multipart chunks)
```

Both pushes create their own candidate. The client still scans and hashes the source on every push; zero uploads does not mean zero local work or zero HTTP requests.

## Command options

```sh
./target/debug/deploy-client push DIRECTORY \
  --url http://127.0.0.1:8788 \
  --site my-site \
  --cdn-prefix 'assets/' \
  --cdn-prefix 'media/' \
  --concurrency 4
```

| Argument or option | Meaning |
| --- | --- |
| `DIRECTORY` | Existing directory containing the files to transfer. |
| `--url` | Required endpoint base URL. |
| `--site` | Required site identifier: 1–64 lowercase ASCII letters, digits, or hyphens; the first character must be a letter or digit. This does not create a website. |
| `--cdn-prefix` | Optional, repeatable literal prefix of a source-relative path. Matching files are uploaded as CDN assets. This is not a glob. |
| `--concurrency` | Positive integer, default `4`. Bounds concurrent multipart part uploads; it does not make all site-file uploads parallel. |

Use `/` in prefixes and include a trailing slash when you mean a directory: `assets/` matches files inside that directory; `assets` also matches names such as `assets-old/logo.png`. Prefix matching is case-sensitive.

The target is currently fixed to `live`; there is no `--target` option. There is no configuration-file support, dry-run command, release-list command, or rollback command.

## File routing and upload counts

- Files **up to and including 16 MiB** are site files unless a CDN prefix matches.
- Only files matching a `--cdn-prefix` are uploaded as CDN assets rather than included among the candidate's site files.
- Files **larger than 16 MiB** outside every configured CDN prefix cause the entire push to fail before any network requests or uploads. Add a matching `--cdn-prefix` or reduce the file size; there is no automatic CDN fallback.
- CDN assets up to 16 MiB use a single upload. Larger assets use 16 MiB multipart parts, with a smaller final part when needed. Transient failed parts can be retried without resending accepted parts.
- Identical site-file bytes are uploaded once even when several source paths contain them. Each path is still included in the candidate.
- Existing verified CDN assets can also be reused. Identical bytes under different filenames can require separate uploads.

The success summary reports:

- **Site files:** the number of site-file paths in your inventory.
- **Blobs uploaded:** the number of unique site-file contents uploaded during this push.
- **CDN assets:** the number of resolved CDN asset paths, including reused assets.
- **Multipart chunks:** the number of completed multipart parts, not the number of upload attempts.

**Takeoff does not rewrite HTML, CSS, or asset references.** Classifying a file as a CDN asset does not automatically update references to that file in your site.

A source file named `release.json` is allowed and is treated as ordinary content.

## Updating your files

Edit, add, rename, or remove files in your source directory, then run the same push command again.

Each candidate contains exactly that push's site-file inventory. Removed files are absent from the new candidate, but older candidates remain unchanged. Renaming a site file with unchanged bytes can reuse its existing content. Only missing content is uploaded.

## Source requirements

- Use regular files and directories only. Symlinks, sockets, FIFOs, and other special files are rejected. The source directory itself cannot be a symlink.
- Filenames must be valid UTF-8 and produce safe relative paths. Literal backslashes, traversal components, and other invalid wire paths are rejected.
- Empty files are supported. Empty directories, file ownership, and original permissions are not preserved.
- Keep source files unchanged during a push; changed upload bytes or sizes cause the push to fail.
- Everything under the source directory is considered input, including hidden files. There is no ignore-file option. Do not include secrets or unrelated files.

## Handling failures

The client writes errors to standard error and exits with status `1` on a failed push. Argument errors also exit nonzero. A successful exit means the candidate was staged and its returned manifest matched the planned inventory—not that a site was published.

After fixing the cause, rerun the push command. It creates a new plan and can reuse content already verified and available. There is no command to resume a specific old plan. If the connection was lost, a candidate may have completed even though the client did not receive success; a failed connection does not prove that staging failed.

| Error or symptom | Action |
| --- | --- |
| Connection refused | Check the URL and whether the supplied endpoint is available. |
| Site identifier rejected | Check that `--site` is valid and matches the identifier assigned to your endpoint. |
| Symlink or special-file error | Replace the unsupported entry with regular files. |
| File exceeds 16 MiB outside every CDN prefix | Add a matching `--cdn-prefix` or reduce the file to 16 MiB or less, then push again. |
| Source changed or integrity check failed | Keep the source stable, then push again. |

## Help

```sh
./target/debug/deploy-client --help
./target/debug/deploy-client push --help
```
