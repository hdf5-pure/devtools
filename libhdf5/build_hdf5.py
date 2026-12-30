#!/usr/bin/env python3
"""Build a relocatable release of the HDF5 C library and its tools.

Usage:
    python3 libhdf5/build_hdf5.py --list [--json]
    python3 libhdf5/build_hdf5.py --resolve <version|series|all> [--json]
    python3 libhdf5/build_hdf5.py <version|series> [--prefix DIR] [--tarball FILE] [--dry-run]

Produces an install prefix with `include/`, `lib/`, and `bin/` configured with
relocatable runtime library paths:
  - Linux: `$ORIGIN` / `$ORIGIN/../lib`
  - macOS: `@loader_path` / `@loader_path/../lib` with `@rpath` install names
  - Windows: bundles vcpkg zlib DLL, import library, and headers into the prefix
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import re
import shutil
import subprocess
import sys
import tarfile
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
RELEASES_FILE = HERE / "releases.toml"
ARCHIVE_URL = "https://github.com/HDFGroup/hdf5/archive/refs/tags/{tag}.tar.gz"

# GCC 14 and recent clang make these errors; older HDF5 releases trip all three.
RELAXED_C_FLAGS = (
    "-Wno-error=incompatible-pointer-types "
    "-Wno-error=implicit-function-declaration "
    "-Wno-error=int-conversion"
)

SYSTEM = platform.system()
WINDOWS = SYSTEM == "Windows"

MACHO_MAGICS = {
    b"\xfe\xed\xfa\xce",
    b"\xce\xfa\xed\xfe",
    b"\xfe\xed\xfa\xcf",
    b"\xcf\xfa\xed\xfe",
    b"\xca\xfe\xba\xbe",
    b"\xbe\xba\xfe\xca",
}


SERIES_HEADER_RE = re.compile(r'^\[series\."([^"]+)"\]$')
KV_RE = re.compile(r'^([A-Za-z0-9_-]+)\s*=\s*"([^"]*)"$')


def load_series() -> dict[str, dict[str, str]]:
    series: dict[str, dict[str, str]] = {}
    current: dict[str, str] | None = None
    for lineno, raw in enumerate(RELEASES_FILE.read_text(encoding="utf-8").splitlines(), start=1):
        line = raw.split("#", 1)[0].strip()
        if not line:
            continue
        header = SERIES_HEADER_RE.match(line)
        if header:
            current = {}
            series[header.group(1)] = current
            continue
        kv = KV_RE.match(line)
        if kv and current is not None:
            current[kv.group(1)] = kv.group(2)
            continue
        sys.exit(f"unsupported line {lineno} in {RELEASES_FILE}: {raw!r}")
    return series


def lookup_release(name: str) -> dict[str, str]:
    for key, entry in load_series().items():
        if name in (key, entry["version"]):
            return entry
    sys.exit(f"no HDF5 release {name!r} in {RELEASES_FILE}")


def resolve_spec(spec: str) -> list[str]:
    if spec == "all" or spec.startswith("all-"):
        return [entry["version"] for entry in load_series().values()]
    return [lookup_release(spec)["version"]]


def find_tool(prefix: Path, name: str) -> Path | None:
    for candidate in (prefix / "bin" / name, prefix / "bin" / f"{name}.exe"):
        if candidate.is_file():
            return candidate
    return None


def vcpkg_installed() -> Path:
    vcpkg = os.environ.get("VCPKG_INSTALLATION_ROOT")
    if not vcpkg:
        sys.exit("set VCPKG_INSTALLATION_ROOT to a vcpkg checkout with zlib installed")
    return Path(vcpkg) / "installed" / "x64-windows"


def vcpkg_zlib_import_library(installed: Path) -> Path:
    for name in ("libz.lib", "z.lib", "zlib.lib"):
        candidate = installed / "lib" / name
        if candidate.is_file():
            return candidate
    found = sorted(p.name for p in (installed / "lib").glob("*.lib"))
    sys.exit(f"no zlib import library under {installed / 'lib'}: {found}")


def cmake_configure_args(source: Path, build_dir: Path, prefix: Path) -> list[str]:
    # Both spellings of the zlib option; HDF5 2.0 renamed it. Static libraries
    # stay on because 1.10 and 1.12 name tools `h5dump-shared` without them.
    args = [
        "cmake",
        "-S",
        str(source),
        "-B",
        str(build_dir),
        f"-DCMAKE_INSTALL_PREFIX={prefix}",
        "-DCMAKE_BUILD_TYPE=Release",
        "-DCMAKE_POLICY_VERSION_MINIMUM=3.5",
        "-DCMAKE_INSTALL_RPATH_USE_LINK_PATH=OFF",
        "-DBUILD_SHARED_LIBS=ON",
        "-DBUILD_TESTING=OFF",
        "-DHDF5_BUILD_TOOLS=ON",
        "-DHDF5_BUILD_EXAMPLES=OFF",
        "-DHDF5_BUILD_HL_LIB=OFF",
        "-DHDF5_BUILD_UTILS=OFF",
        "-DHDF5_ENABLE_Z_LIB_SUPPORT=ON",
        "-DHDF5_ENABLE_ZLIB_SUPPORT=ON",
        "-DHDF5_ENABLE_SZIP_SUPPORT=OFF",
    ]
    if WINDOWS:
        installed = vcpkg_installed()
        args += [
            f"-DZLIB_INCLUDE_DIR={installed / 'include'}",
            f"-DZLIB_LIBRARY={vcpkg_zlib_import_library(installed)}",
        ]
    elif SYSTEM == "Darwin":
        c_flags = f"{os.environ.get('CFLAGS', '')} {RELAXED_C_FLAGS}".strip()
        args += [
            "-DCMAKE_MACOSX_RPATH=ON",
            "-DCMAKE_INSTALL_NAME_DIR=@rpath",
            "-DCMAKE_INSTALL_RPATH=@loader_path;@loader_path/../lib",
            f"-DCMAKE_C_FLAGS={c_flags}",
        ]
    else:
        c_flags = f"{os.environ.get('CFLAGS', '')} {RELAXED_C_FLAGS}".strip()
        args += [
            "-DCMAKE_INSTALL_RPATH=$ORIGIN;$ORIGIN/../lib",
            "-DCMAKE_IGNORE_PREFIX_PATH=/home/linuxbrew/.linuxbrew",
            f"-DCMAKE_C_FLAGS={c_flags}",
        ]
    return args


def download(tag: str, sha256: str, work: Path) -> Path:
    archive = work / "src" / f"{tag}.tar.gz"
    if not archive.is_file():
        archive.parent.mkdir(parents=True, exist_ok=True)
        print(f"==> downloading {tag}")
        urllib.request.urlretrieve(ARCHIVE_URL.format(tag=tag), archive)
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    if digest != sha256:
        archive.unlink()
        sys.exit(f"{archive.name}: sha256 {digest}, expected {sha256}")
    return archive


def extract(archive: Path, work: Path) -> Path:
    with tarfile.open(archive) as tar:
        top = tar.getnames()[0].split("/")[0]
        source = work / "src" / top
        if not source.is_dir():
            print(f"==> extracting {archive.name}")
            tar.extractall(work / "src", filter="data")
    return source


def run_logged(step: str, command: list[str], cwd: Path, work: Path) -> None:
    log = work / f"{step}.log"
    print(f"==> {step} (log: {log})")
    with log.open("w", encoding="utf-8") as handle:
        result = subprocess.run(command, cwd=cwd, stdout=handle, stderr=subprocess.STDOUT)
    if result.returncode != 0:
        text = log.read_text(encoding="utf-8", errors="replace")
        errors = [
            line
            for line in text.splitlines()
            if "error" in line.lower() and "warning" not in line.lower()
        ]
        sys.exit(
            f"{step} failed, see {log}:\n"
            + "\n".join(errors[:40])
            + "\n...\n"
            + text[-1500:]
        )


def is_elf(path: Path) -> bool:
    if path.is_symlink() or not path.is_file():
        return False
    with path.open("rb") as handle:
        return handle.read(4) == b"\x7fELF"


def is_macho(path: Path) -> bool:
    if path.is_symlink() or not path.is_file():
        return False
    with path.open("rb") as handle:
        return handle.read(4) in MACHO_MAGICS


def make_relocatable_linux(prefix: Path) -> None:
    patchelf = shutil.which("patchelf")
    if not patchelf:
        return
    print("==> ensuring relocatable ELF rpaths")
    for directory, rpath in ((prefix / "lib", "$ORIGIN"), (prefix / "bin", "$ORIGIN/../lib")):
        if not directory.is_dir():
            continue
        for path in sorted(directory.iterdir()):
            if is_elf(path):
                subprocess.run([patchelf, "--set-rpath", rpath, str(path)], check=True)


def macho_rpaths(path: Path) -> list[str]:
    output = subprocess.check_output(["otool", "-l", str(path)], text=True)
    rpaths: list[str] = []
    lines = output.splitlines()
    for index, line in enumerate(lines):
        if "cmd LC_RPATH" in line:
            for follow in lines[index + 1 : index + 5]:
                stripped = follow.strip()
                if stripped.startswith("path "):
                    rpaths.append(stripped.split(" ", 2)[1])
                    break
    return rpaths


def macho_deps(path: Path) -> list[str]:
    output = subprocess.check_output(["otool", "-L", str(path)], text=True)
    deps: list[str] = []
    for line in output.splitlines()[1:]:
        dep = line.strip().split(" ", 1)[0]
        if dep:
            deps.append(dep)
    return deps


def make_relocatable_macos(prefix: Path) -> None:
    print("==> ensuring relocatable Mach-O install names and rpaths")
    prefixes = {str(prefix), str(prefix.resolve())}

    def rewrite(path: Path, is_lib: bool, wanted_rpath: str) -> None:
        args: list[str] = []
        if is_lib:
            args += ["-id", f"@rpath/{path.name}"]
        for dep in macho_deps(path):
            if any(dep.startswith(p + "/") for p in prefixes):
                args += ["-change", dep, f"@rpath/{Path(dep).name}"]
        existing_rpaths = macho_rpaths(path)
        for existing in existing_rpaths:
            if any(existing.startswith(p) for p in prefixes):
                args += ["-delete_rpath", existing]
        if wanted_rpath not in existing_rpaths:
            args += ["-add_rpath", wanted_rpath]
        if args:
            subprocess.run(["install_name_tool", *args, str(path)], check=True)
            subprocess.run(["codesign", "--force", "--sign", "-", str(path)], check=True)

    lib_dir = prefix / "lib"
    if lib_dir.is_dir():
        for path in sorted(lib_dir.iterdir()):
            if path.suffix == ".dylib" and is_macho(path):
                rewrite(path, is_lib=True, wanted_rpath="@loader_path")

    bin_dir = prefix / "bin"
    if bin_dir.is_dir():
        for path in sorted(bin_dir.iterdir()):
            if is_macho(path):
                rewrite(path, is_lib=False, wanted_rpath="@loader_path/../lib")


def bundle_windows_zlib(prefix: Path) -> None:
    print("==> bundling vcpkg zlib into install prefix")
    installed = vcpkg_installed()
    bin_dir = installed / "bin"
    dlls = sorted(
        {
            path
            for pattern in ("libz*.dll", "zlib*.dll", "z.dll", "z[0-9]*.dll")
            for path in bin_dir.glob(pattern)
        }
    )
    if not dlls:
        found = sorted(p.name for p in bin_dir.glob("*.dll"))
        sys.exit(f"no zlib DLL found under {bin_dir}: {found}")
    for dll in dlls:
        shutil.copy2(dll, prefix / "bin" / dll.name)

    import_lib = vcpkg_zlib_import_library(installed)
    shutil.copy2(import_lib, prefix / "lib" / import_lib.name)

    for header in ("zlib.h", "zconf.h"):
        src = installed / "include" / header
        if not src.is_file():
            sys.exit(f"missing zlib header {src}")
        shutil.copy2(src, prefix / "include" / header)


def installed_version(prefix: Path) -> str:
    header = prefix / "include" / "H5pubconf.h"
    for line in header.read_text(encoding="utf-8").splitlines():
        if line.startswith("#define H5_VERSION "):
            return line.split('"')[1]
    sys.exit(f"no H5_VERSION in {header}")


def verify_install(prefix: Path, expected_version: str) -> None:
    actual = installed_version(prefix)
    if actual != expected_version:
        sys.exit(f"installed version {actual!r} != expected {expected_version!r}")
    h5dump = find_tool(prefix, "h5dump")
    if not h5dump:
        sys.exit(f"the install under {prefix} has no h5dump")
    env = os.environ.copy()
    for var in ("LD_LIBRARY_PATH", "DYLD_LIBRARY_PATH", "DYLD_FALLBACK_LIBRARY_PATH"):
        env.pop(var, None)
    result = subprocess.run(
        [str(h5dump), "--version"],
        env=env,
        capture_output=True,
        text=True,
        check=True,
    )
    print(f"==> verified {result.stdout.strip()}")


def package_tarball(prefix: Path, tarball: Path) -> Path:
    tarball.parent.mkdir(parents=True, exist_ok=True)
    print(f"==> packaging {tarball}")
    with tarfile.open(tarball, "w:gz") as tar:
        for child in sorted(prefix.iterdir()):
            tar.add(child, arcname=child.name)
    digest = hashlib.sha256(tarball.read_bytes()).hexdigest()
    checksum_path = tarball.with_name(f"{tarball.name}.sha256")
    checksum_path.write_text(f"{digest}  {tarball.name}\n", encoding="utf-8")
    print(f"==> wrote {checksum_path} ({digest})")
    return checksum_path


def build(entry: dict[str, str], prefix: Path, work: Path, dry_run: bool) -> Path:
    version = entry["version"]
    source = work / "src" / f"hdf5-{entry['tag']}"
    build_dir = work / "src" / f"build-{version}"

    if dry_run:
        if WINDOWS and not os.environ.get("VCPKG_INSTALLATION_ROOT"):
            print(f"release: {version} (tag: {entry['tag']}, sha256: {entry['sha256']})")
            print(f"prefix:  {prefix}")
            print("note: set VCPKG_INSTALLATION_ROOT to print Windows CMake arguments")
            return prefix
        configure = cmake_configure_args(source, build_dir, prefix)
        print(f"release: {version} (tag: {entry['tag']}, sha256: {entry['sha256']})")
        print(f"prefix:  {prefix}")
        print("cmake:   " + " ".join(configure))
        return prefix

    work.mkdir(parents=True, exist_ok=True)
    source = extract(download(entry["tag"], entry["sha256"], work), work)
    shutil.rmtree(build_dir, ignore_errors=True)
    shutil.rmtree(prefix, ignore_errors=True)

    configure = cmake_configure_args(source, build_dir, prefix)
    jobs = str(os.cpu_count() or 4)
    run_logged("configure", configure, source, work)
    run_logged(
        "build",
        ["cmake", "--build", str(build_dir), "--config", "Release", "--parallel", jobs],
        source,
        work,
    )
    run_logged(
        "install",
        ["cmake", "--install", str(build_dir), "--config", "Release"],
        source,
        work,
    )

    if WINDOWS:
        bundle_windows_zlib(prefix)
    elif SYSTEM == "Darwin":
        make_relocatable_macos(prefix)
    else:
        make_relocatable_linux(prefix)

    verify_install(prefix, version)
    return prefix


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("version", nargs="?", help="HDF5 series (e.g. 1.14) or release (e.g. 1.14.6)")
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--list", action="store_true", help="print all releases from releases.toml")
    mode.add_argument(
        "--resolve",
        metavar="SPEC",
        help="resolve a version, series, or 'all' / 'all-*' into release versions",
    )
    parser.add_argument("--json", action="store_true", help="with --list or --resolve, format as JSON")
    parser.add_argument("--prefix", type=Path, help="install prefix (default: tmp/hdf5/<version>)")
    parser.add_argument("--work-dir", type=Path, help="download and build directory (default: tmp/hdf5)")
    parser.add_argument("--tarball", type=Path, help="package the install prefix into this .tar.gz and write .sha256")
    parser.add_argument("--dry-run", action="store_true", help="print resolved release and CMake command without building")
    args = parser.parse_args()

    if args.json and not (args.list or args.resolve):
        parser.error("--json requires --list or --resolve")

    if args.list:
        versions = [entry["version"] for entry in load_series().values()]
        print(json.dumps(versions) if args.json else "\n".join(versions))
        return

    if args.resolve is not None:
        versions = resolve_spec(args.resolve)
        print(json.dumps(versions) if args.json else "\n".join(versions))
        return

    if args.version is None:
        parser.error("a version is required unless --list or --resolve is given")

    entry = lookup_release(args.version)
    work = (args.work_dir or Path("tmp") / "hdf5").resolve()
    prefix = (args.prefix or (work / entry["version"])).resolve()

    sys.stdout.reconfigure(line_buffering=True)
    build(entry, prefix, work, dry_run=args.dry_run)
    if args.tarball and not args.dry_run:
        package_tarball(prefix, args.tarball.resolve())


if __name__ == "__main__":
    main()
