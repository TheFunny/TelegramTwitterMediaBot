set shell := ["bash", "-euo", "pipefail", "-c"]

# List available recipes
default:
    @just --list

# Run the full offline CI check suite locally (fmt, clippy, tests, env parity)
check: fmt-check clippy test env-parity

# Format workspace code
fmt:
    cargo fmt --all

# Verify code formatting (CI gate)
fmt-check:
    cargo fmt --check

# Run Clippy denying all warnings across all targets (CI gate)
clippy:
    cargo clippy --workspace --all-targets --locked -- -D warnings

# Run offline workspace tests (uses cargo-nextest when installed)
test:
    if command -v cargo-nextest >/dev/null 2>&1; then \
        cargo nextest run --workspace --locked && cargo test --doc --workspace --locked; \
    else \
        cargo test --workspace --locked; \
    fi

# Run live-network tests (respects PIXIV_REFRESH_TOKEN / TWITTER_AUTH_TOKEN / BILIBILI_COOKIE)
test-live:
    cargo test -p x-media --locked -- --ignored live --show-output
    cargo test -p xmedia-bot --locked -- --ignored live --show-output

# Run heavy offline tests (e.g. >10 MiB PNG transcoding)
test-heavy:
    cargo test --workspace --locked -- --ignored heavy

# Print workspace coverage summary (requires cargo-llvm-cov + llvm-tools-preview)
coverage:
    if command -v cargo-nextest >/dev/null 2>&1; then \
        cargo llvm-cov nextest --workspace --locked --summary-only; \
    else \
        cargo llvm-cov --workspace --locked --summary-only; \
    fi

# Run cargo-deny policy check (advisories, licenses, rustls-only bans, sources)
deny:
    cargo deny --locked check

# Validate docker-compose.yml syntax and .env.example parity
env-parity:
    python3 -c 'import re, sys; lines = [l for l in open("docker-compose.yml") if not l.lstrip().startswith("#")]; vars = sorted(set(re.findall(r"\$\{([A-Z0-9_]+)", "\n".join(lines)))); env = open(".env.example").read(); missing = [v for v in vars if not re.search(rf"^#?\s*{re.escape(v)}=", env, re.M)]; sys.exit(f"missing in .env.example: {missing}") if missing else print(f"OK: {len(vars)} compose env vars documented")'

# Run local infra checks (compose syntax, shellcheck, hadolint, actionlint if installed)
infra: env-parity
    docker compose config --quiet
    if command -v shellcheck >/dev/null 2>&1; then shellcheck docker-entrypoint.sh; fi
    if command -v hadolint >/dev/null 2>&1; then hadolint --failure-threshold warning Dockerfile; fi
    if command -v actionlint >/dev/null 2>&1; then actionlint; fi

# Build the optimized release binary
build-release:
    cargo build --release --locked -p xmedia-bot

# Build the local Docker image with current short GIT_SHA embedded
docker-build tag="tgxmb":
    docker build --build-arg GIT_SHA="$(git rev-parse --short HEAD)" -t {{ tag }} .

# Run the bot locally (reads .env)
run:
    cargo run -p xmedia-bot

# Test fetching a URL through the x-media library example
fetch url:
    cargo run -p x-media --example fetch -- "{{ url }}"
