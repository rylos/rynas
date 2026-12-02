#!/usr/bin/env python3
"""Draft of the GitHub release notes of a version from the interface's news table.

    python3 tools/news-notes.py 0.9.50 > notes.md

Reads `RELEASES` in crates/rynas-ui/src/news.rs and the English texts of their keys in
crates/rynas-ui/src/i18n.rs, and prints "## ✨ New in X.Y.Z" with one line per item. The
draft is a start: the notes may say more (where to find each item, fixes too small for the
window).
"""

import pathlib
import re
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
NEWS = ROOT / "crates/rynas-ui/src/news.rs"
I18N = ROOT / "crates/rynas-ui/src/i18n.rs"


def english() -> dict:
    text = I18N.read_text(encoding="utf-8")
    return {k: v.replace('\\"', '"') for k, v in re.findall(r'^\s*"([^"]+)" => "((?:[^"\\]|\\.)*)";', text, re.M)}


def items(version: str) -> list:
    text = NEWS.read_text(encoding="utf-8")
    table = text.split("pub const RELEASES", 1)[1].split("\n];", 1)[0]
    blocks = re.split(r"Release \{", table)[1:]
    for b in blocks:
        m = re.search(r'version: "([^"]+)"', b)
        if m and m.group(1) == version:
            return re.findall(r'Item \{ kind: Kind::(\w+), admin: (\w+), title: "([^"]+)", text: "([^"]+)"', b)
    return []


def main() -> int:
    if len(sys.argv) != 2:
        print(__doc__.strip(), file=sys.stderr)
        return 2
    version = sys.argv[1]
    found = items(version)
    if not found:
        print(f"no news for {version} in {NEWS.relative_to(ROOT)}", file=sys.stderr)
        return 1
    en = english()
    print(f"## ✨ New in {version}\n")
    for kind, _admin, title, text in found:
        label = "NEW" if kind == "New" else "FIX"
        print(f"- **{label} — {en.get(title, title)}:** {en.get(text, text)}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
