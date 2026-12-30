#!/usr/bin/env python3
"""Read manifest.toml, for the scripts and workflows.

  manifest.py IMAGE KEY       one value, such as `manifest.py kernel version`
  manifest.py of-tag TAG      the image that a tag is of: `kernel` for kernel-6.12.122-1. Fails if the manifest has another version
"""
import os, sys, tomllib

HERE = os.path.dirname(os.path.abspath(__file__))
with open(os.path.join(HERE, "manifest.toml"), "rb") as f:
    IMAGES = tomllib.load(f)


def tag(image):
    return f"{image}-{IMAGES[image]['version']}"


def main(args):
    match args:
        case ["of-tag", wanted]:
            found = [i for i in IMAGES if tag(i) == wanted]
            if not found:
                sys.exit(f"{wanted} is not in image/manifest.toml, which has {', '.join(map(tag, IMAGES))}")
            print(found[0])
        case [image, key] if key in IMAGES.get(image, {}):
            print(IMAGES[image][key])
        case _:
            sys.exit(__doc__)


if __name__ == "__main__":
    main(sys.argv[1:])
