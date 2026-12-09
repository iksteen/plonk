# plonk

A fast, read-only git web frontend in the spirit of cgit. Built on
[actix-web](https://actix.rs) and [gitoxide](https://github.com/GitoxideLabs/gitoxide).

- Repository index, summary, refs, log (optionally limited to a path), tree, blob, raw, commit, patch, `.tar.gz` snapshots
- Branch switcher, and log search by message, author, committer or commit range (`A..B`)
- Blame (follows renames; matches `git blame --diff-algorithm=histogram`)
- Diffs between any two commits, unified or side-by-side, with adjustable context, an
  ignore-whitespace option and a raw `git diff`-style view
- Atom feeds per branch, optionally limited to a path
- Syntax highlighting (syntect with bat's syntax set), light and dark themes via `prefers-color-scheme`
- Markdown rendering (GFM tables, task lists, footnotes, highlighted code blocks), including the
  `README.md` / `README.txt` / `README` of each directory; relative links and images resolve into the repository
- Optional read-only cloning over smart HTTP (`--clone`)
- No JavaScript

## Usage

```sh
cargo build --release
./target/release/plonk /srv/git --listen 0.0.0.0:8080 --clone-url 'https://git.example.com/{name}'
```

Each path is scanned (to `--max-depth`) for bare repositories and work trees. Names are the relative
path with a trailing `.git` removed, so `/srv/git/tools/foo.git` is served at `/tools/foo/`.
The description comes from the repository's `description` file, and the owner from `gitweb.owner`.

| Option | Default | |
|---|---|---|
| `--listen` | `127.0.0.1:8080` | address to bind |
| `--max-depth` | `3` | directory depth to scan |
| `--export-ok` | off | only list repositories containing `git-daemon-export-ok` |
| `--clone-url` | none | clone URL template for the summary page (repeatable) |
| `--clone` | off | allow `git clone` / `fetch` over HTTP (needs `git` installed) |
| `--clone-limit` | `4` | clone requests served at once; the rest get `503` |
| `--git` | `git` | git executable used for cloning |
| `--rescan` | `60` | seconds between rescans for added/removed repositories (`0` = never) |
| `--cache-mb` | `256` | memory budget for rendered fragments |
| `--object-cache-mb` | `16` | git object cache per worker thread and repository |
| `--pack-cache-mb` | `32` | delta-base cache per worker thread and repository |
| `--workers` | CPU count | actix worker threads |

## Cloning

With `--clone`, every listed repository can be cloned and fetched over HTTP:

```sh
git clone https://git.example.com/tools/foo.git
```

gitoxide has no server side for fetch negotiation, so plonk hands these
requests to `git upload-pack --stateless-rpc`, as `git http-backend` does.
Protocol v0, v1 and v2 work, as do shallow (`--depth`) and partial
(`--filter=blob:none`) clones. Pushing is always refused, and so are dumb-HTTP
clients.

- Only branches, tags and `HEAD` are offered, matching what the web UI shows;
  a work tree's remote-tracking branches, stash and notes stay private.
- Each request runs one git process. `--clone-limit` caps how many run at once,
  so a burst of clones cannot starve page rendering. A client that disconnects
  has its git processes killed.
- Without `--clone-url`, the summary page shows `<this server>/<repo>.git`.
  Behind a reverse proxy, pass `X-Forwarded-Proto` and `X-Forwarded-Host` (or
  `Forwarded`) so that URL is right.
- Clones of big repositories are much cheaper with bitmaps:
  `git repack -adb` (or `git gc` with `repack.writeBitmaps=true`).

## Docker

```sh
docker build -t plonk .
docker run -d -p 8080:8080 -v /srv/git:/data:ro plonk
```

The image runs plonk as a non-root user (uid 65532) on `/data`, listening on
port 8080. Mount either a directory of repositories or a single repository
(bare or with a work tree) there; read-only is fine, but the files must be
readable by that user. A repository mounted directly on `/data` is listed as
`data`; mount it at `/data/<name>` to choose its name:

```sh
docker run -d -p 8080:8080 -v ~/src/plonk:/data/plonk:ro plonk
```

Extra options are passed through, e.g. `docker run ... plonk --clone` to allow
cloning (the image carries a minimal git for this).

## URLs

```
/                                   repository index
/{repo}/                            summary
/{repo}/refs/                       branches and tags
/{repo}/log/{path}?h=&id=&ofs=      history, optionally limited to a path
           ...&qt=grep&q=           search: qt is grep (message), author, committer or range (q=A..B)
/{repo}/tree/{path}?h=&id=          directory listing or file view (?plain=1 shows markdown source)
/{repo}/raw/{path}?h=&id=           raw file
/{repo}/blame/{path}?h=&id=         blame
/{repo}/commit/?id=                 commit with diff
/{repo}/diff/{path}?id=&id2=        diff from id2 (default: id's parent) to id, limited to path
/{repo}/rawdiff/{path}?id=&id2=     the same as plain text
/{repo}/atom/{path}?h=              Atom feed of the latest 50 commits
/{repo}/patch/?id=                  commit as a patch
/{repo}/snapshot/{name}.tar.gz?id=  archive
/{repo}.git                         clone URL (with --clone); /{repo}.git/... also works for any page
```

`h` selects a branch or any revision, and `id` a specific commit. Without either, `HEAD` is used.
Commit and diff pages also take `context=N`, `ignorews=1` and `ss=1` (side-by-side).

## Why it's fast

- Repositories are opened once. Each worker thread keeps its own handle per repository, so object and
  pack caches stay warm across requests.
- Git objects are immutable, so everything derived from them is cached without invalidation: decoded
  commits, highlighted files, rendered markdown, commit diffs, directory listings, and path lookups
  for path-limited history.
- Pages that depend only on a commit get an ETag, and unchanged pages answer `304` before any rendering.
- Templates are compiled ([maud](https://maud.lambda.xyz)), the allocator is mimalloc, release builds use fat LTO.

Blame is the exception to "everything is fast": it walks the file's history, which on large
repositories takes about 1.5–2× as long as `git blame` the first time. It runs off the request
workers, a limited number at once, and the result is cached.

History walks have no commit-graph acceleration unless the repository has one. Run
`git commit-graph write --reachable` in large repositories to speed up log pages.

## Security

Repository content is untrusted. Markdown HTML is sanitised with ammonia. Raw files are never served
as HTML: images keep their type, text is `text/plain`, everything else is a download, and all of it
goes out with a sandboxing CSP. Pages carry a strict Content-Security-Policy and no scripts.

Cloning only ever runs `git upload-pack`, with a cleared environment (no user or global git config),
and only for repositories plonk lists (so `--export-ok` applies). upload-pack is built to serve
repositories owned by others, as `git daemon` does: their config cannot make it run commands
(`uploadpack.packObjectsHook` is ignored there). plonk therefore passes `safe.directory=*`, since
served repositories usually belong to another user than the server.
