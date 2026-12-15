# Contributing to the docs

This site is built with [MkDocs](https://www.mkdocs.org) from the Markdown
files in `docs/`, with the navigation in `mkdocs.yml`. This page covers what
you need to change it.

## Build the docs locally

With [`just`](https://just.systems):

```bash
just docs        # serve the site with live reload at http://127.0.0.1:8000
just docs-build  # build it into site/, failing on any warning, as CI does
```

Both create a virtual environment in `.venv-docs` and install the pinned
dependencies from `requirements-docs.txt` the first time. Without `just`:

```bash
python3 -m venv .venv-docs
.venv-docs/bin/python -m pip install --require-hashes -r requirements-docs.txt
.venv-docs/bin/mkdocs serve
```

Run `just docs-build` before you open a pull request. It uses
`mkdocs build --strict`, so a link or an anchor that does not resolve fails the
build.

## Add a page

1. Create the Markdown file under `docs/`, in the section it belongs to, such as
   `docs/guides/` or `docs/reference/`.
2. Add it to `nav:` in `mkdocs.yml`, where it should appear in the navigation.
3. Link to other pages with relative paths to their `.md` files, such as
   `[the server guide](../guides/server.md)`, so the strict build can check
   them.

The docs are also exported as plain Markdown for the A2A site to mount
(`just docs-export`). The export follows the same `nav:`, so a page that is in
the navigation needs nothing else.

## Include code from the repository

Show code from a file that is built and tested, rather than pasting it, so the
page follows the code. Mark the region in the source file with a start and an
end comment:

```rust
// ;--8<-- [start:routers]
let app = axum::Router::new()
    .nest("/jsonrpc", a2a_server::jsonrpc::jsonrpc_router(handler.clone()));
// ;--8<-- [end:routers]
```

Then include it in a page by path and section name, inside a code block:

````markdown
```rust
;--8<-- "examples/src/helloworld/server.rs:routers"
```
````

Paths are relative to the repository root. A missing file or section fails the
build, and the common indentation of the region is removed. Keep the markers
when you edit the code around them.

To show a snippet line literally in a page, as this one does, put `;` directly
before the `--8<--`. Without it the line is processed even inside a code block.

## Spelling

CI checks the spelling of `docs/`, `mkdocs.yml` and `a2acli/README.md` with
[typos](https://github.com/crate-ci/typos), using `.typos.toml`. If it flags a
word that is spelled correctly, add it under `[default.extend-words]` with a
comment that says why:

```toml
[default.extend-words]
# The CLI's own error messages and the README spell it this way.
unparseable = "unparseable"
```

## Links

CI also checks every link in the built site with
[lychee](https://github.com/lycheeverse/lychee), using `lychee.toml`. A link to
an external page that is down fails the check, so prefer stable URLs.
