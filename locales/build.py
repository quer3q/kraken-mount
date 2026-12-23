#!/usr/bin/env python3
"""The translations: check them, compare one with English, put them into the web page.

  python3 locales/build.py              check every file (CI runs this)
  python3 locales/build.py review de    each text of a language next to the English one
  python3 locales/build.py page OUT     check, then write src/ui.html with the texts and the version in it
"""
import json
import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
LOCALES = ROOT / "locales"


def load(path):
    def pairs(items):
        keys = [k for k, _ in items]
        twice = sorted({k for k in keys if keys.count(k) > 1})
        if twice:
            raise ValueError(f"written twice: {', '.join(twice)}")
        return dict(items)

    return json.loads(path.read_text(encoding="utf-8"), object_pairs_hook=pairs)


def holes(text):
    return sorted(set(re.findall(r"\{\w+\}", text)))


def check():
    """Every file as {folder: {language: texts}}, and the errors. A missing text only shows in English."""
    texts, errors = {"ui": {}, "toasts": {}}, []
    for folder, langs in texts.items():
        english = load(LOCALES / folder / "en.json")
        for path in sorted((LOCALES / folder).glob("*.json")):
            name = f"locales/{folder}/{path.name}"
            try:
                own = langs[path.stem] = load(path)
            except ValueError as e:
                errors.append(f"{name}: {e}")
                continue
            for key, text in own.items():
                if key not in english:
                    errors.append(f"{name}: {key}: not in en.json")
                elif not isinstance(text, str) or not text.strip():
                    errors.append(f"{name}: {key}: empty or not a text")
                elif holes(text) != holes(english[key]):
                    errors.append(f"{name}: {key}: must use {holes(english[key])}, uses {holes(text)}")
            missing = [k for k in english if k not in own]
            if missing:
                print(f"{name}: in English until translated: {', '.join(missing)}", file=sys.stderr)
    return texts, errors


def check_lists(page, ui):
    """A UI language is a file, a LANGS row (src/ui.html) and a UI_LANGS entry (src/config.rs)."""
    table = re.search(r"^var LANGS = \{(.*?)^\};", page, re.S | re.M)[1]
    config = (ROOT / "src/config.rs").read_text(encoding="utf-8")
    config = re.search(r"UI_LANGS: &\[&str\] = &\[(.*?)\];", config, re.S)[1]
    lists = {"LANGS in src/ui.html": re.findall(r"(\w+): \{ name:", table),
             "UI_LANGS in src/config.rs": re.findall(r'"([^"]+)"', config)}
    return [f"{where} and the files in locales/ui differ: {', '.join(sorted(set(langs) ^ set(ui)))}"
            for where, langs in lists.items() if set(langs) != set(ui)]


def main(args):
    texts, errors = check()
    page = (ROOT / "src/ui.html").read_text(encoding="utf-8")
    errors += check_lists(page, texts["ui"])
    if errors:
        sys.exit("\n".join(errors))
    if args[:1] == ["review"] and len(args) == 2:
        for folder, langs in texts.items():
            if args[1] not in langs:
                continue
            for key, english in langs["en"].items():
                own = langs[args[1]].get(key, "")
                note = "  (missing)" if not own else "  (same as English)" if own == english else ""
                print(f"{folder}/{key}{note}\n  en: {english}\n  {args[1]}: {own}")
    elif args[:1] == ["page"] and len(args) == 2:
        # A "<" could end or break the page's <script>; old WebKit takes no raw U+2028/9 in a string.
        messages = json.dumps(texts["ui"], ensure_ascii=False, separators=(",", ":"))
        messages = messages.replace("<", "\\u003c").replace("\u2028", "\\u2028").replace("\u2029", "\\u2029")
        cargo = (ROOT / "Cargo.toml").read_text(encoding="utf-8")
        version = re.search(r'^version = "(.*)"', cargo, re.M)[1]
        if page.count("__MESSAGES__") != 1:
            sys.exit("src/ui.html: __MESSAGES__ must be there once")
        page = page.replace("__VERSION__", version).replace("__MESSAGES__", messages)
        Path(args[1]).write_text(page, encoding="utf-8")
    elif args:
        sys.exit(__doc__)
    else:
        print(f"ok: {len(texts['ui'])} UI languages, {len(texts['toasts'])} toast languages")


main(sys.argv[1:])
