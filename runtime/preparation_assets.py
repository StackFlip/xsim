"""Build-time inventory shared by OCI and compatibility host packages."""

from pathlib import Path

MODULES = (
    "__init__.py",
    "prepare_worker.py",
    "catalog_refresh.py",
    "prepare_runtime.py",
    "common.py",
    "coresim_archive.py",
    "device_types.py",
    "adhoc_codesign.py",
    "phase_g_webinspector_bridge.py",
    "phase_g_xcuitest_bridge.py",
    "phase_h_net_bridge.py",
    "xsim_appctl.m",
)


def sources(root: Path) -> list[Path]:
    paths = [root / "runtime" / name for name in MODULES]
    for group in ("kernel", "display"):
        paths.extend(sorted((root / "adapters" / group).glob("*.[chm]")))
    for path in paths:
        if path.is_symlink() or not path.is_file():
            raise ValueError(f"Expected regular preparation source: {path}")
    return paths
