#!/usr/bin/env python3
"""Build Hallmark's macOS .app bundle and .dmg with optional signing/notarisation.

Code signing and notarisation are gated on repository secrets:
  MACOS_CERTIFICATE            base64-encoded PKCS#12 developer ID certificate
  MACOS_CERTIFICATE_PASSWORD   password for the PKCS#12 bundle
  MACOS_SIGNING_IDENTITY       signing identity (optional; auto-detected from cert)
  MACOS_NOTARIZATION_USERNAME  Apple ID for notarytool
  MACOS_NOTARIZATION_PASSWORD  app-specific password for notarytool
  MACOS_NOTARIZATION_TEAM_ID   Apple Developer Team ID

When any required secret is absent, the script emits a clear notice and produces
an unsigned .app/.dmg suitable for E2E smoke tests on forks and dry runs.

Usage:
    python3 scripts/package_macos.py --bin-dir target/release --out-dir dist \
        [--version v0.0.1] [--sign] [--notarize]
"""

import argparse
import base64
import os
import re
import shutil
import subprocess
import sys
from pathlib import Path
from xml.sax.saxutils import escape

sys.path.insert(0, str(Path(__file__).resolve().parent))
import packaging_common as common  # noqa: E402

NOTICE_MISSING = (
    "::notice::macOS code signing skipped: MACOS_CERTIFICATE / "
    "MACOS_CERTIFICATE_PASSWORD are not configured (expected on forks and dry runs); "
    "building an unsigned .app and .dmg for smoke testing."
)
NOTICE_NOTARY_MISSING = (
    "::notice::macOS notarisation skipped: MACOS_NOTARIZATION_USERNAME / "
    "MACOS_NOTARIZATION_PASSWORD / MACOS_NOTARIZATION_TEAM_ID are not configured; "
    "building a signed but unnotarised .app and .dmg."
)


def bundle_version(version: str) -> str:
    nums = re.findall(r"\d+", common.clean_version(version))
    parts = (nums + ["0", "0", "0"])[:3]
    return ".".join(str(min(int(p), 65535)) for p in parts)


def info_plist(version: str, ts: int) -> str:
    short = common.clean_version(version)
    build = bundle_version(version)
    return f"""<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleDevelopmentRegion</key><string>en</string>
  <key>CFBundleDisplayName</key><string>Hallmark</string>
  <key>CFBundleExecutable</key><string>{common.BINARY_APP}</string>
  <key>CFBundleIconFile</key><string>Hallmark</string>
  <key>CFBundleIdentifier</key><string>{escape(common.APP_ID)}</string>
  <key>CFBundleInfoDictionaryVersion</key><string>6.0</string>
  <key>CFBundleName</key><string>Hallmark</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>{escape(short)}</string>
  <key>CFBundleVersion</key><string>{escape(build)}</string>
  <key>LSMinimumSystemVersion</key><string>12.0</string>
  <key>NSHighResolutionCapable</key><true/>
  <key>NSPrincipalClass</key><string>NSApplication</string>
  <key>CFBundleDocumentTypes</key><array/>
  <key>NSHumanReadableCopyright</key><string>Copyright 2026 Hallmark contributors (Apache-2.0)</string>
</dict>
</plist>
"""


def sign_bundle(app: Path, identity: str) -> None:
    common.run(["codesign", "--force", "--deep", "--options", "runtime", "--sign", identity, str(app)])


def setup_keychain(work: Path, b64_cert: str, password: str) -> tuple[Path, str]:
    keychain = work / "hallmark-signing.keychain-db"
    keychain_pass = "hallmark-ci-ephemeral-keychain"
    common.run(["security", "create-keychain", "-p", keychain_pass, str(keychain)])
    common.run(["security", "set-keychain-settings", "-lut", "21600", str(keychain)])
    common.run(["security", "unlock-keychain", "-p", keychain_pass, str(keychain)])
    common.run(
        ["security", "set-key-partition-list", "-S", "apple-tool:,apple:,codesign:", "-s", "-k", keychain_pass, str(keychain)]
    )
    pfx = work / "signing-cert.p12"
    pfx.write_bytes(base64.b64decode(b64_cert))
    common.run_quiet(
        ["security", "import", str(pfx), "-k", str(keychain), "-P", password, "-T", "/usr/bin/codesign", "-T", "/usr/bin/productsign"],
        "security import signing certificate",
    )
    pfx.unlink(missing_ok=True)
    common.run(["security", "list-keychains", "-d", "user", "-s", str(keychain), os.environ.get("HOME", "") + "/Library/Keychains/login.keychain-db"])
    return keychain, keychain_pass


def detect_identity(keychain: Path) -> str:
    out = subprocess.check_output(
        ["security", "find-certificate", "-a", "-c", "Developer ID Application", "-Z", str(keychain)],
        text=True,
        stderr=subprocess.DEVNULL,
    )
    hashes = re.findall(r"SHA-1 hash:\s*([0-9A-Fa-f]{40})", out)
    if not hashes:
        raise SystemExit("ERROR: no 'Developer ID Application' certificate found in signing keychain")
    return hashes[0]


def notarize(path: Path, username: str, password: str, team_id: str, keychain: Path, keychain_pass: str) -> None:
    profile = "hallmark-notary"
    common.run_quiet(
        [
            "xcrun", "notarytool", "store-credentials", profile,
            "--apple-id", username, "--password", password, "--team-id", team_id,
            "--keychain", str(keychain),
        ],
        "xcrun notarytool store-credentials",
    )
    common.run(
        ["xcrun", "notarytool", "submit", str(path), "--keychain-profile", profile, "--wait"],
        env={**os.environ, "NOTARY_KEYCHAIN_PASSWORD": keychain_pass},
    )
    common.run(["xcrun", "stapler", "staple", str(path)])


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin-dir", type=Path, required=True)
    parser.add_argument("--out-dir", type=Path, required=True)
    parser.add_argument("--version", default=common.workspace_version())
    parser.add_argument("--sign", action="store_true", help="enable signing when credentials are available")
    parser.add_argument("--notarize", action="store_true", help="enable notarisation when credentials are available")
    args = parser.parse_args()

    version = common.clean_version(args.version)
    ts = common.epoch()
    args.out_dir.mkdir(parents=True, exist_ok=True)
    work = args.out_dir / "_macos-build"
    if work.exists():
        shutil.rmtree(work)
    work.mkdir(parents=True)

    for name in (common.BINARY_APP, common.BINARY_CLI):
        src = args.bin_dir / name
        if not src.is_file():
            raise SystemExit(f"ERROR: missing binary {src}")

    # Deterministic ICNS from the same generator that produces packaging/icons/hallmark.icns.
    subprocess.run(
        [
            sys.executable,
            str(common.ROOT / "scripts" / "build_icons.py"),
            "--icns", str(work / "Hallmark.icns"),
        ],
        check=True,
    )

    app = work / "Hallmark.app"
    contents = app / "Contents"
    macos = contents / "MacOS"
    resources = contents / "Resources"
    macos.mkdir(parents=True)
    resources.mkdir(parents=True)
    common.copy_file(args.bin_dir / common.BINARY_APP, macos / common.BINARY_APP, ts)
    common.copy_file(args.bin_dir / common.BINARY_CLI, macos / common.BINARY_CLI, ts)
    common.copy_file(work / "Hallmark.icns", resources / "Hallmark.icns", ts)
    common.stage_symbolic_icons(resources / "icons" / "symbolic", ts)
    common.stage_licenses(resources, ts)
    common.write_text(contents / "Info.plist", info_plist(version, ts), ts)
    common.normalize_tree(app, ts)

    keychain: Path | None = None
    keychain_pass = ""
    signed = False
    try:
        cert = os.environ.get("MACOS_CERTIFICATE", "")
        cert_pass = os.environ.get("MACOS_CERTIFICATE_PASSWORD", "")
        identity = os.environ.get("MACOS_SIGNING_IDENTITY", "").strip()
        if args.sign and cert and cert_pass:
            keychain, keychain_pass = setup_keychain(work, cert, cert_pass)
            identity = identity or detect_identity(keychain)
            sign_bundle(app, identity)
            signed = True
        elif args.sign:
            print(NOTICE_MISSING, flush=True)
        else:
            print("::notice::macOS signing not requested (--sign not set); building unsigned bundle.", flush=True)

        dmg = args.out_dir / f"Hallmark-{version}.dmg"
        common.run(["hdiutil", "create", "-volname", "Hallmark", "-srcfolder", str(app), "-ov", "-format", "UDZO", str(dmg)])
        if signed:
            common.run(["codesign", "--force", "--options", "runtime", "--sign", identity, str(dmg)])

        username = os.environ.get("MACOS_NOTARIZATION_USERNAME", "")
        notary_pass = os.environ.get("MACOS_NOTARIZATION_PASSWORD", "")
        team_id = os.environ.get("MACOS_NOTARIZATION_TEAM_ID", "")
        if args.notarize and signed and username and notary_pass and team_id:
            assert keychain is not None
            notarize(app, username, notary_pass, team_id, keychain, keychain_pass)
            notarize(dmg, username, notary_pass, team_id, keychain, keychain_pass)
        elif args.notarize and (not username or not notary_pass or not team_id):
            print(NOTICE_NOTARY_MISSING, flush=True)

        print(f"Created {app}")
        print(f"Created {dmg}")
    finally:
        if keychain is not None:
            common.run(["security", "delete-keychain", str(keychain)])
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
