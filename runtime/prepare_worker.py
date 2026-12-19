"""Offline entry point inside the preparation-capable runtime image."""

import argparse
import subprocess
import sys
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[1]))
from runtime import prepare_runtime as prep  # noqa: E402

OUTPUT = Path("/output")
UNPACK = Path("/var/lib/xsim/unpack")


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("phase", choices=["unpack", "prepare"])
    parser.add_argument("engine", choices=["podman", "docker"])
    parser.add_argument("image")
    parser.add_argument("image_id")
    args = parser.parse_args()
    if args.phase == "unpack":
        prep.check_disk_floor(UNPACK, prep.DEFAULT_MIN_FREE_GIB)
        subprocess.run(["bash", "-c", prep.UNPACK_SCRIPT], check=True)
        prep.make_tree_readonly(UNPACK)
        return
    cache = Path("/input/dyld")
    prep.prepare_runtime(
        out_dir=OUTPUT,
        runtime_root=OUTPUT / "RuntimeRoot",
        coresim_root=Path("/input/coresim"),
        catalog_dir=Path("/input/catalog"),
        dyld_cache_dir=cache if cache.is_dir() else None,
        image=args.image,
        engine=args.engine,
        # The disk floor was checked immediately before extraction.
        min_free_gib=1,
        worker=prep.ImageInputs(
            args.image_id,
            Path("/usr/libexec/darling"),
            Path("/usr/local/libexec/xsim/sim-system"),
            Path("/input/iokit-power-bridge"),
        ),
    )


if __name__ == "__main__":
    main()
