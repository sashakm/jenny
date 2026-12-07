{#-
  The pages of llms-full.txt (templates/llms-full.txt): a page's or a section's own
  markdown, read from content/ and rendered for a reader of plain text, never copied
  (site/README.md). Called as

    {{ <llms_page path="agents/index.md" /> }}        one page
    {{ <llms_section path="features/_index.md" /> }}  a section, its pages, its subsections

  Content is markdown with one kind of template call, the `code` component on a line of
  its own: those lines are quoted here through the same component, with a markdown
  caption. Internal links (`@/…`) become the site's URLs. Anything else is left as it
  is, so a new kind of call in content has to be taught here, or llms-full.txt shows it
  unrendered (site/README.md).
-#}
{% component llms_page(path: string, @config) %}
{%- set source = load_data(path="content/" ~ path, format="plain") -%}
{%- set parts = source | split(pat="+++\n") -%}
{%- if parts | length < 3 or parts[0] != "" -%}
  {{- throw(message="llms-full.txt: content/" ~ path ~ " does not start with +++ front matter") -}}
{%- endif -%}
{%- set body = parts[2:] | join(sep="+++\n") | trim -%}
{%- if path is ending_with(pat="_index.md") -%}
  {%- set item = get_section(path=path, metadata_only=true) -%}
{%- else -%}
  {%- set item = get_page(path=path) -%}
{%- endif %}
# {{ item.title }}

URL: {{ item.permalink }}
{% if item.description %}
> {{ item.description }}
{% endif %}
{% for line in body | split(pat="\n") -%}
{%- if line is starting_with(pat="{{ <code ") -%}
{%- set quoted_path %}{{ <llms_attribute line={line} name="path" /> }}{% endset -%}
{%- set anchor %}{{ <llms_attribute line={line} name="anchor" /> }}{% endset -%}
{%- set from %}{{ <llms_attribute line={line} name="from" /> }}{% endset -%}
{%- set to %}{{ <llms_attribute line={line} name="to" /> }}{% endset -%}
{%- if quoted_path == "" -%}
{{- throw(message="llms-full.txt: a `code` call without a path in content/" ~ path ~ ": " ~ line) -}}
{%- elif anchor != "" -%}
{{ <code path={quoted_path} anchor={anchor} text={true} /> }}
{%- elif from != "" and to != "" -%}
{{ <code path={quoted_path} from={from} to={to} text={true} /> }}
{%- elif from != "" -%}
{{ <code path={quoted_path} from={from} text={true} /> }}
{%- else -%}
{{- throw(message="llms-full.txt: cannot quote this call in content/" ~ path ~ ": " ~ line) -}}
{%- endif %}
{% elif line is containing(pat="](@/") -%}
{{ <llms_links line={line} /> }}
{% else -%}
{{ line }}
{% endif -%}
{%- endfor %}
{% endcomponent llms_page %}

{#- A section's own page (when it has text), then its pages and subsections, in order. -#}
{% component llms_section(path: string) %}
{%- set section = get_section(path=path) -%}
{{ <llms_page path={path} /> }}
{%- for page in section.pages %}
{{ <llms_page path={page.relative_path} /> }}
{%- endfor %}
{%- for sub in section.subsections %}
{{ <llms_section path={sub} /> }}
{%- endfor %}
{% endcomponent llms_section %}

{#- The value of `name="…"` (or `name='…'`) in a `code` call, or nothing. -#}
{% component llms_attribute(line: string, name: string) %}
{%- for quote in ['"', "'"] -%}
{%- set parts = line | split(pat=" " ~ name ~ "=" ~ quote) -%}
{%- if parts | length == 2 -%}{{ parts[1] | split(pat=quote) | first }}{%- endif -%}
{%- endfor -%}
{% endcomponent llms_attribute %}

{#- A line with its internal links, `](@/path.md#anchor)`, made the site's URLs. -#}
{% component llms_links(line: string) %}
{%- set parts = line | split(pat="](@/") -%}
{{ parts[0] }}
{%- for piece in parts[1:] -%}
{%- set target = piece | split(pat=")") | first -%}
{%- set page = target | split(pat="#") | first -%}
{%- set fragment = (target | split(pat="#"))[1:] | join(sep="#") -%}
]({{ get_url(path="@/" ~ page) }}{% if fragment != "" %}#{{ fragment }}{% endif %}){{ (piece | split(pat=")"))[1:] | join(sep=")") }}
{%- endfor -%}
{% endcomponent llms_links %}
