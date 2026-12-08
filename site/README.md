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
from `docs/media/Logo/` into `static/brand/` and the repository's `examples/` into
`quoted/` (both git-ignored), and then runs Zola; the workflow calls the script directly.
`ZOLA=/path/to/zola` picks another binary.

## Where things live

| Path | Holds |
|---|---|
| `zola.toml` | the site's configuration: base URL, search, highlighting, the link checker |
| `content/_index.md` | the landing page's text (its layout is `templates/index.html`) |
| `content/features/` | one page per feature area, ordered by `weight` |
| `content/coming.md` | the roadmap: only what is not built |
| `content/tutorials/` | the tutorials: `first-service.md`, `helpdesk/` (one page per chapter) and `multi-protocol.md`, ordered by `weight` |
| `content/configuration/` | the configuration guide: `how-it-works.md`, `recipes.md`, and `reference/`, one page per top-level section; `reference.yaml`, the complete configuration its pages quote, which `crates/jenny-server/tests/configuration_reference.rs` loads |
| `content/agents/index.md` | the guide for coding agents building a service with jenny (`/agents/`) |
| `templates/` | the theme: `base.html` (header, footer), `docs.html` (the sidebar), `page.html`, `section.html`, `index.html` |
| `templates/components/code.md` | the `code` component, which quotes the examples (below) |
| `templates/llms.txt`, `templates/llms-full.txt`, `templates/components/llms.md` | `/llms.txt` and `/llms-full.txt` (below) |
| `sass/site.scss` | the styles, from `docs/media/design.md` |
| `static/search.js` | the search box over Zola's index; no framework |

## What belongs here

The site is a **showcase, not a reference**, with one exception: the configuration guide
(`content/configuration/`) lists every key the runtime reads, because no other document
does, and its reference file is tested (below). A feature page says what problem the
feature solves in about 200 words, shows at most two snippets of 20 lines or fewer, and
links to the API docs on docs.rs, the ADR and an example. It never copies rustdoc text
or repeats what the rustdoc explains item by item.

The site describes `main`. A change to public behaviour or configuration updates the
page that describes it in the same pull request (see `CLAUDE.md`), and something built
moves from `content/coming.md` to a features page.

## Code in the tutorials is quoted, never copied

Pre-1.0, jenny's API changes often, and code written only in markdown rots unnoticed. So
every Rust, YAML, Cedar and SQL block in `content/tutorials/` comes from an example that
CI compiles and tests, through the `code` component (Zola 0.23 replaced shortcodes with
Tera components):

```text
{{ <code path="examples/helpdesk/domain/model/ticket.rs" anchor="value_object" /> }}
{{ <code path="examples/basic/domain/model/item.rs" from="pub struct ItemName" to="}" /> }}
```

- `anchor` quotes the lines between `ANCHOR: <name>` and `ANCHOR_END: <name>` comments in
  the file (`//`, `#` or `--`, whatever the language comments with), without the marker
  lines, and without those of another region nested inside it. Add the anchors a page
  needs to the example as plain comments; they change no behaviour.
- A `path` under `site/` is read where it is rather than from `quoted/`: the
  configuration guide quotes `site/content/configuration/reference.yaml` this way.
- `from` (and `to`, default `}`) is for `examples/basic`, which carries no markers: a test
  keeps it byte for byte what `cargo jenny new` generates, so markers there would land in
  every generated project. It quotes from the one line that starts with `from` through
  the first line after it that is exactly `to`.
- A file that is not there, an anchor that is missing or doubled, or a `from` that starts
  no line or several, fails `just site` and `just site-check`: the example moved on, and
  the page has to follow. A caption links the quoted lines on GitHub.

Shell commands and HTTP exchanges may be written inline; a response shown must be what
the example's test asserts.

## The configuration guide is checked by a test

`content/configuration/reference.yaml` is a complete configuration: every section, and
as many keys as can be set together. The guide's pages quote it a region at a time
(`# ANCHOR: <name>` comments), and `crates/jenny-server/tests/configuration_reference.rs`
loads it with every feature on, failing on a key the runtime does not read or a value of
the wrong type. So a key added, renamed or removed in a config struct updates the file
and the section's page in `content/configuration/reference/` together (`CLAUDE.md`).
Zola copies the file beside the guide, at `/configuration/reference.yaml`.

## llms.txt and llms-full.txt

`/llms.txt` ([llmstxt.org](https://llmstxt.org)) indexes the key pages with their
`description`s, and `/llms-full.txt` is the agents guide, the features, the tutorials
and the configuration guide as one markdown file, for tools that read a site whole.
Both are rendered by Zola on every build, as feeds (`feed_filenames` in `zola.toml`), so
neither is ever edited by hand, and a page added to one of those sections is in them
without a change. `llms-full.txt` reads each page's source from `content/` and
quotes the `code` calls through the same component, with a markdown caption; `@/` links
become the site's URLs. A content page may therefore hold no template call but `code`,
on a line of its own: teach `components/llms.md` any other first, or `llms-full.txt`
shows it unrendered.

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
