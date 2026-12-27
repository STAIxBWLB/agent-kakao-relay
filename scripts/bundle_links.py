"""Check relative Markdown destinations in the two extracted bundle READMEs."""
from pathlib import Path
import re
import sys
from urllib.parse import unquote, urlsplit


def anchors(text):
    for heading in re.findall(r"^#+ (.+)$", text, re.MULTILINE):
        yield re.sub(r"[^\w -]", "", heading.lower()).replace(" ", "-")


def check(root):
    for name in ("README.md", "README.ko.md"):
        source = root / name
        text = source.read_text(encoding="utf-8")
        links = re.findall(r"\]\(([^)]+)\)", text)
        links.extend(re.findall(r"^\[[^]]+\]:\s*(\S+)", text, re.MULTILINE))
        for url in links:
            link = urlsplit(url.strip("<>"))
            if link.scheme in ("https", "http", "mailto"):
                continue
            target = (root / unquote(link.path)).resolve() if link.path else source
            if link.scheme or link.netloc or root not in target.parents or not target.is_file():
                sys.exit(f"Broken or non-local relative link in {name}")
            if link.fragment and unquote(link.fragment) not in anchors(target.read_text(encoding="utf-8")):
                sys.exit(f"Missing section in a relative link in {name}")


if __name__ == "__main__":
    check(Path(sys.argv[1]).resolve())
