#!/usr/bin/env python3
"""Run the Tauri CLI with the workspace-local Rust toolchain.

Node.js (>= 20.19) and the dependencies from `npm install` are still required.
Usage:
    python3 tools/desktop.py dev
    python3 tools/desktop.py build --no-bundle
    python3 tools/desktop.py build
"""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys

root = Path(__file__).resolve().parents[1]
config_path = root / '.local-toolchain.json'
config = json.loads(config_path.read_text()) if config_path.exists() else {}
env = os.environ.copy()
toolchain_root = os.environ.get('PORT_GUARD_TOOLCHAIN', config.get('root'))
# `.local-toolchain.json` is machine-specific and git-ignored, so the recorded
# path may not exist on this machine. Fall back to PATH instead of failing.
if toolchain_root:
    toolchain_root = Path(toolchain_root)
    candidates = sorted((toolchain_root / 'rustup/toolchains').glob('stable-*'))
    if len(candidates) == 1:
        env['CARGO_HOME'] = os.environ.get('CARGO_HOME', str(toolchain_root / 'cargo'))
        env['RUSTUP_HOME'] = str(toolchain_root / 'rustup')
        env['RUSTUP_TOOLCHAIN'] = candidates[0].name
        exe = '.exe' if os.name == 'nt' else ''
        env['RUSTC'] = str(candidates[0] / 'bin' / f'rustc{exe}')
        env['RUSTDOC'] = str(candidates[0] / 'bin' / f'rustdoc{exe}')
        env['PATH'] = str(candidates[0] / 'bin') + os.pathsep + env.get('PATH', '')
    else:
        print(
            f'warning: {toolchain_root} does not contain exactly one stable toolchain; '
            'falling back to the toolchain on PATH',
            file=sys.stderr,
        )
target_dir = config.get('target_dir')
if target_dir and Path(target_dir).parent.is_dir():
    env['CARGO_TARGET_DIR'] = target_dir

# npm installs a `tauri` shell shim on Unix and `tauri.cmd` on Windows.
tauri = root / 'node_modules' / '.bin' / ('tauri.cmd' if os.name == 'nt' else 'tauri')
if not tauri.exists():
    raise SystemExit('Install the desktop dependencies first: npm install')
if len(sys.argv) < 2:
    raise SystemExit('Usage: python3 tools/desktop.py dev | build [--no-bundle] | icon <source.png>')

if sys.argv[1] in ('build', 'dev'):
    # Tauri's externalBin requires the sidecar to exist for the target triple
    # before the bundle/dev build runs.
    target = None
    if '--target' in sys.argv:
        index = sys.argv.index('--target')
        if index + 1 < len(sys.argv):
            target = sys.argv[index + 1]
    if target is None:
        rustc = env.get('RUSTC') or shutil.which('rustc')
        if not rustc:
            raise SystemExit('Install Rust, or set PORT_GUARD_TOOLCHAIN to a local rustup directory')
        output = subprocess.run([rustc, '-vV'], capture_output=True, text=True, check=True).stdout
        for line in output.splitlines():
            if line.startswith('host: '):
                target = line.split(':', 1)[1].strip()
    if not target:
        raise SystemExit('Unable to determine the Rust host target triple')
    subprocess.run(
        [sys.executable, str(root / 'tools/release.py'), 'sidecar', target],
        cwd=root, env=env, check=True,
    )

raise SystemExit(subprocess.run([str(tauri), *sys.argv[1:]], cwd=root, env=env).returncode)
