"""Offline entry point inside the preparation-capable runtime image."""

import argparse
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from runtime import catalog_refresh  # noqa: E402
from runtime import prepare_runtime as prep

OUTPUT = Path("/output")
UNPACK = Path("/var/lib/xsim/unpack")
RUNTIME = Path(prep.CONTAINER_RUNTIME_MOUNT)
CACHE = Path(prep.CONTAINER_DYLD_CACHE_MOUNT)
# The files of iOS 26.5 take 22.8 GiB.
UNPACK_FREE_GIB = 25
# A finished iOS 26.5 cache needs 4.4 GiB. Leave room for the rest of the preparation.
CACHE_FREE_GIB = 10
# The files take about 0.7 GiB, and twice as much while they are written.
TRANSLATIONS_FREE_GIB = 3
DARLING = Path("/usr/libexec/darling")


def generate_catalog(out: Path, workspace: Path | None = None) -> Path:
    """Use only the read-only runtime and the independent Apple root pin in the image."""
    root = out / "RuntimeRoot"
    if not os.statvfs(root).f_flag & os.ST_RDONLY:
        raise ValueError("Catalog generation requires a read-only runtime mount")
    from xsim_catalog import signature_catalog

    dest = (workspace or out) / ".generated-catalog"
    print("Verifying runtime executables and generating the signature catalog...", file=sys.stderr)
    counts = signature_catalog.prepare(root, dest, prep.sysroot_arch(DARLING))
    print(f"Catalog verdicts: {counts}", file=sys.stderr)
    return dest


def prepare(
    out: Path, catalog: Path | None, engine: str, image: str, image_id: str, previous: Path | None = None
) -> None:
    if catalog is not None and not (catalog / "server.v2.tsv").is_file():
        raise FileNotFoundError("Explicit catalog lacks server.v2.tsv")
    cache, coresim = Path("/input/dyld"), Path("/input/coresim")
    inventory = None
    indexes = None
    with tempfile.TemporaryDirectory(dir=out) as tmp:
        if catalog is None:
            root = out / "RuntimeRoot"
            if not os.statvfs(root).f_flag & os.ST_RDONLY:
                raise ValueError("Catalog generation requires a read-only runtime mount")
            inventory = catalog_refresh.Inventory(root, prep.sysroot_arch(DARLING))
            if previous is not None and catalog_refresh.reuse(previous, Path(tmp), root, inventory):
                indexes = Path(tmp)
                catalog = indexes / "catalog"
            else:
                catalog = generate_catalog(out, Path(tmp))
        prep.prepare_runtime(
            out_dir=out,
            runtime_root=out / "RuntimeRoot",
            coresim_root=coresim if coresim.exists() else None,
            catalog_dir=catalog,
            verified_indexes=indexes,
            inventory=inventory if inventory and inventory.fingerprint is None else None,
            dyld_cache_dir=cache if cache.is_dir() else None,
            image=image,
            engine=engine,
            # The disk floor was checked immediately before extraction.
            min_free_gib=1,
            worker=prep.ImageInputs(
                image_id,
                DARLING,
                Path("/usr/local/libexec/xsim/sim-system"),
                Path("/input/iokit-power-bridge"),
                Path("/opt/xsim/prebuilt/xsim-appctl"),
            ),
        )
    if inventory is not None:
        catalog_refresh.publish(out, inventory)


def build_shared_cache(runtime: Path, cache: Path) -> None:
    """Run Apple's cache builder in Darling. Its many warnings are shown only if it fails."""
    prep.check_disk_floor(cache, CACHE_FREE_GIB)
    arch = prep.sysroot_arch(DARLING)
    print("Building the shared library cache...", file=sys.stderr)
    run = subprocess.run(
        ["bash", "-c", prep.dyld_cache_script(arch, darling_root=DARLING, verbose=False)],
        env={**os.environ, "DPREFIX": prep.DYLD_CACHE_PREFIX, "DSERVER_LOG_LEVEL": "warning"},
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
        text=True,
        errors="replace",
        check=False,
    )
    if run.returncode != 0:
        print("\n".join(run.stdout.splitlines()[-15:]), file=sys.stderr)
        raise SystemExit(f"The shared library cache builder failed with exit code {run.returncode}")
    prep.verify_dyld_cache_dir(cache)
    prep.verify_dyld_cache_matches_runtime(cache, runtime, arch)


def translate_shared_cache(cache: Path) -> None:
    """Translate the recorded parts of an ARM64 cache with the loader of this image."""
    prep.check_disk_floor(cache, TRANSLATIONS_FREE_GIB)
    loader = DARLING / "usr/libexec/darling/mldr"
    run = subprocess.run([str(loader), "--translate-arm64-shared-cache", str(cache)], stdout=sys.stderr, check=False)
    if run.returncode != 0:
        raise SystemExit(f"The loader failed with exit code {run.returncode}")


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("phase", choices=["unpack", "host-libraries", "dyld-cache", "translate-cache", "prepare"])
    parser.add_argument("engine", choices=["podman", "docker"])
    parser.add_argument("image")
    parser.add_argument("image_id")
    parser.add_argument("--generate-catalog", action="store_true")
    args = parser.parse_args()
    if args.phase == "unpack":
        prep.check_disk_floor(UNPACK, UNPACK_FREE_GIB)
        subprocess.run(["bash", "-c", prep.UNPACK_SCRIPT], check=True)
        prep.make_tree_readonly(UNPACK)
        return
    if args.phase == "host-libraries":
        print(json.dumps(prep.image_host_libraries(DARLING, prep.sysroot_arch(DARLING))))
        return
    if args.phase == "dyld-cache":
        build_shared_cache(RUNTIME, CACHE)
        return
    if args.phase == "translate-cache":
        translate_shared_cache(CACHE)
        return
    catalog = None if args.generate_catalog else Path("/input/catalog")
    previous = Path("/input/previous") if os.environ.get("XSIM_REFRESH") == "1" else None
    prepare(OUTPUT, catalog, args.engine, args.image, args.image_id, previous)


if __name__ == "__main__":
    main()
