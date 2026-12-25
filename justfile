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

# Validate docker-compose.yml, config.rs, and .env.example env var parity
env-parity:
    python3 -c 'import re, sys; compose = set(re.findall(r"\$\{([A-Z0-9_]+)", "\n".join(l for l in open("docker-compose.yml") if not l.lstrip().startswith("#")))); cfg_src = open("crates/xmedia-bot/src/config.rs").read().split("#[cfg(test)]", 1)[0]; cfg = set(re.findall(r"\"([A-Z][A-Z0-9_]{2,})\"", "\n".join(l for l in cfg_src.splitlines() if not l.lstrip().startswith("//")))); env = set(re.findall(r"^#?\s*([A-Z][A-Z0-9_]+)=", open(".env.example").read(), re.M)); opt = {"WEBHOOK_CERT"}; miss_env = sorted((compose | cfg) - env); miss_cmp = sorted((cfg - opt) - compose); errs = (["extracted 0 vars from config.rs"] if not cfg else []) + ([f"missing in .env.example: {miss_env}"] if miss_env else []) + ([f"config.rs vars missing in docker-compose.yml: {miss_cmp}"] if miss_cmp else []); sys.exit("; ".join(errs)) if errs else print(f"OK: {len(compose)} compose and {len(cfg)} config.rs env vars verified")'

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
