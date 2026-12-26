#!/usr/bin/env python3
"""Generate a reviewable notices file for the Linux or Windows server release."""

import argparse
import json
from pathlib import Path
import subprocess


ROOT = Path(__file__).resolve().parents[1]
TARGETS = ("x86_64-unknown-linux-gnu", "x86_64-pc-windows-msvc")
# cargo-about falls back to a generic text for these locked versions even
# though the crate archive has a notice. Preserve the original file instead.
# A new fallback (including a version change) fails pending review.
FALLBACKS = {
    ("libm", "0.2.16"): "LICENSE.txt",
    ("siphasher", "1.0.3"): "COPYING",
    ("whoami", "2.1.3"): "LICENSE_MIT",
    ("windows-link", "0.2.1"): "license-mit",
    ("windows-sys", "0.61.2"): "license-mit",
}


def identity(package):
    return package["name"], package["version"]


def label(package):
    return " ".join(identity(package))


def original_notice(package, filename):
    path = Path(package["manifest_path"]).parent / filename
    return path.read_text(encoding="utf-8").strip()


def generate(target):
    inventory = json.loads(subprocess.check_output(
        [
            "cargo", "about", "generate", "--locked", "--fail",
            "--manifest-path", "crates/server/server/Cargo.toml",
            "--config", "about.toml", "--target", target, "--format", "json",
        ],
        cwd=ROOT,
    ))
    packages = {
        entry["package"]["id"]: entry["package"]
        for entry in inventory["crates"]
        if entry["package"]["source"] is not None
    }
    covered = set()
    sections = []
    for license in inventory["licenses"]:
        external = [
            entry["crate"] for entry in license["used_by"]
            if entry["crate"]["source"] is not None
        ]
        if not external:
            continue
        covered.update(package["id"] for package in external)
        if license["source_path"] is None:
            for package in external:
                filename = FALLBACKS.get(identity(package))
                if not filename or license["id"] != "MIT":
                    raise ValueError(f"Unreviewed licence fallback: {label(package)}")
                notice = original_notice(package, filename)
                # COPYING contains the actual copyright attribution, but
                # refers to MIT's terms by URL. Include those terms as well.
                if package["name"] == "siphasher":
                    terms = license["text"]
                    marker = "Permission is hereby granted"
                    notice += "\n\n" + terms[terms.index(marker):].strip()
                sections.append((license["id"], label(package), notice))
        else:
            names = ", ".join(sorted(label(package) for package in external))
            sections.append((license["id"], names, license["text"].strip()))

    if covered != set(packages):
        raise ValueError("License report does not cover every external package")

    # Retain additional packaged NOTICE and attribution files even when
    # cargo-about selected a different acceptable license.
    for package in packages.values():
        source = Path(package["manifest_path"]).parent
        for path in source.iterdir():
            if path.is_file() and path.name.upper().startswith(("NOTICE", "COPYRIGHT")):
                sections.append(
                    ("Additional notice", label(package), path.read_text(encoding="utf-8").strip())
                )

    result = [
        f"OpenShard server third-party notices ({target})",
        "",
        "Generated from the locked openshard-server dependency graph.",
        "Includes build dependencies; excludes dev-only and client dependencies.",
        "OpenShard's own license texts are supplied separately.",
        "",
        "Bundled SQLite in libsqlite3-sys is dedicated to the public domain:",
        "https://sqlite.org/copyright.html",
    ]
    for spdx, names, notice in sorted(sections):
        result.extend(("", "=" * 72, spdx, names, "", notice))
    return "\n".join(result) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", required=True, choices=TARGETS)
    parser.add_argument("--output", required=True, type=Path)
    args = parser.parse_args()
    notices = generate(args.target)
    args.output.write_text(notices, encoding="utf-8", newline="\n")


if __name__ == "__main__":
    main()
