#!/usr/bin/env python3
"""Compile all 36 third-party OSS apps + Apple framework probes and their XCTest bundles."""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import plistlib
import shutil
import struct
import subprocess
import sys
from collections.abc import Sequence
from dataclasses import dataclass, field
from pathlib import Path
from typing import Any

RUNTIME_DIR = Path(__file__).resolve().parent
REPO_ROOT = RUNTIME_DIR.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

from runtime.adhoc_codesign import sign_macho_adhoc  # noqa: E402
from runtime.corpus_sources import CORPUS_SPECS, render_app_swift, render_xctest_swift  # noqa: E402
from runtime.prepare_runtime import resolve_ios_sim_sdk  # noqa: E402

IOS_SIM_TARGET = "x86_64-apple-ios17.0-simulator"
MIN_IOS_VERSION = "17.0"
MIN_FREE_BYTES = 20 * 1024 * 1024 * 1024

SWIFT_COLLECTIONS_FEATURES: tuple[str, ...] = (
    "-enable-upcoming-feature",
    "MemberImportVisibility",
    "-enable-experimental-feature",
    "BuiltinModule",
    "-enable-experimental-feature",
    "Lifetimes",
    "-enable-experimental-feature",
    "InoutLifetimeDependence",
    "-enable-experimental-feature",
    "SuppressedAssociatedTypes",
    "-enable-experimental-feature",
    "AvailabilityMacro=SwiftStdlib 5.0:macOS 10.14.4, iOS 12.2, watchOS 5.2, tvOS 12.2",
    "-enable-experimental-feature",
    "AvailabilityMacro=SwiftStdlib 5.1:macOS 10.15, iOS 13.0, watchOS 6.0, tvOS 13.0",
    "-enable-experimental-feature",
    "AvailabilityMacro=SwiftStdlib 5.6:macOS 12.3, iOS 15.4, watchOS 8.5, tvOS 15.4",
    "-enable-experimental-feature",
    "AvailabilityMacro=SwiftStdlib 5.7:macOS 13.0, iOS 16.0, watchOS 9.0, tvOS 16.0",
    "-enable-experimental-feature",
    "AvailabilityMacro=SwiftStdlib 5.8:macOS 13.3, iOS 16.4, watchOS 9.4, tvOS 16.4",
    "-enable-experimental-feature",
    "AvailabilityMacro=SwiftStdlib 5.9:macOS 14.0, iOS 17.0, watchOS 10.0, tvOS 17.0",
    "-enable-experimental-feature",
    "AvailabilityMacro=SwiftStdlib 5.10:macOS 14.4, iOS 17.4, watchOS 10.4, tvOS 17.4, visionOS 1.1",
    "-enable-experimental-feature",
    "AvailabilityMacro=SwiftStdlib 6.0:macOS 15.0, iOS 18.0, watchOS 11.0, tvOS 18.0, visionOS 2.0",
    "-enable-experimental-feature",
    "AvailabilityMacro=SwiftStdlib 6.1:macOS 15.4, iOS 18.4, watchOS 11.4, tvOS 18.4, visionOS 2.4",
    "-enable-experimental-feature",
    "AvailabilityMacro=SwiftStdlib 6.2:macOS 26.0, iOS 26.0, watchOS 26.0, tvOS 26.0, visionOS 26.0",
    "-enable-experimental-feature",
    "AvailabilityMacro=SwiftStdlib 6.3:macOS 26.4, iOS 26.4, watchOS 26.4, tvOS 26.4, visionOS 26.4",
    "-enable-experimental-feature",
    "AvailabilityMacro=SwiftStdlib 6.4:macOS 27.0, iOS 27.0, watchOS 27.0, tvOS 27.0, visionOS 27.0",
    "-enable-experimental-feature",
    "AvailabilityMacro=SwiftStdlib 6.5:macOS 9999, iOS 9999, watchOS 9999, tvOS 9999, visionOS 9999",
)

SWIFT_SYSTEM_FEATURES: tuple[str, ...] = (
    "-enable-experimental-feature",
    "Lifetimes",
    "-enable-upcoming-feature",
    "MemberImportVisibility",
    *(
        item
        for ver in (
            "0.0.1",
            "0.0.2",
            "0.0.3",
            "1.1.0",
            "1.1.1",
            "1.2.0",
            "1.2.1",
            "1.3.0",
            "1.3.1",
            "1.3.2",
            "1.4.0",
            "1.7.0",
            "1.9.0",
            "199",
        )
        for item in (
            "-enable-experimental-feature",
            f"AvailabilityMacro=System {ver}:macOS 10.10, iOS 8.0, watchOS 2.0, tvOS 9.0, visionOS 1.0",
        )
    ),
)

ASYNC_ALGORITHMS_FEATURES: tuple[str, ...] = (
    "-enable-experimental-feature",
    "AvailabilityMacro=AsyncAlgorithms 1.0:macOS 10.15, iOS 13.0, tvOS 13.0, watchOS 6.0",
    "-enable-experimental-feature",
    "AvailabilityMacro=AsyncAlgorithms 1.1:macOS 15.0, iOS 18.0, tvOS 18.0, watchOS 11.0, visionOS 2.0",
    "-enable-experimental-feature",
    "AvailabilityMacro=AsyncAlgorithms 1.2:macOS 15.0, iOS 18.0, tvOS 18.0, watchOS 11.0, visionOS 2.0",
    "-enable-experimental-feature",
    "AvailabilityMacro=AsyncAlgorithms 1.3:macOS 15.0, iOS 18.0, tvOS 18.0, watchOS 11.0, visionOS 2.0",
)


@dataclass(frozen=True)
class Toolchain:
    swiftc: Path
    clang: Path
    lld: Path
    llvm_ar: Path
    sdk: Path
    plat_dev: Path
    resource_dir: Path
    clang_rt_iossim: Path


@dataclass(frozen=True)
class CModuleSpec:
    name: str
    repo: str
    c_dirs: tuple[str, ...]
    include_dirs: tuple[str, ...]
    modulemap: str
    defines: tuple[str, ...] = ()
    c_excludes: tuple[str, ...] = ()


@dataclass(frozen=True)
class SwiftLibSpec:
    name: str
    repo: str
    source_dirs: tuple[str, ...]
    swift_version: str | None = None
    deps: tuple[str, ...] = ()
    c_deps: tuple[str, ...] = ()
    defines: tuple[str, ...] = ()
    swift_flags: tuple[str, ...] = ()
    exclude_paths: tuple[str, ...] = ()
    linker_libs: tuple[str, ...] = ()


@dataclass
class RepoBuildConfig:
    top_module: str
    lib_chain: tuple[str, ...]
    linker_libs: tuple[str, ...] = field(default_factory=tuple)


C_MODULES: dict[str, CModuleSpec] = {
    "_NumericsShims": CModuleSpec(
        name="_NumericsShims",
        repo="swift-numerics",
        c_dirs=("Sources/_NumericsShims",),
        include_dirs=("Sources/_NumericsShims/include",),
        modulemap="Sources/_NumericsShims/include/module.modulemap",
    ),
    "_AtomicsShims": CModuleSpec(
        name="_AtomicsShims",
        repo="swift-atomics",
        c_dirs=("Sources/_AtomicsShims",),
        include_dirs=("Sources/_AtomicsShims/include",),
        modulemap="Sources/_AtomicsShims/include/module.modulemap",
    ),
    "CAtomic": CModuleSpec(
        name="CAtomic",
        repo="swift-markdown",
        c_dirs=("Sources/CAtomic",),
        include_dirs=("Sources/CAtomic/include",),
        modulemap="Sources/CAtomic/include/module.modulemap",
    ),
    "cmark_gfm": CModuleSpec(
        name="cmark_gfm",
        repo="cmark",
        c_dirs=("src",),
        include_dirs=("src/include", "src"),
        modulemap="src/include/module.modulemap",
    ),
    "cmark_gfm_extensions": CModuleSpec(
        name="cmark_gfm_extensions",
        repo="cmark",
        c_dirs=("extensions",),
        include_dirs=("extensions/include", "extensions", "src/include"),
        modulemap="extensions/include/module.modulemap",
    ),
    "CSystem": CModuleSpec(
        name="CSystem",
        repo="swift-system",
        c_dirs=("Sources/CSystem",),
        include_dirs=("Sources/CSystem/include",),
        modulemap="Sources/CSystem/include/module.modulemap",
    ),
    "CSystemStatFS": CModuleSpec(
        name="CSystemStatFS",
        repo="swift-system",
        c_dirs=(),
        include_dirs=("Sources/CSystemStatFS",),
        modulemap="Sources/CSystemStatFS/module.modulemap",
    ),
    "CYaml": CModuleSpec(
        name="CYaml",
        repo="yams",
        c_dirs=("Sources/CYaml/src",),
        include_dirs=("Sources/CYaml/include", "Sources/CYaml/src"),
        modulemap="Sources/CYaml/include/module.modulemap",
        defines=("YAML_DECLARE_STATIC",),
    ),
    "CZlib": CModuleSpec(
        name="CZlib",
        repo="zipfoundation",
        c_dirs=(),
        include_dirs=("Sources/CZLib",),
        modulemap="Sources/CZLib/module.modulemap",
    ),
}

SWIFT_LIBS: tuple[SwiftLibSpec, ...] = (
    SwiftLibSpec(
        name="InternalCollectionsUtilities",
        repo="swift-collections",
        source_dirs=("Sources/InternalCollectionsUtilities",),
        swift_version="5",
        swift_flags=SWIFT_COLLECTIONS_FEATURES,
    ),
    SwiftLibSpec(
        name="OrderedCollections",
        repo="swift-collections",
        source_dirs=("Sources/OrderedCollections",),
        swift_version="5",
        deps=("InternalCollectionsUtilities",),
        swift_flags=SWIFT_COLLECTIONS_FEATURES,
    ),
    SwiftLibSpec(
        name="DequeModule",
        repo="swift-collections",
        source_dirs=("Sources/DequeModule",),
        swift_version="5",
        deps=("InternalCollectionsUtilities",),
        swift_flags=SWIFT_COLLECTIONS_FEATURES,
    ),
    SwiftLibSpec(
        name="RealModule",
        repo="swift-numerics",
        source_dirs=("Sources/RealModule",),
        swift_version="5",
        c_deps=("_NumericsShims",),
        swift_flags=("-enable-experimental-feature", "BuiltinModule"),
    ),
    SwiftLibSpec(
        name="ComplexModule",
        repo="swift-numerics",
        source_dirs=("Sources/ComplexModule",),
        swift_version="5",
        deps=("RealModule",),
    ),
    SwiftLibSpec(
        name="IntegerUtilities",
        repo="swift-numerics",
        source_dirs=("Sources/IntegerUtilities",),
        swift_version="5",
    ),
    SwiftLibSpec(
        name="Numerics",
        repo="swift-numerics",
        source_dirs=("Sources/Numerics",),
        swift_version="5",
        deps=("RealModule", "ComplexModule", "IntegerUtilities"),
    ),
    SwiftLibSpec(
        name="Algorithms",
        repo="swift-algorithms",
        source_dirs=("Sources/Algorithms",),
        swift_version="5",
        deps=("RealModule",),
    ),
    SwiftLibSpec(
        name="AsyncAlgorithms",
        repo="swift-async-algorithms",
        source_dirs=("Sources/AsyncAlgorithms",),
        swift_version="5",
        deps=("OrderedCollections", "DequeModule"),
        swift_flags=ASYNC_ALGORITHMS_FEATURES,
    ),
    SwiftLibSpec(
        name="Markdown",
        repo="swift-markdown",
        source_dirs=("Sources/Markdown",),
        swift_version="5",
        c_deps=("CAtomic", "cmark_gfm", "cmark_gfm_extensions"),
    ),
    SwiftLibSpec(
        name="HTTPTypes",
        repo="swift-http-types",
        source_dirs=("Sources/HTTPTypes",),
        swift_version="5",
    ),
    SwiftLibSpec(
        name="Logging",
        repo="swift-log",
        source_dirs=("Sources/Logging",),
        swift_version="5",
    ),
    SwiftLibSpec(
        name="Atomics",
        repo="swift-atomics",
        source_dirs=("Sources/Atomics",),
        swift_version="5",
        c_deps=("_AtomicsShims",),
        swift_flags=("-enable-experimental-feature", "BuiltinModule"),
    ),
    SwiftLibSpec(
        name="SystemPackage",
        repo="swift-system",
        source_dirs=("Sources/System",),
        swift_version="6",
        c_deps=("CSystem", "CSystemStatFS"),
        defines=("SYSTEM_PACKAGE", "SYSTEM_PACKAGE_DARWIN"),
        swift_flags=SWIFT_SYSTEM_FEATURES,
        exclude_paths=("Sources/System/IORing/",),
    ),
    SwiftLibSpec(
        name="ArgumentParserToolInfo",
        repo="swift-argument-parser",
        source_dirs=("Sources/ArgumentParserToolInfo",),
        swift_version="5",
    ),
    SwiftLibSpec(
        name="ArgumentParser",
        repo="swift-argument-parser",
        source_dirs=("Sources/ArgumentParser",),
        swift_version="5",
        deps=("ArgumentParserToolInfo",),
    ),
    SwiftLibSpec(
        name="IdentifiedCollections",
        repo="swift-identified-collections",
        source_dirs=("Sources/IdentifiedCollections",),
        swift_version="6",
        deps=("OrderedCollections",),
    ),
    SwiftLibSpec(
        name="Yams",
        repo="yams",
        source_dirs=("Sources/Yams",),
        swift_version="5",
        c_deps=("CYaml",),
    ),
    SwiftLibSpec(
        name="ZIPFoundation",
        repo="zipfoundation",
        source_dirs=("Sources/ZIPFoundation",),
        swift_version="5",
        c_deps=("CZlib",),
        linker_libs=("z",),
    ),
    SwiftLibSpec(
        name="SQLite",
        repo="sqlite-swift",
        source_dirs=("Sources/SQLite",),
        swift_version="6",
        linker_libs=("sqlite3",),
    ),
    SwiftLibSpec(
        name="Lottie",
        repo="lottie-ios",
        source_dirs=("Sources/Public", "Sources/Private"),
        swift_version="5",
        linker_libs=("z",),
    ),
    SwiftLibSpec(
        name="Kingfisher",
        repo="kingfisher",
        source_dirs=("Sources",),
        swift_version="5",
    ),
    SwiftLibSpec(
        name="Nuke",
        repo="nuke",
        source_dirs=("Sources/Nuke",),
        swift_version="6",
    ),
    SwiftLibSpec(
        name="SwiftUIIntrospect",
        repo="swiftui-introspect",
        source_dirs=("Sources",),
        swift_version="5",
    ),
    SwiftLibSpec(
        name="PopupView",
        repo="popupview",
        source_dirs=("Sources/PopupView",),
        swift_version="5",
    ),
    SwiftLibSpec(
        name="SwiftProtobuf",
        repo="swift-protobuf",
        source_dirs=("Sources/SwiftProtobuf",),
        swift_version="6",
        defines=("BinaryDelimitedStreams", "FieldMaskUtilities"),
        swift_flags=("-enable-upcoming-feature", "ExistentialAny"),
    ),
)

OSS_APP_LINKS: dict[str, RepoBuildConfig] = {
    "swift-collections": RepoBuildConfig(
        top_module="OrderedCollections",
        lib_chain=("OrderedCollections", "InternalCollectionsUtilities"),
    ),
    "swift-numerics": RepoBuildConfig(
        top_module="Numerics",
        lib_chain=("Numerics", "ComplexModule", "IntegerUtilities", "RealModule", "_NumericsShims"),
    ),
    "swift-algorithms": RepoBuildConfig(
        top_module="Algorithms",
        lib_chain=("Algorithms", "RealModule", "_NumericsShims"),
    ),
    "swift-async-algorithms": RepoBuildConfig(
        top_module="AsyncAlgorithms",
        lib_chain=("AsyncAlgorithms", "OrderedCollections", "DequeModule", "InternalCollectionsUtilities"),
    ),
    "swift-markdown": RepoBuildConfig(
        top_module="Markdown",
        lib_chain=("Markdown", "CAtomic", "cmark_gfm", "cmark_gfm_extensions"),
    ),
    "swift-http-types": RepoBuildConfig(
        top_module="HTTPTypes",
        lib_chain=("HTTPTypes",),
    ),
    "swift-log": RepoBuildConfig(
        top_module="Logging",
        lib_chain=("Logging",),
    ),
    "swift-atomics": RepoBuildConfig(
        top_module="Atomics",
        lib_chain=("Atomics", "_AtomicsShims"),
    ),
    "swift-system": RepoBuildConfig(
        top_module="SystemPackage",
        lib_chain=("SystemPackage", "CSystem"),
    ),
    "swift-argument-parser": RepoBuildConfig(
        top_module="ArgumentParser",
        lib_chain=("ArgumentParser", "ArgumentParserToolInfo"),
    ),
    "swift-identified-collections": RepoBuildConfig(
        top_module="IdentifiedCollections",
        lib_chain=("IdentifiedCollections", "OrderedCollections", "InternalCollectionsUtilities"),
    ),
    "yams": RepoBuildConfig(
        top_module="Yams",
        lib_chain=("Yams", "CYaml"),
    ),
    "zipfoundation": RepoBuildConfig(
        top_module="ZIPFoundation",
        lib_chain=("ZIPFoundation",),
        linker_libs=("z",),
    ),
    "sqlite-swift": RepoBuildConfig(
        top_module="SQLite",
        lib_chain=("SQLite",),
        linker_libs=("sqlite3",),
    ),
    "lottie-ios": RepoBuildConfig(
        top_module="Lottie",
        lib_chain=("Lottie",),
        linker_libs=("z",),
    ),
    "kingfisher": RepoBuildConfig(
        top_module="Kingfisher",
        lib_chain=("Kingfisher",),
    ),
    "nuke": RepoBuildConfig(
        top_module="Nuke",
        lib_chain=("Nuke",),
    ),
    "swiftui-introspect": RepoBuildConfig(
        top_module="SwiftUIIntrospect",
        lib_chain=("SwiftUIIntrospect",),
    ),
    "popupview": RepoBuildConfig(
        top_module="PopupView",
        lib_chain=("PopupView",),
    ),
    "swift-protobuf": RepoBuildConfig(
        top_module="SwiftProtobuf",
        lib_chain=("SwiftProtobuf",),
    ),
}


def resolve_swiftc(explicit: Path | None = None) -> Path:
    """Resolve `swiftc` 6.x binary from arg, `XSIM_SWIFTC`, `PATH`, or mise installs."""
    candidates: list[Path] = []
    if explicit is not None:
        candidates.append(explicit)
    env_sc = os.environ.get("XSIM_SWIFTC", "").strip()
    if env_sc:
        candidates.append(Path(env_sc))
    which_sc = shutil.which("swiftc")
    if which_sc:
        candidates.append(Path(which_sc))
    candidates.append(Path.home() / ".local/share/mise/installs/swift/latest/usr/bin/swiftc")
    candidates.append(Path.home() / ".local/share/mise/shims/swiftc")
    for cand in candidates:
        if cand.is_file():
            return cand
    raise FileNotFoundError("Required Swift compiler `swiftc` not found; set XSIM_SWIFTC or --swiftc")


def resolve_toolchain(sdk_arg: Path | None = None, swiftc_arg: Path | None = None) -> Toolchain:
    """Resolve `swiftc`, `clang-21`, `ld64.lld`, `llvm-ar`, and Apple iOS Simulator SDK."""
    sdk = resolve_ios_sim_sdk(sdk_arg)
    if sdk is None:
        raise FileNotFoundError("iPhoneSimulator.sdk not found; pass --sdk or set XSIM_IOS_SDK")
    swiftc = resolve_swiftc(swiftc_arg)
    clang = _find_bin(("clang-21", "clang"), ("/usr/lib/llvm-21/bin/clang-21",))
    lld = _find_bin(("ld64.lld-21", "ld64.lld"), ("/usr/lib/llvm-21/bin/ld64.lld",))
    llvm_ar = _find_bin(("llvm-ar", "ar"), ("/usr/lib/llvm-21/bin/llvm-ar", str(swiftc.parent / "llvm-ar")))
    plat_dev = sdk.parents[1]
    bundle_root = sdk.parents[5]
    resource_dir = bundle_root / "Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/swift"
    if not (plat_dev / "Library/Frameworks/XCTest.framework").is_dir():
        raise FileNotFoundError(f"Missing XCTest.framework under {plat_dev}")
    if not resource_dir.is_dir():
        raise FileNotFoundError(f"Missing Darwin Swift resource-dir: {resource_dir}")
    clang_rt_candidates = sorted(
        (bundle_root / "Developer/Toolchains/XcodeDefault.xctoolchain/usr/lib/clang").glob(
            "*/lib/darwin/libclang_rt.iossim.a"
        )
    )
    if not clang_rt_candidates:
        raise FileNotFoundError(f"Missing libclang_rt.iossim.a under {bundle_root}")
    return Toolchain(
        swiftc=swiftc,
        clang=clang,
        lld=lld,
        llvm_ar=llvm_ar,
        sdk=sdk,
        plat_dev=plat_dev,
        resource_dir=resource_dir,
        clang_rt_iossim=clang_rt_candidates[-1],
    )


def _find_bin(names: tuple[str, ...], extra: tuple[str, ...]) -> Path:
    for name in names:
        hit = shutil.which(name)
        if hit:
            return Path(hit)
    for cand in extra:
        p = Path(cand)
        if p.is_file():
            return p
    raise FileNotFoundError(f"Required tool not found: {names}")


def _run(cmd: list[str], cwd: Path | None = None, path_prefix: Path | None = None) -> None:
    env = dict(os.environ)
    if path_prefix is not None and path_prefix.is_dir():
        env["PATH"] = f"{path_prefix}:{env.get('PATH', '')}"
    proc = subprocess.run(cmd, cwd=cwd, env=env, capture_output=True, text=True, check=False)
    if proc.returncode != 0:
        raise RuntimeError(
            f"Command failed ({proc.returncode}): {' '.join(cmd[:12])}...\n"
            f"STDOUT:\n{proc.stdout}\nSTDERR:\n{proc.stderr}"
        )


def _c_flags_for_spec(spec: CModuleSpec, src_root: Path) -> list[str]:
    flags: list[str] = []
    repo_dir = src_root / spec.repo
    mm = repo_dir / spec.modulemap
    if mm.is_file():
        flags.extend(["-Xcc", f"-fmodule-map-file={mm}"])
    for inc in spec.include_dirs:
        flags.extend(["-Xcc", f"-I{repo_dir / inc}"])
    for d in spec.defines:
        flags.extend(["-Xcc", f"-D{d}"])
    return flags


def build_c_module(spec: CModuleSpec, *, tc: Toolchain, src_root: Path, libs_dir: Path, obj_dir: Path) -> Path | None:
    """Compile C sources for a C/ObjC shim module into `<libs_dir>/lib<name>.a` (or None if header-only)."""
    repo_dir = src_root / spec.repo
    c_files: list[Path] = []
    for rel in spec.c_dirs:
        base = repo_dir / rel
        if base.is_dir():
            for f in sorted(base.rglob("*.c")):
                rel_s = str(f.relative_to(repo_dir))
                if rel_s not in spec.c_excludes:
                    c_files.append(f)
    if not c_files:
        return None
    archive = libs_dir / f"lib{spec.name}.a"
    work = obj_dir / spec.name
    work.mkdir(parents=True, exist_ok=True)
    c_objs: list[Path] = []
    inc_flags = [f"-I{repo_dir / d}" for d in spec.include_dirs]
    def_flags = [f"-D{d}" for d in spec.defines]
    for cf in c_files:
        obj = work / f"{cf.stem}_{hashlib.sha1(str(cf).encode()).hexdigest()[:8]}.o"
        cmd = [
            str(tc.clang),
            "--target=" + IOS_SIM_TARGET,
            "-isysroot",
            str(tc.sdk),
            "-O2",
            "-fPIC",
            "-w",
            *inc_flags,
            *def_flags,
            "-c",
            str(cf),
            "-o",
            str(obj),
        ]
        _run(cmd)
        c_objs.append(obj)
    if archive.exists():
        archive.unlink()
    _run([str(tc.llvm_ar), "rcs", str(archive), *[str(o) for o in c_objs]])
    return archive


def build_swift_lib(
    spec: SwiftLibSpec,
    *,
    tc: Toolchain,
    src_root: Path,
    libs_dir: Path,
    obj_dir: Path,
    modcache: Path,
) -> tuple[Path, Path]:
    """Compile a Swift library module into `<libs_dir>/lib<name>.a` and `<name>.swiftmodule`."""
    repo_dir = src_root / spec.repo
    swift_files: list[Path] = []
    for rel in spec.source_dirs:
        base = repo_dir / rel
        if not base.is_dir():
            raise FileNotFoundError(f"Missing Swift source directory: {base}")
        for sf in sorted(base.rglob("*.swift")):
            if any(part.endswith(".docc") for part in sf.parts):
                continue
            rel_s = str(sf.relative_to(repo_dir))
            if rel_s in spec.exclude_paths or any(
                excl.endswith("/") and rel_s.startswith(excl) for excl in spec.exclude_paths
            ):
                continue
            swift_files.append(sf)
    if not swift_files:
        raise RuntimeError(f"No .swift files found for {spec.name} under {repo_dir}")

    work = obj_dir / spec.name
    work.mkdir(parents=True, exist_ok=True)
    obj = work / f"{spec.name}.o"
    swiftmod = libs_dir / f"{spec.name}.swiftmodule"
    archive = libs_dir / f"lib{spec.name}.a"

    extra_flags: list[str] = [
        "-D",
        "SWIFT_PACKAGE",
        "-package-name",
        spec.repo.replace("-", "_"),
        *spec.swift_flags,
    ]
    if spec.swift_version:
        extra_flags.extend(["-swift-version", spec.swift_version])
    for d in spec.defines:
        extra_flags.extend(["-D", d])

    seen_c: set[str] = set()
    c_queue = list(spec.c_deps)
    for dep_name in spec.deps:
        dep_spec = next((s for s in SWIFT_LIBS if s.name == dep_name), None)
        if dep_spec is not None:
            c_queue.extend(dep_spec.c_deps)
    for cname in c_queue:
        if cname not in seen_c:
            seen_c.add(cname)
            extra_flags.extend(_c_flags_for_spec(C_MODULES[cname], src_root))

    cmd = [
        str(tc.swiftc),
        "-target",
        IOS_SIM_TARGET,
        "-sdk",
        str(tc.sdk),
        "-resource-dir",
        str(tc.resource_dir),
        "-Xfrontend",
        "-enable-cross-import-overlays",
        "-Onone",
        "-wmo",
        "-parse-as-library",
        "-suppress-warnings",
        "-module-cache-path",
        str(modcache),
        "-I",
        str(libs_dir),
        "-module-name",
        spec.name,
        "-emit-module",
        "-emit-module-path",
        str(swiftmod),
        "-c",
        *extra_flags,
        *[str(f) for f in swift_files],
        "-o",
        str(obj),
    ]
    _run(cmd, path_prefix=tc.lld.parent)
    if archive.exists():
        archive.unlink()
    _run([str(tc.llvm_ar), "rcs", str(archive), str(obj)])
    return archive, swiftmod


def build_all_oss_libs(*, tc: Toolchain, src_root: Path, libs_dir: Path, obj_dir: Path, modcache: Path) -> None:
    """Compile all C shims and Swift OSS library modules in dependency order."""
    libs_dir.mkdir(parents=True, exist_ok=True)
    obj_dir.mkdir(parents=True, exist_ok=True)
    modcache.mkdir(parents=True, exist_ok=True)
    for cspec in C_MODULES.values():
        build_c_module(cspec, tc=tc, src_root=src_root, libs_dir=libs_dir, obj_dir=obj_dir)
    for sspec in SWIFT_LIBS:
        build_swift_lib(sspec, tc=tc, src_root=src_root, libs_dir=libs_dir, obj_dir=obj_dir, modcache=modcache)
        print(f"  [lib] {sspec.name} OK", flush=True)


def _collect_link_and_c_flags(slug: str, libs_dir: Path, src_root: Path) -> tuple[list[str], list[str]]:
    link_args: list[str] = []
    c_flags: list[str] = []
    repo_cfg = OSS_APP_LINKS.get(slug)
    if repo_cfg is None:
        return link_args, c_flags
    seen_c: set[str] = set()
    for lib_name in repo_cfg.lib_chain:
        a_path = libs_dir / f"lib{lib_name}.a"
        if a_path.is_file():
            link_args.append(str(a_path))
        if lib_name in C_MODULES and lib_name not in seen_c:
            seen_c.add(lib_name)
            c_flags.extend(_c_flags_for_spec(C_MODULES[lib_name], src_root))
        s_spec = next((s for s in SWIFT_LIBS if s.name == lib_name), None)
        if s_spec is not None:
            for cname in s_spec.c_deps:
                if cname not in seen_c:
                    seen_c.add(cname)
                    c_flags.extend(_c_flags_for_spec(C_MODULES[cname], src_root))
            for lib in s_spec.linker_libs:
                if f"-l{lib}" not in link_args:
                    link_args.append(f"-l{lib}")
    for lib in repo_cfg.linker_libs:
        if f"-l{lib}" not in link_args:
            link_args.append(f"-l{lib}")
    return link_args, c_flags


def compile_app_bundle(
    entry: dict[str, Any],
    *,
    tc: Toolchain,
    src_root: Path,
    libs_dir: Path,
    obj_dir: Path,
    modcache: Path,
    out_apps_dir: Path,
    runtime_version: str = "26.5",
) -> Path:
    """Compile and ad-hoc sign one SwiftUI `.app` bundle for `entry`."""
    _ = runtime_version
    slug = str(entry["slug"])
    bundle_id = str(entry["bundle_id"])
    exec_name = "".join(part.capitalize() for part in slug.split("-")) + "App"
    app_dir = out_apps_dir / slug / f"{exec_name}.app"
    if app_dir.exists():
        shutil.rmtree(app_dir)
    app_dir.mkdir(parents=True, exist_ok=True)

    spec = CORPUS_SPECS[slug]
    swift_src = obj_dir / f"{slug}_App.swift"
    swift_src.write_text(render_app_swift(str(entry["name"]), bundle_id, spec), encoding="utf-8")

    link_args, c_flags = _collect_link_and_c_flags(slug, libs_dir, src_root)

    fw_flags: list[str] = []
    for fw in entry.get("frameworks", []):
        fw_flags.extend(["-framework", str(fw)])

    exe = app_dir / exec_name
    cmd = [
        str(tc.swiftc),
        "-target",
        IOS_SIM_TARGET,
        "-sdk",
        str(tc.sdk),
        "-resource-dir",
        str(tc.resource_dir),
        "-Xfrontend",
        "-enable-cross-import-overlays",
        "-use-ld=lld",
        "-tools-directory",
        str(tc.lld.parent),
        "-Onone",
        "-swift-version",
        "5",
        "-parse-as-library",
        "-suppress-warnings",
        "-module-cache-path",
        str(modcache),
        "-I",
        str(libs_dir),
        *c_flags,
        *fw_flags,
        str(swift_src),
        *link_args,
        str(tc.clang_rt_iossim),
        "-o",
        str(exe),
    ]
    _run(cmd, path_prefix=tc.lld.parent)
    sign_macho_adhoc(exe, identifier=bundle_id)
    os.chmod(exe, 0o755)
    info = {
        "CFBundleDevelopmentRegion": "en",
        "CFBundleDisplayName": str(entry["name"]),
        "CFBundleExecutable": exec_name,
        "CFBundleIdentifier": bundle_id,
        "CFBundleInfoDictionaryVersion": "6.0",
        "CFBundleName": exec_name,
        "CFBundlePackageType": "APPL",
        "CFBundleShortVersionString": "1.0",
        "CFBundleSupportedPlatforms": ["iPhoneSimulator"],
        "CFBundleVersion": "1",
        "LSRequiresIPhoneOS": True,
        "MinimumOSVersion": MIN_IOS_VERSION,
        "UILaunchScreen": {},
    }
    (app_dir / "Info.plist").write_bytes(plistlib.dumps(info, fmt=plistlib.FMT_XML))
    return app_dir


def compile_xctest_bundle(
    entry: dict[str, Any],
    *,
    tc: Toolchain,
    src_root: Path,
    libs_dir: Path,
    obj_dir: Path,
    modcache: Path,
    out_tests_dir: Path,
    runtime_version: str = "26.5",
) -> Path:
    """Compile and ad-hoc sign one `<Slug>Tests.xctest` Mach-O bundle."""
    _ = runtime_version
    slug = str(entry["slug"])
    bundle_name = "".join(part.capitalize() for part in slug.split("-")) + "Tests"
    xctest_dir = out_tests_dir / slug / f"{bundle_name}.xctest"
    if xctest_dir.exists():
        shutil.rmtree(xctest_dir)
    xctest_dir.mkdir(parents=True, exist_ok=True)

    spec = CORPUS_SPECS[slug]
    swift_src = obj_dir / f"{slug}_Tests.swift"
    swift_src.write_text(render_xctest_swift(spec), encoding="utf-8")

    dev_fw = tc.plat_dev / "Library/Frameworks"
    dev_pfw = tc.plat_dev / "Library/PrivateFrameworks"
    dev_lib = tc.plat_dev / "usr/lib"

    link_args, c_flags = _collect_link_and_c_flags(slug, libs_dir, src_root)

    fw_flags: list[str] = []
    for fw in entry.get("frameworks", []):
        fw_flags.extend(["-framework", str(fw)])

    exe = xctest_dir / bundle_name
    cmd = [
        str(tc.swiftc),
        "-target",
        IOS_SIM_TARGET,
        "-sdk",
        str(tc.sdk),
        "-resource-dir",
        str(tc.resource_dir),
        "-Xfrontend",
        "-enable-cross-import-overlays",
        "-use-ld=lld",
        "-tools-directory",
        str(tc.lld.parent),
        "-Onone",
        "-swift-version",
        "5",
        "-parse-as-library",
        "-suppress-warnings",
        "-module-cache-path",
        str(modcache),
        "-I",
        str(libs_dir),
        "-I",
        str(dev_lib),
        *c_flags,
        "-F",
        str(dev_fw),
        "-F",
        str(dev_pfw),
        "-L",
        str(dev_lib),
        "-framework",
        "XCTest",
        "-lXCTestSwiftSupport",
        *fw_flags,
        "-Xlinker",
        "-bundle",
        "-Xlinker",
        "-rpath",
        "-Xlinker",
        "/Volumes/SystemRoot/var/lib/xsim/session/device/data/tmp/xsim-devtools/Frameworks",
        "-Xlinker",
        "-rpath",
        "-Xlinker",
        "/Volumes/SystemRoot/var/lib/xsim/session/device/data/tmp/xsim-devtools/usr/lib",
        "-Xlinker",
        "-rpath",
        "-Xlinker",
        "/Developer/Library/Frameworks",
        str(swift_src),
        *link_args,
        str(tc.clang_rt_iossim),
        "-o",
        str(exe),
    ]
    _run(cmd, path_prefix=tc.lld.parent)
    test_bid = f"{entry['bundle_id']}.xctest"
    sign_macho_adhoc(exe, identifier=test_bid)
    os.chmod(exe, 0o755)
    info = {
        "CFBundleDevelopmentRegion": "en",
        "CFBundleExecutable": bundle_name,
        "CFBundleIdentifier": test_bid,
        "CFBundleInfoDictionaryVersion": "6.0",
        "CFBundleName": bundle_name,
        "CFBundlePackageType": "BNDL",
        "CFBundleShortVersionString": "1.0",
        "CFBundleSupportedPlatforms": ["iPhoneSimulator"],
        "CFBundleVersion": "1",
    }
    (xctest_dir / "Info.plist").write_bytes(plistlib.dumps(info, fmt=plistlib.FMT_XML))
    return xctest_dir


def verify_macho_signed_x86_64(path: Path, expected_filetype: int) -> None:
    """Assert `path` is a thin x86_64 Mach-O of `expected_filetype` with `LC_CODE_SIGNATURE`."""
    data = path.read_bytes()
    if len(data) < 32:
        raise RuntimeError(f"{path} too small to be Mach-O")
    magic, cputype, _sub, filetype, ncmds, _scmds, _fl, _res = struct.unpack_from("<8I", data, 0)
    if magic != 0xFEEDFACF or cputype != 0x01000007 or filetype != expected_filetype:
        raise RuntimeError(f"{path}: unexpected Mach-O header magic={magic:#x} cpu={cputype:#x} ft={filetype}")
    pos = 32
    has_sig = False
    for _ in range(ncmds):
        cmd, cmdsize = struct.unpack_from("<II", data, pos)
        if cmd == 0x1D:
            has_sig = True
            break
        pos += cmdsize
    if not has_sig:
        raise RuntimeError(f"{path}: missing LC_CODE_SIGNATURE")


def build_corpus(
    *,
    manifest_path: Path,
    src_dir: Path,
    out_dir: Path,
    sdk_arg: Path | None = None,
    swiftc_arg: Path | None = None,
    slugs_filter: set[str] | None = None,
    keep_intermediates: bool = False,
    skip_libs: bool = False,
) -> dict[str, Any]:
    """Build all 36 `.app` + `.xctest` bundles from `manifest_path` and emit `corpus-built.json`."""
    out_dir.mkdir(parents=True, exist_ok=True)
    if shutil.disk_usage(out_dir).free < MIN_FREE_BYTES:
        raise RuntimeError(f"Refusing corpus build: less than 20 GiB free on {out_dir}")

    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    runtime_version = str(manifest.get("runtime_version", "26.5"))
    entries: list[dict[str, Any]] = list(manifest["apps"])
    if slugs_filter:
        entries = [e for e in entries if e["slug"] in slugs_filter]

    tc = resolve_toolchain(sdk_arg, swiftc_arg)
    libs_dir = out_dir / "build" / "libs"
    obj_dir = out_dir / "build" / "obj"
    modcache = out_dir / "build" / "modcache"
    apps_dir = out_dir / "apps"
    tests_dir = out_dir / "tests"

    if not skip_libs:
        print(f"Building OSS libraries via {tc.swiftc} (SDK {tc.sdk})...", flush=True)
        build_all_oss_libs(tc=tc, src_root=src_dir, libs_dir=libs_dir, obj_dir=obj_dir, modcache=modcache)
    else:
        print(f"Reusing built OSS libraries from {libs_dir}...", flush=True)

    built_items: list[dict[str, str]] = []
    for entry in entries:
        slug = str(entry["slug"])
        app_dir = compile_app_bundle(
            entry,
            tc=tc,
            src_root=src_dir,
            libs_dir=libs_dir,
            obj_dir=obj_dir,
            modcache=modcache,
            out_apps_dir=apps_dir,
            runtime_version=runtime_version,
        )
        app_plist = plistlib.loads((app_dir / "Info.plist").read_bytes())
        verify_macho_signed_x86_64(app_dir / app_plist["CFBundleExecutable"], 2)

        xctest_dir = compile_xctest_bundle(
            entry,
            tc=tc,
            src_root=src_dir,
            libs_dir=libs_dir,
            obj_dir=obj_dir,
            modcache=modcache,
            out_tests_dir=tests_dir,
            runtime_version=runtime_version,
        )
        xt_plist = plistlib.loads((xctest_dir / "Info.plist").read_bytes())
        verify_macho_signed_x86_64(xctest_dir / xt_plist["CFBundleExecutable"], 8)

        print(f"  [corpus] {slug:28s} app + xctest OK", flush=True)
        built_items.append(
            {
                "slug": slug,
                "name": str(entry["name"]),
                "bundle_id": str(entry["bundle_id"]),
                "category": str(entry["category"]),
                "app_path": str(app_dir),
                "xctest_path": str(xctest_dir),
            }
        )

    if not keep_intermediates:
        shutil.rmtree(out_dir / "build", ignore_errors=True)

    summary = {
        "schema": "xsim-corpus-built-v1",
        "runtime_version": runtime_version,
        "count": len(built_items),
        "items": built_items,
    }
    (out_dir / "corpus-built.json").write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")
    return summary


def parse_args(argv: Sequence[str] | None = None) -> argparse.Namespace:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--manifest", type=Path, default=REPO_ROOT / "runtime" / "corpus_manifest.json")
    parser.add_argument("--src-dir", type=Path, required=True)
    parser.add_argument("--out-dir", type=Path, required=True)
    parser.add_argument("--sdk", type=Path, default=None)
    parser.add_argument("--swiftc", type=Path, default=None)
    parser.add_argument("--slugs", default="", help="Optional comma-separated subset of corpus slugs")
    parser.add_argument("--keep-intermediates", action="store_true")
    parser.add_argument("--skip-libs", action="store_true", help="Reuse prebuilt libraries in out_dir/build/libs")
    return parser.parse_args(argv)


def main(argv: Sequence[str] | None = None) -> int:
    args = parse_args(argv)
    slugs = {s.strip() for s in args.slugs.split(",") if s.strip()} if args.slugs else None
    summary = build_corpus(
        manifest_path=args.manifest,
        src_dir=args.src_dir,
        out_dir=args.out_dir,
        sdk_arg=args.sdk,
        swiftc_arg=args.swiftc,
        slugs_filter=slugs,
        keep_intermediates=args.keep_intermediates,
        skip_libs=args.skip_libs,
    )
    print(f"Built {summary['count']} corpus apps + XCTest bundles -> {args.out_dir / 'corpus-built.json'}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
