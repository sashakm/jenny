# print this overview
@default:
  just --list

# Broken intra-doc links fail the build: docs.rs is the first thing users read.
[doc('build rustdoc for every crate, warnings as errors')]
lint-documentation:
  RUSTDOCFLAGS="-D warnings" cargo doc --workspace --all-features --no-deps

[doc('check formatting')]
lint-quick:
  cargo fmt --all --check

[doc('run clippy on every target and feature, warnings as errors')]
clippy:
  cargo clippy --workspace --all-targets --all-features -- -D warnings

# Compile each feature combination on its own.
#
# `--all-features` cannot catch a `#[cfg]` that only holds when two features are on
# together — which is exactly how the telemetry backends were broken for anyone who
# enabled one of them alone.
[doc('compile every supported feature combination on its own')]
features:
  #!/usr/bin/env bash
  set -euo pipefail
  for f in "" telemetry-otlp telemetry-prometheus telemetry-otlp,telemetry-prometheus \
           persistence persistence,messaging objects objects,persistence security \
           security,openapi security,persistence security,messaging; do
    echo "==> jenny-server [${f:-none}]"
    cargo check -p jenny-server --no-default-features ${f:+--features "$f"}
  done
  # The revocation tests that only exist without a store backend.
  echo "==> jenny-server tests [security]"
  cargo check -p jenny-server --no-default-features --features security --tests
  for f in "" graph; do
    echo "==> jenny-persistence [${f:-none}]"
    cargo check -p jenny-persistence --no-default-features ${f:+--features "$f"}
  done
  for f in "" rest server messaging persistence graph objects security openapi \
           server,openapi server,swagger-ui server,messaging server,messaging,openapi \
           server,persistence server,graph server,objects server,telemetry-otlp \
           server,telemetry-prometheus server,security full; do
    echo "==> jenny [${f:-none}]"
    cargo check -p jenny --no-default-features ${f:+--features "$f"}
  done

[doc('all lints, as CI runs them')]
lint-ci: lint-documentation lint-quick clippy features

[doc('alias of lint-ci, used by CI')]
check: lint-ci

[doc('run every test with all features')]
test-all:
  cargo test --workspace --all-features

[doc('run the doc tests only')]
doc-tests:
  cargo test --doc --workspace --all-features

# Generate a project with the CLI and prove it builds and passes its own tests.
#
# The scaffolding is only worth having if what it emits actually works, and templates
# are exactly the kind of thing that rots silently.
[doc('scaffold a default project and prove it builds, tests and lints clean')]
test-cli:
  #!/usr/bin/env bash
  set -euo pipefail
  root="$(pwd)"
  workdir="$(mktemp -d)"
  trap 'rm -rf "$workdir"' EXIT
  # Every generated compose.yaml must parse, with and without the `app` profile.
  # Without docker this is skipped, except under CI, as the backend tests are.
  compose_config() {
    if ! docker compose version >/dev/null 2>&1; then
      [ -n "${CI:-}" ] && { echo "docker compose is required under CI" >&2; exit 1; }
      echo "skipping docker compose config: no docker compose"
      return 0
    fi
    (cd "$1" && docker compose config --quiet && docker compose --profile app config --quiet)
  }
  cargo build -p cargo-jenny
  "$root/target/debug/cargo-jenny" jenny new scaffolded --resource note \
      --path "$workdir/scaffolded" --jenny-path "$root"
  compose_config "$workdir/scaffolded"
  cd "$workdir/scaffolded"
  cargo test
  "$root/target/debug/cargo-jenny" jenny add resource order
  cargo test
  cargo clippy --all-targets -- -D warnings

# Scaffold one project per optional feature and prove each builds, tests and lints clean.
#
# `test-cli` covers the default features only, which is how scaffolded `openapi`
# projects shipped without the `utoipa` dependency their own DTOs need.
[doc('scaffold one project per optional feature, same checks as test-cli')]
test-cli-features:
  #!/usr/bin/env bash
  set -euo pipefail
  root="$(pwd)"
  workdir="$(mktemp -d)"
  trap 'rm -rf "$workdir"' EXIT
  # Every generated compose.yaml must parse, with and without the `app` profile.
  # Without docker this is skipped, except under CI, as the backend tests are.
  compose_config() {
    if ! docker compose version >/dev/null 2>&1; then
      [ -n "${CI:-}" ] && { echo "docker compose is required under CI" >&2; exit 1; }
      echo "skipping docker compose config: no docker compose"
      return 0
    fi
    (cd "$1" && docker compose config --quiet && docker compose --profile app config --quiet)
  }
  cargo build -p cargo-jenny
  # One target dir for every generated project, so dependencies build once.
  export CARGO_TARGET_DIR="$workdir/target"
  for features in persistence graph messaging objects security openapi swagger-ui telemetry \
                  persistence,graph,messaging,objects,security,swagger-ui,telemetry; do
    name="svc-${features//,/-}"
    echo "==> cargo jenny new --features $features"
    "$root/target/debug/cargo-jenny" jenny new "$name" --features "$features" \
        --path "$workdir/$name" --jenny-path "$root"
    compose_config "$workdir/$name"
    (cd "$workdir/$name" && cargo test && cargo clippy --all-targets -- -D warnings)
  done

# Build the generated Containerfile and prove the image serves (ADR-027): one project
# with the default features, one with all of them. The runtime image runs as CI and a
# cluster would, with a read-only root filesystem, a tmpfs at /tmp and config.yaml
# mounted, and must answer `/j/health/live`; the `dev` stage must build and hold its
# tools. A `--jenny-path` dependency must be inside the build context, so the checkout's
# files (tracked or not, nothing ignored) are copied into the project, the dependency
# points at the copy, and its crates join the project's workspace. The projects go under
# `target/`, where a sandboxed docker can still bind-mount from.
[doc('build the generated Containerfile, default and all features, and probe the image (docker)')]
test-image:
  #!/usr/bin/env bash
  set -euo pipefail
  root="$(pwd)"
  workdir="$root/target/test-image-$$"
  tag="jenny-test-image-$$"
  containers=()
  images=()
  cleanup() {
    set +e
    [ "${#containers[@]}" -gt 0 ] && docker rm -f "${containers[@]}" >/dev/null 2>&1
    [ "${#images[@]}" -gt 0 ] && docker rmi -f "${images[@]}" >/dev/null 2>&1
    rm -rf "$workdir"
  }
  trap cleanup EXIT
  cargo build -p cargo-jenny
  mkdir -p "$workdir"
  # Build steps run on the host's network: an HTTP proxy the docker client hands to
  # them by a name only the host resolves is then reachable. A plain network is fine
  # without one.
  build=(docker build --network host)
  for features in default persistence,graph,messaging,objects,security,swagger-ui,telemetry; do
    name="svc-${features//,/-}"
    dir="$workdir/$name"
    echo "==> cargo jenny new --features $features"
    args=()
    [ "$features" != default ] && args=(--features "$features")
    "$root/target/debug/cargo-jenny" jenny new "$name" "${args[@]}" \
        --path "$dir" --jenny-path "$root"
    mkdir "$dir/jenny"
    git ls-files -z --cached --others --exclude-standard \
        | tar --null -T - --ignore-failed-read -cf - 2>/dev/null | tar -xf - -C "$dir/jenny"
    sed -i "s|path = \"$root/crates/jenny\"|path = \"jenny/crates/jenny\"|" "$dir/Cargo.toml"
    grep -q 'path = "jenny/crates/jenny"' "$dir/Cargo.toml"
    # cargo-chef's recipe holds the project's workspace members only, so the copy's
    # crates become members: jenny's workspace tables replace the project's empty
    # `[workspace]`, re-rooted under jenny/, and jenny's lock file becomes the project's.
    sed 's|"crates/|"jenny/crates/|g' "$dir/jenny/Cargo.toml" > "$dir/jenny-workspace.toml"
    awk 'FNR == NR { ws = ws $0 "\n"; next } $0 == "[workspace]" { printf "%s", ws; next } { print }' \
        "$dir/jenny-workspace.toml" "$dir/Cargo.toml" > "$dir/Cargo.toml.merged"
    mv "$dir/Cargo.toml.merged" "$dir/Cargo.toml"
    mv "$dir/jenny/Cargo.lock" "$dir/Cargo.lock"
    rm "$dir/jenny/Cargo.toml" "$dir/jenny-workspace.toml"
    grep -q '"jenny/crates/jenny-core"' "$dir/Cargo.toml"
    # The image builds `--locked`, as a project with its lock file committed does: add the
    # project's own entries to jenny's lock, keeping every version jenny pins.
    (cd "$dir" && cargo metadata --format-version 1 >/dev/null)

    echo "==> $name: docker build --target dev"
    images+=("$tag-$name-dev")
    "${build[@]}" -f "$dir/Containerfile" --target dev -t "$tag-$name-dev" "$dir"
    docker run --rm "$tag-$name-dev" bash -c \
        'set -e; watchexec --version; cargo --version; test "$(id -u):$(id -g)" = 1000:1000;
         test "$CARGO_HOME:$CARGO_TARGET_DIR" = /cargo:/target; touch /cargo/w /target/w /src/w'

    echo "==> $name: docker build (runtime)"
    images+=("$tag-$name")
    "${build[@]}" -f "$dir/Containerfile" -t "$tag-$name" "$dir"
    container="$tag-$name"
    containers+=("$container")
    docker run -d --name "$container" --read-only --tmpfs /tmp \
        -v "$dir/config.yaml:/app/config.yaml:ro" -p 127.0.0.1::8000 "$tag-$name" >/dev/null
    port="$(docker port "$container" 8000/tcp 2>/dev/null | head -n1 | sed 's/.*://' || true)"
    if [ -z "$port" ]; then
      docker logs "$container"
      echo "$name exited at startup" >&2
      exit 1
    fi
    for attempt in $(seq 1 30); do
      curl -sf "http://127.0.0.1:$port/j/health/live" && echo && break
      if [ "$attempt" = 30 ] || [ "$(docker inspect -f '{{{{.State.Running}}' "$container")" != true ]; then
        docker logs "$container"
        echo "$name never answered /j/health/live" >&2
        exit 1
      fi
      sleep 1
    done
  done

# Run a generated project's dev environment the way a developer does (ADR-034): an
# all-features project with `--jenny-path`, `cargo jenny dev --no-follow`, then
# `/j/health/ready` must report Postgres, NATS and the object store, and an edit to
# config.yaml must restart the service (seen in its startup log line, which prints the
# greeting). A compose project name of its own, and a `compose.override.yaml` that
# publishes the app's port on a free one and no other, so a dev environment already
# running does not collide. The project goes under `target/`, where a sandboxed docker
# can bind-mount from; the scaffold writes no collector configuration, so a minimal one
# is added. Slow: the first build compiles the project and jenny inside the dev image,
# which is removed afterwards with the volumes.
[doc('start a generated project with cargo jenny dev and probe it, then edit it (docker, slow)')]
test-dev-env:
  #!/usr/bin/env bash
  set -euo pipefail
  root="$(pwd)"
  workdir="$root/target/test-dev-env-$$"
  dir="$workdir/svc"
  cli="$root/target/debug/cargo-jenny"
  export COMPOSE_PROJECT_NAME="jenny-test-dev-env-$$"
  cleanup() {
    set +e
    if [ -f "$dir/compose.yaml" ]; then
      (cd "$dir" && "$cli" jenny dev --down >/dev/null 2>&1)
      (cd "$dir" && docker compose --profile app down --volumes --remove-orphans --rmi local >/dev/null 2>&1)
    fi
    rm -rf "$workdir"
  }
  trap cleanup EXIT
  cargo build -p cargo-jenny
  mkdir -p "$workdir"
  "$cli" jenny new svc --features persistence,graph,messaging,objects,security,swagger-ui,telemetry \
      --path "$dir" --jenny-path "$root"
  cat > "$dir/otel-collector.yaml" <<'YAML'
  receivers:
    otlp:
      protocols:
        grpc: { endpoint: 0.0.0.0:4317 }
        http: { endpoint: 0.0.0.0:4318 }
  exporters:
    debug: {}
  service:
    pipelines:
      traces: { receivers: [otlp], exporters: [debug] }
      logs: { receivers: [otlp], exporters: [debug] }
      metrics: { receivers: [otlp], exporters: [debug] }
  YAML
  # compose reads compose.override.yaml because `cargo jenny dev` passes no `-f`;
  # `!override` and `!reset` need compose 2.24.4 or later.
  {
    echo "services:"
    echo "  app:"
    echo "    ports: !override [\"127.0.0.1::8000\"]"
    # A proxy the docker client hands to containers by a name only the host resolves
    # (the sandbox's) is reachable from the build on the host's network, and from the
    # running app through an extra hosts entry. A plain network needs neither.
    proxy="$(docker info -f '{{{{.HTTPSProxy}}' 2>/dev/null | sed -E 's#^[a-z]+://([^@/]*@)?([^:/]+).*#\2#')"
    if [ -n "$proxy" ] && ! [[ "$proxy" =~ ^[0-9.]+$ ]] && address="$(getent hosts "$proxy" | awk '{print $1; exit}')" && [ -n "$address" ]; then
      echo "    build: { network: host }"
      echo "    extra_hosts: [\"$proxy:$address\"]"
    fi
    for service in postgres nats objects otel-collector; do
      echo "  $service:"
      echo "    ports: !reset []"
    done
  } > "$dir/compose.override.yaml"
  cd "$dir"
  docker compose --profile app config --quiet

  echo "==> cargo jenny dev --no-follow"
  "$cli" jenny dev --no-follow
  port="$(docker compose port app 8000 | sed 's/.*://')"
  ready() {
    local deadline=$((SECONDS + $1)) body
    while [ "$SECONDS" -lt "$deadline" ]; do
      if body="$(curl -sf "http://127.0.0.1:$port/j/health/ready")"; then
        echo "$body"
        return 0
      fi
      if [ -z "$(docker compose ps --status running -q app)" ]; then
        docker compose logs app | tail -50 >&2
        echo "the app container stopped" >&2
        return 1
      fi
      sleep 5
    done
    docker compose logs app | tail -50 >&2
    echo "/j/health/ready did not answer within $1 s" >&2
    return 1
  }
  body="$(ready 2400)"
  echo "$body"
  for check in postgres nats objects; do
    grep -qE "\"name\":\"$check\",\"kind\":\"[a-z]+\",\"status\":\"up\"" <<<"$body" \
        || { echo "readiness does not report $check up" >&2; exit 1; }
  done

  echo "==> edit config.yaml: the watcher must restart the service"
  greeting="restarted by test-dev-env $$"
  sed -i "s/greeting: \"hello from config.yaml\"/greeting: \"$greeting\"/" config.yaml
  grep -q "$greeting" config.yaml
  for attempt in $(seq 1 180); do
    docker compose logs app 2>/dev/null | grep -q "says: $greeting" && break
    if [ "$attempt" = 180 ]; then
      docker compose logs app | tail -50
      echo "the service never restarted with the new greeting" >&2
      exit 1
    fi
    sleep 5
  done
  ready 300 >/dev/null
  # Files the service and cargo wrote into the bind mount are the invoking user's.
  if found="$(find "$dir" -not -user "$(id -u)" -print -quit)" && [ -n "$found" ]; then
    echo "$found is not owned by $(id -u)" >&2
    exit 1
  fi

  echo "==> cargo jenny dev --down"
  "$cli" jenny dev --down
  [ -z "$(docker compose --profile app ps -aq)" ] || { echo "containers left after --down" >&2; exit 1; }

# The database tests read `JENNY_TEST_POSTGRES_URL` and skip without it (fail, under
# CI). This gives them one: a disposable Postgres 18 on a free port, removed on exit.
[doc('run the Postgres tests against a throwaway database (needs docker)')]
test-postgres:
  #!/usr/bin/env bash
  set -euo pipefail
  name="jenny-test-postgres-$$"
  docker run -d --rm --name "$name" -e POSTGRES_USER=jenny -e POSTGRES_PASSWORD=jenny \
      -e POSTGRES_DB=jenny -p 127.0.0.1::5432 postgres:18 >/dev/null
  trap 'docker stop "$name" >/dev/null' EXIT
  port="$(docker port "$name" 5432/tcp | head -n1 | sed 's/.*://')"
  # Over TCP: the image's first server, during initdb, listens on the socket only.
  for _ in $(seq 1 60); do
    docker exec "$name" pg_isready -h 127.0.0.1 -U jenny -q && break
    sleep 1
  done
  export JENNY_TEST_POSTGRES_URL="postgres://jenny:jenny@127.0.0.1:${port}/jenny"
  cargo test -p jenny-persistence --tests
  cargo test -p jenny-server --features persistence --lib -- postgres configured_pool outbox
  cargo test -p jenny-server --features persistence,messaging --lib -- outbox
  cargo test -p jenny-server --features persistence,messaging,telemetry-otlp --test trace_context
  cargo test -p jenny-server --features security,persistence --test revocation -- postgres
  # The example's end-to-end suite, with its notes in Postgres instead of memory, then
  # with their events going through the outbox to the bus.
  JENNY__PERSISTENCE__POSTGRES__URL="$JENNY_TEST_POSTGRES_URL" \
      cargo test -p jenny --features server,persistence --example basic
  JENNY__PERSISTENCE__POSTGRES__URL="$JENNY_TEST_POSTGRES_URL" \
  JENNY__PERSISTENCE__POSTGRES__OUTBOX=true \
      cargo test -p jenny --features server,persistence,messaging --example basic

# The NATS tests read `JENNY_TEST_NATS_URL` and skip without it (fail, under CI). This
# gives them one: a disposable NATS with JetStream on a free port, removed on exit. And
# a second, for the TLS tests (ADR-031): mTLS with `verify_and_map` and no anonymous
# access, its certificates from `scripts/nats-test-certs.sh` under `target/` (the
# directory it mounts must be one docker can see), as `JENNY_TEST_NATS_TLS_URL` and
# `JENNY_TEST_NATS_TLS_DIR`.
[doc('run the NATS key-value and TLS tests against throwaway servers (needs docker)')]
test-nats:
  #!/usr/bin/env bash
  set -euo pipefail
  name="jenny-test-nats-$$"
  tls_name="jenny-test-nats-tls-$$"
  tls_dir="$PWD/target/nats-tls-$$"
  trap 'docker stop "$name" "$tls_name" >/dev/null 2>&1 || true; rm -rf "$tls_dir"' EXIT
  scripts/nats-test-certs.sh "$tls_dir"
  docker run -d --rm --name "$name" -p 127.0.0.1::4222 nats:2-alpine -js >/dev/null
  docker run -d --rm --name "$tls_name" -p 127.0.0.1::4222 -v "$tls_dir:/certs:ro" \
      nats:2-alpine -js -c /certs/nats.conf >/dev/null
  port() { docker port "$1" 4222/tcp | head -n1 | sed 's/.*://'; }
  for server in "$name" "$tls_name"; do
    for attempt in $(seq 1 31); do
      docker logs "$server" 2>&1 | grep -q 'Server is ready' && break
      [ "$attempt" = 31 ] && { docker logs "$server"; echo "$server never got ready" >&2; exit 1; }
      sleep 1
    done
  done
  export JENNY_TEST_NATS_URL="nats://127.0.0.1:$(port "$name")"
  export JENNY_TEST_NATS_TLS_URL="tls://127.0.0.1:$(port "$tls_name")"
  export JENNY_TEST_NATS_TLS_DIR="$tls_dir"
  cargo test -p jenny-messaging --test kv_test --test tls_test --test inbound_test --test lease_test
  cargo test -p jenny-server --features messaging --lib -- nats buckets handler
  cargo test -p jenny-server --features messaging,telemetry-otlp --test trace_context
  cargo test -p jenny-server --features security,messaging --test revocation -- nats
  # The example's end-to-end suite, with its notes in a NATS bucket.
  JENNY__MESSAGING__NATS__URL="$JENNY_TEST_NATS_URL" JENNY__MESSAGING__NAMESPACE="example-$$" \
      cargo test -p jenny --features server,messaging --example basic

# The graph tests read `JENNY_TEST_AGE_URL` and skip without it (fail, under CI). This
# gives them one, twice: Postgres 18 with Apache AGE preloaded, as the image ships it,
# then without the preload, where each transaction loads AGE itself.
[doc('run the Apache AGE graph tests against throwaway databases (needs docker)')]
test-age:
  #!/usr/bin/env bash
  set -euo pipefail
  names=()
  trap 'docker stop "${names[@]}" >/dev/null' EXIT
  for preload in shared_preload_libraries=age none; do
    name="jenny-test-age-$$-${#names[@]}"
    command=(postgres)
    [ "$preload" != none ] && command+=(-c "$preload")
    docker run -d --rm --name "$name" -e POSTGRES_USER=jenny -e POSTGRES_PASSWORD=jenny \
        -e POSTGRES_DB=jenny -p 127.0.0.1::5432 apache/age:release_PG18_1.8.0 \
        "${command[@]}" >/dev/null
    names+=("$name")
    port="$(docker port "$name" 5432/tcp | head -n1 | sed 's/.*://')"
    for _ in $(seq 1 60); do
      docker exec "$name" pg_isready -h 127.0.0.1 -U jenny -q && break
      sleep 1
    done
    echo "==> AGE, preloaded: $preload"
    export JENNY_TEST_AGE_URL="postgres://jenny:jenny@127.0.0.1:${port}/jenny"
    cargo test -p jenny-persistence --features graph --test graph_test
    # The example's end-to-end suite, its notes in Postgres and their links in a graph.
    JENNY__PERSISTENCE__POSTGRES__URL="$JENNY_TEST_AGE_URL" \
        cargo test -p jenny --features server,graph --example basic
  done

[doc('doc tests, then all tests under coverage (writes coverage.xml)')]
ci-test: doc-tests
  @cargo llvm-cov --all-targets --all-features --examples --cobertura --output-path coverage.xml
  @cargo llvm-cov report --json --summary-only | jq -c '.data[].totals.lines'

[doc('alias of ci-test, used by CI')]
test: ci-test

# Package every publishable crate and build each tarball against the others, the way
# crates.io will see them. Nothing is uploaded; release-plz publishes (release-plz.toml).
#
# The tarballs are verified through a temporary local registry, which cargo extracts
# into `registry/src/-<hash>/` once per crate *version*. Without a version bump a second
# run would build against the first run's sources, so those extractions are cleared.
#
# The compiled crates have the same problem: cargo trusts a registry crate's version and
# never rechecks its sources, so a jenny-core built by the last run is reused even when
# its tarball changed. Verification therefore builds in its own target dir, with every
# jenny artifact cleared first; third-party dependencies stay cached.
[doc('package and verify every publishable crate without uploading')]
package *args:
  rm -rf "${CARGO_HOME:-$HOME/.cargo}"/registry/src/-*/jenny-* "${CARGO_HOME:-$HOME/.cargo}"/registry/src/-*/cargo-jenny-*
  rm -rf target/package-verify/debug/.fingerprint/*jenny* target/package-verify/debug/deps/*jenny* target/package-verify/debug/build/*jenny*
  cargo package --workspace --target-dir target/package-verify {{args}}

# Build against the declared `rust-version` (needs `rustup toolchain install 1.94`).
[doc('check the workspace on the declared rust-version (1.94)')]
msrv:
  cargo +1.94 check --workspace --all-features --all-targets --locked

# The object-storage tests read `JENNY_TEST_S3_URL` and the standard `AWS_*` variables,
# and skip without them (fail, under CI). This starts RustFS, an S3-compatible server
# that checks signatures — so the signed-URL tests prove something — on a free port.
[doc('object-storage tests against a disposable S3-compatible server (RustFS, docker)')]
test-objects:
  #!/usr/bin/env bash
  set -euo pipefail
  name="jenny-test-s3-$$"
  docker run -d --rm --name "$name" -p 127.0.0.1::9000 \
      -e RUSTFS_ACCESS_KEY=jenny -e RUSTFS_SECRET_KEY=jenny-secret rustfs/rustfs:1.0.6 >/dev/null
  trap 'docker stop "$name" >/dev/null' EXIT
  port="$(docker port "$name" 9000/tcp | head -n1 | sed 's/.*://')"
  endpoint="http://127.0.0.1:${port}"
  # Buckets are infrastructure, not the service's to create: make one, signed, by hand,
  # retried until the server has started.
  for attempt in $(seq 1 30); do
    curl -sf -o /dev/null --aws-sigv4 "aws:amz:us-east-1:s3" --user jenny:jenny-secret \
        -X PUT "$endpoint/jenny-test" && break
    [ "$attempt" = 30 ] && { echo "the S3 server never accepted a bucket" >&2; exit 1; }
    sleep 1
  done
  export JENNY_TEST_S3_URL="s3://jenny-test" AWS_ENDPOINT="$endpoint" AWS_ALLOW_HTTP=true \
      AWS_REGION=us-east-1 AWS_ACCESS_KEY_ID=jenny AWS_SECRET_ACCESS_KEY=jenny-secret
  cargo test -p jenny-objects --test objects_test
  # The example's end-to-end suite, with its attachments in the bucket.
  JENNY__OBJECTS__URL="$JENNY_TEST_S3_URL/example-$$" \
      cargo test -p jenny --features server,objects --example basic
