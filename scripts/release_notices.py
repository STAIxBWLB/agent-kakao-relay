"""Collect notices for the locked Apple silicon dependency graph, offline."""

import argparse
import json
from pathlib import Path
import re
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
TARGET = "aarch64-apple-darwin"
REQUIRED = {
    "matchit": {"LICENSE", "LICENSE.httprouter"},
    "unicode-ident": {"LICENSE-UNICODE", "LICENSE-MIT"},
    "sync_wrapper": {"LICENSE"},
    "ryu": {"LICENSE-APACHE"},
    "atomic-waker": {"LICENSE-THIRD-PARTY"},
}


def dependency_graph(metadata):
    resolve = metadata["resolve"]
    nodes = {node["id"]: node for node in resolve["nodes"]}
    packages = {p["id"]: p for p in metadata["packages"]}
    seen = set()
    todo = [resolve["root"]]
    while todo:
        key = todo.pop()
        if key in seen:
            continue
        seen.add(key)
        for dep in nodes[key]["deps"]:
            if any(d["kind"] != "dev" for d in dep["dep_kinds"]):
                todo.append(dep["pkg"])
        if key != resolve["root"]:
            yield packages[key]


def license_texts(package):
    name = package["name"]
    directory = Path(package["manifest_path"]).parent
    if name == "staix-cli-output":
        directory = directory.parent
        if (directory / "LICENSE").read_bytes() != (ROOT / "vendor/cli-output/LICENSE").read_bytes():
            raise ValueError("review updated cli-output license")
    elif not (package["source"] or "").startswith("registry+"):
        raise ValueError(f"review source for {name}")
    texts = {}
    for entry in sorted(directory.iterdir()):
        if not entry.name.upper().startswith(
            ("LICENSE", "LICENCE", "COPYING", "UNLICENSE", "AUTHORS", "COPYRIGHT", "NOTICE")
        ):
            continue
        if entry.is_symlink() or not entry.is_file():
            raise ValueError(f"review non-regular notice in {name}")
        text = entry.read_text(encoding="utf-8")
        if not text.strip():
            raise ValueError(f"empty notice in {name}")
        texts[entry.name] = text
    if not any(key.upper().startswith(("LICENSE", "LICENCE", "COPYING")) for key in texts):
        raise ValueError(f"missing license in {name}")
    if not REQUIRED.get(name, set()).issubset(texts):
        raise ValueError(f"incomplete notices in {name}")
    return texts


def render(packages, inventory):
    declarations = {}
    for line in inventory.splitlines():
        if line.startswith("| `"):
            expression, *keys = re.findall(r"`([^`]+)`", line)
            declarations.update(dict.fromkeys(keys, expression))
    sections = []
    for package in sorted(packages, key=lambda p: (p["name"], p["version"])):
        key = f'{package["name"]}@{package["version"]}'
        if not package["license"] or declarations.get(key) != package["license"]:
            raise ValueError(f"review {key} in THIRD_PARTY_NOTICES.md")
        sections.append(f"=== {key} ({package['license']}) ===")
        for filename, text in license_texts(package).items():
            sections.append(f"--- {filename} ---\n{text}")
    if not sections:
        raise ValueError("empty dependency graph")
    return "\n\n".join(sections) + "\n"


def self_test():
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        package = dict(name="matchit", version="1", source="registry+test",
                       manifest_path=str(root / "Cargo.toml"), license="MIT AND BSD-3-Clause")
        inventory = "| `MIT AND BSD-3-Clause` (1) | `matchit@1` |"
        (root / "LICENSE").write_text("synthetic MIT")
        for invalid in (inventory, ""):
            try:
                render([package], invalid)
            except ValueError:
                continue
            raise AssertionError("incomplete license data accepted")
        (root / "LICENSE.httprouter").write_text("synthetic BSD")
        (root / "NOTICE").write_text("synthetic notice")
        output = render([package], inventory)
        if str(root) in output or not all(s in output for s in ("synthetic MIT", "synthetic BSD", "synthetic notice")):
            raise AssertionError("bad license bundle")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    task = parser.add_mutually_exclusive_group(required=True)
    task.add_argument("--output", type=Path)
    task.add_argument("--self-test", action="store_true")
    args = parser.parse_args()
    if args.self_test:
        self_test()
        return
    metadata = json.loads(subprocess.check_output([
        "cargo", "metadata", "--format-version", "1", "--locked", "--offline",
        "--filter-platform", TARGET,
    ], cwd=ROOT))
    inventory = (ROOT / "THIRD_PARTY_NOTICES.md").read_text(encoding="utf-8")
    output = render(dependency_graph(metadata), inventory)
    with args.output.open("x", encoding="utf-8") as stream:
        stream.write(output)


if __name__ == "__main__":
    main()
