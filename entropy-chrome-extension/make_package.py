#!/usr/bin/env python3
"""Package the unpacked extension into a zip for easy transfer/install."""
import json
import zipfile
from pathlib import Path

HERE = Path(__file__).resolve().parent
SKIP_DIRS = {"dist", "__pycache__", ".git"}
SKIP_FILES = {".DS_Store", "make_package.py", "make_icons.py"}

manifest = json.loads((HERE / "manifest.json").read_text(encoding="utf-8"))
version = manifest["version"]
OUT = HERE / "dist" / f"entropy-console-extension-v{version}.zip"

required = [
    manifest["action"]["default_popup"],
    manifest["side_panel"]["default_path"],
    manifest["background"]["service_worker"],
    manifest["options_page"],
    "common.js",
    "floating.js",
    *manifest["icons"].values(),
]
for rel in required:
    if not (HERE / rel).is_file():
        raise SystemExit(f"missing required file: {rel}")

files = sorted(
    p for p in HERE.rglob("*")
    if p.is_file()
    and not set(p.relative_to(HERE).parts) & SKIP_DIRS
    and p.name not in SKIP_FILES
)
OUT.parent.mkdir(parents=True, exist_ok=True)
with zipfile.ZipFile(OUT, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as z:
    for p in files:
        z.write(p, p.relative_to(HERE).as_posix())
print(f"{OUT} ({OUT.stat().st_size} bytes, {len(files)} files)")
for p in files:
    print("  " + p.relative_to(HERE).as_posix())
