#!/usr/bin/env bash
# Build, serve or check the website in site/ (Zola).
#
#   scripts/build-site.sh build [zola build options]
#   scripts/build-site.sh serve [zola serve options]
#   scripts/build-site.sh check [zola check options]
#
# The brand files are never copied into the repository twice: docs/media/Logo/ is the
# one source (docs/media/design.md), and this script copies the logo and favicon into
# site/static/brand/ (git-ignored) before running Zola. The Pages workflow calls this
# script, so it needs nothing but bash and zola. ZOLA names another binary.
#
# Zola reads no file outside site/, and the tutorials quote the examples rather than
# copy them (site/README.md). So this script also copies examples/ into site/quoted/
# (git-ignored), where the `code` component (site/templates/components/code.md) finds
# them; a quoted file or region that is not there fails the build.
set -euo pipefail

root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
site="$root/site"
zola="${ZOLA:-zola}"

command="${1:-build}"
shift || true

case "$command" in
  build | serve | check) ;;
  *)
    echo "usage: $0 build|serve|check [zola options]" >&2
    exit 2
    ;;
esac

if ! command -v "$zola" > /dev/null; then
  echo "zola not found: install it (https://www.getzola.org/documentation/getting-started/installation/) or set ZOLA" >&2
  exit 1
fi

brand="$site/static/brand"
rm -rf "$brand"   # generated: only what the loop below copies
mkdir -p "$brand"
for file in jenny-logo.svg jenny-logo.ico; do
  cp "$root/docs/media/Logo/$file" "$brand/$file"
done

quoted="$site/quoted"
rm -rf "$quoted"  # generated: a copy of examples/, so nothing stale is ever quoted
mkdir -p "$quoted"
cp -R "$root/examples" "$quoted/examples"

cd "$site"
exec "$zola" "$command" "$@"
