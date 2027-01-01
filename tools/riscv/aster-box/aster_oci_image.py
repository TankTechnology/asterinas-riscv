#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0
"""aster_oci_image: Native OCI / Docker Image Importer for Asterinas Agentic OS.

Supports:
  1. Importing standard `docker save` / OCI tar archives (`import_tar`)
  2. Pulling directly from Docker Hub / OCI Registry v2 over HTTPS (`pull_registry`)
  3. Unpacking each OCI layer into immutable read-only directories under
     `$ASTER_BOX_STATE/images/<sanitized>/layers/L00..Lnn` so `aster-box` can mount
     them directly as OverlayFS lowerdirs in < 1 ms (zero Docker daemon needed!).
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import socket
import tarfile
import tempfile
import urllib.error
import urllib.request
from pathlib import Path

# Prefer IPv4 on kernels without IPv6 routing (avoids ENETUNREACH on AAAA records)
_orig_getaddrinfo = socket.getaddrinfo
def _ipv4_first_getaddrinfo(host, port, family=0, type=0, proto=0, flags=0):
    if family == 0:
        try:
            res = _orig_getaddrinfo(host, port, socket.AF_INET, type, proto, flags)
            if res:
                return res
        except OSError:
            pass
    return _orig_getaddrinfo(host, port, family, type, proto, flags)
socket.getaddrinfo = _ipv4_first_getaddrinfo

STATE_DIR = Path(os.environ.get("ASTER_BOX_STATE", "/var/lib/aster-box"))


def images_dir(state_dir: Path | None = None) -> Path:
    return (state_dir or STATE_DIR) / "images"


def sanitize_image_name(ref: str) -> str:
    return re.sub(r"[^A-Za-z0-9._-]+", "_", ref.strip())


def _safe_extract_layer(tar_path: Path, dst_dir: Path) -> int:
    """Extract a single OCI layer tarball into `dst_dir`, preserving symlinks and handling whiteouts."""
    dst_dir.mkdir(parents=True, exist_ok=True)
    count = 0
    with tarfile.open(tar_path, "r:*") as tf:
        for m in tf.getmembers():
            name = m.name.lstrip("./")
            if not name or name == ".":
                continue
            # Reject path traversal
            parts = Path(name).parts
            if ".." in parts:
                continue
            # Handle OCI whiteout markers `.wh.<name>` (skip creating broken literal files)
            base = Path(name).name
            if base.startswith(".wh."):
                continue
            target = dst_dir / name
            target.parent.mkdir(parents=True, exist_ok=True)
            if m.isdir():
                target.mkdir(parents=True, exist_ok=True)
                try:
                    os.chmod(target, m.mode & 0o7777)
                except OSError:
                    pass
            elif m.issym():
                if target.exists() or target.is_symlink():
                    if target.is_dir() and not target.is_symlink():
                        shutil.rmtree(target, ignore_errors=True)
                    else:
                        target.unlink(missing_ok=True)
                os.symlink(m.linkname, target)
            elif m.islnk():
                link_src = dst_dir / m.linkname.lstrip("./")
                if link_src.exists():
                    target.unlink(missing_ok=True)
                    try:
                        os.link(link_src, target)
                    except OSError:
                        shutil.copy2(link_src, target)
            elif m.isfile():
                if target.is_dir() and not target.is_symlink():
                    shutil.rmtree(target, ignore_errors=True)
                elif target.is_symlink():
                    target.unlink(missing_ok=True)
                src_f = tf.extractfile(m)
                if src_f is not None:
                    with open(target, "wb") as out_f:
                        shutil.copyfileobj(src_f, out_f)
                    try:
                        os.chmod(target, m.mode & 0o7777)
                    except OSError:
                        pass
            count += 1
    return count


def _ensure_sandbox_essentials(top_layer: Path) -> None:
    """Ensure minimal mountpoints/etc files exist in the base image for chroot execution."""
    for d in ("proc", "sys", "dev", "tmp", "work", "etc"):
        (top_layer / d).mkdir(parents=True, exist_ok=True)
    try:
        os.chmod(top_layer / "tmp", 0o1777)
    except OSError:
        pass
    for dev, minor in (("null", 3), ("zero", 5), ("urandom", 9), ("random", 8)):
        dp = top_layer / "dev" / dev
        if not dp.exists():
            try:
                os.mknod(dp, 0o666 | 0o020000, os.makedev(1, minor))
            except OSError:
                pass
    if not (top_layer / "etc/resolv.conf").exists() and Path("/etc/resolv.conf").exists():
        try:
            shutil.copy2("/etc/resolv.conf", top_layer / "etc/resolv.conf", follow_symlinks=True)
        except OSError:
            pass
    if not (top_layer / "etc/hosts").exists():
        (top_layer / "etc/hosts").write_text("127.0.0.1 localhost\n")


def import_tar(tar_path: Path, image_ref: str | None = None, state_dir: Path | None = None) -> dict:
    """Import a standard `docker save` or OCI image tarball into OverlayFS-ready immutable layers."""
    tmp = Path(tempfile.mkdtemp(prefix="aster_oci_import_"))
    try:
        with tarfile.open(tar_path, "r:*") as tf:
            tf.extractall(tmp, filter="data") if hasattr(tarfile, "data_filter") else tf.extractall(tmp)

        manifest_file = tmp / "manifest.json"
        if not manifest_file.exists():
            raise RuntimeError(f"Not a valid docker-save/OCI tarball (missing manifest.json): {tar_path}")

        manifest = json.loads(manifest_file.read_text())
        entry = manifest[0]
        ref = image_ref or (entry.get("RepoTags") or [tar_path.stem])[0]
        img_id = sanitize_image_name(ref)
        img_root = images_dir(state_dir) / img_id
        if img_root.exists():
            shutil.rmtree(img_root)
        layers_root = img_root / "layers"
        layers_root.mkdir(parents=True, exist_ok=True)

        # Read default Env/Cmd/Workdir from config json if present
        cfg_env: list[str] = []
        cfg_cmd: list[str] = ["/bin/sh"]
        cfg_workdir: str = "/work"
        cfg_path = tmp / entry.get("Config", "")
        if cfg_path.is_file():
            cfg = json.loads(cfg_path.read_text()).get("config", {})
            cfg_env = cfg.get("Env") or []
            cfg_cmd = cfg.get("Cmd") or cfg.get("Entrypoint") or ["/bin/sh"]
            if cfg.get("WorkingDir"):
                cfg_workdir = cfg["WorkingDir"]

        layer_paths: list[str] = []
        total_files = 0
        for idx, rel_layer in enumerate(entry.get("Layers", [])):
            lsrc = tmp / rel_layer
            ldst = layers_root / f"L{idx:02d}"
            total_files += _safe_extract_layer(lsrc, ldst)
            layer_paths.append(str(ldst))

        if not layer_paths:
            raise RuntimeError("Image contained 0 layers")

        # Create a thin top runtime overlay shim layer for /proc, /dev/null, /work, /etc/resolv.conf
        shim = layers_root / "L_shim"
        _ensure_sandbox_essentials(shim)

        # OverlayFS lowerdir order is top-to-bottom (newest layer first, base layer last)
        overlay_lowers = [str(shim)] + list(reversed(layer_paths))
        meta = {
            "ref": ref,
            "id": img_id,
            "layers_count": len(layer_paths),
            "files_extracted": total_files,
            "lowers": overlay_lowers,
            "env": cfg_env,
            "cmd": cfg_cmd,
            "workdir": cfg_workdir,
            "self_contained": True,
        }
        (img_root / "meta.json").write_text(json.dumps(meta, indent=2))
        return meta
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def _http_json(url: str, headers: dict[str, str] | None = None) -> dict:
    req = urllib.request.Request(url, headers=headers or {})
    with urllib.request.urlopen(req, timeout=30) as resp:
        return json.loads(resp.read().decode())


def _download_file(url: str, dst: Path, headers: dict[str, str] | None = None) -> None:
    req = urllib.request.Request(url, headers=headers or {})
    with urllib.request.urlopen(req, timeout=120) as resp, open(dst, "wb") as f:
        shutil.copyfileobj(resp, f)


def pull_registry(image_ref: str, arch: str | None = None, state_dir: Path | None = None) -> dict:
    """Pull an OCI image directly from Docker Hub (registry-1.docker.io) with zero Docker daemon."""
    if arch is None:
        m = os.uname().machine
        arch = "riscv64" if "riscv" in m else ("arm64" if "aarch64" in m else "amd64")

    # Parse ref: e.g. "alpine:3.20" -> registry-1.docker.io / library/alpine : 3.20
    if "/" not in image_ref:
        repo_and_tag = f"library/{image_ref}"
        registry = "registry-1.docker.io"
    else:
        first, rest = image_ref.split("/", 1)
        if "." in first or ":" in first:
            registry = first
            repo_and_tag = rest
        else:
            registry = "registry-1.docker.io"
            repo_and_tag = image_ref

    if ":" in repo_and_tag:
        repo, tag = repo_and_tag.rsplit(":", 1)
    else:
        repo, tag = repo_and_tag, "latest"

    # Obtain bearer token for Docker Hub
    auth_headers: dict[str, str] = {}
    if registry == "registry-1.docker.io":
        tok = _http_json(
            f"https://auth.docker.io/token?service=registry.docker.io&scope=repository:{repo}:pull"
        )["token"]
        auth_headers["Authorization"] = f"Bearer {tok}"

    accept_hdr = ", ".join([
        "application/vnd.oci.image.index.v1+json",
        "application/vnd.docker.distribution.manifest.list.v2+json",
        "application/vnd.oci.image.manifest.v1+json",
        "application/vnd.docker.distribution.manifest.v2+json",
    ])
    m_headers = {**auth_headers, "Accept": accept_hdr}
    manifest = _http_json(f"https://{registry}/v2/{repo}/manifests/{tag}", m_headers)

    # Resolve multi-arch manifest list to current CPU architecture
    if "manifests" in manifest:
        chosen = None
        for item in manifest["manifests"]:
            plat = item.get("platform") or {}
            if plat.get("os") == "linux" and plat.get("architecture") == arch:
                chosen = item["digest"]
                break
        if not chosen:
            raise RuntimeError(f"No linux/{arch} manifest found in {image_ref}")
        manifest = _http_json(f"https://{registry}/v2/{repo}/manifests/{chosen}", m_headers)

    img_id = sanitize_image_name(image_ref)
    img_root = images_dir(state_dir) / img_id
    if img_root.exists():
        shutil.rmtree(img_root)
    layers_root = img_root / "layers"
    layers_root.mkdir(parents=True, exist_ok=True)

    tmp = Path(tempfile.mkdtemp(prefix="aster_oci_pull_"))
    try:
        # Fetch image config
        cfg_digest = manifest["config"]["digest"]
        cfg_file = tmp / "config.json"
        _download_file(f"https://{registry}/v2/{repo}/blobs/{cfg_digest}", cfg_file, auth_headers)
        cfg = json.loads(cfg_file.read_text()).get("config", {})

        layer_paths: list[str] = []
        total_files = 0
        for idx, layer in enumerate(manifest.get("layers", [])):
            digest = layer["digest"]
            blob_file = tmp / f"layer_{idx}.tar.gz"
            _download_file(f"https://{registry}/v2/{repo}/blobs/{digest}", blob_file, auth_headers)
            ldst = layers_root / f"L{idx:02d}"
            total_files += _safe_extract_layer(blob_file, ldst)
            layer_paths.append(str(ldst))

        shim = layers_root / "L_shim"
        _ensure_sandbox_essentials(shim)
        overlay_lowers = [str(shim)] + list(reversed(layer_paths))
        meta = {
            "ref": image_ref,
            "id": img_id,
            "arch": arch,
            "layers_count": len(layer_paths),
            "files_extracted": total_files,
            "lowers": overlay_lowers,
            "env": cfg.get("Env") or [],
            "cmd": cfg.get("Cmd") or cfg.get("Entrypoint") or ["/bin/sh"],
            "workdir": cfg.get("WorkingDir") or "/work",
            "self_contained": True,
        }
        (img_root / "meta.json").write_text(json.dumps(meta, indent=2))
        return meta
    finally:
        shutil.rmtree(tmp, ignore_errors=True)


def get_image_meta(image_ref: str, state_dir: Path | None = None) -> dict | None:
    img_root = images_dir(state_dir) / sanitize_image_name(image_ref)
    mf = img_root / "meta.json"
    if mf.is_file():
        return json.loads(mf.read_text())
    return None


def list_images(state_dir: Path | None = None) -> list[dict]:
    root = images_dir(state_dir)
    if not root.exists():
        return []
    out = []
    for p in sorted(root.iterdir()):
        mf = p / "meta.json"
        if mf.is_file():
            out.append(json.loads(mf.read_text()))
    return out
