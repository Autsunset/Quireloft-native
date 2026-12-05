#!/usr/bin/env python3
"""Register this portable Quireloft installation for the current Linux user."""

import argparse
import os
import shutil
import subprocess
import tempfile
from pathlib import Path

APP_ID = "app.quireloft.Native"
MIME_TYPES = (
    "application/pdf;text/plain;text/markdown;text/csv;text/tab-separated-values;"
    "application/msword;application/vnd.ms-excel;application/vnd.ms-powerpoint;"
    "application/vnd.openxmlformats-officedocument.wordprocessingml.document;"
    "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet;"
    "application/vnd.openxmlformats-officedocument.presentationml.presentation;"
    "application/vnd.oasis.opendocument.text;application/vnd.oasis.opendocument.spreadsheet;"
    "application/vnd.oasis.opendocument.presentation;application/epub+zip;"
    "application/vnd.apple.pages;application/vnd.apple.numbers;application/vnd.apple.keynote;"
    "image/tiff;image/png;image/jpeg;image/webp;image/svg+xml;image/vnd.dwg;image/vnd.dxf;"
)


def atomic_write(path, data):
    path.parent.mkdir(parents=True, exist_ok=True)
    with tempfile.NamedTemporaryFile(dir=path.parent, delete=False) as handle:
        temporary = Path(handle.name)
        try:
            handle.write(data)
            handle.close()
            temporary.replace(path)
        finally:
            temporary.unlink(missing_ok=True)


def desktop_entry(binary):
    command = str(binary)
    if "%" in command or any(ord(char) < 32 for char in command):
        raise ValueError("请将解压目录和 XDG_DATA_HOME 放在不含百分号或控制字符的路径中。")
    # Backslash escaping is applied first for Exec quoting and again for the
    # desktop-entry string type. Field codes are only used outside the quotes.
    command = "".join("\\" + char if char in '\\\"`$' else char for char in command)
    command = command.replace("\\", "\\\\")
    return (
        "[Desktop Entry]\n"
        "Type=Application\n"
        "Name=Quireloft\n"
        "Name[zh_CN]=页间\n"
        "Comment=Open and edit local documents\n"
        f'Exec="{command}" %F\n'
        f"Icon={APP_ID}\n"
        "Terminal=false\n"
        "Categories=Office;Viewer;\n"
        f"MimeType={MIME_TYPES}\n"
    ).encode()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--uninstall", action="store_true", help="remove the desktop registration")
    args = parser.parse_args()
    current = Path(__file__).resolve().parent
    data = Path(os.environ.get("XDG_DATA_HOME", ""))
    if not data.is_absolute():
        data = Path.home() / ".local/share"
    entry = data / "applications" / f"{APP_ID}.desktop"
    icon = data / "icons/hicolor/256x256/apps" / f"{APP_ID}.png"
    if args.uninstall:
        entry.unlink(missing_ok=True)
        icon.unlink(missing_ok=True)
    else:
        binary = current / "quireloft-native"
        if not binary.is_file() or not os.access(binary, os.X_OK):
            parser.error(f"missing executable: {binary}")
        try:
            registration = desktop_entry(binary)
        except ValueError as error:
            parser.error(str(error))
        atomic_write(icon, (current / "quireloft.png").read_bytes())
        atomic_write(entry, registration)
    update = shutil.which("update-desktop-database")
    if update and entry.parent.is_dir():
        subprocess.run([update, entry.parent], check=True)
    print(entry)


if __name__ == "__main__":
    main()
