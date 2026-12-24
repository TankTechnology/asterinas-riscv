#!/usr/bin/env python3
# SPDX-License-Identifier: MPL-2.0

"""Immutable package and filesystem identities for Debian rootfs profiles."""

from __future__ import annotations

from dataclasses import dataclass
import argparse
from collections.abc import Sequence


@dataclass(frozen=True)
class RootfsProfile:
    """The exact requested packages and filesystem identity of one profile."""

    name: str
    schema_version: int
    root_label: str
    root_uuid: str
    requested_packages: tuple[str, ...]
    identity_packages: tuple[str, ...]
    root_size_bytes: int = 1024 * 1024 * 1024
    filesystem_type: str = "ext2"
    journal: bool = False


_M1_IDENTITY_PACKAGES = (
    "base-files",
    "libc6",
    "bash",
    "coreutils",
    "util-linux",
)

_PROFILES = {
    "minimal-m1": RootfsProfile(
        name="minimal-m1",
        schema_version=1,
        root_label="ASTER_DEBIANROOT",
        root_uuid="7b7ad749-77d0-4e59-89e4-e117244a70aa",
        requested_packages=(
            "bash",
            "ca-certificates",
            "coreutils",
            "procps",
            "util-linux",
        ),
        identity_packages=_M1_IDENTITY_PACKAGES,
    ),
    "systemd-m2": RootfsProfile(
        name="systemd-m2",
        schema_version=2,
        root_label="ASTER_DEBIANM2",
        root_uuid="4a5d8b91-2189-44fa-a908-ae88dc76f2a1",
        requested_packages=(
            "bash",
            "ca-certificates",
            "coreutils",
            "dbus",
            "procps",
            "systemd-sysv",
            "util-linux",
        ),
        identity_packages=_M1_IDENTITY_PACKAGES
        + (
            "systemd",
            "systemd-sysv",
            "dbus",
        ),
    ),
    "systemd-ext4-m3": RootfsProfile(
        name="systemd-ext4-m3",
        schema_version=9,
        root_label="ASTER_DEBIANE4",
        root_uuid="d6f1c3c9-0e34-4e98-9e2e-6fca8e3dd1b4",
        requested_packages=(
            "bash",
            "ca-certificates",
            "coreutils",
            "dbus",
            "procps",
            "systemd-sysv",
            "util-linux",
        ),
        identity_packages=_M1_IDENTITY_PACKAGES
        + (
            "systemd",
            "systemd-sysv",
            "dbus",
        ),
        filesystem_type="ext4",
        journal=True,
    ),
    "desktop-m3": RootfsProfile(
        name="desktop-m3",
        schema_version=3,
        root_label="ASTER_DEBIANM3",
        root_uuid="87dc62d5-cd0b-47a3-a82b-32b24f2ed9d3",
        requested_packages=(
            "bash",
            "ca-certificates",
            "coreutils",
            "dbus",
            "libpam-systemd",
            "matchbox-window-manager",
            "procps",
            "systemd-sysv",
            "udev",
            "util-linux",
            "xauth",
            "x11-utils",
            "xfonts-base",
            "xinit",
            "xserver-xorg-core",
            "xserver-xorg-input-evdev",
            "xserver-xorg-video-fbdev",
            "xterm",
        ),
        identity_packages=_M1_IDENTITY_PACKAGES
        + (
            "systemd",
            "systemd-sysv",
            "dbus",
            "udev",
            "libpam-systemd",
            "xserver-xorg-core",
            "xterm",
        ),
    ),
    "desktop-m4": RootfsProfile(
        name="desktop-m4",
        schema_version=4,
        root_label="ASTER_DEBIANM4",
        root_uuid="e13bd1e8-8719-539f-b5e7-5c7b5f5df3c8",
        requested_packages=(
            "bash",
            "ca-certificates",
            "coreutils",
            "dbus",
            "libpam-systemd",
            "librsvg2-common",
            "lxpanel",
            "netsurf-gtk",
            "openbox",
            "pcmanfm",
            "procps",
            "systemd-sysv",
            "udev",
            "util-linux",
            "x11-utils",
            "xauth",
            "xdotool",
            "xfonts-base",
            "xinit",
            "xserver-xorg-core",
            "xserver-xorg-input-evdev",
            "xserver-xorg-video-fbdev",
            "xterm",
        ),
        identity_packages=_M1_IDENTITY_PACKAGES
        + (
            "systemd",
            "systemd-sysv",
            "dbus",
            "udev",
            "libpam-systemd",
            "xserver-xorg-core",
            "xterm",
            "xdotool",
            "librsvg2-common",
            "lxpanel",
            "netsurf-gtk",
            "openbox",
            "pcmanfm",
        ),
    ),
    "desktop-m4-firefox": RootfsProfile(
        name="desktop-m4-firefox",
        schema_version=4,
        # Stage1 deliberately matches the stable M4 label before it can
        # hand off to systemd.  The UUID and profile name keep this larger
        # Firefox image distinct in the immutable host-side contract.
        root_label="ASTER_DEBIANM4",
        root_uuid="5ef5d5ca-2a96-4db5-8f91-8debb9e8e6e4",
        requested_packages=(
            "bash",
            "ca-certificates",
            "coreutils",
            "dbus",
            "firefox-esr",
            "libdrm2",
            "libegl1",
            "libgl1-mesa-dri",
            "libgles2",
            "libpam-systemd",
            "librsvg2-common",
            "lxpanel",
            "netsurf-gtk",
            "openbox",
            "pcmanfm",
            "polkitd",
            "procps",
            "python3-minimal",
            "sudo",
            "systemd-sysv",
            "udev",
            "util-linux",
            "x11-apps",
            "x11-utils",
            "xauth",
            "xfonts-base",
            "xinit",
            "xserver-xorg-core",
            "xserver-xorg-input-evdev",
            "xserver-xorg-video-fbdev",
            "xdotool",
            "xterm",
        ),
        identity_packages=(
            "base-files",
            "bash",
            "ca-certificates",
            "coreutils",
            "dbus",
            "firefox-esr",
            "libdrm2",
            "libegl1",
            "libgl1-mesa-dri",
            "libgles2",
            "libpam-systemd",
            "librsvg2-common",
            "libc6",
            "lxpanel",
            "netsurf-gtk",
            "openbox",
            "pcmanfm",
            "procps",
            "python3-minimal",
            "systemd",
            "systemd-sysv",
            "udev",
            "util-linux",
            "xserver-xorg-core",
            "xterm",
            "xdotool",
        ),
        root_size_bytes=2 * 1024 * 1024 * 1024,
    ),

    "desktop-m5-network": RootfsProfile(
        name="desktop-m5-network",
        schema_version=5,
        root_label="ASTER_DEBIANM5",
        root_uuid="182e1ea4-296d-5383-8bcb-ea67e40db074",
        requested_packages=(
            "bash",
            "ca-certificates",
            "coreutils",
            "curl",
            "dbus",
            "fonts-wqy-microhei",
            "iproute2",
            "iputils-ping",
            "libpam-systemd",
            "librsvg2-common",
            "lxpanel",
            "netsurf-gtk",
            "openbox",
            "pcmanfm",
            "polkitd",
            "procps",
            "systemd-sysv",
            "udev",
            "util-linux",
            "x11-apps",
            "x11-utils",
            "xauth",
            "xdotool",
            "xfonts-base",
            "xinit",
            "xserver-xorg-core",
            "xserver-xorg-input-evdev",
            "xserver-xorg-video-fbdev",
            "xterm",
        ),
        identity_packages=_M1_IDENTITY_PACKAGES
        + (
            "systemd",
            "systemd-sysv",
            "dbus",
            "udev",
            "libpam-systemd",
            "xserver-xorg-core",
            "xterm",
            "librsvg2-common",
            "lxpanel",
            "netsurf-gtk",
            "openbox",
            "pcmanfm",
            "curl",
            "iproute2",
            "iputils-ping",
            "xdotool",
            "x11-apps",
        ),
    ),
    "desktop-drm": RootfsProfile(
        name="desktop-drm",
        schema_version=8,
        root_label="ASTER_DEBIANDRM",
        root_uuid="5b9b1d5f-0a8a-4d7d-8d8d-6c3f9d9f3a80",
        # Kept to the DRM path on purpose: no `xserver-xorg-video-fbdev`, so a
        # desktop can only come up through `/dev/dri/card0`. `libgl1-mesa-dri`
        # carries the drivers, `libglx-mesa0` the GLX front end, and
        # `mesa-utils` the `glxinfo` whose renderer line the Mesa gate reads.
        requested_packages=(
            "bash",
            "ca-certificates",
            "coreutils",
            "dbus",
            "libdrm2",
            "libgl1-mesa-dri",
            "libglx-mesa0",
            "libpam-systemd",
            "librsvg2-common",
            "lxpanel",
            "mesa-utils",
            "openbox",
            "pcmanfm",
            "procps",
            "systemd-sysv",
            "udev",
            "util-linux",
            "x11-utils",
            "xauth",
            "xfonts-base",
            "xinit",
            "xserver-xorg-core",
            "xserver-xorg-input-evdev",
            "xterm",
        ),
        identity_packages=(
            *_M1_IDENTITY_PACKAGES,
            "systemd",
            "systemd-sysv",
            "dbus",
            "udev",
            "libpam-systemd",
            "xserver-xorg-core",
            "xterm",
            "libdrm2",
            "libgl1-mesa-dri",
            "libglx-mesa0",
            "mesa-utils",
            "librsvg2-common",
            "lxpanel",
            "openbox",
            "pcmanfm",
        ),
    ),
}

_PROFILES["browser-m5"] = RootfsProfile(
    name="browser-m5",
    schema_version=6,
    root_label="ASTER_BROWSERM5",
    root_uuid="41be8ca6-8168-5ef0-84b1-25824d8f87f5",
    requested_packages=tuple(
        package
        for package in _PROFILES["desktop-m5-network"].requested_packages
        if package not in {"netsurf-gtk", "xdotool"}
    )
    + ("firefox-esr", "python3-minimal", "systemd-timesyncd"),
    identity_packages=tuple(
        package
        for package in _PROFILES["desktop-m5-network"].identity_packages
        if package not in {"netsurf-gtk", "xdotool"}
    )
    + ("firefox-esr", "python3-minimal", "systemd-timesyncd"),
)

_PROFILES["desktop-m9-software"] = RootfsProfile(
    name="desktop-m9-software",
    # M9 adds runtime software evidence while retaining the signed metadata
    # manifest format used by the stable M5 desktop profile.
    schema_version=5,
    root_label="ASTER_DEBIANM9",
    root_uuid="6f7af5d0-3f2f-5a32-9f7e-c0aa3c8c2e91",
    requested_packages=tuple(
        sorted(
            _PROFILES["desktop-m5-network"].requested_packages
            + ("ffmpeg", "vim")
        )
    ),
    identity_packages=tuple(
        sorted(
            _PROFILES["desktop-m5-network"].identity_packages
            + ("ffmpeg", "vim")
        )
    ),
)

# The package set schema 7 introduced. It is kept separately from the set the
# profile installs today so that a manifest written by an older build stays
# admissible: the contract uses this tuple to recognise "this image predates
# the packages added afterwards".
BROWSER_WEB_SCHEMA_SEVEN_PACKAGES = (
    "mousepad",
    "ristretto",
    "atril",
    "xarchiver",
    "zip",
    "unzip",
    "dbus-x11",
)

# Keep these together for older browser-web manifests. GIO needs the
# desktop-entry index in addition to shared-mime-info's file type database.
BROWSER_WEB_ASSOCIATION_PACKAGES = ("desktop-file-utils", "libglib2.0-bin", "xdg-utils")
BROWSER_WEB_NATIVE_BUILD_PACKAGES = ("cpio", "cmake", "ninja-build")

BROWSER_WEB_DESKTOP_PACKAGES = BROWSER_WEB_SCHEMA_SEVEN_PACKAGES + (
    *BROWSER_WEB_ASSOCIATION_PACKAGES,
    # Native initramfs packaging and incremental C/C++ builds on Megrez.
    *BROWSER_WEB_NATIVE_BUILD_PACKAGES,
    # The online desktop is the board's daily-use environment, so it has to be
    # able to write and build a program without a package download first:
    # gcc/make were present but there was no editor and no C++ front end.
    "vim",
    "g++",
    # Remote access replaces the serial console for day-to-day checks; the
    # console drops characters on long lines and has no flow control.
    "openssh-server",
    # Chinese input. fonts-wqy-microhei already ships the glyphs, so without
    # these the desktop can display Chinese but cannot type it.
    "fcitx5",
    "fcitx5-table",
    "fcitx5-table-extra",
    "fcitx5-chinese-addons",
    "fcitx5-frontend-gtk3",
    "fcitx5-frontend-gtk2",
    # Day-to-day applications.  lxterminal is the GTK terminal the desktop
    # launcher opens (xterm's Xlib XIM never receives keys from fcitx here,
    # so Chinese input only worked in GTK clients); git and pip are what a
    # user reaches for first; scrot is the screenshot tool every bug report
    # starts with.
    "lxterminal",
    "git",
    "python3-pip",
    "scrot",
    # tar(1) shells out to xz for -J; the base image has gzip but not xz, so
    # `tar -cJf` failed in every workflow check that touched a .tar.xz.
    "xz-utils",
    # Remote access. openssh-server is the default SSH server (the two kernel
    # bugs behind its old stall are fixed); dropbear stays installed for the
    # disabled fake-pty fallback unit. rsync rides on either.
    "dropbear-bin",
    "rsync",
    # The image ships /etc/sudoers.d/asterinas; without the package that file
    # grants nothing, which left remote/console administration impossible.
    "sudo",
    # API-drivable Python harnesses (DeepSeek and friends) install cleanly
    # into a venv; Debian splits ensurepip out of the base interpreter.
    "python3-venv",
    # The desktop motion dialog uses GLib to edit the user's GTK key file.
    "python3-gi",
    # Socket activation for the desktop user manager and the service workbench.
    "dbus-user-session",
)


_PROFILES["browser-web"] = RootfsProfile(
    name="browser-web",
    schema_version=7,
    root_label="ASTER_BROWSERWEB",
    root_uuid="c2ce5134-afcc-4d7c-b71e-7e6d4a8f2b10",
    # Firefox decodes H.264 and HEVC only through libavcodec, and Debian keeps
    # those in firefox-esr's Recommends rather than its Depends. The build
    # installs with --no-install-recommends, so every site that serves H.264,
    # which is most of them including bilibili, fails to play while the page
    # itself loads. Name the decoder explicitly instead of relying on a
    # recommendation the build discards.
    requested_packages=_PROFILES["browser-m5"].requested_packages
    + ("xdotool", "libavcodec-extra61", "build-essential")
    + BROWSER_WEB_DESKTOP_PACKAGES,
    identity_packages=_PROFILES["browser-m5"].identity_packages
    + ("ca-certificates", "xdotool", "libavcodec-extra61", "build-essential")
    + BROWSER_WEB_DESKTOP_PACKAGES,
    # Firefox's installed files consume most of a 1 GiB image.  A persistent
    # profile and even a small controlled download then hit ENOSPC during the
    # normal bookmark/places maintenance path.  Two gigabytes still left only
    # 49 MB free on the board, which is where the browser's first profile
    # write landed: the service failed with "No space left on device" and the
    # desktop had no browser.  The board's root partition is 4 GiB, so give the
    # long-lived online browser a real working margin.
    root_size_bytes=3 * 1024 * 1024 * 1024,
)


PROFILE_NAMES = tuple(_PROFILES)


def get_profile(name: str) -> RootfsProfile:
    """Returns a frozen profile or rejects an unknown identity."""

    try:
        return _PROFILES[name]
    except KeyError as error:
        raise ValueError(f"unknown rootfs profile: {name}") from error


def main(arguments: Sequence[str] | None = None) -> int:
    """Prints one profile as newline-delimited fields for the shell builder."""

    parser = argparse.ArgumentParser(prog="profiles")
    parser.add_argument("--profile", required=True)
    values = parser.parse_args(arguments)
    try:
        profile = get_profile(values.profile)
    except ValueError as error:
        parser.error(str(error))
    print(profile.root_label)
    print(profile.root_uuid)
    print(profile.root_size_bytes)
    print(profile.filesystem_type)
    print("journal" if profile.journal else "nojournal")
    print(*profile.requested_packages, sep="\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
