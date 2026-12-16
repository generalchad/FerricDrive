"""Validate a release request against Cargo's workspace membership (Python 3.11+)."""

import json
from pathlib import Path
import re
import subprocess
import sys
import tomllib


def release_tag(requested=None):
    metadata = json.loads(subprocess.check_output([
        "cargo", "metadata", "--format-version", "1", "--no-deps", "--locked"
    ]))
    root = Path(metadata["workspace_root"])
    with (root / "Cargo.toml").open("rb") as manifest:
        version = tomllib.load(manifest)["workspace"]["package"]["version"]
    if not re.fullmatch(r"[0-9]+\.[0-9]+\.[0-9]+", version):
        raise ValueError("Expected a workspace release version of X.Y.Z")
    for package in metadata["packages"]:
        with Path(package["manifest_path"]).open("rb") as manifest:
            declared = tomllib.load(manifest)["package"]["version"]
        if declared != {"workspace": True} or package["version"] != version:
            raise ValueError(f"{package['name']} must inherit workspace version {version}")
    tag = f"v{version}"
    if requested is not None and requested not in (version, tag):
        raise ValueError(f"Release request must match {tag}")
    return tag


if __name__ == "__main__":
    try:
        print(release_tag(*sys.argv[1:]))
    except ValueError as error:
        sys.exit(str(error))
