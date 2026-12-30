#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

command=${1:?usage: docker/build.sh build|publish FAMILY TAG}
family=${2:?missing image family (i686|s390x|matio|miri)}
tag=${3:?missing image tag}

case "$command" in
    build|publish) ;;
    *) echo "Unknown command: $command" >&2; exit 1 ;;
esac

registry="${IMAGE_REGISTRY:-ghcr.io/hdf5-pure}"
revision="$(git rev-parse HEAD)"

catalog() {
    awk -v table="[$1]" -v key="$2" '
        /^\[/ { selected = ($0 == table) }
        selected && $1 == key && $2 == "=" { sub(/^[^=]*= /, ""); gsub(/"/, ""); print }
    ' docker/images.toml
}

publish_if_requested() {
    local image=$1
    local detail=$2
    local size
    size=$(docker image inspect --format '{{.Size}}' "$image")
    printf 'Image: %s\nSize: %s bytes\n%s\n' "$image" "$size" "$detail"
    if [[ "$command" == publish ]]; then
        local attempt
        for attempt in 1 2 3; do
            if docker push "$image"; then
                break
            fi
            if [[ "$attempt" -eq 3 ]]; then
                return 1
            fi
            echo "docker push failed (attempt $attempt/3); retrying in 5s..." >&2
            sleep 5
        done
        local digest
        digest=$(docker image inspect --format '{{index .RepoDigests 0}}' "$image" 2>/dev/null || printf '%s' "$image")
        printf 'Published: %s\nDigest: %s\n%s\n' "$image" "$digest" "$detail"
        if [[ -n "${GITHUB_STEP_SUMMARY:-}" ]]; then
            printf -- '- %s (%s) — %s\n' "$image" "$digest" "$detail" >> "$GITHUB_STEP_SUMMARY"
        fi
    fi
}

context=$(mktemp -d)
trap 'rm -rf "$context"' EXIT

case "$family" in
    i686|s390x)
        image="${registry}/cross-${family}:${tag}"
        target=$(catalog "images.$family" target)
        parent=$(catalog "images.$family.build" parent)
        platform=$(catalog "images.$family.build" platform)
        version=$(catalog cmake version)
        url=$(catalog cmake url)
        sha256=$(catalog cmake sha256)
        test "$target" = "$family-unknown-linux-gnu"
        test -n "$parent"
        test "$platform" = linux/amd64
        read -ra inputs <<< "$(catalog "images.$family.build" inputs | tr -d '[],')"
        test "${#inputs[@]}" -gt 0
        cp --parents "${inputs[@]}" "$context"
        docker pull --platform "$platform" "$parent"
        docker image inspect --format '{{json .Config}}' "$parent" | jq --raw-output '
            (.Env[] | capture("^(?<key>[^=]+)=(?<value>.*)$") |
                "ENV \(.key)=\(.value | tojson)"),
            (.Labels | to_entries[] | "LABEL \(.key | tojson)=\(.value | tojson)"),
            "CMD \(.Cmd | tojson)"
        ' > "$context/parent-config"
        sed "/^FROM scratch$/r $context/parent-config" docker/cross/Dockerfile \
            > "$context/docker/cross/Dockerfile"
        docker build --platform "$platform" --file "$context/docker/cross/Dockerfile" \
            --build-arg "BASE_IMAGE=$parent" \
            --build-arg "CMAKE_VERSION=$version" \
            --build-arg "CMAKE_URL=$url" \
            --build-arg "CMAKE_SHA256=$sha256" \
            --build-arg "SOURCE_REVISION=$revision" \
            --tag "$image" "$context"
        publish_if_requested "$image" "CMake $version"
        ;;
    matio)
        # shellcheck source=/dev/null
        source docker/matio.env
        : "${MATIO_PARENT:?missing MATIO_PARENT}" "${RUST_VERSION:?missing RUST_VERSION}"
        image="${registry}/matio:${tag}"
        cp --parents docker/matio.env docker/matio/* docker/install-mold.sh "$context"
        docker build --platform linux/amd64 --file "$context/docker/matio/Dockerfile" \
            --build-arg "BASE_IMAGE=$MATIO_PARENT" \
            --build-arg "RUST_VERSION=$RUST_VERSION" \
            --build-arg "SOURCE_REVISION=$revision" \
            --tag "$image" "$context"
        publish_if_requested "$image" "Rust $RUST_VERSION"
        ;;
    miri)
        # shellcheck source=/dev/null
        source docker/miri.env
        : "${MIRI_PARENT:?missing MIRI_PARENT}" "${MIRI_TOOLCHAIN:?missing MIRI_TOOLCHAIN}"
        image="${registry}/miri:${tag}"
        cp --parents docker/miri.env docker/miri/* "$context"
        docker build --platform linux/amd64 --file "$context/docker/miri/Dockerfile" \
            --build-arg "BASE_IMAGE=$MIRI_PARENT" \
            --build-arg "SOURCE_REVISION=$revision" \
            --tag "$image" "$context"
        publish_if_requested "$image" "Miri $MIRI_TOOLCHAIN"
        ;;
    *)
        echo "Unknown image family: $family" >&2
        exit 1
        ;;
esac
