#!/usr/bin/env python3
"""Build Hallmark's Windows MSIX package with optional Authenticode signing.

Production signing is gated on repository secrets:
  WINDOWS_SIGNING_CERT       base64-encoded PKCS#12 code-signing certificate
  WINDOWS_SIGNING_PASSWORD   password for the PKCS#12 bundle
  WINDOWS_PUBLISHER          subject of the signing cert (default: CN=HuntedRaven7)
  WINDOWS_SIGNING_THUMBPRINT optional SHA-1 thumbprint in the CurrentUser\\My store

When the production secrets are absent, an unsigned MSIX is emitted with a clear
notice. For E2E install smoke tests, pass --smoke-self-sign to generate a
throwaway self-signed dev certificate, trust it on the runner, and sign the
smoke MSIX so `Add-AppxPackage` can install it.

Usage:
    python3 scripts/package_windows.py --bin-dir target/release --out-dir dist \
        [--version v0.0.1] [--sign] [--smoke-self-sign]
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
    "::notice::Windows code signing skipped: WINDOWS_SIGNING_CERT / "
    "WINDOWS_SIGNING_PASSWORD are not configured (expected on forks and dry runs); "
    "building an unsigned MSIX for smoke testing."
)

DEFAULT_PUBLISHER = "CN=HuntedRaven7"


def msix_version(version: str) -> str:
    nums = re.findall(r"\d+", common.clean_version(version))
    parts = (nums + ["0", "0", "0", "0"])[:4]
    return ".".join(str(min(int(p), 65535)) for p in parts)


def manifest(version: str, publisher: str, ts: int) -> str:
    return f"""<?xml version="1.0" encoding="utf-8"?>
<Package
  xmlns="http://schemas.microsoft.com/appx/manifest/foundation/windows10"
  xmlns:uap="http://schemas.microsoft.com/appx/manifest/uap/windows10"
  xmlns:rescap="http://schemas.microsoft.com/appx/manifest/foundation/windows10/restrictedcapabilities"
  IgnorableNamespaces="uap rescap">
  <Identity Name="HuntedRaven7.Hallmark" Publisher="{escape(publisher)}"
            Version="{escape(msix_version(version))}" ProcessorArchitecture="x64" />
  <Properties>
    <DisplayName>Hallmark</DisplayName>
    <PublisherDisplayName>Hallmark contributors</PublisherDisplayName>
    <Logo>Assets/StoreLogo.png</Logo>
    <Description>Git and forge client centred on reviewing changes</Description>
  </Properties>
  <Dependencies>
    <TargetDeviceFamily Name="Windows.Desktop" MinVersion="10.0.17763.0" MaxVersionTested="10.0.22621.0" />
  </Dependencies>
  <Resources>
    <Resource Language="en-US" />
  </Resources>
  <Applications>
    <Application Id="Hallmark" Executable="hallmark-app.exe" EntryPoint="Windows.FullTrustApplication">
      <uap:VisualElements DisplayName="Hallmark"
        Description="Git and forge client centred on reviewing changes"
        BackgroundColor="transparent"
        Square150x150Logo="Assets/Square150x150Logo.png"
        Square44x44Logo="Assets/Square44x44Logo.png">
        <uap:DefaultTile Wide310x150Logo="Assets/Wide310x150Logo.png" />
      </uap:VisualElements>
    </Application>
    <Application Id="HallmarkCli" Executable="hallmark.exe" EntryPoint="Windows.FullTrustApplication">
      <uap:VisualElements DisplayName="Hallmark CLI"
        Description="Hallmark command-line interface"
        BackgroundColor="transparent"
        Square150x150Logo="Assets/Square150x150Logo.png"
        Square44x44Logo="Assets/Square44x44Logo.png" />
    </Application>
  </Applications>
  <Capabilities>
    <rescap:Capability Name="runFullTrust" />
  </Capabilities>
</Package>
"""


def make_self_signed_cert() -> str:
    """Create a throwaway dev code-signing cert and return its SHA-1 thumbprint."""
    ps = (
        "$cert = New-SelfSignedCertificate -Subject 'CN=Hallmark CI Smoke' "
        "-Type CodeSigningCert -CertStoreLocation 'Cert:\\CurrentUser\\My' "
        "-FriendlyName 'Hallmark CI Smoke'; "
        "$thumb = $cert.Thumbprint; "
        "$pfx = Join-Path $env:TEMP 'hallmark-smoke.pfx'; "
        "$pwd = ConvertTo-SecureString 'hallmark-smoke' -AsPlainText -Force; "
        "Export-PfxCertificate -Cert $cert -FilePath $pfx -Password $pwd | Out-Null; "
        "Import-PfxCertificate -FilePath $pfx "
        "-CertStoreLocation 'Cert:\\LocalMachine\\TrustedPeople' -Password $pwd | Out-Null; "
        "Write-Output $thumb"
    )
    return subprocess.check_output(
        ["powershell", "-NoProfile", "-NonInteractive", "-Command", ps], text=True
    ).strip().splitlines()[-1]


def ensure_windows_sdk_tools() -> None:
    """Add the newest Windows SDK x64 bin directory to PATH if tools aren't there."""
    if shutil.which("makeappx") and shutil.which("signtool"):
        return
    base = Path(os.environ.get("ProgramFiles(x86)", "C:/Program Files (x86)")) / "Windows Kits" / "10" / "bin"
    for directory in sorted(base.glob("*/x64"), reverse=True):
        if (directory / "makeappx.exe").is_file() and (directory / "signtool.exe").is_file():
            os.environ["PATH"] = str(directory) + os.pathsep + os.environ.get("PATH", "")
            return
    raise SystemExit("ERROR: makeappx.exe and signtool.exe not found; install the Windows SDK")


def pack(staging: Path, out_msix: Path) -> None:
    common.run(["makeappx", "pack", "/d", str(staging), "/p", str(out_msix), "/o"])


def sign(msix: Path, thumbprint: str = "") -> None:
    """Sign via a certificate installed in the CurrentUser\\My store (no /p on argv)."""
    cmd = ["signtool", "sign", "/fd", "SHA256"]
    if thumbprint:
        cmd += ["/sha1", thumbprint]
    cmd += [str(msix)]
    common.run_quiet(cmd, "signtool sign")


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--bin-dir", type=Path, required=True)
    parser.add_argument("--out-dir", type=Path, required=True)
    parser.add_argument("--version", default=common.workspace_version())
    parser.add_argument("--sign", action="store_true", help="enable production signing when secrets are available")
    parser.add_argument("--smoke-self-sign", action="store_true", help="self-sign an installable smoke package")
    args = parser.parse_args()

    ensure_windows_sdk_tools()
    version = common.clean_version(args.version)
    ts = common.epoch()
    args.out_dir.mkdir(parents=True, exist_ok=True)
    work = args.out_dir / "_windows-build"
    if work.exists():
        shutil.rmtree(work)
    work.mkdir(parents=True)

    for name in (common.BINARY_APP, common.BINARY_CLI):
        src = args.bin_dir / (name + ".exe")
        if not src.is_file():
            raise SystemExit(f"ERROR: missing binary {src}")

    subprocess.run(
        [
            sys.executable,
            str(common.ROOT / "scripts" / "build_icons.py"),
            "--msix-assets", str(work / "Assets"),
        ],
        check=True,
    )
    common.copy_file(common.ROOT / "packaging" / "icons" / "hallmark.ico", work / "Assets" / "hallmark.ico", ts)

    publisher = os.environ.get("WINDOWS_PUBLISHER", "").strip() or DEFAULT_PUBLISHER
    staging = work / "staging"
    staging.mkdir(parents=True)
    common.copy_file(args.bin_dir / (common.BINARY_APP + ".exe"), staging / (common.BINARY_APP + ".exe"), ts)
    common.copy_file(args.bin_dir / (common.BINARY_CLI + ".exe"), staging / (common.BINARY_CLI + ".exe"), ts)
    for asset in sorted((work / "Assets").glob("*.png")):
        common.copy_file(asset, staging / "Assets" / asset.name, ts)
    common.stage_symbolic_icons(staging / "icons" / "symbolic", ts)
    common.stage_licenses(staging / "licenses", ts)
    common.write_text(staging / "AppxManifest.xml", manifest(version, publisher, ts), ts)
    common.normalize_tree(staging, ts)

    msix = args.out_dir / f"Hallmark-{version}-x64.msix"
    signed = False
    cert_b64 = os.environ.get("WINDOWS_SIGNING_CERT", "")
    cert_pass = os.environ.get("WINDOWS_SIGNING_PASSWORD", "")
    thumbprint = os.environ.get("WINDOWS_SIGNING_THUMBPRINT", "").strip()

    if args.sign and cert_b64 and cert_pass:
        pfx = work / "signing-cert.pfx"
        pfx.write_bytes(base64.b64decode(cert_b64))
        common.run_quiet(
            ["certutil", "-user", "-p", cert_pass, "-importPFX", str(pfx)],
            "certutil import signing certificate",
        )
        pfx.unlink(missing_ok=True)
        signed = True
    elif args.sign:
        print(NOTICE_MISSING, flush=True)
    elif args.smoke_self_sign:
        thumbprint = make_self_signed_cert()
        publisher = "CN=Hallmark CI Smoke"
        common.write_text(staging / "AppxManifest.xml", manifest(version, publisher, ts), ts)
        common.normalize_tree(staging, ts)
        signed = True
    else:
        print("::notice::Windows signing not requested (--sign not set); building unsigned MSIX.", flush=True)

    pack(staging, msix)
    if signed:
        sign(msix, thumbprint=thumbprint)

    print(f"Created {msix}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
