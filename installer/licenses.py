"""Collects the licenses of everything that ends up in the programs."""

import json
import pathlib
import subprocess
import sys

TARGET = "x86_64-pc-windows-msvc"

metadata = json.loads(
    subprocess.check_output(
        ["cargo", "metadata", "--format-version=1", "--locked", "--filter-platform", TARGET,
         "--manifest-path", "rust/Cargo.toml"]
    )
)
packages = {p["id"]: p for p in metadata["packages"]}
nodes = {n["id"]: n for n in metadata["resolve"]["nodes"]}
root = metadata["resolve"]["root"]

used, todo = set(), [root]
while todo:
    for dep in nodes[todo.pop()]["deps"]:
        # Build and test tools are not part of the result.
        if dep["pkg"] not in used and any(k["kind"] is None for k in dep["dep_kinds"]):
            used.add(dep["pkg"])
            todo.append(dep["pkg"])

out = ["SteadySync contains the software below."]
for package in sorted((packages[i] for i in used), key=lambda p: (p["name"], p["version"])):
    out += ["", "=" * 80, f"{package['name']} {package['version']} ({package['license']})"]
    out += [package["repository"] or ""]
    folder = pathlib.Path(package["manifest_path"]).parent
    for file in sorted(folder.iterdir()):
        if file.is_file() and file.name.upper().startswith(("LICENSE", "LICENCE", "COPYING", "NOTICE")):
            out += ["", file.read_text(encoding="utf-8", errors="replace").strip()]

pathlib.Path(sys.argv[1]).write_text("\n".join(out) + "\n", encoding="utf-8")
print(f"{len(used)} licenses collected")
