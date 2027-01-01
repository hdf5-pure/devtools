# hdf5-pure devtools

Tools, prebuilt artifacts, CI images, and composite actions for
[`hdf5-pure`](https://github.com/hdf5-pure/hdf5-pure) development and CI.

## Components

| Directory | Tag pattern | Output |
| --- | --- | --- |
| [`h5p-dev/`](h5p-dev/) | `h5p-dev-v*` | `h5p-dev` pure-Rust CLI (`hdf5`, `prose`, `mutants`, `semver`, `release`) bundled with pinned `vale` and `cargo-mutants` for Linux (x86_64, arm64), macOS (Intel, Apple silicon), and Windows |
| [`h5p-lens/`](h5p-lens/) | `h5p-lens-v*` | `h5p-lens` Linux `x86_64` binary with statically linked `libhdf5` |
| [`libhdf5/`](libhdf5/) | `libhdf5-*` | Relocatable `libhdf5` tarballs for Linux (x86_64, arm64), macOS (Intel, Apple silicon), and Windows |
| [`docker/`](docker/) | `ci-images-*` | GHCR CI images (`cross-i686`, `cross-s390x`, `matio`, `miri`) |
| [`actions/`](actions/) | — | Reusable GitHub Actions (`install-tools`, `setup-mold`, `upload-codecov`) |

## Development and releases

Run `just` to list development and release recipes:

```bash
just check
just build-h5p-dev
just build-h5p-lens
just release-h5p-dev 0.1.0
just release-h5p-lens 0.1.0
just release-libhdf5 2.3.1
just release-images 2026-12-30
```

## Repository configuration read by `h5p-dev`

`h5p-dev` reads its data files from the `.config/` directory of the hdf5-pure checkout:
`hdf5-releases.toml`, `api-profiles.toml`, and `mutants-suites.toml`, which defines the
packages, features, files, and test arguments of `h5p-dev mutants diff` and
`h5p-dev mutants suite <name>`. The settings of cargo-mutants itself stay in
`.cargo/mutants.toml`.
