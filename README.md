# hdf5-pure devtools

Internal CI acceleration tools, prebuilt artifacts, and container images for
[`hdf5-pure`](https://github.com/hdf5-pure/hdf5-pure). Distributed via GitHub
Releases and GHCR rather than crates.io.

## Components

| Directory | Tag Pattern | Output |
| --- | --- | --- |
| [`h5p-lens/`](h5p-lens/) | `h5p-lens-v*` | Prebuilt `h5p-lens` binary (statically linked `libhdf5`) for bounded `HDFGroup/h5lens` corpus sweeps and differential checks |

## Releasing

Tag a release with the component prefix and push:

```bash
git tag h5p-lens-v0.1.0
git push origin h5p-lens-v0.1.0
```
