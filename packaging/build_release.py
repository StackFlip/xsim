#!/usr/bin/env python3
"""Deterministic release packaging, Ed25519 manifest signing, OCI export, and verification."""

from __future__ import annotations

import argparse
import base64
import gzip
import hashlib
import json
import os
import re
import shutil
import struct
import subprocess
import sys
import tarfile
import tempfile
import tomllib
from collections.abc import Sequence
from datetime import UTC, datetime
from pathlib import Path
from typing import Any, NamedTuple
from urllib.parse import urlsplit

REPO_ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO_ROOT))
from runtime import preparation_assets, prepare_runtime  # noqa: E402

PINS_DIR = REPO_ROOT / "pins"
FORKS_TOML_PATH = PINS_DIR / "forks.toml"
OCI_TOML_PATH = PINS_DIR / "oci.toml"
PACKAGING_DIR = REPO_ROOT / "packaging"

HOST_BINARIES: tuple[str, ...] = ("xsim", "xsim-serve", "xsim-viewer", "xsim-gpud")
ALLOWED_LDD_PREFIXES: tuple[str, ...] = (
    "linux-vdso.so",
    "libc.so.",
    "libm.so.",
    "libgcc_s.so.",
    "ld-linux-x86-64.so.",
)
ELF_MAGIC = b"\x7fELF"
ELF_CLASS_64 = 2
ELF_DATA_LSB = 1
ELF_MACHINE_X86_64 = 62
DISALLOWED_APPLE_SUFFIXES: tuple[str, ...] = (".dmg", ".xip")
LDD_PATH_RE = re.compile(r"=>\s+(\S+)")
LOWER_HEX64_RE = re.compile(r"^[0-9a-f]{64}$")


def sha256_file(path: Path) -> str:
    """Return lowercase hex SHA-256 of `path`."""
    h = hashlib.sha256()
    with path.open("rb") as f:
        while chunk := f.read(1024 * 1024):
            h.update(chunk)
    return h.hexdigest()


def run_checked(cmd: Sequence[str], *, cwd: Path | None = None) -> subprocess.CompletedProcess[str]:
    """Run subprocess command and raise with captured output on failure."""
    res = subprocess.run(list(cmd), cwd=cwd, capture_output=True, text=True, check=False)
    if res.returncode != 0:
        raise RuntimeError(
            f"command {' '.join(cmd)} failed (rc={res.returncode}):\n{res.stderr.strip() or res.stdout.strip()}"
        )
    return res


def _workspace_version() -> str:
    with (REPO_ROOT / "Cargo.toml").open("rb") as cargo:
        return tomllib.load(cargo)["workspace"]["package"]["version"]


def _release_version(version: str) -> str:
    expected = _workspace_version()
    if version != expected:
        raise ValueError(f"release version {version!r} != workspace version {expected!r}")
    return expected


def debian_version(version: str) -> str:
    """Convert upstream version (e.g. `0.1.0-dev`) into a valid Debian package version."""
    return version.strip().replace("-", "~")


def validate_url_not_apple(url: str) -> None:
    """Ensure a release URL is HTTPS/loopback HTTP and never references Apple `.dmg`/`.xip` archives."""
    parts = urlsplit(url.strip())
    is_https = parts.scheme == "https"
    is_loopback = parts.scheme == "http" and parts.hostname in ("127.0.0.1", "localhost", "::1")
    if not (is_https or is_loopback):
        raise ValueError(f"disallowed release URL scheme/host: {url!r}")
    clean_path = parts.path.lower()
    if clean_path.endswith(DISALLOWED_APPLE_SUFFIXES):
        raise ValueError(f"disallowed Apple archive URL (ADR-0001): {url!r}")


def validate_digest_and_size(sha256: str, size_bytes: int, label: str) -> None:
    """Reject placeholder hashes (>= 48 leading zeros) or trivial byte counts."""
    if not LOWER_HEX64_RE.match(sha256):
        raise ValueError(f"{label}: invalid sha256 {sha256!r}")
    if sha256.startswith("0" * 48):
        raise ValueError(f"{label}: placeholder sha256 rejected ({sha256})")
    if size_bytes <= 1:
        raise ValueError(f"{label}: placeholder size rejected ({size_bytes} bytes)")


def verify_elf_x86_64(bin_path: Path) -> None:
    """Verify ELF64 little-endian x86_64 header on a compiled binary."""
    with bin_path.open("rb") as f:
        hdr = f.read(20)
    if len(hdr) < 20 or hdr[:4] != ELF_MAGIC:
        raise RuntimeError(f"{bin_path} is not a valid ELF binary")
    ei_class, ei_data = hdr[4], hdr[5]
    if ei_class != ELF_CLASS_64 or ei_data != ELF_DATA_LSB:
        raise RuntimeError(f"{bin_path} must be ELF64 little-endian (class={ei_class}, data={ei_data})")
    e_machine = struct.unpack_from("<H", hdr, 18)[0]
    if e_machine != ELF_MACHINE_X86_64:
        raise RuntimeError(f"{bin_path} e_machine={e_machine}, expected {ELF_MACHINE_X86_64} (x86_64)")


def parse_ldd_libs(ldd_stdout: str) -> list[str]:
    """Parse shared library basenames referenced in `ldd` output."""
    libs: list[str] = []
    for raw_line in ldd_stdout.splitlines():
        line = raw_line.strip()
        if not line or line in ("not a dynamic executable", "statically linked"):
            continue
        first_tok = line.split()[0]
        if first_tok == "=>" or "not found" in line:
            raise RuntimeError(f"unresolved shared library in ldd output: {line}")
        m = LDD_PATH_RE.search(line)
        target = m.group(1) if m else first_tok
        if target.startswith("("):
            continue
        libs.append(Path(target).name)
    return libs


def verify_ldd_allowlist(bin_path: Path, allowed_prefixes: Sequence[str] = ALLOWED_LDD_PREFIXES) -> list[str]:
    """Verify `bin_path` links only standard glibc/libgcc/libm runtime libraries."""
    verify_elf_x86_64(bin_path)
    res = run_checked(["ldd", str(bin_path)])
    libs = parse_ldd_libs(res.stdout)
    disallowed = [name for name in libs if not any(name.startswith(pref) for pref in allowed_prefixes)]
    if disallowed:
        raise RuntimeError(f"{bin_path} links disallowed shared libraries: {disallowed}")
    return libs


def inspect_tarball_safety(tar_path: Path) -> list[str]:
    """Reject absolute paths, `..` traversal, symlinks, hardlinks, or special devices in tar archives."""
    names: list[str] = []
    seen: set[str] = set()
    with tarfile.open(tar_path, "r:*") as tf:
        for member in tf.getmembers():
            name = member.name
            if name.startswith("/") or "\\" in name:
                raise RuntimeError(f"unsafe tarball member path: {name!r}")
            parts = Path(name).parts
            if ".." in parts:
                raise RuntimeError(f"unsafe traversal in tarball member: {name!r}")
            if not (member.isreg() or member.isdir()):
                raise RuntimeError(f"disallowed tarball member type ({member.type!r}): {name!r}")
            if name in seen:
                raise RuntimeError(f"duplicate tarball member: {name!r}")
            seen.add(name)
            names.append(name)
    return names


def _add_deterministic_file(tf: tarfile.TarFile, arcname: str, src: Path, mode: int) -> None:
    info = tarfile.TarInfo(name=arcname)
    info.mode = mode
    info.mtime = 0
    info.uid = 0
    info.gid = 0
    info.uname = "root"
    info.gname = "root"
    with src.open("rb") as stream:
        info.size = os.fstat(stream.fileno()).st_size
        tf.addfile(info, stream)


def _write_deterministic_tar_gz(entries: list[tuple[str, Path, int]], out_path: Path) -> None:
    out_path.parent.mkdir(parents=True, exist_ok=True)
    tmp_path = out_path.with_name(f".{out_path.name}.tmp.{os.getpid()}")
    with (
        tmp_path.open("wb") as raw_out,
        gzip.GzipFile(filename="", mode="wb", fileobj=raw_out, mtime=0) as gz,
        tarfile.open(fileobj=gz, mode="w") as tf,
    ):
        for arcname, src, mode in sorted(entries, key=lambda item: item[0]):
            _add_deterministic_file(tf, arcname, src, mode)
    tmp_path.replace(out_path)


def cmd_keygen(args: argparse.Namespace) -> int:
    """Generate an Ed25519 keypair via OpenSSL CLI for release manifest signing."""
    out_dir: Path = args.out_dir.resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    priv = out_dir / "release.key"
    pub = out_dir / "release.pub.pem"
    pub_b64 = out_dir / "release.pubkey.b64"
    for p in (priv, pub, pub_b64):
        if p.exists() and not args.force:
            raise FileExistsError(f"refusing to overwrite existing key file {p} (pass --force)")

    run_checked(["openssl", "genpkey", "-algorithm", "ED25519", "-out", str(priv)])
    priv.chmod(0o600)
    run_checked(["openssl", "pkey", "-in", str(priv), "-pubout", "-out", str(pub)])
    der_res = subprocess.run(
        ["openssl", "pkey", "-pubin", "-in", str(pub), "-outform", "DER"],
        capture_output=True,
        check=True,
    )
    pub_b64.write_text(base64.b64encode(der_res.stdout).decode("ascii") + "\n", encoding="utf-8")
    print(json.dumps({"private_key": str(priv), "public_key": str(pub), "public_key_b64": str(pub_b64)}, indent=2))
    return 0


def _preparation_entries(work: Path) -> list[tuple[str, Path, int]]:
    """Keep the host helper available when using older images without a worker."""
    bridge = work / "iokit-power-bridge"
    prepare_runtime.compile_iokit_power_bridge(bridge)
    verify_elf_x86_64(bridge)
    entries = [("share/xsim/iokit-power-bridge", bridge, 0o755)]
    for source in preparation_assets.sources(REPO_ROOT):
        entries.append((f"share/xsim/{source.relative_to(REPO_ROOT)}", source, 0o644))
    return entries


def _collect_host_payload_entries(target_dir: Path) -> list[tuple[str, Path, int]]:
    entries: list[tuple[str, Path, int]] = []
    for binary in HOST_BINARIES:
        bin_path = target_dir / binary
        if not bin_path.is_file():
            raise FileNotFoundError(f"missing release binary: {bin_path}")
        verify_ldd_allowlist(bin_path)
        entries.append((f"bin/{binary}", bin_path, 0o755))

    entries.append(("share/xsim/pins/forks.toml", FORKS_TOML_PATH, 0o644))
    entries.append(("share/xsim/pins/oci.toml", OCI_TOML_PATH, 0o644))
    for lic_name, src in (
        ("LICENSE-MIT", REPO_ROOT / "LICENSE-MIT"),
        ("LICENSE-APACHE", REPO_ROOT / "LICENSE-APACHE"),
        ("LICENSE-GPL-3.0-NOTICE.txt", PACKAGING_DIR / "LICENSE-GPL-3.0-NOTICE.txt"),
    ):
        entries.append((f"share/xsim/licenses/{lic_name}", src, 0o644))

    compat_md = REPO_ROOT / "docs" / "compatibility-matrix.md"
    if compat_md.is_file():
        entries.append(("share/xsim/docs/compatibility-matrix.md", compat_md, 0o644))

    for rel in (
        "debian/control.in",
        "rpm/xsim.spec.in",
        "arch/PKGBUILD.in",
        "polkit/dev.stackflip.xsim.policy",
    ):
        entries.append((f"share/xsim/packaging/{rel}", PACKAGING_DIR / rel, 0o644))
    return entries


def cmd_package_host(args: argparse.Namespace) -> int:
    """Build deterministic `xsim-<version>-linux-x86_64.tar.gz` host tarball."""
    version = _release_version(args.version)
    entries = _collect_host_payload_entries(args.target_dir.resolve())
    tar_name = f"xsim-{version}-linux-x86_64.tar.gz"
    tar_path = args.out_dir.resolve() / tar_name
    with tempfile.TemporaryDirectory(prefix="xsim-power-") as tmp:
        entries.extend(_preparation_entries(Path(tmp)))
        _write_deterministic_tar_gz(entries, tar_path)
    members = inspect_tarball_safety(tar_path)
    info = {
        "filename": tar_name,
        "path": str(tar_path),
        "sha256": sha256_file(tar_path),
        "bytes": tar_path.stat().st_size,
        "member_count": len(members),
    }
    print(json.dumps(info, indent=2))
    return 0


def cmd_package_deb(args: argparse.Namespace) -> int:
    """Build `xsim_<deb-ver>_amd64.deb` with `podman | docker.io` dependency metadata."""
    version = _release_version(args.version)
    deb_ver = debian_version(version)
    target_dir = args.target_dir.resolve()
    out_dir = args.out_dir.resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    deb_name = f"xsim_{deb_ver}_amd64.deb"
    deb_path = out_dir / deb_name

    with tempfile.TemporaryDirectory(prefix="xsim-deb-") as tmp:
        stage = Path(tmp) / "pkg"
        usr_bin = stage / "usr/bin"
        polkit_dir = stage / "usr/share/polkit-1/actions"
        doc_dir = stage / "usr/share/doc/xsim"
        debian_dir = stage / "DEBIAN"
        for d in (usr_bin, polkit_dir, doc_dir, debian_dir):
            d.mkdir(parents=True, exist_ok=True)
            d.chmod(0o755)

        for binary in HOST_BINARIES:
            src = target_dir / binary
            verify_ldd_allowlist(src)
            dst = usr_bin / binary
            shutil.copy2(src, dst)
            dst.chmod(0o755)

        for rel, src, mode in _preparation_entries(Path(tmp)):
            dst = stage / "usr" / rel
            dst.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(src, dst)
            dst.chmod(mode)

        polkit_dst = polkit_dir / "dev.stackflip.xsim.policy"
        shutil.copy2(PACKAGING_DIR / "polkit/dev.stackflip.xsim.policy", polkit_dst)
        polkit_dst.chmod(0o644)

        shutil.copy2(PACKAGING_DIR / "LICENSE-GPL-3.0-NOTICE.txt", doc_dir / "copyright")
        (doc_dir / "copyright").chmod(0o644)
        for src_doc in (
            REPO_ROOT / "LICENSE-MIT",
            REPO_ROOT / "LICENSE-APACHE",
            REPO_ROOT / "docs/compatibility-matrix.md",
        ):
            if src_doc.is_file():
                dst_doc = doc_dir / src_doc.name
                shutil.copy2(src_doc, dst_doc)
                dst_doc.chmod(0o644)

        control_tpl = (PACKAGING_DIR / "debian/control.in").read_text(encoding="utf-8")
        control_rendered = control_tpl.replace("@VERSION@", deb_ver)
        (debian_dir / "control").write_text(control_rendered, encoding="utf-8")
        (debian_dir / "control").chmod(0o644)

        run_checked(["dpkg-deb", "--root-owner-group", "--build", str(stage), str(deb_path)])

    deb_info = run_checked(["dpkg-deb", "--info", str(deb_path)]).stdout
    if "podman | docker.io" not in deb_info:
        raise RuntimeError(f"built .deb missing expected 'podman | docker.io' Depends:\n{deb_info}")
    print(
        json.dumps(
            {
                "filename": deb_name,
                "path": str(deb_path),
                "deb_version": deb_ver,
                "sha256": sha256_file(deb_path),
                "bytes": deb_path.stat().st_size,
            },
            indent=2,
        )
    )
    return 0


def _append_git_archive(output: tarfile.TarFile, repo: Path, prefix: str, scratch: Path, *paths: str) -> None:
    archive = scratch / "snapshot.tar"
    run_checked(
        [
            "git",
            "-C",
            str(repo),
            "archive",
            "--format=tar",
            f"--prefix={prefix}",
            "-o",
            str(archive),
            "HEAD",
            "--",
            *paths,
        ]
    )
    with tarfile.open(archive, "r") as snapshot:
        for member in snapshot:
            # Git emits empty directories for gitlinks, including the lzfse mount point.
            if member.isdir():
                continue
            member.mtime = member.uid = member.gid = 0
            member.uname = member.gname = "root"
            output.addfile(member, snapshot.extractfile(member) if member.isfile() else None)


def _require_clean(repo: Path, *paths: str) -> None:
    dirty = run_checked(["git", "-C", str(repo), "status", "--porcelain", "--untracked-files=all", "--", *paths])
    if dirty.stdout:
        raise RuntimeError(f"{repo} has dirty working tree:\n{dirty.stdout.strip()}")


def _archive_fork(
    output: tarfile.TarFile, repo: Path, pin: dict[str, str], root_prefix: str, scratch: Path
) -> dict[str, Any]:
    if not repo.is_dir():
        raise FileNotFoundError(f"missing fork checkout: {repo}")
    name, expected = pin["name"], pin["commit"]
    head = run_checked(["git", "-C", str(repo), "rev-parse", "HEAD"]).stdout.strip()
    if head != expected:
        raise RuntimeError(f"fork {name} HEAD {head} != pinned {expected}")
    _require_clean(repo)
    prefix = f"{root_prefix}/forks/{name}-{expected[:12]}"
    _append_git_archive(output, repo, f"{prefix}/", scratch)
    entry: dict[str, Any] = {
        key: pin[key] for key in ("name", "repo", "upstream", "branch", "tag", "commit", "license")
    }
    entry["archive_prefix"] = prefix
    if name == "darling":
        tree = run_checked(["git", "-C", str(repo), "ls-tree", "-r", "HEAD"])
        submodules = {}
        for line in tree.stdout.splitlines():
            if line.startswith("160000 commit "):
                info, path = line.split("\t", 1)
                submodules[path] = info.split()[-1]
        entry["submodules"] = submodules
    if name == "apfs-fuse":
        lzfse = repo / "3rdparty/lzfse"
        if (lzfse / ".git").exists():
            _require_clean(lzfse)
            _append_git_archive(output, lzfse, f"{prefix}/3rdparty/lzfse/", scratch)
    return entry


def cmd_package_gpl_source(args: argparse.Namespace) -> int:
    """Archive all 8 pinned StackFlip GPL/APSL/BSD forks + adapters into `.tar.zst`."""
    forks_data = tomllib.loads(FORKS_TOML_PATH.read_text(encoding="utf-8"))
    milestone = str(forks_data["milestone"])
    forks: list[dict[str, Any]] = list(forks_data["forks"])
    forks_dir: Path = args.forks_dir.resolve()
    out_dir: Path = args.out_dir.resolve()
    out_dir.mkdir(parents=True, exist_ok=True)

    root_prefix = f"xsim-gpl-source-{milestone}"
    tar_path = out_dir / f"{root_prefix}.tar"
    zst_path = out_dir / f"{root_prefix}.tar.zst"
    _require_clean(REPO_ROOT, "adapters", "oci")

    with tempfile.TemporaryDirectory(prefix="xsim-gpl-src-") as tmp:
        tmp_dir = Path(tmp)
        with tarfile.open(tar_path, "w") as out_tf:
            manifest_entries = [
                _archive_fork(out_tf, forks_dir / pin["name"], pin, root_prefix, tmp_dir) for pin in forks
            ]
            _append_git_archive(
                out_tf,
                REPO_ROOT,
                f"{root_prefix}/",
                tmp_dir,
                "adapters",
                "oci",
                "crates/xsim-gpud",
                "Cargo.toml",
                "Cargo.lock",
            )
            _add_deterministic_file(out_tf, f"{root_prefix}/pins/forks.toml", FORKS_TOML_PATH, 0o644)
            _add_deterministic_file(out_tf, f"{root_prefix}/pins/oci.toml", OCI_TOML_PATH, 0o644)
            _add_deterministic_file(
                out_tf,
                f"{root_prefix}/LICENSE-GPL-3.0-NOTICE.txt",
                PACKAGING_DIR / "LICENSE-GPL-3.0-NOTICE.txt",
                0o644,
            )

    if zst_path.exists():
        zst_path.unlink()
    run_checked(["zstd", "-3", "-f", "--rm", str(tar_path), "-o", str(zst_path)])

    gpl_manifest = {
        "schema_version": 1,
        "milestone": milestone,
        "archive_filename": zst_path.name,
        "sha256": sha256_file(zst_path),
        "bytes": zst_path.stat().st_size,
        "fork_count": len(manifest_entries),
        "forks": manifest_entries,
    }
    manifest_path = out_dir / "gpl-source-manifest.json"
    manifest_path.write_text(json.dumps(gpl_manifest, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(gpl_manifest, indent=2))
    return 0


def _read_oci_archive_metadata(archive_path: Path) -> tuple[str, list[str], list[str]]:
    """Read the config digest, uncompressed diff IDs, and ordered layer media types in one pass."""
    with tarfile.open(archive_path, "r") as tf:
        index_member = tf.extractfile("index.json")
        if index_member is None:
            raise RuntimeError(f"OCI archive {archive_path} missing index.json")
        index_doc = json.loads(index_member.read().decode("utf-8"))
        manifest_digest = str(index_doc["manifests"][0]["digest"])
        manifest_blob_name = "blobs/" + manifest_digest.replace(":", "/", 1)
        manifest_member = tf.extractfile(manifest_blob_name)
        if manifest_member is None:
            raise RuntimeError(f"OCI archive {archive_path} missing manifest blob {manifest_blob_name}")
        manifest_doc = json.loads(manifest_member.read().decode("utf-8"))
        layer_media_types = [str(layer["mediaType"]) for layer in manifest_doc.get("layers", [])]
        config_digest = str(manifest_doc["config"]["digest"])
        config_blob_name = "blobs/" + config_digest.replace(":", "/", 1)
        config_member = tf.extractfile(config_blob_name)
        if config_member is None:
            raise RuntimeError(f"OCI archive {archive_path} missing config blob {config_blob_name}")
        config_doc = json.loads(config_member.read().decode("utf-8"))
        diff_ids = [str(x) for x in config_doc.get("rootfs", {}).get("diff_ids", [])]
        return config_digest, diff_ids, layer_media_types


def _read_oci_archive_config_digest_and_layers(archive_path: Path) -> tuple[str, list[str]]:
    """Return the image identity and rootfs diff IDs independent of layer compression."""
    config_digest, diff_ids, _ = _read_oci_archive_metadata(archive_path)
    return config_digest, diff_ids


def _load_podman_image_into_docker(local_tag: str, archive_diff_ids: list[str]) -> str:
    """Stream `podman save --format docker-archive` into `docker load` and verify layer diff IDs."""
    with subprocess.Popen(
        ["podman", "save", "--format", "docker-archive", local_tag],
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    ) as save_proc:
        if save_proc.stdout is None:
            raise RuntimeError("podman save stdout pipe unavailable")
        with subprocess.Popen(
            ["docker", "load"],
            stdin=save_proc.stdout,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
        ) as load_proc:
            save_proc.stdout.close()
            load_out_b, load_err_b = load_proc.communicate()
            load_rc = load_proc.returncode
        save_err_b = save_proc.stderr.read() if save_proc.stderr is not None else b""
        save_rc = save_proc.wait()
        if save_rc != 0:
            raise RuntimeError(
                f"podman save --format docker-archive {local_tag} failed (rc={save_rc}): "
                f"{save_err_b.decode('utf-8', 'replace').strip()}"
            )
        load_out = load_out_b.decode("utf-8", "replace")
        load_err = load_err_b.decode("utf-8", "replace")
        if load_rc != 0:
            raise RuntimeError(f"docker load failed (rc={load_rc}): {(load_err or load_out).strip()}")

    id_match = re.search(r"Loaded image ID:\s*(sha256:[0-9a-f]{64})", load_out)
    tag_probe = subprocess.run(["docker", "image", "inspect", local_tag], capture_output=True, text=True, check=False)
    if tag_probe.returncode != 0:
        if not id_match:
            raise RuntimeError(f"docker load succeeded but tag {local_tag} missing: {load_out}")
        run_checked(["docker", "tag", id_match.group(1), local_tag])
    docker_doc = json.loads(run_checked(["docker", "image", "inspect", local_tag]).stdout)[0]
    docker_loaded_id = str(docker_doc["Id"])
    docker_layers = [str(x) for x in docker_doc.get("RootFS", {}).get("Layers", [])]
    if docker_layers != archive_diff_ids:
        raise RuntimeError(f"Docker rootfs layers {docker_layers} != OCI archive {archive_diff_ids}")
    return docker_loaded_id


def cmd_export_oci(args: argparse.Namespace) -> int:
    """Export pinned OCI image from Podman and optionally verify loading into Docker."""
    oci_pin = tomllib.loads(OCI_TOML_PATH.read_text(encoding="utf-8"))
    local_tag = str(oci_pin["local_tag"])
    tag = str(oci_pin["tag"])
    pinned_digest = str(oci_pin["digest"])
    pinned_id = str(oci_pin["image_id"])

    inspect_raw = run_checked(["podman", "image", "inspect", local_tag]).stdout
    inspected = json.loads(inspect_raw)[0]
    actual_id = str(inspected["Id"]).removeprefix("sha256:")
    if actual_id != pinned_id:
        raise RuntimeError(f"Podman {local_tag} image_id {actual_id} != pinned {pinned_id}")
    digest_candidates = {str(inspected.get("Digest", ""))} | {
        d.split("@", 1)[-1] for d in inspected.get("RepoDigests", [])
    }
    if pinned_digest not in digest_candidates:
        raise RuntimeError(f"Podman {local_tag} digests {sorted(digest_candidates)} missing pinned {pinned_digest}")

    out_dir: Path = args.out_dir.resolve()
    out_dir.mkdir(parents=True, exist_ok=True)
    archive_name = f"xsim-runtime-{tag}-oci.tar"
    archive_path = out_dir / archive_name
    if archive_path.exists():
        archive_path.unlink()
    compression = args.compression
    if compression == "zstd":
        destination = f"oci-archive:{archive_path}:{local_tag}"
        run_checked(["podman", "push", "--compression-format", "zstd", "--force-compression", local_tag, destination])
    else:
        run_checked(["podman", "save", "--format", "oci-archive", "-o", str(archive_path), local_tag])

    config_digest, archive_diff_ids, layer_media_types = _read_oci_archive_metadata(archive_path)
    docker_loaded_id = _load_podman_image_into_docker(local_tag, archive_diff_ids) if args.load_docker else None

    receipt = {
        "schema_version": 1,
        "local_tag": local_tag,
        "repository": str(oci_pin["repository"]),
        "tag": tag,
        "digest": pinned_digest,
        "image_id": pinned_id,
        "config_digest": config_digest,
        "rootfs_diff_ids": archive_diff_ids,
        "compression": compression,
        "layer_media_types": layer_media_types,
        "archive_filename": archive_name,
        "sha256": sha256_file(archive_path),
        "bytes": archive_path.stat().st_size,
        "docker_loaded": bool(args.load_docker),
        "docker_loaded_id": docker_loaded_id,
    }
    (out_dir / "oci-export.json").write_text(json.dumps(receipt, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(receipt, indent=2))
    return 0


def _sign_ed25519(file_path: Path, secret_key: Path, sig_out: Path) -> None:
    with tempfile.NamedTemporaryFile(delete=False) as raw_sig:
        raw_sig_path = Path(raw_sig.name)
    try:
        run_checked(
            [
                "openssl",
                "pkeyutl",
                "-sign",
                "-inkey",
                str(secret_key),
                "-rawin",
                "-in",
                str(file_path),
                "-out",
                str(raw_sig_path),
            ]
        )
        sig_out.write_text(base64.b64encode(raw_sig_path.read_bytes()).decode("ascii") + "\n", encoding="utf-8")
    finally:
        raw_sig_path.unlink(missing_ok=True)


def _verify_ed25519(file_path: Path, public_key: Path, sig_path: Path) -> None:
    raw_sig = base64.b64decode(sig_path.read_text(encoding="utf-8").strip(), validate=True)
    with tempfile.NamedTemporaryFile(delete=False) as raw_sig_file:
        raw_sig_file.write(raw_sig)
        raw_sig_tmp = Path(raw_sig_file.name)
    try:
        run_checked(
            [
                "openssl",
                "pkeyutl",
                "-verify",
                "-pubin",
                "-inkey",
                str(public_key),
                "-rawin",
                "-in",
                str(file_path),
                "-sigfile",
                str(raw_sig_tmp),
            ]
        )
    finally:
        raw_sig_tmp.unlink(missing_ok=True)


class _ReleaseFiles(NamedTuple):
    host: Path
    deb: Path
    gpl: Path
    gpl_manifest: Path
    oci: Path


def _release_files(dist: Path, version: str, milestone: str, oci_tag: str) -> _ReleaseFiles:
    return _ReleaseFiles(
        dist / f"xsim-{version}-linux-x86_64.tar.gz",
        dist / f"xsim_{debian_version(version)}_amd64.deb",
        dist / f"xsim-gpl-source-{milestone}.tar.zst",
        dist / "gpl-source-manifest.json",
        dist / f"xsim-runtime-{oci_tag}-oci.tar",
    )


def _oci_identity(pin: dict[str, Any]) -> dict[str, str]:
    fields = ("repository", "tag", "local_tag", "digest", "image_id", "platform")
    return {**{key: pin[key] for key in fields}, "pinned_ref": f"{pin['repository']}@{pin['digest']}"}


def cmd_build_manifest(args: argparse.Namespace) -> int:
    """Build signed `xsim-release-manifest.json` and `SHA256SUMS` aligned with `xtoolbox` Stage 3.1."""
    version = _release_version(args.version)
    base_url = str(args.release_base_url).strip().rstrip("/")
    validate_url_not_apple(base_url)

    dist_dir: Path = args.dist_dir.resolve()
    secret_key: Path = args.secret_key.resolve()
    forks_data = tomllib.loads(FORKS_TOML_PATH.read_text(encoding="utf-8"))
    oci_pin = tomllib.loads(OCI_TOML_PATH.read_text(encoding="utf-8"))
    milestone = str(forks_data["milestone"])
    files = _release_files(dist_dir, version, milestone, oci_pin["tag"])
    for req in files:
        if not req.is_file():
            raise FileNotFoundError(f"missing required release artifact in {dist_dir}: {req.name}")

    # Both signed documents describe the same bytes. Verification independently
    # re-reads each artifact after signing.
    digests = {path: sha256_file(path) for path in files}

    def _asset_obj(path: Path) -> dict[str, Any]:
        digest = digests[path]
        size = path.stat().st_size
        url = f"{base_url}/{path.name}"
        validate_url_not_apple(url)
        validate_digest_and_size(digest, size, path.name)
        return {"filename": path.name, "url": url, "sha256": digest, "bytes": size}

    gpl_manifest = json.loads(files.gpl_manifest.read_text(encoding="utf-8"))
    manifest = {
        "schema_version": 1,
        "version": version,
        "milestone": milestone,
        "generated_at_utc": datetime.now(UTC).isoformat(),
        "distro_deps": {
            "debian_depends": "libc6, podman | docker.io",
            "rpm_requires": "(podman or docker-ce or moby-engine)",
            "arch_depends": ["glibc"],
            "arch_optdepends": ["podman", "docker"],
            "polkit_action": "dev.stackflip.xsim.install-engine",
        },
        "assets": {"linux-x86_64": _asset_obj(files.host)},
        "deb": {**_asset_obj(files.deb), "depends": "libc6, podman | docker.io"},
        "oci": {**_oci_identity(oci_pin), "archive": _asset_obj(files.oci)},
        "gpl_source": {
            **_asset_obj(files.gpl),
            "manifest": _asset_obj(files.gpl_manifest),
            "fork_count": int(gpl_manifest["fork_count"]),
            "forks": gpl_manifest["forks"],
        },
    }

    manifest_path = dist_dir / "xsim-release-manifest.json"
    manifest_path.write_text(json.dumps(manifest, indent=2) + "\n", encoding="utf-8")

    digests[manifest_path] = sha256_file(manifest_path)
    sum_targets = sorted(digests, key=lambda p: p.name)
    sums_path = dist_dir / "SHA256SUMS"
    sums_lines = [f"{digests[p]}  {p.name}\n" for p in sum_targets]
    sums_path.write_text("".join(sums_lines), encoding="utf-8")

    manifest_sig = dist_dir / "xsim-release-manifest.json.sig"
    sums_sig = dist_dir / "SHA256SUMS.sig"
    _sign_ed25519(manifest_path, secret_key, manifest_sig)
    _sign_ed25519(sums_path, secret_key, sums_sig)
    receipt = {
        "manifest": str(manifest_path),
        "manifest_sig": str(manifest_sig),
        "sha256sums": str(sums_path),
        "sha256sums_sig": str(sums_sig),
    }
    print(json.dumps(receipt, indent=2))
    return 0


def _collect_manifest_urls(node: Any) -> list[str]:
    urls: list[str] = []
    if isinstance(node, dict):
        for k, v in node.items():
            if k in ("url", "zsync", "sig") and isinstance(v, str):
                urls.append(v)
            else:
                urls.extend(_collect_manifest_urls(v))
    elif isinstance(node, list):
        for item in node:
            urls.extend(_collect_manifest_urls(item))
    return urls


def _verify_sums(sums_path: Path, required: Sequence[Path]) -> dict[str, str]:
    dist = sums_path.parent
    sums: dict[str, str] = {}
    for line in sums_path.read_text(encoding="utf-8").splitlines():
        if not line.strip():
            continue
        digest, _, name = line.partition("  ")
        if not LOWER_HEX64_RE.fullmatch(digest) or not name or name in sums:
            raise ValueError(f"invalid or duplicate SHA256SUMS entry: {line!r}")
        path = dist / name
        if "/" in name or "\\" in name or ".." in name or path.is_symlink() or path.resolve().parent != dist:
            raise ValueError(f"unsafe SHA256SUMS filename: {name!r}")
        sums[name] = digest
    missing = {path.name for path in required} - sums.keys()
    if missing:
        raise RuntimeError(f"SHA256SUMS missing required files: {sorted(missing)}")
    for name, digest in sums.items():
        path = dist / name
        if not path.is_file() or sha256_file(path) != digest:
            raise RuntimeError(f"SHA256SUMS mismatch or missing file: {name}")
    return sums


def _verify_asset(path: Path, asset: dict[str, Any], sums: dict[str, str]) -> None:
    digest, size = sums[path.name], path.stat().st_size
    validate_digest_and_size(digest, size, path.name)
    if (
        asset["filename"] != path.name
        or asset["sha256"] != digest
        or type(asset["bytes"]) is not int
        or asset["bytes"] != size
    ):
        raise RuntimeError(f"{path.name} filename/digest/size mismatch")


def _verify_source(files: _ReleaseFiles, source: dict[str, Any], pins: dict[str, Any]) -> None:
    document = json.loads(files.gpl_manifest.read_text(encoding="utf-8"))
    if document["milestone"] != pins["milestone"] or document["archive_filename"] != files.gpl.name:
        raise RuntimeError("gpl-source-manifest.json milestone/archive mismatch")
    if (
        document["sha256"] != source["sha256"]
        or type(document["bytes"]) is not int
        or document["bytes"] != source["bytes"]
    ):
        raise RuntimeError("gpl-source-manifest.json archive digest/size mismatch")
    expected = {pin["name"]: pin for pin in pins["forks"]}
    for record in (document, source):
        forks = record["forks"]
        count = record["fork_count"]
        if type(count) is not int or count != len(expected) or not isinstance(forks, list) or len(forks) != count:
            raise RuntimeError("GPL source fork_count mismatch")
        remaining = expected.copy()
        for fork in forks:
            pin = remaining.pop(fork["name"], None)
            if pin is None or any(fork[key] != pin[key] for key in ("repo", "commit", "license")):
                raise RuntimeError(f"GPL source fork pin mismatch: {fork['name']}")


def _verify_host_packages(files: _ReleaseFiles) -> None:
    inspect_tarball_safety(files.host)
    depends = run_checked(["dpkg-deb", "--field", str(files.deb), "Depends"]).stdout
    if "podman | docker.io" not in (group.strip() for group in depends.split(",")):
        raise RuntimeError(".deb missing 'podman | docker.io' Depends")
    with tempfile.TemporaryDirectory(prefix="xsim-verify-") as tmp:
        host, deb = Path(tmp) / "host", Path(tmp) / "deb"
        with tarfile.open(files.host, "r:gz") as tf:
            tf.extractall(host, filter="data")
        run_checked(["dpkg-deb", "-x", str(files.deb), str(deb)])
        for directory in (host / "bin", deb / "usr/bin"):
            for binary in HOST_BINARIES:
                path = directory / binary
                if not path.is_file() or path.resolve() != path:
                    raise RuntimeError(f"missing or linked release binary: {path}")
                verify_ldd_allowlist(path)


def _git_commit() -> str | None:
    try:
        return run_checked(["git", "-C", str(REPO_ROOT), "rev-parse", "HEAD"]).stdout.strip()
    except (OSError, RuntimeError):
        return None


def cmd_verify_release(args: argparse.Namespace) -> int:
    """Verify signatures, all signed artifacts and pins, and both host packages."""
    dist: Path = args.dist_dir.resolve()
    public_key: Path = args.public_key.resolve()
    manifest_path = dist / "xsim-release-manifest.json"
    sums_path = dist / "SHA256SUMS"
    _verify_ed25519(manifest_path, public_key, dist / "xsim-release-manifest.json.sig")
    _verify_ed25519(sums_path, public_key, dist / "SHA256SUMS.sig")

    manifest = json.loads(manifest_path.read_text(encoding="utf-8"))
    version = _release_version(manifest["version"])
    for url in _collect_manifest_urls(manifest):
        validate_url_not_apple(url)
    forks_pin = tomllib.loads(FORKS_TOML_PATH.read_text(encoding="utf-8"))
    oci_pin = tomllib.loads(OCI_TOML_PATH.read_text(encoding="utf-8"))
    if manifest["milestone"] != forks_pin["milestone"]:
        raise RuntimeError("release milestone does not match pins/forks.toml")
    for field, value in _oci_identity(oci_pin).items():
        if manifest["oci"].get(field) != value:
            raise RuntimeError(f"release OCI {field} does not match pins/oci.toml")

    files = _release_files(dist, version, forks_pin["milestone"], oci_pin["tag"])
    sums = _verify_sums(sums_path, [*files, manifest_path])
    source = manifest["gpl_source"]
    _verify_asset(files.host, manifest["assets"]["linux-x86_64"], sums)
    _verify_asset(files.deb, manifest["deb"], sums)
    _verify_asset(files.oci, manifest["oci"]["archive"], sums)
    _verify_asset(files.gpl, source, sums)
    _verify_asset(files.gpl_manifest, source["manifest"], sums)
    _verify_source(files, source, forks_pin)
    _verify_host_packages(files)

    receipt = {
        "verified": True,
        "version": version,
        "git_commit": _git_commit(),
        "milestone": manifest["milestone"],
        "pinned_oci_ref": manifest["oci"]["pinned_ref"],
        "host_tarball": files.host.name,
        "deb_package": files.deb.name,
        "gpl_source_archive": files.gpl.name,
    }
    print(json.dumps(receipt, indent=2))
    return 0


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    p_kg = sub.add_parser("keygen")
    p_kg.add_argument("--out-dir", type=Path, required=True)
    p_kg.add_argument("--force", action="store_true")

    p_host = sub.add_parser("package-host")
    p_host.add_argument("--version", required=True)
    p_host.add_argument("--target-dir", type=Path, required=True)
    p_host.add_argument("--out-dir", type=Path, required=True)

    p_deb = sub.add_parser("package-deb")
    p_deb.add_argument("--version", required=True)
    p_deb.add_argument("--target-dir", type=Path, required=True)
    p_deb.add_argument("--out-dir", type=Path, required=True)

    p_gpl = sub.add_parser("package-gpl-source")
    p_gpl.add_argument("--forks-dir", type=Path, required=True)
    p_gpl.add_argument("--out-dir", type=Path, required=True)

    p_oci = sub.add_parser("export-oci")
    p_oci.add_argument("--out-dir", type=Path, required=True)
    p_oci.add_argument("--compression", choices=("gzip", "zstd"), default="gzip")
    p_oci.add_argument("--load-docker", action="store_true")

    p_bm = sub.add_parser("build-manifest")
    p_bm.add_argument("--version", required=True)
    p_bm.add_argument("--release-base-url", required=True)
    p_bm.add_argument("--dist-dir", type=Path, required=True)
    p_bm.add_argument("--secret-key", type=Path, required=True)

    p_vr = sub.add_parser("verify-release")
    p_vr.add_argument("--dist-dir", type=Path, required=True)
    p_vr.add_argument("--public-key", type=Path, required=True)
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    args = _build_parser().parse_args(argv)
    dispatch = {
        "keygen": cmd_keygen,
        "package-host": cmd_package_host,
        "package-deb": cmd_package_deb,
        "package-gpl-source": cmd_package_gpl_source,
        "export-oci": cmd_export_oci,
        "build-manifest": cmd_build_manifest,
        "verify-release": cmd_verify_release,
    }
    return int(dispatch[args.command](args))


if __name__ == "__main__":
    raise SystemExit(main())
