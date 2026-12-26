#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Generate a platform-filtered THIRD-PARTY-LICENSES.txt using `cargo metadata --filter-platform`.
# Usage: scripts/third-party-licenses.sh <target-triple> <version> <output-path>
set -euo pipefail

if [ "$#" -ne 3 ]; then
  echo "usage: $0 <target-triple> <version> <output-path>" >&2
  exit 2
fi

TARGET="$1"
VER="$2"
OUT_PATH="$3"

python3 - "$TARGET" "$VER" "$OUT_PATH" <<'PY'
import json, os, re, subprocess, sys

target, ver, out_path = sys.argv[1], sys.argv[2], sys.argv[3]
meta = json.loads(
    subprocess.check_output(
        ["cargo", "metadata", "--format-version", "1", "--locked", "--filter-platform", target],
        text=True,
    )
)
ws_ids = set(meta["workspace_members"])
pkgs = sorted(
    (p for p in meta["packages"] if p["id"] not in ws_ids),
    key=lambda p: (p["name"], p["version"]),
)
lines = [
    f"RoomFIR v{ver} ({target}) - Third-Party Rust Crate Licenses & Notices",
    "====================================================================",
    "",
    "RoomFIR itself is licensed under GPL-3.0-or-later (see LICENSE).",
    f"The following third-party Rust crates are resolved for {target}:",
    "",
]
for pkg in pkgs:
    lic = pkg.get("license") or "(see crate manifest)"
    repo = pkg.get("repository") or "(no repository listed)"
    lines += [
        "------------------------------------------------------------------------",
        f"{pkg['name']} {pkg['version']}",
        f"License   : {lic}",
        f"Repository: {repo}",
    ]
    crate_dir = os.path.dirname(pkg["manifest_path"])
    if os.path.isdir(crate_dir):
        for name in sorted(os.listdir(crate_dir)):
            full = os.path.join(crate_dir, name)
            if os.path.isfile(full) and re.match(r"^(LICENSE|LICENCE|COPYING|NOTICE)", name):
                with open(full, "r", encoding="utf-8", errors="replace") as lf:
                    lines += ["", f"--- {name} ---", lf.read().strip()]
    lines.append("")

os.makedirs(os.path.dirname(os.path.abspath(out_path)), exist_ok=True)
with open(out_path, "w", encoding="utf-8") as out:
    out.write("\n".join(lines) + "\n")
print(f"Wrote {len(pkgs)} third-party notices for {target} to {out_path}")
PY
