#!/usr/bin/env python3
"""Build the apt repository for the .deb files in dist/: python3 scripts/apt.py

Writes dist/apt, ready to publish at /deb:

  pool/main/h/hx/hx_<version>_<arch>.deb
  dists/stable/main/binary-<arch>/Packages(.gz)
  dists/stable/Release, InRelease, Release.gpg
  hx.asc

Release is signed by the key named with --key (default: the "hx apt" key),
or left unsigned with --unsigned. apt needs the signature, so unsigned output
is only for testing.
"""

import argparse
import email.utils
import gzip
import hashlib
import io
import os
import shutil
import subprocess
import sys
import tarfile
import time

ROOT = os.path.dirname(os.path.dirname(os.path.abspath(__file__)))
DIST = os.path.join(ROOT, "dist")
POOL = "pool/main/h/hx"
SUITE = "stable"
COMPONENT = "main"


def ar_members(data):
    """Yield (name, bytes) from an ar archive."""
    if not data.startswith(b"!<arch>\n"):
        raise ValueError("not an ar archive")
    pos = 8
    while pos + 60 <= len(data):
        header = data[pos:pos + 60]
        name = header[:16].decode().strip()
        size = int(header[48:58].decode().strip())
        pos += 60
        yield name.rstrip("/"), data[pos:pos + size]
        pos += size + (size % 2)


def control_from_deb(path):
    with open(path, "rb") as f:
        members = dict(ar_members(f.read()))
    tar = tarfile.open(fileobj=io.BytesIO(members["control.tar.gz"]), mode="r:gz")
    for member in tar.getmembers():
        if member.name.lstrip("./") == "control":
            return tar.extractfile(member).read().decode()
    raise ValueError(path + ": no control file")


def stanza(path, filename, control, size):
    """The deb's own control fields, plus the pool location apt looks for."""
    lines = control.rstrip("\n").splitlines()
    at = next((i for i, line in enumerate(lines) if line.startswith("Description:")), len(lines))
    with open(path, "rb") as f:
        data = f.read()
    extra = [
        f"Filename: {filename}",
        f"Size: {size}",
        f"MD5sum: {hashlib.md5(data).hexdigest()}",
        f"SHA256: {hashlib.sha256(data).hexdigest()}",
    ]
    return "\n".join(lines[:at] + extra + lines[at:]) + "\n"


def write(path, data):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "wb") as f:
        f.write(data)


def main():
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--key", default=os.environ.get("HX_APT_KEY", "hx apt"),
                    help="GPG key that signs Release (default: 'hx apt')")
    ap.add_argument("--unsigned", action="store_true", help="skip signing (testing only)")
    ap.add_argument("--out", default=os.path.join(DIST, "apt"))
    args = ap.parse_args()

    debs = sorted(f for f in os.listdir(DIST) if f.endswith(".deb"))
    if not debs:
        sys.exit("hx apt: no .deb files in dist/; run scripts/deb.py first")

    out = args.out
    shutil.rmtree(out, ignore_errors=True)
    per_arch = {}
    for name in debs:
        src = os.path.join(DIST, name)
        dest = os.path.join(out, POOL, name)
        os.makedirs(os.path.dirname(dest), exist_ok=True)
        shutil.copy2(src, dest)
        control = control_from_deb(src)
        arch = [line for line in control.splitlines() if line.startswith("Architecture:")][0]
        arch = arch.split(":", 1)[1].strip()
        per_arch.setdefault(arch, []).append(
            stanza(dest, f"{POOL}/{name}", control, os.path.getsize(dest)))

    hashes = []  # (path, bytes) relative to dists/stable
    for arch, stanzas in sorted(per_arch.items()):
        packages = "\n".join(stanzas).encode()
        base = f"{COMPONENT}/binary-{arch}"
        write(os.path.join(out, "dists", SUITE, base, "Packages"), packages)
        gz = gzip.compress(packages, 9, mtime=0)
        write(os.path.join(out, "dists", SUITE, base, "Packages.gz"), gz)
        hashes.append((f"{base}/Packages", packages))
        hashes.append((f"{base}/Packages.gz", gz))

    release = [
        "Origin: hx",
        "Label: hx",
        f"Suite: {SUITE}",
        f"Codename: {SUITE}",
        f"Date: {email.utils.formatdate(time.time(), usegmt=True)}",
        f"Architectures: {' '.join(sorted(per_arch))}",
        f"Components: {COMPONENT}",
        "Description: hx package repository",
        "MD5Sum:",
    ]
    release += [f" {hashlib.md5(data).hexdigest()} {len(data):>16} {path}" for path, data in hashes]
    release.append("SHA256:")
    release += [f" {hashlib.sha256(data).hexdigest()} {len(data):>16} {path}" for path, data in hashes]
    release_path = os.path.join(out, "dists", SUITE, "Release")
    write(release_path, ("\n".join(release) + "\n").encode())

    if args.unsigned:
        print("hx apt: Release left unsigned (--unsigned)")
    else:
        try:
            for cmd in (
                ["gpg", "--batch", "--yes", "--local-user", args.key, "--digest-algo", "SHA256",
                 "--clearsign", "--output", release_path + ".tmp", release_path],
                ["gpg", "--batch", "--yes", "--local-user", args.key, "--digest-algo", "SHA256",
                 "--armor", "--detach-sign", "--output", release_path + ".gpg", release_path],
            ):
                subprocess.run(cmd, check=True)
            public = subprocess.run(["gpg", "--armor", "--export", args.key],
                                    check=True, capture_output=True).stdout
        except (subprocess.CalledProcessError, FileNotFoundError) as e:
            sys.exit(f"hx apt: signing failed ({e}); create the '{args.key}' GPG key or use --unsigned")
        os.replace(release_path + ".tmp", os.path.join(out, "dists", SUITE, "InRelease"))
        write(os.path.join(out, "hx.asc"), public)
        print("hx apt: signed with " + args.key)

    print(f"hx apt: {out}")
    for path, _ in hashes:
        print("  dists/" + SUITE + "/" + path)


if __name__ == "__main__":
    main()
