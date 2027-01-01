"""Plan the release jobs after the exact-commit CI check passes."""

import json
import os


def release_matrix(env):
    arm = "aarch64-apple-darwin"
    intel = "x86_64-apple-darwin"
    if (
        env["GITHUB_EVENT_NAME"] == "push"
        and env["GITHUB_REF"].startswith("refs/tags/v")
        and env.get("LOCAL_MACOS_SHA")
        and env["LOCAL_MACOS_SHA"] == env["GITHUB_SHA"]
    ):
        # The release controller provisions one disposable VM for this run.
        macs = [dict(name="macos", os="pockets-mac-" + env["GITHUB_RUN_ID"],
                     targets=f"{arm},{intel}")]
    else:
        hosted = env.get("MACOS_RUNNER") or "macos-26-intel"
        macs = [
            dict(name="macos-arm64", os=hosted, targets=arm),
            dict(name="macos-x64", os=hosted, targets=intel),
        ]

    return {"include": [
        *macs,
        dict(name="linux-x64", os="ubuntu-latest", targets="x86_64-unknown-linux-gnu"),
        dict(name="linux-arm64", os="ubuntu-24.04-arm", targets="aarch64-unknown-linux-gnu"),
    ]}


if __name__ == "__main__":
    print("matrix=" + json.dumps(release_matrix(os.environ)))
