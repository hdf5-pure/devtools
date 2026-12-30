# hdf5-pure devtools

Tools and prebuilt artifacts for [`hdf5-pure`](https://github.com/hdf5-pure/hdf5-pure)
development and CI.

## Components

| Directory | Tag pattern | Output |
| --- | --- | --- |
| [`h5p-lens/`](h5p-lens/) | `h5p-lens-v*` | `h5p-lens` Linux `x86_64` binary with statically linked `libhdf5` |

## Development and releases

Run `just` to list development and release recipes:

```bash
just check
just build-h5p-lens
just release-h5p-lens 0.1.0
```
