{#-
  Quote a region of a file in examples/, which CI compiles and tests, so the site never
  holds code of its own (site/README.md). A Tera component (Zola 0.23 has no shortcodes),
  called from content as

    {{ <code path="examples/helpdesk/domain/model/ticket.rs" anchor="value_object" /> }}
      the lines between `// ANCHOR: value_object` and `// ANCHOR_END: value_object`
      (`#` before the markers in YAML, `--` in SQL), without the markers, and without
      the marker lines of any other region inside it;
    {{ <code path="examples/basic/domain/model/item.rs" from="pub struct ItemName" to="}" /> }}
      for files that carry no markers (examples/basic is what `cargo jenny new`
      generates, byte for byte): from the one line that starts with `from` through the
      first line after it that is exactly `to` (default `}`).

  `from` must start exactly one line of the file. A file, an anchor or a `to` that is
  not there, or a `from` that starts no line or several, fails the build: the example
  moved on, and the page quoting it has to follow. `lang` overrides the fence's
  language, which otherwise follows the file's extension. `text` captions the quote with
  a markdown line instead of HTML, for llms-full.txt (components/llms.md).

  scripts/build-site.sh copies examples/ into site/quoted/ before Zola runs. A path
  under site/ (`site/content/configuration/reference.yaml`, which a test of jenny-server
  loads) is read where it is, since Zola reads site/ itself.
-#}
{% component code(path: string, anchor: string = None, from: string = None, to: string = "}", lang: string = None, text: bool = false, @config) %}
{%- if path is starting_with(pat="site/") -%}
  {%- set source = load_data(path=path | replace(from="site/", to=""), format="plain") -%}
{%- else -%}
  {%- set source = load_data(path="quoted/" ~ path, format="plain") -%}
{%- endif -%}
{%- if anchor is not none -%}
  {%- set opened = source | split(pat="ANCHOR: " ~ anchor ~ "\n") -%}
  {%- if opened | length != 2 -%}
    {{- throw(message="code: " ~ path ~ " must have exactly one `ANCHOR: " ~ anchor ~ "`") -}}
  {%- endif -%}
  {%- set closed = opened[1] | split(pat="ANCHOR_END: " ~ anchor ~ "\n") -%}
  {%- if closed | length != 2 -%}
    {{- throw(message="code: " ~ path ~ " must have exactly one `ANCHOR_END: " ~ anchor ~ "` after its `ANCHOR: " ~ anchor ~ "`") -}}
  {%- endif -%}
  {#- The region's last line is the comment before `ANCHOR_END`: drop it. -#}
  {%- set lines = (closed[0] | split(pat="\n"))[:-1] -%}
  {%- set first = opened[0] | split(pat="\n") | length + 1 -%}
{%- elif from is not none -%}
  {%- set opened = ("\n" ~ source) | split(pat="\n" ~ from) -%}
  {%- if opened | length != 2 -%}
    {{- throw(message="code: exactly one line of " ~ path ~ " must start with `" ~ from ~ "`, " ~ (opened | length - 1) ~ " do") -}}
  {%- endif -%}
  {%- set closed = opened[1] | split(pat="\n" ~ to ~ "\n") -%}
  {%- if closed | length < 2 -%}
    {{- throw(message="code: no line `" ~ to ~ "` follows `" ~ from ~ "` in " ~ path) -}}
  {%- endif -%}
  {%- set lines = (from ~ closed[0] ~ "\n" ~ to) | split(pat="\n") -%}
  {%- set first = opened[0] | split(pat="\n") | length -%}
{%- else -%}
  {{- throw(message="code: " ~ path ~ ": name an `anchor`, or `from` (and `to`)") -}}
{%- endif -%}
{%- set extension = path | split(pat=".") | last -%}
{%- set languages = {"rs": "rust", "yaml": "yaml", "yml": "yaml", "toml": "toml", "sql": "sql", "json": "json", "sh": "bash"} -%}
{%- if lang is not none -%}
  {%- set language = lang -%}
{%- elif extension in languages -%}
  {%- set language = languages[extension] -%}
{%- else -%}
  {%- set language = "text" -%}
{%- endif %}
{%- set source_url = config.extra.repository ~ "/blob/main/" ~ path ~ "#L" ~ first ~ "-L" ~ (first + lines | length - 1) %}
{% if text -%}
From [`{{ path }}`]({{ source_url }}):
{%- else -%}
<p class="code-source"><a href="{{ source_url }}"><code>{{ path }}</code></a></p>
{%- endif %}

```{{ language }}
{% for line in lines %}{% if not line is containing(pat="ANCHOR: ") and not line is containing(pat="ANCHOR_END: ") %}{{ line }}
{% endif %}{% endfor %}```
{% endcomponent code %}
