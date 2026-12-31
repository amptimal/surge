# Support And Compatibility

This page summarizes the supported build and release surface for this
repository.

## Public Surfaces

- Rust workspace crates
- `surge-solve` CLI
- `surge` Python package built from `src/surge-py`

## Supported Versions

### Rust

- MSRV: Rust 1.88+

### Python

- Supported versions: 3.12 through 3.14

The Python package metadata and wheel workflows are expected to match that
range exactly.

## Build Requirements

### Required For All Source Builds

- C/C++ compiler (`gcc`, `clang`, or MSVC)

### Default LP backend

Surge builds [Xepa 0.1.0](https://github.com/amptimal/xepa/tree/v0.1.0) into
`surge-opf` by default. The native backend needs no separate solver installation.
Set `XEPA_LIBRARY` to an absolute shared-library path only to override it.

### Optional HiGHS backend

Surge loads HiGHS at runtime via `libloading`, as it does for Ipopt, Gurobi,
COPT and CPLEX.

For benchmark and release parity, build HiGHS from source and point
`HIGHS_LIB_DIR` at that shared-library directory. The local development layout
uses a sibling checkout such as `../HiGHS/build/lib`.

If HiGHS is installed to a custom location, set `HIGHS_LIB_DIR` to the
directory containing `libhighs.{so,dylib}`.

> **Note:** `pip install highspy` does **not** provide `libhighs`. The pip
> package statically links HiGHS into a Python extension module and does not
> install a standalone shared library.

### Required For AC Workflows

- SuiteSparse / KLU development libraries

### Default AC-OPF backend

Surge includes a built-in pure-Rust interior-point solver (**Surge-IPM**) that
runs by default for supported AC-OPF formulations with no external NLP library
required. When a problem uses features outside Surge-IPM or requires an
external backend, Surge falls back to runtime-loaded NLP solvers (`COPT → Ipopt
→ Gurobi`).

### Optional Ipopt backend

- Ipopt runtime library (`libipopt.so` on Linux, `libipopt.dylib` on macOS)

> **Note:** `pip install cyipopt` does **not** bundle `libipopt`. It is a
> source-only package that wraps an existing system install. Install Ipopt via
> your system package manager (`brew install ipopt` /
> `apt install coinor-libipopt-dev`).

### Optional Runtime Solvers

- Gurobi
- COPT
- CPLEX

Commercial solvers and HiGHS are discovered at runtime via `libloading`.

## Source Build Support

Supported source-build paths:

- Rust builds from the workspace root with Cargo
- Python builds through `maturin develop --release` from `src/surge-py/`

See [contributing/setup.md](contributing/setup.md) for platform-specific setup
commands.

## Platform Notes

### Tested Build Platforms

| Platform | Architecture | Toolchain | Notes |
|---|---|---|---|
| Ubuntu / Debian | x86_64, aarch64 | gcc, system packages | CI default |
| macOS | aarch64 (Apple Silicon) | Xcode CLT + Homebrew | `IPOPT_LIB_DIR=/opt/homebrew/lib` for runtime Ipopt |
| macOS | x86_64 (Intel) | Xcode CLT + Homebrew | `IPOPT_LIB_DIR=/usr/local/lib` for runtime Ipopt |
| Windows | x86_64 | MSVC + vcpkg | KLU via vcpkg; no Ipopt |

### Public Wheel Targets

- Linux x86_64
- Linux aarch64
- macOS aarch64
- Windows x86_64

These define the generic PyPI wheel matrix. Additional targeted
`x86-64-v4` wheels, when built, are GitHub Release artifacts only.

## Packaging Notes

- The Rust crates intended for crates.io publication are:
  `surge-network`, `surge-solution`, `surge-sparse`, `surge-io`,
  `surge-topology`, `surge-dc`, `surge-ac`, `surge-hvdc`,
  `surge-contingency`, `surge-transfer`, `surge-opf`,
  `surge-dispatch`, `surge-market`, and `surge-bindings`.
- The interface/packaging crate `surge-py` is a workspace member but is not
  published to crates.io.
- Generic Python wheels are published to PyPI as part of the coordinated
  release process.
- Targeted `x86-64-v4` wheels, when built, are GitHub Release artifacts only.
- Native text case files use `surge-json` at schema version `0.1.0`.
- Native binary case files use `surge-bin` at schema version `0.1.0`.
