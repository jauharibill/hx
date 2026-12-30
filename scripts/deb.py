#!/usr/bin/env python3
"""Build a Debian package for hx: python3 scripts/deb.py v0.6.0

Writes dist/hx_<version>_amd64.deb from the static release binary (see
scripts/release.sh), or the one given with --binary. Only the standard
library is used, so this runs on macOS as well as Linux: the .deb is an ar
archive of debian-binary, control.tar.gz and data.tar.gz.
"""

import argparse
import gzip
import hashlib
import io
import os
import tarfile
import sys

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DIST = os.path.join(ROOT, "dist")
EPOCH = int(os.environ.get("SOURCE_DATE_EPOCH", "0"))

MAINTAINER = "Bill Tanthowi Jauhari <bill@qiscus.co>"
HOMEPAGE = "https://helix.bill.web.id"

DESCRIPTION = """\
Helix (binary hx) is a Hermes alternative built in Rust: one CLI binary
with OpenAI-compatible and Anthropic providers, chat channels (Telegram/Slack),
local history pruning, prompt caching, skills, an MCP client, and permission
modes with credential/database guardrails.
"""

ARCHES = {"amd64": "amd64"}


def add_file(tar, name, mode, data):
    info = tarfile.TarInfo(name)
    info.size = len(data)
    info.mode = mode
    info.mtime = EPOCH
    info.uid = info.gid = 0
    info.uname = info.gname = "root"
    tar.addfile(info, io.BytesIO(data))


def tar_gz(files, directories=()):
    """files is [(path, mode, bytes)]; paths get the ./ prefix dpkg expects."""
    raw = io.BytesIO()
    with gzip.GzipFile(fileobj=raw, mode="wb", mtime=EPOCH) as gz:
        with tarfile.open(fileobj=gz, mode="w", format=tarfile.GNU_FORMAT) as tar:
            for path in directories:
                info = tarfile.TarInfo("./" + path)
                info.type = tarfile.DIRTYPE
                info.mode = 0o755
                info.mtime = EPOCH
                info.uid = info.gid = 0
                info.uname = info.gname = "root"
                tar.addfile(info)
            for path, mode, data in files:
                add_file(tar, "./" + path, mode, data)
    return raw.getvalue()


def ar_archive(members):
    """members is [(name, bytes)] in the order dpkg expects."""
    out = io.BytesIO()
    out.write(b"!<arch>\n")
    for name, data in members:
        header = "{:<16}{:<12}{:<6}{:<6}{:<8o}{:<10}".format(
            name, EPOCH, 0, 0, 0o100644, len(data)).encode()
        out.write(header + b"`\n")
        out.write(data)
        if len(data) % 2:
            out.write(b"\n")
    return out.getvalue()


def control_text(version, arch, installed):
    return (
        "Package: hx\n"
        f"Version: {version}\n"
        "Section: utils\n"
        "Priority: optional\n"
        f"Architecture: {arch}\n"
        "Depends: ca-certificates\n"
        f"Installed-Size: {installed}\n"
        f"Maintainer: {MAINTAINER}\n"
        f"Homepage: {HOMEPAGE}\n"
        "Description: Hermes alternative built in Rust, with CLI and chat channels\n"
        + "".join(" " + line + "\n" for line in DESCRIPTION.splitlines())
    )


def build(version, debarch, binary_path):
    if not os.path.exists(binary_path):
        sys.exit(f"hx deb: missing {binary_path}; build it as in scripts/release.sh first")

    readme = open(os.path.join(ROOT, "README.md"), "rb").read()
    license_text = open(os.path.join(ROOT, "LICENSE"), "rb").read()
    bin_data = open(binary_path, "rb").read()

    files = [
        ("usr/bin/hx", 0o755, bin_data),
        ("usr/share/doc/hx/README.md", 0o644, readme),
        ("usr/share/doc/hx/copyright", 0o644, license_text),
    ]
    sums = "".join(
        f"{hashlib.md5(data).hexdigest()}  {path}\n"
        for path, _, data in files if path.startswith("usr/bin/")
    )
    installed = (len(bin_data) + len(readme) + len(license_text) + 1023) // 1024

    control = control_text(version, debarch, installed).encode()
    control_tar = tar_gz([
        ("control", 0o644, control),
        ("md5sums", 0o644, sums.encode()),
    ])
    data_tar = tar_gz(
        files,
        directories=["usr", "usr/bin", "usr/share", "usr/share/doc", "usr/share/doc/hx"],
    )

    os.makedirs(DIST, exist_ok=True)
    name = f"hx_{version}_{debarch}.deb"
    path = os.path.join(DIST, name)
    with open(path, "wb") as f:
        f.write(ar_archive([
            ("debian-binary", b"2.0\n"),
            ("control.tar.gz", control_tar),
            ("data.tar.gz", data_tar),
        ]))
    return path


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("tag", help="release tag, for example v0.6.0")
    ap.add_argument("--arch", default="amd64", help="Debian architecture (default amd64)")
    ap.add_argument("--binary", default=os.path.join(ROOT, "target", "x86_64-unknown-linux-musl", "release", "hx"),
                    help="path to the built hx binary")
    args = ap.parse_args()
    version = args.tag[1:] if args.tag.startswith("v") else args.tag
    if args.arch not in ARCHES:
        sys.exit(f"hx deb: unsupported architecture {args.arch}")
    path = build(version, ARCHES[args.arch], args.binary)
    print(f"{path}  {os.path.getsize(path)} bytes")


if __name__ == "__main__":
    main()
