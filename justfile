set shell := ["bash", "-euo", "pipefail", "-c"]

# List available recipes.
default:
    @just --list

# Format all Rust crates.
fmt:
    cargo fmt --manifest-path h5p-dev/Cargo.toml --all
    cargo fmt --manifest-path h5p-lens/Cargo.toml --all

# Check Rust formatting.
fmt-check:
    cargo fmt --manifest-path h5p-dev/Cargo.toml --all -- --check
    cargo fmt --manifest-path h5p-lens/Cargo.toml --all -- --check

# Run Clippy on Rust crates.
clippy:
    cargo clippy --manifest-path h5p-dev/Cargo.toml --locked --all-targets -- -D warnings
    cargo clippy --manifest-path h5p-lens/Cargo.toml --locked --all-targets -- -D warnings

# Run tests for Rust crates.
test:
    cargo test --manifest-path h5p-dev/Cargo.toml --locked
    cargo test --manifest-path h5p-lens/Cargo.toml --locked

# Check libhdf5 build script and releases.toml.
check-libhdf5:
    python3 -m py_compile libhdf5/build_hdf5.py
    python3 libhdf5/build_hdf5.py --help >/dev/null
    python3 libhdf5/build_hdf5.py --list >/dev/null
    python3 libhdf5/build_hdf5.py --resolve all --json >/dev/null
    python3 libhdf5/build_hdf5.py --dry-run 2.3.1 >/dev/null

# Check shell scripts under docker/ and actions/.
check-scripts:
    #!/usr/bin/env bash
    set -euo pipefail
    mapfile -t scripts < <(find docker actions -name '*.sh' | sort)
    bash -n "${scripts[@]}"
    if command -v shellcheck >/dev/null 2>&1; then
        shellcheck "${scripts[@]}"
    fi
    diff -u docker/install-mold.sh actions/setup-mold/install-mold.sh

# Audit GitHub Actions workflows and composite actions with zizmor.
zizmor:
    zizmor .github actions

# Run all local checks.
check: fmt-check clippy test check-libhdf5 check-scripts zizmor

# Build the release h5p-dev binary and check it has no external SSL or HDF5 linkage.
build-h5p-dev:
    cargo build --manifest-path h5p-dev/Cargo.toml --locked --release
    ldd h5p-dev/target/release/h5p-dev
    ! ldd h5p-dev/target/release/h5p-dev | grep -Eqi 'libssl|libcrypto|libhdf5'

# Build the release h5p-lens binary and check static libhdf5 linkage.
build-h5p-lens:
    cargo build --manifest-path h5p-lens/Cargo.toml --locked --release
    ldd h5p-lens/target/release/h5p-lens
    ! ldd h5p-lens/target/release/h5p-lens | grep -qi libhdf5

# Tag and push a h5p-dev release (for example: `just release-h5p-dev 0.1.0`).
release-h5p-dev VERSION: check
    #!/usr/bin/env bash
    set -euo pipefail
    version="{{ VERSION }}"
    version="${version#v}"
    version="${version#h5p-dev-v}"
    tag="h5p-dev-v${version}"

    if [[ -n "$(git status --porcelain)" ]]; then
        echo "error: working tree is not clean" >&2
        exit 1
    fi
    branch="$(git branch --show-current)"
    if [[ "$branch" != "master" ]]; then
        echo "error: release tags must be created from master (currently on $branch)" >&2
        exit 1
    fi
    crate_version="$(awk -F'"' '/^version = / { print $2; exit }' h5p-dev/Cargo.toml)"
    if [[ "$crate_version" != "$version" ]]; then
        echo "error: h5p-dev/Cargo.toml has version ${crate_version}, expected ${version}" >&2
        exit 1
    fi
    if git rev-parse -q --verify "refs/tags/${tag}" >/dev/null; then
        echo "error: tag ${tag} already exists" >&2
        exit 1
    fi

    git tag "$tag"
    git push origin master
    git push origin "$tag"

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

# Tag and push a libhdf5 release (for example: `just release-libhdf5 2.3.1` or `just release-libhdf5 all-2026-12-30`).
release-libhdf5 SPEC: check
    #!/usr/bin/env bash
    set -euo pipefail
    spec="{{ SPEC }}"
    spec="${spec#libhdf5-}"
    tag="libhdf5-${spec}"

    if [[ -n "$(git status --porcelain)" ]]; then
        echo "error: working tree is not clean" >&2
        exit 1
    fi
    branch="$(git branch --show-current)"
    if [[ "$branch" != "master" ]]; then
        echo "error: release tags must be created from master (currently on $branch)" >&2
        exit 1
    fi
    python3 libhdf5/build_hdf5.py --resolve "$spec" >/dev/null
    if git rev-parse -q --verify "refs/tags/${tag}" >/dev/null; then
        echo "error: tag ${tag} already exists" >&2
        exit 1
    fi

    git tag "$tag"
    git push origin master
    git push origin "$tag"

# Tag and push a CI images release (for example: `just release-images 2026-12-30`).
release-images TAG: check
    #!/usr/bin/env bash
    set -euo pipefail
    image_tag="{{ TAG }}"
    image_tag="${image_tag#ci-images-}"
    tag="ci-images-${image_tag}"

    if [[ -n "$(git status --porcelain)" ]]; then
        echo "error: working tree is not clean" >&2
        exit 1
    fi
    branch="$(git branch --show-current)"
    if [[ "$branch" != "master" ]]; then
        echo "error: release tags must be created from master (currently on $branch)" >&2
        exit 1
    fi
    if git rev-parse -q --verify "refs/tags/${tag}" >/dev/null; then
        echo "error: tag ${tag} already exists" >&2
        exit 1
    fi

    git tag "$tag"
    git push origin master
    git push origin "$tag"
