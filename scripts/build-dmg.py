"""Build or verify the Elite Studio drag-to-Applications disk image."""

import argparse
from contextlib import contextmanager, nullcontext
import os
from pathlib import Path
import plistlib
import shutil
import subprocess
import sys
import tempfile


ROOT = Path(__file__).resolve().parents[1]
APP_NAME = "Elite Studio.app"
DMG_NAME = "Elite-Studio-macos-arm64.dmg"
BACKGROUND = Path("Contents/Resources/installer-background.tiff")
HDIUTIL = "/usr/bin/hdiutil"
CODESIGN = "/usr/bin/codesign"


def run(*args):
    subprocess.run(args, check=True)


@contextmanager
def scratch_in(directory):
    scratch = Path(tempfile.mkdtemp(prefix=".elite-dmg.", dir=directory)).resolve()
    try:
        yield scratch
    finally:
        # Preserve scratch if macOS could not detach one of our mounts.
        if any(os.path.ismount(path) for path in scratch.iterdir()):
            print(f"Disk still mounted. Scratch preserved at {scratch}", file=sys.stderr)
        else:
            shutil.rmtree(scratch)


@contextmanager
def mounted(image, mount, *, writable=False):
    mount.mkdir()
    try:
        mode = [] if writable else ["-readonly"]
        run(HDIUTIL, "attach", "-quiet", "-nobrowse", "-noautoopen", "-mountpoint", mount, *mode, image)
        yield
    finally:
        if os.path.ismount(mount):
            run(HDIUTIL, "detach", "-quiet", mount)


def compile_layout(scratch):
    layout = scratch / "dmg-layout"
    run(
        "/usr/bin/xcrun", "clang", "-fobjc-arc", "-Wall", "-Wextra", "-Werror",
        "-Wno-deprecated-declarations", "-framework", "Foundation", "-framework", "CoreServices",
        ROOT / "packaging/dmg-layout.m", "-o", layout,
    )
    return layout


def attached_mount(image):
    info = plistlib.loads(subprocess.check_output([HDIUTIL, "info", "-plist"]))
    for attachment in info["images"]:
        path = attachment.get("image-path")
        if path and Path(path).resolve() == image.resolve():
            for entity in attachment["system-entities"]:
                point = entity.get("mount-point")
                if point and os.path.ismount(point):
                    return Path(point)
    return None


def verify(image, scratch, layout, *, distributed=False, allow_attached=False):
    run(CODESIGN, "--verify", "--strict", image)
    if distributed:
        run("/usr/bin/xcrun", "stapler", "validate", image)
        run("/usr/sbin/spctl", "--assess", "--type", "open", "--context", "context:primary-signature", image)
    # Finder aliases prefer an existing mount when the same image is attached twice.
    existing = attached_mount(image) if allow_attached else None
    point = existing or scratch / "verification"
    with nullcontext() if existing else mounted(image, point):
        run(layout, "verify", point)
        app = point / APP_NAME
        run(sys.executable, ROOT / "scripts/check-app.py", app)
        if distributed:
            run("/usr/bin/xcrun", "stapler", "validate", app)
            run("/usr/bin/syspolicy_check", "distribution", app)


def build(app, output, identity, *, distribution):
    if not (app / BACKGROUND).is_file():
        raise ValueError("Build Elite Studio.app with scripts/build-app.sh first")
    if output.exists() or output.is_symlink():
        raise FileExistsError(f"Installer already exists at {output}")
    if distribution and identity == "-":
        raise ValueError("Distribution requires a Developer ID Application identity")
    run(CODESIGN, "--verify", "--deep", "--strict", app)
    output.parent.mkdir(parents=True, exist_ok=True)
    with scratch_in(output.parent) as scratch:
        layout = compile_layout(scratch)
        source = scratch / "source"
        source.mkdir()
        run("/usr/bin/ditto", app, source / APP_NAME)
        writable = scratch / "layout.dmg"
        run(HDIUTIL, "create", "-quiet", "-format", "UDRW", "-fs", "HFS+", "-volname",
            "Elite Studio", "-srcfolder", source, writable)
        point = scratch / "layout"
        with mounted(writable, point, writable=True):
            (point / "Applications").symlink_to("/Applications")
            run(layout, "write", point)
        image = scratch / DMG_NAME
        run(HDIUTIL, "convert", "-quiet", writable, "-format", "UDZO", "-o", image)
        timestamp = "--timestamp" if distribution else "--timestamp=none"
        run(CODESIGN, "--sign", identity, timestamp, image)
        if distribution:
            details = subprocess.check_output([CODESIGN, "-dv", "--verbose=2", image], stderr=subprocess.STDOUT)
            if b"Authority=Developer ID Application:" not in details:
                raise ValueError("Installer requires a Developer ID Application signature")
        verify(image, scratch, layout)
        # Publish only a verified image. A concurrent build cannot replace one already there.
        os.link(image, output)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--app", type=Path, default=ROOT / "dist" / APP_NAME)
    parser.add_argument("--output", type=Path, default=ROOT / "dist" / DMG_NAME)
    parser.add_argument("--identity", default="-")
    parser.add_argument("--distribution", action="store_true")
    parser.add_argument("--verify", type=Path, metavar="DMG", help="Verify an existing disk image")
    args = parser.parse_args()
    if args.verify:
        with scratch_in(None) as scratch:
            verify(
                args.verify.absolute(), scratch, compile_layout(scratch),
                distributed=args.distribution, allow_attached=not args.distribution,
            )
    else:
        result = args.output.absolute()
        build(args.app.absolute(), result, args.identity, distribution=args.distribution)
        print(result)


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, subprocess.CalledProcessError) as error:
        sys.exit(str(error))
