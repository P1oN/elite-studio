"""Check the signed bundle and replay the profile plan fixtures without opening USB."""

import argparse
import copy
import hashlib
import json
import subprocess
from pathlib import Path


def main():
    root = Path(__file__).resolve().parents[1]
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("app", nargs="?", type=Path, default=root / "dist/Elite Studio.app")
    app = parser.parse_args().app.resolve()
    helper = app / "Contents/Helpers/elite-studio-profile"
    gui = app / "Contents/MacOS/elite-studio"
    subprocess.run(["/usr/bin/codesign", "--verify", "--deep", "--strict", app], check=True)
    subprocess.run(["/usr/bin/lipo", "-verify_arch", "arm64", gui], check=True)
    subprocess.run(["/usr/bin/lipo", "-verify_arch", "arm64", helper], check=True)
    digest = hashlib.sha256(helper.read_bytes()).hexdigest()
    if digest.encode("ascii") not in gui.read_bytes():
        raise ValueError("GUI does not contain the bundled helper's SHA-256")
    linked = subprocess.check_output(["/usr/bin/otool", "-L", helper], text=True)
    for dependency in linked.splitlines()[1:]:
        path = dependency.strip().split(" (compatibility version", 1)[0]
        if not path.startswith(("/System/Library/", "/usr/lib/")):
            raise ValueError(f"Unexpected runtime dependency: {path}")

    fixtures = root / "helper/testdata"
    snapshots = {
        "hardware": json.loads((fixtures / "profiles-before.json").read_text()),
        "no_keyboard_reference": json.loads(
            (fixtures / "profiles-no-keyboard-reference.json").read_text()
        ),
    }
    cases = json.loads((fixtures / "plans.json").read_text())
    for case in cases:
        source = copy.deepcopy(snapshots[case.get("source_fixture", "hardware")])
        for slot in source:
            for page in slot["pages"]:
                if page["page_id"] in case["source_pages"]:
                    page["hex"] = case["source_pages"][page["page_id"]]
        request = {"slot": 3, "snapshot": source, "edits": case["edits"]}
        command = [helper, "preview", json.dumps(request, separators=(",", ":"))]
        preview = json.loads(subprocess.check_output(command, env={}, cwd="/", timeout=10))
        gui_preview = json.loads(subprocess.check_output(
            [gui, "--offline-preview"], input=command[2].encode(), env={}, cwd="/", timeout=10
        ))
        if gui_preview != preview:
            raise ValueError(f"App and helper disagree: {case['name']}")
        if preview != case["preview"]:
            raise ValueError(f"Packaged preview differs from expected plan: {case['name']}")
    print(f"Signed bundle, pinned helper, system libraries and {len(cases)} offline previews in both binaries passed.")


if __name__ == "__main__":
    main()
