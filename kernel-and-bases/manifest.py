#!/usr/bin/env python3
"""Read manifest.toml, for the scripts and workflows.

  manifest.py NAME KEY     one value, such as `manifest.py kernel version`
"""
import os, sys, tomllib

HERE = os.path.dirname(os.path.abspath(__file__))
with open(os.path.join(HERE, "manifest.toml"), "rb") as f:
    MANIFEST = tomllib.load(f)


if __name__ == "__main__":
    match sys.argv[1:]:
        case [name, key] if key in MANIFEST.get(name, {}):
            print(MANIFEST[name][key])
        case _:
            sys.exit(__doc__)
