#!/usr/bin/env python3
"""Prepare versioned desktop builds and collect GitHub Release installers."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import re
import shutil
import subprocess
import sys


ROOT = Path(__file__).resolve().parents[1]
NUMBER = r"(?:0|[1-9][0-9]*)"
IDENTIFIER = rf"(?:{NUMBER}|[0-9]*[A-Za-z-][0-9A-Za-z-]*)"
VERSION = re.compile(
    rf"{NUMBER}\.{NUMBER}\.{NUMBER}"
    rf"(?:-{IDENTIFIER}(?:\.{IDENTIFIER})*)?"
    r"(?:\+[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*)?"
)
PLATFORMS = {
    "aarch64-apple-darwin": ("macos-arm64", "dmg", ".dmg"),
    "x86_64-apple-darwin": ("macos-x64", "dmg", ".dmg"),
    "x86_64-pc-windows-msvc": ("windows-x64", "nsis", ".exe"),
}
CRATE_MANIFESTS = (
    "Cargo.toml",
    "src-tauri/Cargo.toml",
    "crates/port-guard-events/Cargo.toml",
    "crates/port-guard-ipc/Cargo.toml",
    "crates/port-guard-store/Cargo.toml",
    "crates/port-guard-service/Cargo.toml",
)
CRATE_NAMES = (
    "pf-probe",
    "port-guard-desktop",
    "port-guard-events",
    "port-guard-ipc",
    "port-guard-store",
    "port-guard-service",
)


def parse_tag(tag):
    if not tag.startswith("v") or not VERSION.fullmatch(tag[1:]):
        raise ValueError("Expected a version tag such as v0.1.0 or v0.1.0-beta.1")
    return tag[1:]


def metadata(root, tag):
    version = parse_tag(tag) if tag else json.loads(
        (root / "src-tauri/tauri.conf.json").read_text(encoding="utf-8")
    )["version"]
    parse_tag("v" + version)
    return {
        "tag": tag,
        "version": version,
        "prerelease": str("-" in version.split("+", 1)[0]).lower(),
        "publish": str(bool(tag)).lower(),
    }


def prepare(root, version):
    parse_tag("v" + version)
    updates = {}
    for relative in (
        "package.json", "package-lock.json", "ui/package.json",
        "ui/package-lock.json", "src-tauri/tauri.conf.json",
    ):
        path = root / relative
        data = json.loads(path.read_text(encoding="utf-8"))
        data["version"] = version
        if relative.endswith("package-lock.json"):
            data["packages"][""]["version"] = version
        updates[path] = json.dumps(data, indent=2, ensure_ascii=False) + "\n"

    for relative in CRATE_MANIFESTS:
        path = root / relative
        content, count = re.subn(
            r'(?ms)(^\[package\]\s*\n(?:(?!^\[).)*?^version\s*=\s*)"[^"]+"',
            lambda match: match[1] + '"' + version + '"',
            path.read_text(encoding="utf-8"),
        )
        if count != 1:
            raise ValueError(f"Expected one package version in {relative}")
        updates[path] = content

    lock = root / "Cargo.lock"
    content = lock.read_text(encoding="utf-8")
    for name in CRATE_NAMES:
        content, count = re.subn(
            rf'(?m)(^\[\[package\]\]\nname = "{name}"\nversion = )"[^"]+"',
            lambda match: match[1] + '"' + version + '"', content,
        )
        if count != 1:
            raise ValueError(f"Expected one {name} package in Cargo.lock")
    updates[lock] = content
    for path, content in updates.items():
        path.write_text(content, encoding="utf-8")


def asset_name(version, target):
    platform, _, extension = PLATFORMS[target]
    return f"port-guard-{version}-{platform}{extension}"


def collect(root, version, target):
    parse_tag("v" + version)
    _, bundle, extension = PLATFORMS[target]
    source = root / "target" / target / "release/bundle" / bundle
    installers = sorted(source.glob("*" + extension))
    if len(installers) != 1 or installers[0].stat().st_size == 0:
        raise ValueError(f"Expected exactly one non-empty {extension} installer in {source}")
    output = root / "release-assets"
    if not output.is_dir():
        output.mkdir(exist_ok=True)
    destination = output / asset_name(version, target)
    shutil.copy2(installers[0], destination)
    return destination


def cargo_environment(root):
    """Matches tools/dev.py: use a workspace-local toolchain when configured.

    `.local-toolchain.json` is machine-specific and git-ignored, so a checkout
    that has one may still be moved or copied to a machine where the recorded
    path no longer exists. A stale entry falls back to the toolchain on PATH with
    a warning instead of failing every build.
    """
    env = os.environ.copy()
    config_path = root / ".local-toolchain.json"
    config = json.loads(config_path.read_text(encoding="utf-8")) if config_path.exists() else {}
    toolchain_root = os.environ.get("PORT_GUARD_TOOLCHAIN", config.get("root"))
    if toolchain_root:
        toolchain_root = Path(toolchain_root)
        candidates = sorted((toolchain_root / "rustup/toolchains").glob("stable-*"))
        if len(candidates) == 1:
            env["CARGO_HOME"] = env.get("CARGO_HOME", str(toolchain_root / "cargo"))
            env["RUSTUP_HOME"] = str(toolchain_root / "rustup")
            env["RUSTUP_TOOLCHAIN"] = candidates[0].name
            exe = ".exe" if os.name == "nt" else ""
            env["RUSTC"] = str(candidates[0] / "bin" / f"rustc{exe}")
            env["RUSTDOC"] = str(candidates[0] / "bin" / f"rustdoc{exe}")
            env["PATH"] = str(candidates[0] / "bin") + os.pathsep + env.get("PATH", "")
            cargo = str(candidates[0] / "bin/cargo")
        else:
            print(
                f"warning: {toolchain_root} does not contain exactly one stable toolchain; "
                "falling back to the toolchain on PATH",
                file=sys.stderr,
            )
            toolchain_root = None
    if not toolchain_root:
        cargo = shutil.which("cargo")
        if not cargo:
            raise ValueError("Install Rust, or set PORT_GUARD_TOOLCHAIN to a local rustup directory")
    if config.get("target_dir") and "CARGO_TARGET_DIR" not in env:
        env["CARGO_TARGET_DIR"] = config["target_dir"]
    return cargo, env


def sidecar_path(root, target):
    suffix = ".exe" if "windows" in target else ""
    return root / "src-tauri" / "binaries" / f"port-guard-service-{target}{suffix}"


def build_sidecar(root, target):
    """Builds the privileged service for `target` and places it where Tauri's
    `externalBin` expects the sidecar for that target triple."""
    if target not in PLATFORMS:
        raise ValueError(f"Unsupported sidecar target: {target}")
    cargo, env = cargo_environment(root)
    subprocess.run(
        [cargo, "build", "--locked", "--release", "-p", "port-guard-service",
         "--bin", "port-guard-service", "--target", target],
        cwd=root, env=env, check=True,
    )
    target_dir = Path(env.get("CARGO_TARGET_DIR") or (root / "target"))
    suffix = ".exe" if "windows" in target else ""
    built = target_dir / target / "release" / f"port-guard-service{suffix}"
    if not built.is_file() or built.stat().st_size == 0:
        raise ValueError(f"Built sidecar is missing or empty: {built}")
    destination = sidecar_path(root, target)
    if not destination.parent.is_dir():
        destination.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(built, destination)
    return destination


def checksums(root, version):
    parse_tag("v" + version)
    output = root / "release-assets"
    expected = {asset_name(version, target) for target in PLATFORMS}
    actual = {path.name for path in output.iterdir() if path.name != "SHA256SUMS"}
    if actual != expected:
        raise ValueError(f"Installer set is incomplete or unexpected: {sorted(actual)}")
    lines = []
    for name in sorted(expected):
        path = output / name
        if not path.is_file() or path.stat().st_size == 0:
            raise ValueError(f"Empty or invalid installer: {name}")
        digest = hashlib.sha256()
        with path.open("rb") as file:
            for chunk in iter(lambda: file.read(1024 * 1024), b""):
                digest.update(chunk)
        lines.append(f"{digest.hexdigest()}  {name}\n")
    (output / "SHA256SUMS").write_text("".join(lines), encoding="utf-8")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    commands.add_parser("metadata").add_argument("tag", nargs="?", default="")
    commands.add_parser("prepare").add_argument("version")
    collector = commands.add_parser("collect")
    collector.add_argument("version")
    collector.add_argument("target", choices=PLATFORMS)
    sidecar = commands.add_parser("sidecar")
    sidecar.add_argument("target", choices=PLATFORMS)
    commands.add_parser("checksums").add_argument("version")
    args = parser.parse_args()
    if args.command == "metadata":
        for key, value in metadata(ROOT, args.tag).items():
            print(f"{key}={value}")
    elif args.command == "prepare":
        prepare(ROOT, args.version)
    elif args.command == "collect":
        print(collect(ROOT, args.version, args.target))
    elif args.command == "sidecar":
        print(build_sidecar(ROOT, args.target))
    else:
        checksums(ROOT, args.version)


if __name__ == "__main__":
    main()
