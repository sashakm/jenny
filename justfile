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
           security,openapi security,persistence security,messaging \
           grpc grpc,persistence grpc,security streams streams,security streams,grpc \
           streams,grpc,security; do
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
  # The derive alone: its output depends on its own features (ADR-005, ADR-021).
  for f in "" openapi protobuf openapi,protobuf; do
    echo "==> jenny-macros [${f:-none}]"
    cargo check -p jenny-macros --no-default-features ${f:+--features "$f"}
  done
  for f in "" protobuf; do
    echo "==> jenny-core [${f:-none}]"
    cargo check -p jenny-core --no-default-features ${f:+--features "$f"}
  done
  # The gRPC adapter on its own, the core and the derive only through it (ADR-021); its
  # event streams and live resources with `streams` (ADR-022).
  for f in "" streams; do
    echo "==> jenny-grpc [${f:-none}]"
    cargo check -p jenny-grpc --no-default-features ${f:+--features "$f"} --tests
  done
  # `Body`'s bound and negotiation change with `protobuf` (ADR-021).
  for f in "" openapi protobuf openapi,protobuf streams streams,protobuf websocket; do
    echo "==> jenny-rest [${f:-none}]"
    cargo check -p jenny-rest --no-default-features ${f:+--features "$f"} --tests
  done
  for f in "" rest server messaging persistence graph objects security openapi protobuf \
           openapi,protobuf rest,protobuf server,protobuf server,openapi server,swagger-ui server,messaging \
           server,messaging,openapi \
           server,persistence server,graph server,objects server,telemetry-otlp \
           server,telemetry-prometheus server,security grpc grpc,security grpc,persistence \
           streams server,streams server,streams,security websocket rest,websocket \
           server,websocket server,websocket,security grpc,streams full; do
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
  # With dependencies, the dev PKI (the default) and `--no-dev-tls` must both parse.
  for flags in "" --no-dev-tls; do
    "$root/target/debug/cargo-jenny" jenny new tls-check --features persistence,messaging \
        --path "$workdir/tls-check${flags}" --jenny-path "$root" $flags >/dev/null
    compose_config "$workdir/tls-check${flags}"
  done
  # Instructions for coding agents are opt-in: only `--agents` writes them.
  for file in AGENTS.md CLAUDE.md; do
    [ ! -e "$workdir/scaffolded/$file" ] || { echo "a default project has $file" >&2; exit 1; }
  done
  "$root/target/debug/cargo-jenny" jenny new agents-check --agents \
      --path "$workdir/agents-check" --jenny-path "$root" >/dev/null
  [ -s "$workdir/agents-check/AGENTS.md" ] || { echo "--agents wrote no AGENTS.md" >&2; exit 1; }
  [ "$(head -n1 "$workdir/agents-check/CLAUDE.md")" = "@AGENTS.md" ] \
      || { echo "--agents wrote no CLAUDE.md importing AGENTS.md" >&2; exit 1; }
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
  for features in persistence graph messaging objects security openapi swagger-ui telemetry grpc \
                  persistence,graph,messaging,objects,security,swagger-ui,telemetry,grpc; do
    name="svc-${features//,/-}"
    echo "==> cargo jenny new --features $features"
    # `--agents` too, so each of AGENTS.md's feature blocks renders.
    "$root/target/debug/cargo-jenny" jenny new "$name" --features "$features" --agents \
        --path "$workdir/$name" --jenny-path "$root"
    [ -s "$workdir/$name/AGENTS.md" ] && [ -s "$workdir/$name/CLAUDE.md" ] \
        || { echo "--agents wrote no AGENTS.md or CLAUDE.md in $name" >&2; exit 1; }
    compose_config "$workdir/$name"
    (cd "$workdir/$name" && cargo test && cargo clippy --all-targets -- -D warnings)
    # A gRPC project's committed contract (ADR-021): `cargo jenny proto --check` passes on
    # it, fails once it is stale, and `cargo jenny proto` writes it again.
    if [[ ",$features," == *,grpc,* ]]; then
      (cd "$workdir/$name" \
        && "$root/target/debug/cargo-jenny" jenny proto --check \
        && echo "// stale" >> "proto/${name//-/_}.v1.proto" \
        && ! "$root/target/debug/cargo-jenny" jenny proto --check \
        && "$root/target/debug/cargo-jenny" jenny proto \
        && "$root/target/debug/cargo-jenny" jenny proto --check) \
        || { echo "cargo jenny proto misbehaved in $name" >&2; exit 1; }
      # A resource added to it gets a gRPC module too, which compiles before it is wired;
      # wiring it (printed, not written) is what changes the contract.
      (cd "$workdir/$name" \
        && "$root/target/debug/cargo-jenny" jenny add resource order \
        && test -f src/adapter/inbound/grpc/order.rs \
        && grep -q '^pub mod order;' src/adapter/inbound/grpc/mod.rs \
        && cargo clippy --all-targets -- -D warnings \
        && "$root/target/debug/cargo-jenny" jenny proto --check)
    fi
  done
  # Each dev identity provider (ADR-034), which implies `security`: the API then requires
  # its tokens, and the project's own tests authenticate otherwise. One with every
  # feature, for the `build_with` that takes a `mut` server.
  for choice in :keycloak :dex persistence,graph,messaging,objects,swagger-ui,telemetry,grpc:zitadel; do
    features="${choice%%:*}"
    idp="${choice##*:}"
    name="svc-idp-$idp"
    echo "==> cargo jenny new --idp $idp ${features:+--features $features}"
    "$root/target/debug/cargo-jenny" jenny new "$name" --idp "$idp" ${features:+--features "$features"} \
        --agents --path "$workdir/$name" --jenny-path "$root"
    grep -q '`just token`' "$workdir/$name/AGENTS.md" \
        || { echo "AGENTS.md in $name has no note on its identity provider" >&2; exit 1; }
    compose_config "$workdir/$name"
    (cd "$workdir/$name" && cargo test && cargo clippy --all-targets -- -D warnings)
  done
  # The same files without the dev PKI parse too; their Rust is the same, so no build,
  # and the all-features project has every block `--no-dev-tls` changes.
  "$root/target/debug/cargo-jenny" jenny new svc-plain \
      --features persistence,graph,messaging,objects,security,swagger-ui,telemetry \
      --path "$workdir/svc-plain" --jenny-path "$root" --no-dev-tls --agents
  ! grep -q '`just ready`' "$workdir/svc-plain/AGENTS.md" \
      || { echo "AGENTS.md names \`just ready\` without the dev PKI" >&2; exit 1; }
  compose_config "$workdir/svc-plain"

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

# Lint, render and validate the generated Helm chart (ADR-027) for a default and an
# all-features project. `helm lint --strict`, then `helm template` with several value
# sets, each checked against the Kubernetes and CRD schemas by `kubeconform -strict` and
# asserted on with `yq`: no Secret ever, the security context, one route of the kind
# asked for, the Certificate's issuerRef, the ServiceMonitor only where its CRD exists,
# and the listeners' certificate (`tls.listeners`): its names, mounts, `server.tls`, the
# client CAs per listener, probes over HTTPS, and no `required` on the probed port.
# The tools run as pinned containers; containers may have no network (the sandbox's do
# not), so the schemas are fetched on the host, once, into target/test-chart-schemas,
# from pinned commits. The projects go under `target/`, where a sandboxed docker can
# bind-mount from.
[doc('lint, render and schema-check the generated Helm chart with several value sets (docker)')]
test-chart:
  #!/usr/bin/env bash
  set -euo pipefail
  root="$(pwd)"
  workdir="$root/target/test-chart-$$"
  trap 'rm -rf "$workdir"' EXIT
  helm_image=alpine/helm:4.3.2
  kubeconform_image=ghcr.io/yannh/kubeconform:v0.7.0
  yq_image=mikefarah/yq:4.54.3
  kube_version=1.36.0
  k8s_schemas=https://raw.githubusercontent.com/yannh/kubernetes-json-schema/e62c03bd5a52fd34ff6ac28d083e2a300e0ae7c1
  crd_schemas=https://raw.githubusercontent.com/datreeio/CRDs-catalog/b50f3fbc45169a14b6d2d3f767b32fd96ef4a3fa
  schemas="$root/target/test-chart-schemas"

  # Every kind the chart can render. A new one fails kubeconform until it is listed here.
  fetch() {
    [ -s "$schemas/$2" ] && return 0
    mkdir -p "$(dirname "$schemas/$2")"
    curl -fsSL "$1/$3" -o "$schemas/$2.part"
    mv "$schemas/$2.part" "$schemas/$2"
  }
  k8s="v$kube_version-standalone-strict"
  for kind in configmap-v1 service-v1 serviceaccount-v1 deployment-apps-v1 \
              poddisruptionbudget-policy-v1 horizontalpodautoscaler-autoscaling-v2 \
              networkpolicy-networking-v1 ingress-networking-v1; do
    fetch "$k8s_schemas" "$k8s/$kind.json" "$k8s/$kind.json"
  done
  for crd in gateway.networking.k8s.io/httproute_v1 monitoring.coreos.com/servicemonitor_v1 \
             cert-manager.io/certificate_v1; do
    fetch "$crd_schemas" "crds/$crd.json" "$crd.json"
  done

  cargo build -p cargo-jenny
  mkdir -p "$workdir"

  fail() { echo "FAIL: $*" >&2; exit 1; }
  helm() { docker run --rm -v "$chart:/chart:ro" "$helm_image" "$@"; }
  # A rendering that must fail, with a message that names the value at fault.
  refuse() {
    local message="$1" out
    shift
    if out="$(helm template svc /chart "$@" 2>&1)"; then fail "$name: $* rendered"; fi
    grep -qF -- "$message" <<< "$out" || fail "$name: $* failed, but not with '$message': $out"
  }
  kubeconform() {
    docker run --rm -i -v "$schemas:/schemas:ro" --entrypoint /kubeconform "$kubeconform_image" \
      -strict -summary -kubernetes-version "$kube_version" \
      -schema-location '/schemas/{{{{ .NormalizedKubernetesVersion }}-standalone{{{{ .StrictSuffix }}/{{{{ .ResourceKind }}{{{{ .KindSuffix }}.json' \
      -schema-location '/schemas/crds/{{{{ .Group }}/{{{{ .ResourceKind }}_{{{{ .ResourceAPIVersion }}.json' \
      -
  }
  # yq over the rendered documents, all of them at once; prints the result.
  query() { docker run --rm -i "$yq_image" eval-all "$1" - < "$rendered"; }
  expect() {
    local got
    got="$(query "$1")"
    [ "$got" = "$2" ] || fail "$name/$label: $1 is '$got', expected '$2'"
  }
  # Render with a set's flags, validate, and check what every rendering must hold.
  render() {
    label="$1"; shift
    rendered="$workdir/$name-$label.yaml"
    echo "==> $name: helm template ($label)"
    helm template svc /chart --namespace apps --kube-version "$kube_version" "$@" > "$rendered"
    kubeconform < "$rendered"
    expect '[select(.kind == "Secret")] | length' 0
    expect 'select(.kind == "Deployment") | .spec.template.spec.securityContext | [.runAsNonRoot, .seccompProfile.type] | join(",")' true,RuntimeDefault
    expect 'select(.kind == "Deployment") | .spec.template.spec.containers[0].securityContext | [.readOnlyRootFilesystem, .allowPrivilegeEscalation, (.capabilities.drop | join(" "))] | join(",")' true,false,ALL
    expect 'select(.kind == "Deployment") | .spec.template.spec.volumes[] | select(.name == "tmp") | has("emptyDir")' true
    expect 'select(.kind == "Deployment") | .spec.template.spec.containers[0].volumeMounts[] | select(.name == "tmp") | .mountPath' /tmp
    expect 'select(.kind == "Deployment") | .spec.template.spec.containers[0].resources.requests | (has("cpu") and has("memory"))' true
    expect 'select(.kind == "Deployment") | .spec.template.spec.containers[0].volumeMounts[] | select(.mountPath == "/app/config.yaml") | .subPath' config.yaml
    expect '[.spec.template.spec.containers[0].volumeMounts[]? | select(.name != "config") | select(has("subPath"))] | length' 0
    expect "select(.kind == \"ConfigMap\") | .data[\"config.yaml\"] | from_yaml | .service_name" "$name"
  }

  for features in default persistence messaging persistence,graph,messaging,objects,security,swagger-ui,telemetry,grpc; do
    case "$features" in
      default|persistence|messaging) name="chart-$features" ;;
      *) name=chart-all ;;
    esac
    args=()
    [ "$features" != default ] && args=(--features "$features")
    "$root/target/debug/cargo-jenny" jenny new "$name" "${args[@]}" \
        --path "$workdir/$name" --jenny-path "$root" >/dev/null
    chart="$workdir/$name/deploy/helm/$name"

    echo "==> $name: helm lint --strict"
    helm lint --strict /chart

    # One feature with TLS: NATS's certificate alone, or Postgres's CA bundle alone,
    # which cert-manager does not issue and must be named.
    if [ "$features" = messaging ]; then
      render certManager --set tls.mode=certManager --set tls.certManager.issuerRef.name=ca
      expect '[select(.kind == "Certificate")] | length' 1
      expect '[select(.kind == "Deployment") | .spec.template.spec.volumes[] | .name] | join(",")' config,tmp,nats-tls
      continue
    fi
    if [ "$features" = persistence ]; then
      refuse "tls.postgres: name the CA bundle" --set tls.mode=certManager \
        --set tls.certManager.issuerRef.name=ca --set tls.postgres.enabled=true
      render trust --set tls.mode=certManager --set tls.certManager.issuerRef.name=ca \
        --set tls.postgres.enabled=true --set tls.trust.existingSecret=pg-ca --set tls.trust.key=bundle.pem
      expect '[select(.kind == "Certificate")] | length' 0
      expect 'select(.kind == "Deployment") | .spec.template.spec.volumes[] | select(.name == "trust") | .secret | .secretName + " " + .items[0].key + " " + .items[0].path' \
        "pg-ca bundle.pem ca.crt"
      expect 'select(.kind == "Deployment") | .spec.template.spec.containers[0].env[] | select(.name == "PGSSLMODE") | .value' verify-full
      continue
    fi

    render defaults
    expect '[.kind] | sort | join(" ")' \
      "ConfigMap Deployment HTTPRoute NetworkPolicy PodDisruptionBudget Service ServiceAccount"
    expect 'select(.kind == "Deployment") | .spec.template.spec.containers[0].readinessProbe.httpGet | .port + " " + .path' \
      "management /j/health/ready"
    expect 'select(.kind == "Service") | [.spec.ports[].port] | join(",")' 8000,8081
    expect 'select(.kind == "HTTPRoute") | .spec.rules[0].backendRefs[0].port' 8000
    expect 'select(.kind == "ConfigMap") | .data["config.yaml"] | from_yaml | .server.management.address' '[::]:8081'
    expect 'select(.kind == "Deployment") | .spec.template.spec.containers[0].image' "$name:0.1.0"

    # gRPC (ADR-021) on the API port takes HTTP/2 to the pod; on a port of its own, a
    # `grpc` container and Service port that the route does not publish.
    if [ "$name" = chart-all ]; then
      expect 'select(.kind == "Service") | [.spec.ports[] | .name + "=" + (.appProtocol // "")] | join(",")' \
        "http=kubernetes.io/h2c,management="
      render grpc-port --set grpc.port=50051
      expect 'select(.kind == "Service") | [.spec.ports[] | .name + "=" + (.appProtocol // "")] | join(",")' \
        "http=,management=,grpc=kubernetes.io/h2c"
      expect 'select(.kind == "ConfigMap") | .data["config.yaml"] | from_yaml | .server.grpc.address' '[::]:50051'
      expect 'select(.kind == "Deployment") | [.spec.template.spec.containers[0].ports[].name] | join(",")' http,management,grpc
      expect 'select(.kind == "NetworkPolicy") | [.spec.ingress[0].ports[].port] | join(",")' http,grpc
      expect 'select(.kind == "HTTPRoute") | .spec.rules[0].backendRefs[0].port' 8000
    fi

    render ingress --set route.kind=ingress --set 'route.hostnames={api.example.com}'
    expect '[select(.kind == "Ingress" or .kind == "HTTPRoute") | .kind] | join(" ")' Ingress
    expect 'select(.kind == "Ingress") | .spec.rules[0].http.paths[0].backend.service.port.name' http

    render no-management --set management.enabled=false --set route.kind=none \
      --set autoscaling.enabled=true
    expect 'select(.kind == "Deployment") | .spec.template.spec.containers[0].livenessProbe.httpGet.port' http
    expect 'select(.kind == "Service") | [.spec.ports[].port] | join(",")' 8000
    expect '[select(.kind == "Ingress" or .kind == "HTTPRoute")] | length' 0
    expect '[select(.kind == "HorizontalPodAutoscaler")] | length' 1
    expect 'select(.kind == "Deployment") | .spec | has("replicas")' false

    render monitor --set serviceMonitor.enabled=true --api-versions monitoring.coreos.com/v1
    expect 'select(.kind == "ServiceMonitor") | .spec.endpoints[0] | .port + " " + .path' \
      "management /j/metrics"
    render monitor-without-crd --set serviceMonitor.enabled=true
    expect '[select(.kind == "ServiceMonitor")] | length' 0

    # The listeners' certificate from cert-manager: HTTPS on both ports, the probes and
    # the ServiceMonitor follow, the management port asks for client certificates from
    # the issuer's CA.
    listeners=(--set tls.mode=certManager --set tls.certManager.issuerRef.name=ca
               --set tls.listeners.enabled=true --set 'route.hostnames={api.example.com}'
               --set tls.listeners.dnsNames={internal.example.com}
               --set tls.listeners.management.clientAuth=optional)
    [ "$features" != default ] && listeners+=(--set tls.nats.enabled=false)
    helm lint --strict /chart "${listeners[@]}"
    render listeners "${listeners[@]}" --set serviceMonitor.enabled=true \
      --api-versions monitoring.coreos.com/v1
    expect '[select(.kind == "Certificate")] | length' 1
    expect 'select(.kind == "Certificate") | .spec | [.secretName, (.dnsNames | join(" ")), (.usages | join(","))] | join(" | ")' \
      "svc-$name-tls | svc-$name svc-$name.apps svc-$name.apps.svc svc-$name.apps.svc.cluster.local api.example.com internal.example.com | server auth,digital signature"
    expect 'select(.kind == "Deployment") | .spec.template.spec.volumes[] | select(.name == "listener-tls") | .secret.secretName' "svc-$name-tls"
    expect 'select(.kind == "Deployment") | .spec.template.spec.containers[0].volumeMounts[] | select(.name == "listener-tls") | [.mountPath, .readOnly] | join(" ")' \
      "/etc/tls/server true"
    expect 'select(.kind == "ConfigMap") | .data["config.yaml"] | from_yaml | .server.tls | to_entries | map(.key + "=" + .value) | join(" ")' \
      "cert=/etc/tls/server/tls.crt key=/etc/tls/server/tls.key"
    expect 'select(.kind == "ConfigMap") | .data["config.yaml"] | from_yaml | .server.management.tls | [.cert, .client_ca, .client_auth] | join(" ")' \
      "/etc/tls/server/tls.crt /etc/tls/server/ca.crt optional"
    expect '[select(.kind == "Deployment") | .spec.template.spec.containers[0] | (.startupProbe, .livenessProbe, .readinessProbe) | .httpGet | .port + " " + .scheme] | unique | join(",")' \
      "management HTTPS"
    expect 'select(.kind == "ServiceMonitor") | .spec.endpoints[0] | [.scheme, .tlsConfig.ca.secret.name, .tlsConfig.serverName] | join(" ")' \
      "https svc-$name-tls svc-$name.apps.svc"
    expect 'select(.kind == "Service") | [.spec.ports[] | .name + "=" + (.appProtocol // "")] | join(",")' \
      "http=https,management=https"

    if [ "$name" = chart-all ]; then
      render listeners-grpc "${listeners[@]}" --set grpc.port=50051
      expect 'select(.kind == "Service") | [.spec.ports[] | .name + "=" + (.appProtocol // "")] | join(",")' \
        "http=https,management=https,grpc=https"
      expect 'select(.kind == "ConfigMap") | .data["config.yaml"] | from_yaml | .server.grpc.tls | [.cert, .key] | join(" ")' \
        "/etc/tls/server/tls.crt /etc/tls/server/tls.key"
    fi

    # From Secrets of your own, without TLS on the management port, and the API's
    # client CA from a ConfigMap.
    render listeners-existingSecret --set tls.mode=existingSecret --set tls.listeners.enabled=true \
      --set tls.listeners.existingSecret=listener --set tls.listeners.management.tls=false \
      --set tls.listeners.api.clientAuth=required --set tls.listeners.api.clientCa.existingConfigMap=clients \
      --set tls.listeners.api.clientCa.key=bundle.pem $( [ "$features" != default ] && echo --set tls.nats.existingSecret=nats-client )
    expect '[select(.kind == "Certificate")] | length' 0
    expect 'select(.kind == "Deployment") | .spec.template.spec.volumes[] | select(.name == "listener-tls") | .secret.secretName' listener
    expect 'select(.kind == "Deployment") | .spec.template.spec.volumes[] | select(.name == "client-ca-api") | .configMap | .name + " " + .items[0].key + " " + .items[0].path' \
      "clients bundle.pem ca.crt"
    expect 'select(.kind == "Deployment") | .spec.template.spec.containers[0].volumeMounts[] | select(.name == "client-ca-api") | .mountPath' /etc/tls/client-ca-api
    expect 'select(.kind == "ConfigMap") | .data["config.yaml"] | from_yaml | .server.tls | [.client_ca, .client_auth] | join(" ")' \
      "/etc/tls/client-ca-api/ca.crt required"
    expect 'select(.kind == "ConfigMap") | .data["config.yaml"] | from_yaml | .server.management | has("tls")' false
    expect 'select(.kind == "Deployment") | .spec.template.spec.containers[0].readinessProbe.httpGet.scheme' HTTP
    expect 'select(.kind == "Service") | [.spec.ports[] | .name + "=" + (.appProtocol // "")] | join(",")' \
      "http=https,management="

    # Without a management port the probes go to the API port, over HTTPS; the
    # management listener's own client CA comes from a Secret.
    render listeners-one-port "${listeners[@]}" --set management.enabled=false
    expect 'select(.kind == "Deployment") | .spec.template.spec.containers[0].readinessProbe.httpGet | .port + " " + .scheme' "http HTTPS"
    expect 'select(.kind == "ConfigMap") | .data["config.yaml"] | from_yaml | .server | has("management")' false
    render listeners-management-ca "${listeners[@]}" --set tls.listeners.management.clientCa.existingSecret=ops-ca
    expect 'select(.kind == "Deployment") | .spec.template.spec.volumes[] | select(.name == "client-ca-management") | .secret.secretName' ops-ca
    expect 'select(.kind == "ConfigMap") | .data["config.yaml"] | from_yaml | .server.management.tls.client_ca' \
      /etc/tls/client-ca-management/ca.crt

    # The kubelet presents no client certificate, so the probed port cannot require one.
    refuse "tls.listeners.management.clientAuth: required refuses the kubelet" "${listeners[@]}" \
      --set tls.listeners.management.clientAuth=required
    refuse "tls.listeners.api.clientAuth: required refuses the kubelet" "${listeners[@]}" \
      --set management.enabled=false --set tls.listeners.api.clientAuth=required
    refuse "tls.listeners.api.clientAuth must be" "${listeners[@]}" --set management.enabled=false \
      --set tls.listeners.api.clientAuth=sometimes
    refuse "tls.listeners.enabled needs tls.mode" --set tls.listeners.enabled=true
    refuse "not both" "${listeners[@]}" --set tls.listeners.management.clientCa.existingSecret=a \
      --set tls.listeners.management.clientCa.existingConfigMap=b
    refuse "tls.listeners.existingSecret" --set tls.mode=existingSecret --set tls.listeners.enabled=true \
      $( [ "$features" != default ] && echo --set tls.nats.existingSecret=nats-client )

    [ "$features" = default ] && continue

    # The backends from existing Secrets, and certificates from cert-manager.
    backends=(--set persistence.postgres.existingSecret=pg --set messaging.nats.url=tls://nats:4222
              --set objects.url=s3://bucket --set objects.existingSecret=s3
              --set telemetry.otlp.endpoint=http://alloy:4317)
    for issuer in ca-issuer:ClusterIssuer:cert-manager.io step-issuer:StepClusterIssuer:certmanager.step.sm; do
      IFS=: read -r issuer_name issuer_kind issuer_group <<< "$issuer"
      flags=("${backends[@]}" --set tls.mode=certManager --set tls.postgres.enabled=true
             --set "tls.certManager.issuerRef.name=$issuer_name"
             --set "tls.certManager.issuerRef.kind=$issuer_kind"
             --set "tls.certManager.issuerRef.group=$issuer_group")
      echo "==> $name: helm lint --strict ($issuer_kind)"
      helm lint --strict /chart "${flags[@]}"
      render "$issuer_kind" "${flags[@]}"
      expect 'select(.kind == "Certificate") | .spec.issuerRef | .name + " " + .kind + " " + .group' \
        "$issuer_name $issuer_kind $issuer_group"
      expect 'select(.kind == "Certificate") | .spec | [.secretName, .commonName, .privateKey.algorithm, .privateKey.rotationPolicy] | join(" ")' \
        "svc-$name-nats-tls $name ECDSA Always"
      expect 'select(.kind == "Deployment") | .spec.template.spec.volumes[] | select(.name == "nats-tls") | .secret.secretName' \
        "svc-$name-nats-tls"
      expect 'select(.kind == "Deployment") | .spec.template.spec.volumes[] | select(.name == "trust") | .secret.secretName' \
        "svc-$name-nats-tls"
      expect 'select(.kind == "Deployment") | .spec.template.spec.containers[0].volumeMounts[] | select(.name == "nats-tls") | [.mountPath, .readOnly] | join(" ")' \
        "/etc/tls/nats true"
      expect 'select(.kind == "ConfigMap") | .data["config.yaml"] | from_yaml | .messaging.nats | [.url, .tls.ca, .tls.cert, .tls.key] | join(" ")' \
        "tls://nats:4222 /etc/tls/nats/ca.crt /etc/tls/nats/tls.crt /etc/tls/nats/tls.key"
      expect 'select(.kind == "ConfigMap") | .data["config.yaml"] | from_yaml | [.objects.url, .telemetry.otlp.endpoint] | join(" ")' \
        "s3://bucket http://alloy:4317"
      expect 'select(.kind == "Deployment") | .spec.template.spec.containers[0].env[] | select(.name == "JENNY__PERSISTENCE__POSTGRES__URL") | .valueFrom.secretKeyRef | .name + " " + .key' \
        "pg url"
      expect 'select(.kind == "Deployment") | .spec.template.spec.containers[0].env[] | select(.name == "PGSSLROOTCERT") | .value' \
        /etc/tls/trust/ca.crt
      expect 'select(.kind == "Deployment") | .spec.template.spec.containers[0].envFrom[0].secretRef.name' s3
    done

    # Certificates from Secrets of your own, the CA bundle from a ConfigMap.
    render existingSecret --set tls.mode=existingSecret --set tls.nats.existingSecret=nats-client \
      --set tls.postgres.enabled=true --set tls.trust.existingConfigMap=bundle
    expect '[select(.kind == "Certificate")] | length' 0
    expect 'select(.kind == "Deployment") | .spec.template.spec.volumes[] | select(.name == "nats-tls") | .secret.secretName' nats-client
    expect 'select(.kind == "Deployment") | .spec.template.spec.volumes[] | select(.name == "trust") | .configMap.name' bundle

    # values `config:` wins over the chart's own settings and config.yaml.
    render config --set config.telemetry.logs.stdout.format=json --set config.server.framework_path=/ops
    expect 'select(.kind == "ConfigMap") | .data["config.yaml"] | from_yaml | .telemetry.logs.stdout | .format + " " + .level' \
      "json info"
    expect 'select(.kind == "Deployment") | .spec.template.spec.containers[0].readinessProbe.httpGet.path' /ops/health/ready

    # NATS's certificate alone does not make the service check Postgres's.
    render nats-only "${backends[@]}" --set tls.mode=certManager --set tls.certManager.issuerRef.name=ca
    expect '[select(.kind == "Deployment") | .spec.template.spec.containers[0].env[] | select(.name | test("^PGSSL"))] | length' 0
    expect '[select(.kind == "Deployment") | .spec.template.spec.volumes[] | select(.name == "trust")] | length' 0

    # Mistakes fail the rendering with a message naming the value.
    refuse "tls.certManager.issuerRef.name" --set tls.mode=certManager
    refuse "tls.nats.existingSecret" --set tls.mode=existingSecret
    refuse "route.kind must be" --set route.kind=gateway
    refuse "tls.mode must be" --set tls.mode=sometimes
  done
  echo "test-chart: every rendering lints, validates and holds"

# Run a generated project's dev environment the way a developer does (ADR-034): an
# all-features project with `--jenny-path`, `cargo jenny dev --no-follow`, then
# `/j/health/ready` must report Postgres, NATS and the object store, and an edit to
# config.yaml must restart the service (seen in its startup log line, which prints the
# greeting). First with `--no-dev-tls` (plaintext throughout), then with the default
# dev PKI, which must also: issue certificates that verify against the dev CA's root,
# serve HTTPS on the API port that verifies against it, refuse plain HTTP there, refuse
# the management port to a caller without a client certificate and answer the
# developer's (readiness is asked there), refuse plaintext NATS and Postgres from
# another container; once the app's client certificate is force-renewed, have the
# service reconnect, stay ready and keep publishing events; and once its server
# certificate is force-renewed, serve the new serial (`openssl s_client`) without the
# container or the service restarting and without a failed request meanwhile. Both
# projects share a compose project name of their own (the first is stopped, keeping its
# volumes, so the second reuses its build), and a `compose.override.yaml` that publishes
# the app's ports on free ones and no other, so
# a dev environment already running does not collide. The projects go under `target/`,
# where a sandboxed docker can bind-mount from; the scaffold writes no collector
# configuration, so a minimal one is added. Slow: the first build compiles the project
# and jenny inside the dev image, which is removed afterwards with the volumes.
#
# Between the two, one more project per dev identity provider in `idp` (`--idp`, ADR-034;
# Keycloak and Dex by default, `idp=zitadel` for the slow one): `just token` must get a
# token for alice from the provider on localhost, which the API (through the app
# container) must accept (200), and refuse without a token, or with one issued for
# another service (401). Their ports are published at the fixed ones the issuers name.
[doc('start a generated project with cargo jenny dev and probe it, then edit it (docker, slow)')]
test-dev-env idp="keycloak dex":
  #!/usr/bin/env bash
  set -euo pipefail
  root="$(pwd)"
  workdir="$root/target/test-dev-env-$$"
  cli="$root/target/debug/cargo-jenny"
  export COMPOSE_PROJECT_NAME="jenny-test-dev-env-$$"
  network="${COMPOSE_PROJECT_NAME}_default"
  nats_box=natsio/nats-box:0.18.1
  cleanup() {
    set +e
    for dir in "$workdir"/*/svc; do
      if [ -f "$dir/compose.yaml" ]; then
        (cd "$dir" && "$cli" jenny dev --down >/dev/null 2>&1)
        (cd "$dir" && docker compose --profile app down --volumes --remove-orphans --rmi local >/dev/null 2>&1)
      fi
    done
    # Files the dev PKI wrote are yours, but a failed run may leave root-owned ones.
    rm -rf "$workdir" 2>/dev/null || docker run --rm --user 0 -v "$root/target:/target" --entrypoint rm \
        smallstep/step-cli:0.30.2 -rf "/target/${workdir##*/}" >/dev/null 2>&1
  }
  trap cleanup EXIT
  cargo build -p cargo-jenny

  # generate <dir> [flags]: an all-features project with the collector config and the
  # override described above.
  generate() {
    local dir="$1"
    shift
    "$cli" jenny new svc --features persistence,graph,messaging,objects,security,swagger-ui,telemetry \
        --path "$dir" --jenny-path "$root" "$@"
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
      echo "    ports: !override [\"127.0.0.1::8000\", \"127.0.0.1::8081\"]"
      # A proxy the docker client hands to containers by a name only the host resolves
      # (the sandbox's) is reachable from the build on the host's network, and from the
      # running app through an extra hosts entry. A plain network needs neither.
      proxy="$(docker info -f '{{{{.HTTPSProxy}}' 2>/dev/null | sed -E 's#^[a-z]+://([^@/]*@)?([^:/]+).*#\2#')"
      if [ -n "$proxy" ] && ! [[ "$proxy" =~ ^[0-9.]+$ ]] && address="$(getent hosts "$proxy" | awk '{print $1; exit}')" && [ -n "$address" ]; then
        echo "    build: { network: host }"
        echo "    extra_hosts: [\"$proxy:$address\"]"
      fi
      for service in postgres nats objects otel-collector step-ca; do
        # step-ca exists only with the dev PKI; compose refuses an override of nothing.
        [ "$service" = step-ca ] && ! grep -q '^  step-ca:' "$dir/compose.yaml" && continue
        echo "  $service:"
        echo "    ports: !reset []"
      done
    } > "$dir/compose.override.yaml"
    (cd "$dir" && docker compose --profile app config --quiet)
  }

  # How the service is reached: plain HTTP on one port, or, with the dev PKI, HTTPS
  # verified against the dev CA on the API port and the developer's client certificate
  # on the management port. Set before `start`.
  scheme=http
  health_container_port=8000
  api_curl=(--noproxy '*')
  health_curl=(--noproxy '*')

  ready() {
    local deadline=$((SECONDS + $1)) body
    while [ "$SECONDS" -lt "$deadline" ]; do
      if body="$(curl -sf "${health_curl[@]}" "$scheme://127.0.0.1:$health_port/j/health/ready")"; then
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

  # start: `cargo jenny dev --no-follow` in the current project, until every backend is up.
  start() {
    echo "==> cargo jenny dev --no-follow ($1)"
    "$cli" jenny dev --no-follow
    port="$(docker compose port app 8000 | sed 's/.*://')"
    health_port="$(docker compose port app "$health_container_port" | sed 's/.*://')"
    body="$(ready 2400)"
    echo "$body"
    for check in postgres nats objects; do
      grep -qE "\"name\":\"$check\",\"kind\":\"[a-z]+\",\"status\":\"up\"" <<<"$body" \
          || { echo "readiness does not report $check up ($1)" >&2; exit 1; }
    done
  }

  # Files the service, cargo and the dev PKI wrote into the bind mount are the invoking user's.
  owned() {
    if found="$(find . -not -user "$(id -u)" -print -quit)" && [ -n "$found" ]; then
      echo "$found is not owned by $(id -u)" >&2
      exit 1
    fi
  }

  # publish <name>: create a resource; its event must reach the service's listener.
  publish() {
    curl -sf "${api_curl[@]}" -o /dev/null -X POST -H 'content-type: application/json' \
        -d "{\"name\":\"$1\"}" "$scheme://127.0.0.1:$port/api/items" \
        || { echo "POST /api/items failed" >&2; exit 1; }
    for attempt in $(seq 1 30); do
      docker compose logs app 2>/dev/null | grep 'domain event' | grep -q "$1" && return 0
      sleep 1
    done
    docker compose logs app | tail -30
    echo "no domain event for $1" >&2
    exit 1
  }

  mkdir -p "$workdir"

  echo "==> --no-dev-tls: plaintext dependencies"
  generate "$workdir/plain/svc" --no-dev-tls
  cd "$workdir/plain/svc"
  ! grep -q '^  step-ca:' compose.yaml || { echo "--no-dev-tls still has step-ca" >&2; exit 1; }
  start plain
  publish "plain-$$"
  owned
  # Stopped, not removed: the projects below reuse the image and the build volumes.
  docker compose --profile app down

  # status [curl options]: what GET /api/items answers.
  status() {
    curl -s "${api_curl[@]}" -o /dev/null -w '%{http_code}' "$@" "$scheme://127.0.0.1:$port/api/items"
  }
  # `just test-dev-env idp=zitadel` reads as the argument `idp=zitadel`.
  idps="{{idp}}"
  for idp in ${idps#idp=}; do
    echo "==> --idp $idp: the API takes its tokens"
    generate "$workdir/idp-$idp/svc" --no-dev-tls --idp "$idp"
    cd "$workdir/idp-$idp/svc"
    start "idp $idp"
    # The provider may still be starting, or seeding itself.
    token=""
    for attempt in $(seq 1 120); do
      token="$(just token 2>/dev/null || true)"
      [[ "$token" =~ ^[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+$ ]] && break
      token=""
      sleep 5
    done
    [ -n "$token" ] || { docker compose logs --tail 50; echo "no token for alice from $idp" >&2; exit 1; }
    got="$(status -H "Authorization: Bearer $token")"
    [ "$got" = 200 ] || { docker compose logs --tail 30 app; echo "alice's token: $got, not 200" >&2; exit 1; }
    got="$(status)"
    [ "$got" = 401 ] || { echo "no token: $got, not 401" >&2; exit 1; }
    other="$(just token bob Bob-dev-1 other-service)"
    [[ "$other" =~ ^[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+\.[A-Za-z0-9_-]+$ ]] \
        || { echo "no token for another service from $idp: $other" >&2; exit 1; }
    got="$(status -H "Authorization: Bearer $other")"
    [ "$got" = 401 ] || { echo "another service's token: $got, not 401" >&2; exit 1; }
    echo "$idp: alice 200, no token 401, another service's token 401"
    owned
    docker compose --profile app down
  done

  echo "==> the default: the dev PKI"
  generate "$workdir/tls/svc"
  cd "$workdir/tls/svc"
  scheme=https
  health_container_port=8081
  api_curl=(--noproxy '*' --cacert .dev/certs/server/ca.crt)
  health_curl=(--noproxy '*' --cacert .dev/certs/developer/ca.crt
               --cert .dev/certs/developer/tls.crt --key .dev/certs/developer/tls.key)
  start tls

  echo "==> every certificate verifies against the dev CA's root"
  for name in nats postgres app server developer; do
    docker compose run --rm --no-deps --entrypoint step certs \
        certificate verify "/certs/$name/tls.crt" --roots "/certs/$name/ca.crt"
  done

  echo "==> the listeners: HTTPS on the API port, a client certificate on the management port"
  curl -sf "${api_curl[@]}" -o /dev/null "https://127.0.0.1:$port/api/items" \
      || { echo "HTTPS on the API port does not verify against the dev CA" >&2; exit 1; }
  curl -sf "${api_curl[@]}" -o /dev/null "https://localhost:$port/api/items" \
      || { echo "the server certificate does not name localhost" >&2; exit 1; }
  ! curl -sf --noproxy '*' -o /dev/null "http://127.0.0.1:$port/api/items" \
      || { echo "the API port answered plain HTTP" >&2; exit 1; }
  ! curl -sf "${api_curl[@]}" -o /dev/null "https://127.0.0.1:$health_port/j/health/ready" \
      || { echo "the management port answered without a client certificate" >&2; exit 1; }

  echo "==> plaintext and certificate-less clients are refused"
  nats_box() {
    docker run --rm --network "$network" -e NO_PROXY='*' -v "$PWD/.dev/certs/app:/certs:ro" \
        "$nats_box" nats --timeout 5s "$@" 2>&1
  }
  # The server requires TLS, so the client upgrades, and fails without the dev root.
  out="$(nats_box --server nats://nats:4222 rtt || true)"
  grep -q 'certificate' <<<"$out" || { echo "plaintext NATS was not refused: $out" >&2; exit 1; }
  out="$(nats_box --server tls://nats:4222 --tlsca /certs/ca.crt rtt || true)"
  grep -q 'certificate required' <<<"$out" || { echo "NATS without a certificate: $out" >&2; exit 1; }
  nats_box --server tls://nats:4222 --tlsca /certs/ca.crt --tlscert /certs/tls.crt \
      --tlskey /certs/tls.key pub svc.test-dev-env hello >/dev/null
  out="$(docker compose run --rm --no-deps -e PGPASSWORD=svc --entrypoint psql postgres \
      "host=postgres user=svc dbname=svc sslmode=disable" -c 'select 1' 2>&1 || true)"
  grep -q 'no pg_hba.conf entry' <<<"$out" || { echo "plaintext Postgres was not refused: $out" >&2; exit 1; }
  docker compose run --rm --no-deps -e PGPASSWORD=svc -v "$PWD/.dev/certs/app:/client:ro" \
      --entrypoint psql postgres \
      "host=postgres user=svc dbname=svc sslmode=verify-full sslrootcert=/client/ca.crt" -tAc 'select 1' >/dev/null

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

  echo "==> rotation: force-renew the app's client certificate"
  serial() {
    docker compose run --rm --no-deps --entrypoint step certs \
        certificate inspect /certs/app/tls.crt --format json | sed -n 's/.*"serial_number": *"\([^"]*\)".*/\1/p' | head -n1
  }
  before="$(serial)"
  # Only a reconnect after this renewal counts, not the sidecar's own an hour in.
  since="$(date -u +%Y-%m-%dT%H:%M:%SZ)"
  docker compose --profile app run --rm --no-deps --entrypoint step certs-renew ca renew --force \
      --ca-url https://step-ca:9443 --root /certs/app/ca.crt /certs/app/tls.crt /certs/app/tls.key
  after="$(serial)"
  [ -n "$after" ] && [ "$before" != "$after" ] || { echo "the serial did not change: $before" >&2; exit 1; }
  echo "serial $before -> $after"
  # jenny looks at the files every 30 s (`refresh_interval`) and reconnects.
  for attempt in $(seq 1 24); do
    docker compose logs --since "$since" app 2>/dev/null | grep -q 'NATS credential files rotated' && break
    [ "$attempt" = 24 ] && { docker compose logs app | tail -30; echo "the service never reconnected" >&2; exit 1; }
    sleep 5
  done
  body="$(ready 120)"
  grep -qE '"name":"nats","kind":"[a-z]+","status":"up"' <<<"$body" \
      || { echo "NATS is not up after the rotation: $body" >&2; exit 1; }
  publish "rotated-$$"

  echo "==> rotation: force-renew the server certificate, under load"
  served() {
    openssl s_client -connect "127.0.0.1:$port" -servername localhost </dev/null 2>/dev/null \
        | openssl x509 -noout -serial
  }
  on_disk() { openssl x509 -in .dev/certs/server/tls.crt -noout -serial; }
  app_started() { docker inspect -f '{{{{.State.StartedAt}}' "$(docker compose ps -q app)"; }
  starts() { docker compose logs app 2>/dev/null | grep -c 'says: '; }
  before="$(served)"
  [ -n "$before" ] && [ "$before" = "$(on_disk)" ] \
      || { echo "the API port serves $before, not the certificate on disk, $(on_disk)" >&2; exit 1; }
  started_before="$(app_started)"
  starts_before="$(starts)"
  # Requests throughout the switch; every one must succeed.
  load_stop="$workdir/load-stop" load_failed="$workdir/load-failed"
  (
    sent=0 failed=0
    while [ ! -e "$load_stop" ]; do
      sent=$((sent + 1))
      curl -sf "${api_curl[@]}" -o /dev/null "https://127.0.0.1:$port/api/items" || failed=$((failed + 1))
      sleep 0.2
    done
    echo "$failed of $sent" > "$load_failed"
  ) &
  load=$!
  docker compose --profile app run --rm --no-deps --entrypoint step certs-renew ca renew --force \
      --ca-url https://step-ca:9443 --root /certs/server/ca.crt /certs/server/tls.crt /certs/server/tls.key
  renewed="$(on_disk)"
  [ "$renewed" != "$before" ] || { echo "the server certificate's serial did not change" >&2; exit 1; }
  # jenny looks at the files every 10 s (`refresh_interval`); new connections get the new one.
  for attempt in $(seq 1 24); do
    [ "$(served)" = "$renewed" ] && break
    [ "$attempt" = 24 ] && { docker compose logs app | tail -30; echo "the API port still serves $(served), not $renewed" >&2; exit 1; }
    sleep 5
  done
  touch "$load_stop"
  wait "$load"
  echo "served $before -> $renewed; requests failed during the switch: $(cat "$load_failed")"
  grep -q '^0 of [1-9]' "$load_failed" || { echo "requests failed during the switch" >&2; exit 1; }
  [ "$(app_started)" = "$started_before" ] || { echo "the app container restarted" >&2; exit 1; }
  [ "$(starts)" = "$starts_before" ] || { echo "the service restarted" >&2; exit 1; }
  ready 60 >/dev/null
  owned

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
  cargo test -p jenny-server --features security,persistence --test scopes -- postgres
  # The example's end-to-end suite, with its notes in Postgres instead of memory, then
  # with their events going through the outbox to the bus.
  JENNY__PERSISTENCE__POSTGRES__URL="$JENNY_TEST_POSTGRES_URL" \
      cargo test -p jenny --features server,persistence,grpc --example kitchen-sink
  JENNY__PERSISTENCE__POSTGRES__URL="$JENNY_TEST_POSTGRES_URL" \
  JENNY__PERSISTENCE__POSTGRES__OUTBOX=true \
      cargo test -p jenny --features server,persistence,messaging --example kitchen-sink
  # The shop that keeps everything in Postgres: its tables, outbox and leases in a schema
  # of its own, so it relays only its own events.
  JENNY__PERSISTENCE__POSTGRES__URL="$JENNY_TEST_POSTGRES_URL" \
      cargo test -p jenny --features server,persistence,messaging --example postgres
  # With `security` too: profiles, scopes and policy links in Postgres beside the notes. Only the
  # security tests, which use ids of their own; the others list every note in the
  # table, and these leave notes behind, so this goes last.
  JENNY__PERSISTENCE__POSTGRES__URL="$JENNY_TEST_POSTGRES_URL" \
      cargo test -p jenny --features server,persistence,security,grpc --example kitchen-sink -- \
      a_scoped_key only_declared_and_verified a_user_sets_their_profile a_scopes_members a_delegate_links \
      a_grpc_method
  # Event streams (ADR-022): a note changed through the outbox reaches its SSE stream,
  # its WebSocket and its gRPC streams. Each alone, since every server in the process
  # relays from the one outbox table.
  JENNY__PERSISTENCE__POSTGRES__URL="$JENNY_TEST_POSTGRES_URL" \
  JENNY__PERSISTENCE__POSTGRES__OUTBOX=true \
      cargo test -p jenny --features server,persistence,security,streams,websocket --example kitchen-sink -- \
      a_writer_follows_a_notes_changes
  JENNY__PERSISTENCE__POSTGRES__URL="$JENNY_TEST_POSTGRES_URL" \
  JENNY__PERSISTENCE__POSTGRES__OUTBOX=true \
      cargo test -p jenny --features server,persistence,security,streams,websocket --example kitchen-sink -- \
      a_writer_follows_and_renames
  JENNY__PERSISTENCE__POSTGRES__URL="$JENNY_TEST_POSTGRES_URL" \
  JENNY__PERSISTENCE__POSTGRES__OUTBOX=true \
      cargo test -p jenny --features server,persistence,security,streams,grpc --example kitchen-sink -- \
      a_writer_follows_a_note_over_grpc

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
  cargo test -p jenny-messaging --test kv_test --test tls_test --test inbound_test --test lease_test --test stream_test
  cargo test -p jenny-server --features messaging --lib -- nats buckets handler
  cargo test -p jenny-server --features messaging,telemetry-otlp --test trace_context
  cargo test -p jenny-server --features messaging --test streams
  cargo test -p jenny-server --features security,messaging --test revocation -- nats
  cargo test -p jenny-server --features security,messaging --test scopes -- nats
  # The example's end-to-end suite, with its notes in a NATS bucket.
  JENNY__MESSAGING__NATS__URL="$JENNY_TEST_NATS_URL" JENNY__MESSAGING__NAMESPACE="example-$$" \
      cargo test -p jenny --features server,messaging --example kitchen-sink
  # With `security` too: profiles, scopes and policy links in buckets beside the notes (the security
  # tests only, as for Postgres).
  JENNY__MESSAGING__NATS__URL="$JENNY_TEST_NATS_URL" JENNY__MESSAGING__NAMESPACE="example-sec-$$" \
      cargo test -p jenny --features server,messaging,security,grpc,streams,websocket --example kitchen-sink -- \
      a_scoped_key only_declared_and_verified a_user_sets_their_profile a_scopes_members a_delegate_links \
      a_grpc_method a_writer_follows
  # The feature-flags example: its flags in a bucket of the test's own namespace, one
  # test with two replicas on it.
  JENNY__MESSAGING__NATS__URL="$JENNY_TEST_NATS_URL" \
      cargo test -p jenny --features server,messaging --example feature-flags
  # The streaming example: two replicas on the TLS NATS (its stream source needs a NATS
  # that requires authentication), a namespace and a JetStream stream per test.
  cargo test -p jenny --features server,messaging,streams,websocket,security,grpc --example streaming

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
        cargo test -p jenny --features server,graph --example kitchen-sink
    # The follows example: people in Postgres, whom they follow in a graph of its own.
    JENNY__PERSISTENCE__POSTGRES__URL="$JENNY_TEST_AGE_URL" \
        cargo test -p jenny --features server,graph --example follows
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
  cargo package --workspace --exclude jenny-bench --target-dir target/package-verify {{args}}

# Build against the declared `rust-version` (needs `rustup toolchain install 1.94`).
[doc('check the workspace on the declared rust-version (1.94)')]
msrv:
  cargo +1.94 check --workspace --all-features --all-targets --locked

# The dependency tree against the policy in deny.toml: RustSec advisories (vulnerable,
# unmaintained, yanked), licences, banned and duplicate crates, and sources (crates.io
# only, so a committed git `[patch]` fails). Fetches the advisory database. cargo-deny
# skips crates without a source, so a committed path `[patch]` would pass it:
# scripts/check-registry-sources.sh refuses any path crate outside the workspace.
[doc('check the dependency tree with cargo-deny (needs `cargo install cargo-deny --locked`) and refuse path crates outside the workspace')]
deny:
  cargo deny --all-features check
  scripts/check-registry-sources.sh

# Coverage-guided fuzzing (ADR-036): `fuzz/` is a cargo-fuzz crate outside the workspace,
# one libFuzzer target per function in ADR-036's table (`cargo +nightly fuzz list`). The
# corpus grows in fuzz/corpus-work/<target> (ignored); the committed seeds in
# fuzz/corpus/<target> are read, never written. A crash lands in fuzz/artifacts/<target>/
# and is a finding: never commit or push it (ADR-036, "Handling a finding").
[doc('fuzz one target under libFuzzer for a number of seconds (needs nightly and cargo-fuzz)')]
fuzz target seconds="60":
  #!/usr/bin/env bash
  set -euo pipefail
  cd fuzz
  mkdir -p corpus-work/{{target}} corpus/{{target}}
  dict=()
  if [ -f dict/{{target}}.dict ]; then dict=(-dict=dict/{{target}}.dict); fi
  cargo +nightly fuzz run {{target}} corpus-work/{{target}} corpus/{{target}} -- \
    -max_total_time={{seconds}} "${dict[@]}"

[doc('fuzz every target in turn, stopping at the first crash (needs nightly and cargo-fuzz)')]
fuzz-all seconds="30":
  #!/usr/bin/env bash
  set -euo pipefail
  for target in $(cd fuzz && cargo +nightly fuzz list); do
    just fuzz "$target" {{seconds}}
  done

# Tokens, signed keys and certificates are minted with keys generated for the run, so
# rerunning rewrites those seeds.
[doc('rewrite the seed corpora in fuzz/corpus from the test vectors (needs nightly)')]
fuzz-seeds:
  RUSTFLAGS='--cfg fuzzing' cargo +nightly run --manifest-path fuzz/Cargo.toml \
    --target-dir fuzz/target/seeds --example seeds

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
      cargo test -p jenny --features server,objects --example kitchen-sink
  # The file-drop example: its files under a prefix of the test's own, written
  # conditionally (`conditional_put: etag`, from its config.yaml).
  JENNY__OBJECTS__URL="$JENNY_TEST_S3_URL/file-drop-$$" \
      cargo test -p jenny --features server,objects --example file-drop

# The helpdesk example against all three of its backends at once: Postgres 18, NATS with
# JetStream and an S3 (RustFS), each disposable. The test makes its own schema, stream and
# key prefix in them, and removes them.
[doc('the helpdesk example against disposable Postgres, NATS and S3 at once (docker)')]
test-helpdesk:
  #!/usr/bin/env bash
  set -euo pipefail
  pg="jenny-test-helpdesk-pg-$$"
  nats="jenny-test-helpdesk-nats-$$"
  s3="jenny-test-helpdesk-s3-$$"
  trap 'docker stop "$pg" "$nats" "$s3" >/dev/null 2>&1 || true' EXIT
  docker run -d --rm --name "$pg" -e POSTGRES_USER=jenny -e POSTGRES_PASSWORD=jenny \
      -e POSTGRES_DB=jenny -p 127.0.0.1::5432 postgres:18 >/dev/null
  docker run -d --rm --name "$nats" -p 127.0.0.1::4222 nats:2-alpine -js >/dev/null
  docker run -d --rm --name "$s3" -p 127.0.0.1::9000 \
      -e RUSTFS_ACCESS_KEY=jenny -e RUSTFS_SECRET_KEY=jenny-secret rustfs/rustfs:1.0.6 >/dev/null
  port() { docker port "$1" "$2/tcp" | head -n1 | sed 's/.*://'; }
  for attempt in $(seq 1 61); do
    docker exec "$pg" pg_isready -h 127.0.0.1 -U jenny -q && break
    [ "$attempt" = 61 ] && { docker logs "$pg"; echo "Postgres never got ready" >&2; exit 1; }
    sleep 1
  done
  for attempt in $(seq 1 31); do
    docker logs "$nats" 2>&1 | grep -q 'Server is ready' && break
    [ "$attempt" = 31 ] && { docker logs "$nats"; echo "NATS never got ready" >&2; exit 1; }
    sleep 1
  done
  endpoint="http://127.0.0.1:$(port "$s3" 9000)"
  for attempt in $(seq 1 30); do
    curl -sf -o /dev/null --aws-sigv4 "aws:amz:us-east-1:s3" --user jenny:jenny-secret \
        -X PUT "$endpoint/jenny-test" && break
    [ "$attempt" = 30 ] && { echo "the S3 server never accepted a bucket" >&2; exit 1; }
    sleep 1
  done
  export AWS_ENDPOINT="$endpoint" AWS_ALLOW_HTTP=true AWS_REGION=us-east-1 \
      AWS_ACCESS_KEY_ID=jenny AWS_SECRET_ACCESS_KEY=jenny-secret
  JENNY__PERSISTENCE__POSTGRES__URL="postgres://jenny:jenny@127.0.0.1:$(port "$pg" 5432)/jenny" \
  JENNY__MESSAGING__NATS__URL="nats://127.0.0.1:$(port "$nats" 4222)" \
  JENNY__OBJECTS__URL="s3://jenny-test" \
      cargo test -p jenny --features server,persistence,messaging,objects,security --example helpdesk

# The identity example's end-to-end tests read `JENNY_TEST_KEYCLOAK_ISSUER` and skip
# without it (fail, under CI). This starts Keycloak, the same pinned image as the
# scaffold's compose file, with the example's own realm (examples/identity/keycloak)
# imported, on a free port. `JENNY_TEST_KEYCLOAK_IMAGE` names another registry's copy
# of the same image where quay.io cannot be reached.
[doc('the identity example against a disposable Keycloak with its realm imported (docker)')]
test-identity:
  #!/usr/bin/env bash
  set -euo pipefail
  name="jenny-test-keycloak-$$"
  image="${JENNY_TEST_KEYCLOAK_IMAGE:-quay.io/keycloak/keycloak:26.8.2}"
  docker run -d --rm --name "$name" -p 127.0.0.1::8080 \
      -e KC_BOOTSTRAP_ADMIN_USERNAME=admin -e KC_BOOTSTRAP_ADMIN_PASSWORD=admin \
      -v "$PWD/examples/identity/keycloak:/opt/keycloak/data/import:ro" \
      "$image" start-dev --import-realm >/dev/null
  trap 'docker stop "$name" >/dev/null' EXIT
  port="$(docker port "$name" 8080/tcp | head -n1 | sed 's/.*://')"
  # Tokens name the issuer as the client reached it, so the tests use this address
  # for everything: tokens, keys, userinfo and introspection.
  issuer="http://127.0.0.1:${port}/realms/identity"
  # Ready once the realm is imported and its discovery document is served.
  for attempt in $(seq 1 120); do
    curl -sf --noproxy '*' -o /dev/null "$issuer/.well-known/openid-configuration" && break
    [ "$attempt" = 120 ] && { docker logs "$name"; echo "Keycloak never served the realm" >&2; exit 1; }
    sleep 1
  done
  JENNY_TEST_KEYCLOAK_ISSUER="$issuer" \
      cargo test -p jenny --features server,security --example identity

# Load benchmarks of the kitchen sink over REST and gRPC, single-key contention per store,
# its event streams' fan-out over SSE and WebSocket, attachments on object storage and
# links in Apache AGE (benches/kitchen-sink/README.md): an on-demand report, never a CI
# gate. The harness builds the example once per feature set and runs each scenario
# against a fresh release-build process and fresh backend state; this starts only the
# backends the selected scenarios need, once, as `test-postgres`, `test-nats`,
# `test-objects` and `test-age` do, and stops them on exit.
# `just bench postgres-open --duration 5s`.
[doc('load-test the kitchen sink per store, outbox, security and protocol, single-key contention per store, its streams fan-out, attachments and links; report under target/bench (docker for Postgres, NATS, RustFS and AGE)')]
[positional-arguments]
bench *args:
  #!/usr/bin/env bash
  set -euo pipefail
  bench() { cargo run -q --release -p jenny-bench -- "$@"; }
  needs="$(bench backends "$@")"
  names=()
  trap 'if [ "${#names[@]}" -gt 0 ]; then docker stop "${names[@]}" >/dev/null 2>&1 || true; fi' EXIT
  port() { docker port "$1" "$2/tcp" | head -n1 | sed 's/.*://'; }
  if [[ " $needs " == *" postgres "* ]]; then
    pg="jenny-bench-postgres-$$"
    export JENNY_BENCH_POSTGRES_IMAGE="postgres:18"
    docker run -d --rm --name "$pg" -e POSTGRES_USER=jenny -e POSTGRES_PASSWORD=jenny \
        -e POSTGRES_DB=jenny -p 127.0.0.1::5432 "$JENNY_BENCH_POSTGRES_IMAGE" >/dev/null
    names+=("$pg")
    # Over TCP: the image's first server, during initdb, listens on the socket only.
    for attempt in $(seq 1 61); do
      docker exec "$pg" pg_isready -h 127.0.0.1 -U jenny -q && break
      [ "$attempt" = 61 ] && { docker logs "$pg"; echo "Postgres never got ready" >&2; exit 1; }
      sleep 1
    done
    export JENNY_BENCH_POSTGRES_URL="postgres://jenny:jenny@127.0.0.1:$(port "$pg" 5432)/jenny"
  fi
  if [[ " $needs " == *" nats "* ]]; then
    nats="jenny-bench-nats-$$"
    export JENNY_BENCH_NATS_IMAGE="nats:2-alpine"
    # With a token of this run's own: the streams scenarios' NATS source refuses a NATS
    # without authentication. The harness hands it to the service and its own client.
    export JENNY_BENCH_NATS_TOKEN="$(od -An -N16 -tx1 /dev/urandom | tr -d ' \n')"
    docker run -d --rm --name "$nats" -p 127.0.0.1::4222 "$JENNY_BENCH_NATS_IMAGE" -js \
        --auth "$JENNY_BENCH_NATS_TOKEN" >/dev/null
    names+=("$nats")
    for attempt in $(seq 1 31); do
      docker logs "$nats" 2>&1 | grep -q 'Server is ready' && break
      [ "$attempt" = 31 ] && { docker logs "$nats"; echo "NATS never got ready" >&2; exit 1; }
      sleep 1
    done
    export JENNY_BENCH_NATS_URL="nats://127.0.0.1:$(port "$nats" 4222)"
  fi
  if [[ " $needs " == *" s3 "* ]]; then
    s3="jenny-bench-s3-$$"
    export JENNY_BENCH_S3_IMAGE="rustfs/rustfs:1.0.6"
    docker run -d --rm --name "$s3" -p 127.0.0.1::9000 \
        -e RUSTFS_ACCESS_KEY=jenny -e RUSTFS_SECRET_KEY=jenny-secret "$JENNY_BENCH_S3_IMAGE" >/dev/null
    names+=("$s3")
    endpoint="http://127.0.0.1:$(port "$s3" 9000)"
    # The bucket, as `test-objects` makes it; each scenario writes under a prefix of its own.
    for attempt in $(seq 1 30); do
      curl -sf -o /dev/null --aws-sigv4 "aws:amz:us-east-1:s3" --user jenny:jenny-secret \
          -X PUT "$endpoint/jenny-bench" && break
      [ "$attempt" = 30 ] && { docker logs "$s3"; echo "the S3 server never accepted a bucket" >&2; exit 1; }
      sleep 1
    done
    # The harness hands the endpoint to the service; the credentials reach it inherited.
    export JENNY_BENCH_S3_URL="$endpoint" AWS_REGION=us-east-1 \
        AWS_ACCESS_KEY_ID=jenny AWS_SECRET_ACCESS_KEY=jenny-secret
  fi
  if [[ " $needs " == *" age "* ]]; then
    age="jenny-bench-age-$$"
    export JENNY_BENCH_AGE_IMAGE="apache/age:release_PG18_1.8.0"
    docker run -d --rm --name "$age" -e POSTGRES_USER=jenny -e POSTGRES_PASSWORD=jenny \
        -e POSTGRES_DB=jenny -p 127.0.0.1::5432 "$JENNY_BENCH_AGE_IMAGE" >/dev/null
    names+=("$age")
    for attempt in $(seq 1 61); do
      docker exec "$age" pg_isready -h 127.0.0.1 -U jenny -q && break
      [ "$attempt" = 61 ] && { docker logs "$age"; echo "Postgres with AGE never got ready" >&2; exit 1; }
      sleep 1
    done
    export JENNY_BENCH_AGE_URL="postgres://jenny:jenny@127.0.0.1:$(port "$age" 5432)/jenny"
  fi
  bench run "$@"

# The website in site/ (Zola; site/README.md). scripts/build-site.sh copies the logo
# and favicon from docs/media/Logo first, and is what the Pages workflow runs.
[doc('build the website into site/public (zola)')]
[positional-arguments]
site *args:
  scripts/build-site.sh build "$@"

[doc('serve the website locally, rebuilding on changes (zola)')]
[positional-arguments]
site-serve *args:
  scripts/build-site.sh serve "$@"

# Internal and external links. Where a proxy blocks outbound requests (the sandbox),
# `just site-check --skip-external-links` checks the internal ones only; the Pages
# workflow never skips them.
[doc('check the website: build it and check its internal and external links (zola)')]
[positional-arguments]
site-check *args:
  scripts/build-site.sh check "$@"
