#!/usr/bin/env python3
"""Build native Vibe packages into target/packages without installing the app."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import plistlib
import re
import shutil
import subprocess
import tarfile
import tempfile
import time
import zipfile

from notices import write_notices

ROOT = Path(__file__).resolve().parent.parent
APP_ID = "dev.gx.rex"
# Velopack identifies the install by this id (e.g. %LocalAppData%\gx on Windows).
PACK_ID = "gx-rex"



def run(*args):
    subprocess.run([str(arg) for arg in args], cwd=ROOT, check=True)


def copy(source, destination):
    destination.parent.mkdir(parents=True, exist_ok=True)
    shutil.copy2(source, destination)


def legal_files(output):
    """The project license and third-party notices for every package.

    The notices are zipped: they're 2.4 MB of very repetitive text, and 0.1 MB zipped.
    """
    notices, _ = write_notices(output / "legal")
    archive = output / "legal" / "THIRD-PARTY-NOTICES.zip"
    with zipfile.ZipFile(archive, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as file:
        for path in notices:
            # A fixed date, so unchanged notices give the same file in every release.
            entry = zipfile.ZipInfo(path.name, (1980, 1, 1, 0, 0, 0))
            entry.compress_type = zipfile.ZIP_DEFLATED
            entry.external_attr = 0o644 << 16
            file.writestr(entry, path.read_bytes(), compresslevel=9)
    return [archive, ROOT / "LICENSE"]


def velopack(system, arch, version, pack_dir, main_exe, output, icon=None, extra=()):
    """Run `vpk pack`, producing the installer and the update feed for one channel.

    Each OS/architecture pair gets its own channel (e.g. osx-arm64), so all of them
    can share one GitHub release and every install only sees its own builds.
    """
    vpk = shutil.which("vpk")
    if not vpk:
        raise SystemExit("vpk was not found; install it with `dotnet tool install -g vpk`, or package with --no-updater")
    os_name = {"Darwin": "osx", "Linux": "linux", "Windows": "win"}[system]
    channel = f"{os_name}-{arch}"
    releases = output / "velopack"
    releases.mkdir(parents=True, exist_ok=True)
    command = [
        vpk, "pack",
        "--packId", PACK_ID, "--packVersion", version, "--packTitle", "Vibe Rex",
        "--packAuthors", "gx",
        "--packDir", pack_dir, "--mainExe", main_exe,
        "--channel", channel, "--runtime", channel,
        "--outputDir", releases,
    ]
    if icon:
        command += ["--icon", icon]
    notes = os.environ.get("GX_RELEASE_NOTES")
    if notes:
        command += ["--releaseNotes", notes]
    previous = os.environ.get("GX_PREVIOUS_RELEASES_REPO")
    if previous:
        # The latest published release lets vpk build a small delta update from it.
        download = [vpk, "download", "github", "--repoUrl", previous, "--channel", channel, "--outputDir", releases]
        if os.environ.get("GITHUB_TOKEN"):
            download += ["--token", os.environ["GITHUB_TOKEN"]]
        if subprocess.run([str(arg) for arg in download], cwd=ROOT).returncode != 0:
            print(f"No earlier {channel} release was downloaded; packing a full update only")
    started = time.time() - 1
    run(*command, *extra)
    # Earlier releases may sit here too (vpk uses them to build delta packages).
    created = sorted(path for path in releases.iterdir()
                     if path.is_file() and channel in path.name and path.stat().st_mtime >= started)
    if not created:
        raise SystemExit(f"vpk pack produced no files for channel {channel} in {releases}")
    return channel, created


def environment_flags(pairs):
    """Optional signing flags, filled from the environment only when set."""
    flags = []
    for variable, flag in pairs:
        value = os.environ.get(variable)
        if value:
            flags += [flag, value]
    return flags


def mac_architectures(path):
    return subprocess.check_output(["lipo", "-archs", str(path)], text=True).split()


def thin_updater(vpk, arch):
    """Keep only this Mac's half of vpk's universal UpdateMac (about 5 MB less).

    `vpk pack` copies UpdateMac from its own vendor folder into Vibe.app and signs it
    there, so it has to be thinned in that folder first. There's no option for it.
    """
    store = Path(vpk).resolve().parent / ".store/vpk"
    found = sorted(store.glob("*/vpk/*/vendor/UpdateMac"))
    if not found:
        raise SystemExit(f"UpdateMac was not found under {store}; has vpk moved it?")
    want = {"arm64": "arm64", "x64": "x86_64"}[arch]
    for updater in found:
        architectures = mac_architectures(updater)
        if architectures == [want]:
            continue
        if want not in architectures:
            # Thinned earlier for the other kind of Mac.
            raise SystemExit(f"{updater} has no {want} code; reinstall vpk")
        thin = updater.with_name("UpdateMac.thin")
        run("lipo", updater, "-thin", want, "-output", thin)
        shutil.copymode(updater, thin)
        thin.replace(updater)


def report_size(app, arch):
    """Print what's in the finished app, and check its programs are for one kind of Mac."""
    want = {"arm64": "arm64", "x64": "x86_64"}[arch]
    for name in ["gx", "UpdateMac"]:
        program = app / "Contents/MacOS" / name
        if program.exists() and mac_architectures(program) != [want]:
            raise SystemExit(f"{name} should only contain {want}, not {mac_architectures(program)}")
    files = [path for path in app.rglob("*") if path.is_file() and not path.is_symlink()]
    files.sort(key=lambda path: path.stat().st_size, reverse=True)
    print(f"{app.name} is {sum(path.stat().st_size for path in files) / 1e6:.1f} MB installed:")
    for path in files[:5]:
        print(f"  {path.stat().st_size / 1e6:5.1f} MB  {path.relative_to(app)}")


def macos(binary, output, version, arch, legal, *, strip_symbols, with_updater=True):
    app = output / "Vibe Rex.app"
    if app.exists():
        shutil.rmtree(app)
    contents = app / "Contents"
    executable = contents / "MacOS/gx"
    copy(binary, executable)
    if strip_symbols:
        run("xcrun", "strip", "-x", executable)
    resources = contents / "Resources"
    resources.mkdir(parents=True)
    for path in legal:
        copy(path, resources / path.name)
    # Give each release a fresh resource path so macOS can refresh a cached icon.
    icon = resources / f"Vibe-{version}.icns"
    with tempfile.TemporaryDirectory(suffix=".iconset", dir=output) as temp:
        iconset = Path(temp)
        for size in [16, 32, 128, 256, 512]:
            for scale in [1, 2]:
                suffix = "@2x" if scale == 2 else ""
                run("sips", "-z", size * scale, size * scale, ROOT / "packaging/icon-1024.png", "--out", iconset / f"icon_{size}x{size}{suffix}.png")
        run("iconutil", "-c", "icns", iconset, "-o", icon)
    info = {
        "CFBundleName": "Vibe Rex", "CFBundleDisplayName": "Vibe Rex",
        "CFBundleIdentifier": APP_ID, "CFBundleExecutable": "gx",
        "CFBundleIconFile": icon.name, "CFBundlePackageType": "APPL",
        "CFBundleShortVersionString": version, "CFBundleVersion": version,
        "LSMinimumSystemVersion": "13.0", "NSHighResolutionCapable": True,
        "NSPrincipalClass": "NSApplication",
    }
    with (contents / "Info.plist").open("wb") as file:
        plistlib.dump(info, file)
    run("codesign", "--force", "--sign", "-", app)
    run("codesign", "--verify", "--deep", "--strict", app)
    packages = []
    if with_updater:
        vpk = shutil.which("vpk")
        if vpk:
            thin_updater(vpk, arch)
        # vpk adds its updater to the bundle and signs it (and notarizes, when configured).
        signing = environment_flags([
            ("GX_MACOS_SIGN_APP_IDENTITY", "--signAppIdentity"),
            ("GX_MACOS_SIGN_INSTALL_IDENTITY", "--signInstallIdentity"),
            ("GX_MACOS_NOTARY_PROFILE", "--notaryProfile"),
            ("GX_MACOS_KEYCHAIN", "--keychain"),
        ])
        if not os.environ.get("GX_MACOS_SIGN_INSTALL_IDENTITY"):
            # The DMG is the macOS download; the .pkg needs a Developer ID Installer certificate.
            signing.append("--noInst")
        channel, created = velopack("Darwin", arch, version, app, "gx", output, icon, signing)
        packages += created
        portable = next((path for path in created if path.name.endswith("Portable.zip")), None)
        if portable is None:
            raise SystemExit(f"vpk pack produced no portable zip for {channel}")
        # The DMG carries the same self-updating app as the portable zip.
        shutil.rmtree(app)
        run("ditto", "-x", "-k", portable, output)
        if not app.is_dir():
            raise SystemExit(f"{portable.name} did not contain {app.name}")
        if not os.environ.get("GX_MACOS_SIGN_APP_IDENTITY"):
            # Unsigned vpk adds UpdateMac after our ad-hoc seal, breaking it; seal again.
            # (Its Portable.zip and update package keep the broken seal: real
            # releases must be signed with a Developer ID identity.)
            run("codesign", "--force", "--deep", "--sign", "-", app)
        run("codesign", "--verify", "--deep", "--strict", app)
    else:
        archive = output / f"gx-{version}-macos-{arch}.tar.gz"
        with tarfile.open(archive, "w:gz") as file:
            file.add(app, arcname=app.name)
        packages.append(archive)
    report_size(app, arch)
    dmg = output / f"vibe-rex-{version}-macos-{arch}.dmg"
    build_dmg(app, dmg, icon, version)
    if with_updater:
        notarize_dmg(app, dmg)
    packages.append(dmg)
    return packages


def build_dmg(app, dmg, icon, version):
    """The drag-to-install DMG: Vibe.app, an arrow, then an Applications link.

    hdiutil alone makes a plain folder window; the layout lives in the volume's
    .DS_Store, which dmgbuild writes without scripting Finder (so it works in CI).
    The background is packaging/dmg/background.png (and @2x), rendered from
    background.html; the icon positions below must match it.
    """
    try:
        import dmgbuild
    except ImportError:
        raise SystemExit("The macOS DMG needs dmgbuild: python3 -m pip install dmgbuild")
    dmg.unlink(missing_ok=True)
    dmgbuild.build_dmg(str(dmg), f"Vibe Rex {version} Installer", settings={
        "files": [str(app)],
        "symlinks": {"Applications": "/Applications"},
        "format": "UDZO",
        "icon": str(icon),
        "background": str(ROOT / "packaging/dmg/background.png"),
        # The window's height includes its title bar, so the content is 640x400.
        "window_rect": ((200, 120), (640, 433)),
        "default_view": "icon-view",
        "show_toolbar": False,
        "show_status_bar": False,
        "show_sidebar": False,
        "show_tab_view": False,
        "show_pathbar": False,
        "icon_size": 112,
        "text_size": 13,
        "icon_locations": {app.name: (170, 215), "Applications": (470, 215)},
    })


def notarize_dmg(app, dmg):
    """Sign, notarize and staple the DMG, and check Gatekeeper accepts its app."""
    identity = os.environ.get("GX_MACOS_SIGN_APP_IDENTITY")
    if not identity:
        return
    keychain = os.environ.get("GX_MACOS_KEYCHAIN")
    sign = ["codesign", "--force", "--timestamp", "--sign", identity]
    if keychain:
        sign += ["--keychain", keychain]
    run(*sign, dmg)
    profile = os.environ.get("GX_MACOS_NOTARY_PROFILE")
    if not profile:
        print("GX_MACOS_NOTARY_PROFILE is not set; the DMG is signed but not notarized")
        return
    submit = ["xcrun", "notarytool", "submit", dmg, "--keychain-profile", profile, "--wait"]
    if keychain:
        submit += ["--keychain", keychain]
    result = subprocess.run([str(arg) for arg in submit], cwd=ROOT, capture_output=True, text=True)
    print(result.stdout, result.stderr, sep="")
    # notarytool exits 0 even when Apple rejects the upload; check the status line.
    if result.returncode != 0 or "status: Accepted" not in result.stdout:
        raise SystemExit("Apple did not accept the DMG for notarization (run `xcrun notarytool log <id>` for details)")
    run("xcrun", "stapler", "staple", dmg)
    run("xcrun", "stapler", "validate", dmg)
    run("spctl", "--assess", "--type", "open", "--context", "context:primary-signature", "--verbose", dmg)
    run("spctl", "--assess", "--type", "execute", "--verbose", app)


def linux(binary, output, version, arch, legal, *, with_updater=True):
    packages = []
    if with_updater:
        # The AppImage is the self-updating Linux build; the .deb and tarball are not.
        with tempfile.TemporaryDirectory(dir=output) as temp:
            stage = Path(temp)
            copy(binary, stage / "gx")
            for path in legal:
                copy(path, stage / path.name)
            _, created = velopack("Linux", arch, version, stage, "gx", output,
                                  ROOT / "packaging/icon-1024.png", ["--categories", "Development"])
            packages += created
    with tempfile.TemporaryDirectory(dir=output) as temp:
        stage = Path(temp)
        copy(binary, stage / "usr/bin/gx")
        copy(ROOT / "packaging/dev.gx.app.desktop", stage / "usr/share/applications/dev.gx.app.desktop")
        copy(ROOT / "packaging/icon-1024.png", stage / "usr/share/icons/hicolor/1024x1024/apps/dev.gx.app.png")
        for path in legal:
            copy(path, stage / "usr/share/doc/gx" / path.name)
        archive = output / f"gx-{version}-linux-{arch}.tar.gz"
        with tarfile.open(archive, "w:gz") as file:
            file.add(stage / "usr", arcname="usr")
        # Generate an installable Debian/Ubuntu package when the native tool is available.
        packages.append(archive)
        if shutil.which("dpkg-deb"):
            deb_arch = {"x64": "amd64", "arm64": "arm64"}[arch]
            control = stage / "DEBIAN/control"
            control.parent.mkdir()
            control.write_text(
                f"Package: gx\nVersion: {version}\nArchitecture: {deb_arch}\n"
                "Maintainer: gx\nSection: devel\nPriority: optional\n"
                "Depends: libc6 (>= 2.35), libgcc-s1, libstdc++6, libxkbcommon0, libxkbcommon-x11-0, libxcb1, libwayland-client0, libvulkan1, fonts-dejavu-core\n"
                "Recommends: git, xdg-utils, xdg-desktop-portal\n"
                "Description: Native workspace for coding agents\n",
                encoding="utf-8",
            )
            # Include exactly the dynamic dependencies of this build, rather than guessing an ABI.
            with tempfile.TemporaryDirectory(dir=output) as scan_temp:
                scan = Path(scan_temp)
                (scan / "debian").mkdir()
                (scan / "debian/control").write_text("Source: gx\n\nPackage: gx\nArchitecture: any\nDescription: Native workspace for coding agents\n", encoding="utf-8")
                dependencies = subprocess.check_output(
                    ["dpkg-shlibdeps", "-O", str(stage / "usr/bin/gx")],
                    cwd=scan, text=True,
                )
            dynamic = next(line.split("=", 1)[1] for line in dependencies.splitlines() if line.startswith("shlibs:Depends="))
            content = control.read_text(encoding="utf-8")
            content = re.sub(r"^Depends: .+$", f"Depends: {dynamic}, libvulkan1, libwayland-client0, libxkbcommon-x11-0, fonts-dejavu-core", content, flags=re.MULTILINE)
            control.write_text(content, encoding="utf-8")
            deb = output / f"gx-{version}-linux-{arch}.deb"
            run("dpkg-deb", "--root-owner-group", "--build", stage, deb)
            packages.append(deb)
        return packages


def windows(binary, output, version, arch, legal, *, with_updater=True):
    if not with_updater:
        archive = output / f"gx-{version}-windows-{arch}.zip"
        with zipfile.ZipFile(archive, "w", compression=zipfile.ZIP_DEFLATED) as file:
            file.write(binary, "gx/gx.exe")
            for path in legal:
                file.write(path, f"gx/{path.name}")
        return [archive]
    # Velopack's Setup.exe installs per user into %LocalAppData%\gx with Start menu
    # and desktop shortcuts; its Portable.zip updates itself in place.
    signing = environment_flags([
        ("GX_WINDOWS_AZURE_SIGN_FILE", "--azureTrustedSignFile"),
        ("GX_WINDOWS_SIGN_PARAMS", "--signParams"),
    ])
    with tempfile.TemporaryDirectory(dir=output) as temp:
        stage = Path(temp)
        copy(binary, stage / "gx.exe")
        for path in legal:
            copy(path, stage / path.name)
        _, created = velopack("Windows", arch, version, stage, "gx.exe", output,
                              ROOT / "packaging/gx.ico",
                              ["--aumid", APP_ID, "--shortcuts", "StartMenuRoot", *signing])
    return created


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--skip-build", action="store_true", help="package the existing native executable")
    parser.add_argument("--profile", choices=["release", "debug"], default="release")
    parser.add_argument("--no-updater", action="store_true", help="skip Velopack (vpk) and build plain archives only")
    args = parser.parse_args()
    system = platform.system()
    with_updater = not args.no_updater
    if not args.skip_build:
        command = ["cargo", "build", "--locked"]
        if args.profile == "release":
            command.append("--release")
            if system == "Darwin":
                command.extend(["--config", 'profile.release.lto="fat"'])
        run(*command)
    metadata = json.loads(subprocess.check_output(["cargo", "metadata", "--no-deps", "--format-version=1", "--locked"], cwd=ROOT))
    package = next(package for package in metadata["packages"] if package["name"] == "gx")
    target = Path(metadata["target_directory"])
    output = target / "packages"
    output.mkdir(parents=True, exist_ok=True)
    binary = target / args.profile / ("gx.exe" if system == "Windows" else "gx")
    if not binary.is_file():
        raise SystemExit(f"Missing native binary: {binary}")
    machine = platform.machine().lower()
    arch = {"aarch64": "arm64", "arm64": "arm64", "amd64": "x64", "x86_64": "x64"}.get(machine)
    if not arch:
        raise SystemExit(f"Unsupported architecture: {machine}")
    build = {"Darwin": macos, "Linux": linux, "Windows": windows}.get(system)
    if not build:
        raise SystemExit(f"Unsupported operating system: {system}")
    options = {"strip_symbols": args.profile == "release"} if system == "Darwin" else {}
    packages = build(binary, output, package["version"], arch, legal_files(output), with_updater=with_updater, **options)
    checksums = output / f"SHA256SUMS-{system.lower()}-{arch}.txt"
    checksums.write_text("".join(f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {path.name}\n" for path in packages), encoding="utf-8")
    print("\n".join(str(path) for path in [*packages, checksums]))


if __name__ == "__main__":
    main()
