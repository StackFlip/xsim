"""Offline entry point inside the preparation-capable runtime image."""

import argparse
import os
import shutil
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from runtime import prepare_runtime as prep  # noqa: E402

OUTPUT = Path("/output")
UNPACK = Path("/var/lib/xsim/unpack")


def generate_catalog(out: Path) -> Path:
    """Use only the read-only runtime and the independent Apple root pin in the image."""
    root = out / "RuntimeRoot"
    if not os.statvfs(root).f_flag & os.ST_RDONLY:
        raise ValueError("Catalog generation requires a read-only runtime mount")
    from xsim_catalog import signature_catalog

    dest = out / ".generated-catalog"
    print("Verifying runtime executables and generating the signature catalog...", file=sys.stderr)
    counts = signature_catalog.prepare(root, dest)
    print(f"Catalog verdicts: {counts}", file=sys.stderr)
    return dest


def prepare(out: Path, catalog: Path | None, engine: str, image: str, image_id: str) -> None:
    if catalog is not None and not (catalog / "server.v2.tsv").is_file():
        raise FileNotFoundError("Explicit catalog lacks server.v2.tsv")
    cache = Path("/input/dyld")
    generated = None
    if catalog is None:
        generated = generate_catalog(out)
        catalog = generated
    try:
        prep.prepare_runtime(
            out_dir=out,
            runtime_root=out / "RuntimeRoot",
            coresim_root=Path("/input/coresim"),
            catalog_dir=catalog,
            dyld_cache_dir=cache if cache.is_dir() else None,
            image=image,
            engine=engine,
            # The disk floor was checked immediately before extraction.
            min_free_gib=1,
            worker=prep.ImageInputs(
                image_id,
                Path("/usr/libexec/darling"),
                Path("/usr/local/libexec/xsim/sim-system"),
                Path("/input/iokit-power-bridge"),
                Path("/opt/xsim/prebuilt/xsim-appctl"),
            ),
        )
    finally:
        if generated is not None:
            shutil.rmtree(generated)


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("phase", choices=["unpack", "prepare"])
    parser.add_argument("engine", choices=["podman", "docker"])
    parser.add_argument("image")
    parser.add_argument("image_id")
    parser.add_argument("--generate-catalog", action="store_true")
    args = parser.parse_args()
    if args.phase == "unpack":
        prep.check_disk_floor(UNPACK, prep.DEFAULT_MIN_FREE_GIB)
        subprocess.run(["bash", "-c", prep.UNPACK_SCRIPT], check=True)
        prep.make_tree_readonly(UNPACK)
        return
    catalog = None if args.generate_catalog else Path("/input/catalog")
    prepare(OUTPUT, catalog, args.engine, args.image, args.image_id)


if __name__ == "__main__":
    main()
