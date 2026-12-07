# The jenny website

The source of <https://sashakm.github.io/jenny/>, built with [Zola](https://www.getzola.org)
**0.23.6** (the version the Pages workflow installs; use the same one locally).

```sh
just site                               # build into site/public
just site-serve                         # http://127.0.0.1:1111, rebuilt on every change
just site-check                         # build, then check internal and external links
just site-check --skip-external-links   # only where a proxy blocks outbound requests
```

The recipes call `scripts/build-site.sh`, which copies the logo (SVG) and favicon (ICO)
from `docs/media/Logo/` into `static/brand/` (git-ignored) and then runs Zola; the workflow
calls the script directly. `ZOLA=/path/to/zola` picks another binary.

## Where things live

| Path | Holds |
|---|---|
| `zola.toml` | the site's configuration: base URL, search, highlighting, the link checker |
| `content/_index.md` | the landing page's text (its layout is `templates/index.html`) |
| `content/features/` | one page per feature area, ordered by `weight` |
| `content/coming.md` | the roadmap: only what is not built |
| `content/tutorials/`, `content/configuration/` | placeholders until #95 and #96 |
| `templates/` | the theme: `base.html` (header, footer), `docs.html` (the sidebar), `page.html`, `section.html`, `index.html` |
| `sass/site.scss` | the styles, from `docs/media/design.md` |
| `static/search.js` | the search box over Zola's index; no framework |

## What belongs here

The site is a **showcase, not a reference**. A feature page says what problem the
feature solves in about 200 words, shows at most two snippets of 20 lines or fewer, and
links to the API docs on docs.rs, the ADR and an example. It never copies rustdoc text
or repeats what the rustdoc explains item by item.

The site describes `main`. A change to public behaviour or configuration updates the
page that describes it in the same pull request (see `CLAUDE.md`), and something built
moves from `content/coming.md` to a features page.

## The brand

Colours, the logo and the contrast rules come from `docs/media/design.md`. Jenny Lilac
and Cog Blue are for the logo, accents, borders and fills behind dark text, never for
text, and the logo never sits on a mid-tone lilac or blue background. The logo files are
never redrawn or recoloured here: `scripts/build-site.sh` copies them. Fonts are the
system's own stacks until design.md decides them.

## Links to docs.rs

`zola.toml` skips `https://docs.rs/jenny` and `https://docs.rs/cargo-jenny` in the link
checker, since docs.rs answers 404 until the crates are first published. Until then,
check a new docs.rs link against a local build: the path after `/latest/` must exist
under `target/doc/` after `cargo doc --workspace --all-features --no-deps`. Remove the
skip once the first release is out.
