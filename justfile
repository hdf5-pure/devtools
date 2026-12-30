set shell := ["bash", "-euo", "pipefail", "-c"]

# List available recipes.
default:
    @just --list

# Format all Rust crates.
fmt:
    cargo fmt --manifest-path h5p-lens/Cargo.toml --all

# Check Rust formatting.
fmt-check:
    cargo fmt --manifest-path h5p-lens/Cargo.toml --all -- --check

# Run Clippy on h5p-lens.
clippy:
    cargo clippy --manifest-path h5p-lens/Cargo.toml --locked --all-targets -- -D warnings

# Run tests for h5p-lens.
test:
    cargo test --manifest-path h5p-lens/Cargo.toml --locked

# Audit GitHub Actions workflows with zizmor.
zizmor:
    zizmor .github

# Run formatting, Clippy, and tests.
check: fmt-check clippy test

# Build the release h5p-lens binary and check static libhdf5 linkage.
build-h5p-lens:
    cargo build --manifest-path h5p-lens/Cargo.toml --locked --release
    ldd h5p-lens/target/release/h5p-lens
    ! ldd h5p-lens/target/release/h5p-lens | grep -qi libhdf5

# Tag and push a h5p-lens release (for example: `just release-h5p-lens 0.1.0`).
release-h5p-lens VERSION: check
    #!/usr/bin/env bash
    set -euo pipefail
    version="{{ VERSION }}"
    version="${version#v}"
    version="${version#h5p-lens-v}"
    tag="h5p-lens-v${version}"

    if [[ -n "$(git status --porcelain)" ]]; then
        echo "error: working tree is not clean" >&2
        exit 1
    fi
    branch="$(git branch --show-current)"
    if [[ "$branch" != "master" ]]; then
        echo "error: release tags must be created from master (currently on $branch)" >&2
        exit 1
    fi
    crate_version="$(awk -F'"' '/^version = / { print $2; exit }' h5p-lens/Cargo.toml)"
    if [[ "$crate_version" != "$version" ]]; then
        echo "error: h5p-lens/Cargo.toml has version ${crate_version}, expected ${version}" >&2
        exit 1
    fi
    if git rev-parse -q --verify "refs/tags/${tag}" >/dev/null; then
        echo "error: tag ${tag} already exists" >&2
        exit 1
    fi

    git tag "$tag"
    git push origin master
    git push origin "$tag"
