# SPDX-License-Identifier: GPL-3.0-or-later
# Copyright (C) 2026 Vostranox

"""Turns the raw output of match.el into tests/vectors/match/<file>.json.

Usage: python3 -I compact.py RAW_DIR OUT_DIR

The vectors keep every field of the raw output; the four errors the commands raise everywhere become
short codes (`codes` in each file maps them back), which shrinks the files about three times.
"""

import json
import os
import sys

CODES = {
    "ERR:No matching text object here": "E1",
    "ERR:No matching delimiter here": "E2",
    "ERR:No enclosing bracket pair or quotes": "E3",
    "ERR:No larger matching scope here": "E4",
}


def code(value):
    """A result with its error message replaced by its code."""
    if isinstance(value, str):
        return CODES.get(value, value)
    if isinstance(value, list):
        return [code(v) for v in value]
    if isinstance(value, dict):
        return {k: code(v) for k, v in value.items()}
    return value


def main(raw, out):
    os.makedirs(out, exist_ok=True)
    for name in sorted(os.listdir(raw)):
        if not name.endswith(".json"):
            continue
        with open(os.path.join(raw, name), encoding="utf-8") as f:
            data = json.load(f)
        for key in ("objects", "jump1", "jump2", "mark_inside", "mark_sexp", "sequences"):
            if key in data:
                data[key] = code(data[key])
        data["codes"] = {v: k[len("ERR:"):] for k, v in CODES.items()}
        with open(os.path.join(out, name), "w", encoding="utf-8") as f:
            json.dump(data, f, ensure_ascii=False, separators=(",", ":"))
            f.write("\n")


if __name__ == "__main__":
    main(sys.argv[1], sys.argv[2])
