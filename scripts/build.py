#!/usr/bin/env python3
"""Create a native fnOS package or use a locked, prebuilt FFmpeg bundle."""
import argparse
import hashlib
import json
import os
from pathlib import Path
import shutil
import struct
import subprocess
import tarfile
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parent.parent
GLIBC_MIN = "2.28"
ARCH = {
    "amd64": ("x86", 62, "x86_64-unknown-linux-gnu", "/lib64/ld-linux-x86-64.so.2"),
    "arm64": ("arm", 183, "aarch64-unknown-linux-gnu", "/lib/ld-linux-aarch64.so.1"),
}


def digest(path):
    with path.open("rb") as stream:
        return hashlib.file_digest(stream, "sha256").hexdigest()


def check_elf(path, machine, *, interpreter=None):
    with path.open("rb") as stream:
        header = stream.read(64)
        if len(header) != 64 or header[:6] != b"\x7fELF\x02\x01" or struct.unpack_from("<H", header, 18)[0] != machine:
            raise SystemExit(f"ELF architecture mismatch: {path}")
        if interpreter is not None:
            offset = struct.unpack_from("<Q", header, 32)[0]
            entry_size, count = struct.unpack_from("<HH", header, 54)
            for index in range(count):
                stream.seek(offset + index * entry_size)
                kind, _, start, _, _, size = struct.unpack("<IIQQQQ", stream.read(40))
                if kind == 3:  # PT_INTERP
                    stream.seek(start)
                    if stream.read(size) == interpreter.encode() + b"\0":
                        return
                    break
            raise SystemExit(f"Expected glibc interpreter {interpreter}: {path}")


def add_engine(source, dest, machine, arch):
    lock = json.loads((ROOT / "scripts" / "ffmpeg-lock.json").read_text())
    artifact = lock["archives"][arch]
    repository = "https://github.com/FFmpeg-Builds/FFmpeg-Builds"
    if source is None:
        source = ROOT / ".cache" / "ffmpeg" / artifact["name"]
        if not source.exists():
            source.parent.mkdir(parents=True, exist_ok=True)
            with tempfile.TemporaryDirectory(dir=source.parent) as temporary:
                incoming = Path(temporary) / artifact["name"]
                url = f"{repository}/releases/download/{lock['tag']}/{artifact['name']}"
                subprocess.run(["curl", "-fsSL", "--retry", "2", "--max-time", "180", "-o", incoming, url],
                               check=True)
                if digest(incoming) != artifact["sha256"]:
                    raise SystemExit("FFmpeg archive checksum mismatch")
                incoming.replace(source)
    if digest(source) != artifact["sha256"]:
        raise SystemExit(f"FFmpeg archive checksum mismatch: {source}")
    dest.mkdir()
    top = artifact["name"].removesuffix(".tar.xz")
    names = {f"{top}/bin/ffmpeg": "ffmpeg", f"{top}/bin/ffprobe": "ffprobe",
             f"{top}/LICENSE.txt": "LICENSE.txt"}
    with tarfile.open(source, "r:xz") as archive:
        for item in archive:
            if item.name not in names:
                continue
            if not item.isfile():
                raise SystemExit(f"Invalid FFmpeg archive member: {item.name}")
            with archive.extractfile(item) as content, (dest / names[item.name]).open("wb") as output:
                shutil.copyfileobj(content, output)
    for name in ("ffmpeg", "ffprobe"):
        path = dest / name
        check_elf(path, machine)
        path.chmod(0o755)
    if not (dest / "LICENSE.txt").is_file():
        raise SystemExit("FFmpeg archive missing its license")
    (dest / "sources.txt").write_text(
        f"FFmpeg {lock['version']} (GPL version 3)\n"
        f"Binary release: {repository}/releases/tag/{lock['tag']}\n"
        f"FFmpeg source: https://github.com/FFmpeg/FFmpeg/tree/{lock['ffmpegCommit']}\n"
        f"Build scripts and bundled library sources: {repository}/tree/{lock['builderCommit']}/scripts.d\n"
        f"Build workflow: {repository}/actions/runs/{lock['builderRun']}\n"
        f"Original binary archive SHA-256: {artifact['sha256']}\n"
    )

def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--arch", required=True, choices=ARCH)
    parser.add_argument("--fnpack", default="fnpack")
    parser.add_argument("--ffmpeg-archive", type=Path, help="use a local copy of the locked archive")
    parser.add_argument("--system-ffmpeg", action="store_true", help="use the NAS FFmpeg")
    parser.add_argument("--sign", action="store_true")
    parser.add_argument("--version-tag", help="verify a release tag such as v0.2.19")
    args = parser.parse_args()
    fnpack = shutil.which(args.fnpack)
    if fnpack is None:
        parser.error("fnpack is required")
    fnpack = Path(fnpack).resolve()
    if args.system_ffmpeg and args.ffmpeg_archive:
        parser.error("choose either --system-ffmpeg or --ffmpeg-archive")
    manifest_contents = (ROOT / "package" / "manifest").read_text()
    version = next(line.split("=", 1)[1] for line in manifest_contents.splitlines() if line.startswith("version="))
    cargo_version = tomllib.loads((ROOT / "Cargo.toml").read_text())["package"]["version"]
    if version != cargo_version:
        parser.error(f"version mismatch: FPK manifest {version}, Cargo.toml {cargo_version}")
    if args.version_tag is not None and args.version_tag != f"v{version}":
        parser.error(f"tag mismatch: expected v{version}, got {args.version_tag}")
    platform, machine, triple, interpreter = ARCH[args.arch]
    subprocess.run(["cargo", "zigbuild", "--release", "--locked", "--target", f"{triple}.{GLIBC_MIN}"],
                   cwd=ROOT, check=True)
    cargo_target = Path(os.environ.get("CARGO_TARGET_DIR", "target"))
    built = ROOT / cargo_target / triple / "release" / "video-transcode"
    check_elf(built, machine, interpreter=interpreter)
    with tempfile.TemporaryDirectory(prefix="fnos-transcode-build-") as temp:
        stage = Path(temp) / "video-transcode"
        shutil.copytree(ROOT / "package", stage)
        (stage / "wizard").mkdir(exist_ok=True)
        (stage / "manifest").write_text(manifest_contents.replace("@PLATFORM@", platform))
        for notice in ("LICENSE", "THIRD_PARTY_NOTICES.md"):
            shutil.copy2(ROOT / notice, stage / "app" / notice)
        binary = stage / "app" / "bin" / "video-transcode"
        binary.parent.mkdir()
        shutil.copy2(built, binary)
        if not args.system_ffmpeg:
            add_engine(args.ffmpeg_archive, stage / "app" / "ffmpeg", machine, args.arch)
        command = [fnpack, "build"]
        if not args.sign:
            command.append("--nosign")
        subprocess.run(command, cwd=stage, check=True)
        artifacts = list(stage.glob("*.fpk")) + list(Path(temp).glob("*.fpk"))
        if len(artifacts) != 1:
            raise SystemExit("Expected one FPK from fnpack")
        dist = ROOT / "dist"
        dist.mkdir(exist_ok=True)
        edition = "-system" if args.system_ffmpeg else ""
        target = dist / f"video-transcode-{version}-{args.arch}{edition}.fpk"
        shutil.copy2(artifacts[0], target)
        target.with_suffix(".fpk.sha256").write_text(f"{digest(target)}  {target.name}\n")
        print(target)


if __name__ == "__main__":
    main()
