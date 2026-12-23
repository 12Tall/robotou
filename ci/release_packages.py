"""Use one target list for runner selection, packaging and publication."""
import hashlib
import json
import os
from pathlib import Path
import shutil
import sys

RUNNERS = {
    "x86_64-unknown-linux-gnu": "ubuntu-24.04",
    "aarch64-unknown-linux-gnu": "ubuntu-24.04-arm",
    "x86_64-unknown-linux-musl": "ubuntu-24.04",
    "aarch64-unknown-linux-musl": "ubuntu-24.04-arm",
    "x86_64-pc-windows-msvc": "windows-latest",
    "x86_64-apple-darwin": "macos-15-intel",
    "aarch64-apple-darwin": "macos-15",
}
INSTALLERS = ["install.sh", "install.ps1"]


def selected(source):
    targets = source.replace(",", " ").split()
    if not targets or len(set(targets)) != len(targets) or set(targets) - RUNNERS.keys():
        raise ValueError("Expected one or more distinct supported targets")
    return targets


def matrix(targets):
    jobs = {"static": [], "native": []}
    for target in targets:
        kind = "static" if target.endswith("-musl") else "native"
        jobs[kind].append({"os": RUNNERS[target], "target": target})
    return jobs


def packages(target):
    suffix = ".zip" if "windows" in target else ".tar.gz"
    yield f"robotou-{target}{suffix}"
    if target.endswith("-apple-darwin"):
        arch = "arm64" if target.startswith("aarch64") else "x86_64"
        yield f"Robotou-{arch}.app.zip"


def digest(path):
    if path.is_symlink() or not path.is_file() or not path.stat().st_size:
        raise ValueError(f"Expected a nonempty file at {path}")
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def manifest(folder, names):
    return "".join(f"{digest(folder / name)}  {name}\n" for name in sorted(names))


def verify(folder, names):
    checksums = (folder / "SHA256SUMS").read_text(encoding="ascii").splitlines()
    if sorted(checksums) != sorted(manifest(folder, names).splitlines()):
        raise ValueError(f"Missing or mismatched checksums in {folder}")


def assemble(root, targets):
    dest = root / "dist"
    dest.mkdir()
    names = INSTALLERS.copy()
    for target in targets:
        folder = root / "packages" / f"desktop-{target}"
        verify(folder, packages(target))
        for name in packages(target):
            shutil.copy2(folder / name, dest / name)
            names.append(name)
    for name in INSTALLERS:
        shutil.copy2(root / name, dest / name)
    (dest / "SHA256SUMS").write_text(manifest(dest, names), encoding="ascii")


def verify_dist(dest, targets):
    names = INSTALLERS + [name for target in targets for name in packages(target)]
    if {p.name for p in dest.iterdir()} != set(names) | {"SHA256SUMS"}:
        raise ValueError("Release files do not match the selected targets")
    verify(dest, names)


if __name__ == "__main__":
    command = sys.argv[1]
    stable = Path("ci/release-targets.txt").read_text()
    if command == "matrix":
        default = stable if os.environ.get("STABLE") == "true" else " ".join(RUNNERS)
        targets = selected(os.environ.get("TARGETS") or default)
        for kind, jobs in matrix(targets).items():
            print(f"{kind}=" + json.dumps({"include": jobs}, separators=(",", ":")))
            print(f"{kind}_count={len(jobs)}")
    elif command == "assemble":
        assemble(Path.cwd(), selected(stable))
        verify_dist(Path("dist"), selected(stable))
    elif command == "verify":
        verify_dist(Path("dist"), selected(stable))
    else:
        raise SystemExit("Expected matrix, assemble or verify")
