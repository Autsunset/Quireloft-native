"""Package the native Windows installer or the Linux portable release."""

import argparse
import hashlib
import json
import os
import re
import shutil
import subprocess
import tarfile
import tomllib
from pathlib import Path
from tempfile import TemporaryDirectory
from zipfile import ZIP_DEFLATED, ZipFile

ROOT = Path(__file__).resolve().parents[1]
NATIVE = ROOT / "native"
MANIFEST = NATIVE / "Cargo.toml"
with MANIFEST.open("rb") as manifest:
    VERSION = tomllib.load(manifest)["package"]["version"]
RELEASE = f"Quireloft-{VERSION}-native"
SOURCE_DIRS = ("native", "cad", "office", "pdf", "raster", "text", "验收样本")
SOURCE_FILES = (
    "LICENSE",
    "scripts/package-windows.py",
    "tests/native-linux.py",
    "tests/native-update-windows.ps1",
    "tests/native-windows.ps1",
    "tests/windows-memory.ps1",
)
SOURCE_EXCLUDED_DIRS = ("target", "__pycache__")
NOTICE_NAME = re.compile(r"^(license|licence|copying|notice|copyright)(?:$|[. _-])", re.I)
GLIBC_VERSION = re.compile(r"\bName: GLIBC_([0-9]+(?:\.[0-9]+)+)\b")


def linux_glibc(binary):
    result = subprocess.check_output(
        ["readelf", "--wide", "--version-info", str(binary)],
        encoding="utf-8",
        env=dict(os.environ, LC_ALL="C"),
    )
    _, _, dependencies = result.partition("Version needs section")
    return max(
        (tuple(map(int, version.split("."))) for version in GLIBC_VERSION.findall(dependencies)),
        default=None,
    )


def version_string(version):
    return ".".join(map(str, version))


def notices(target):
    metadata = json.loads(subprocess.check_output([
        "cargo", "metadata", "--manifest-path", str(MANIFEST), "--locked",
        "--format-version", "1", "--filter-platform", target,
    ]))
    packages = {package["id"]: package for package in metadata["packages"]}
    nodes = {node["id"]: node for node in metadata["resolve"]["nodes"]}
    pending = [metadata["resolve"]["root"]]
    seen = set()
    components = []
    texts = {}
    while pending:
        package_id = pending.pop()
        if package_id in seen:
            continue
        seen.add(package_id)
        package = packages[package_id]
        pending.extend(dep["pkg"] for dep in nodes[package_id]["deps"]
                       if any(kind["kind"] != "dev" for kind in dep["dep_kinds"]))
        if not package["source"]:
            continue
        label = f'{package["name"]} {package["version"]}'
        components.append(f'{label}  {package["license"] or ""}  {package["repository"] or ""}')
        directory = Path(package["manifest_path"]).parent
        candidates = [p for p in directory.iterdir() if p.is_file() and NOTICE_NAME.match(p.name)]
        if package["name"] == "latex-rust":
            candidates.append(directory / "fonts/stix-two-math/OFL.txt")
        if package.get("license_file"):
            candidates.append(directory / package["license_file"])
        for file in candidates:
            try:
                text = file.read_text(encoding="utf-8-sig").strip()
            except UnicodeError:
                continue
            if text:
                texts.setdefault(text, set()).add(label)
    lines = ["Quireloft native third-party components", "", *sorted(components)]
    for text, labels in sorted(texts.items(), key=lambda item: (sorted(item[1]), item[0])):
        lines.extend(["", "=" * 64, ", ".join(sorted(labels)), "", text])
    lines.extend(["", (ROOT / "pdf/assets/NOTICES.txt").read_text(encoding="utf-8")])
    return "\n".join(lines)


def sources_archive(output):
    if (ROOT / ".git").exists():
        paths = subprocess.check_output(
            [
                "git", "ls-files", "-z", "--cached", "--others", "--exclude-standard",
                "--", *SOURCE_DIRS, *SOURCE_FILES,
                *(f":(exclude,glob)**/{name}/**" for name in SOURCE_EXCLUDED_DIRS),
            ],
            cwd=ROOT,
        ).split(b"\0")
        files = {ROOT / os.fsdecode(path) for path in paths if path}
    else:
        files = {ROOT / name for name in SOURCE_FILES}
        for directory in SOURCE_DIRS:
            for folder, dirs, names in os.walk(ROOT / directory):
                dirs[:] = [name for name in dirs if not name.startswith(".")
                           and name not in SOURCE_EXCLUDED_DIRS]
                files.update(Path(folder) / name for name in names if not name.startswith("."))
    with ZipFile(output, "w", ZIP_DEFLATED, compresslevel=7) as archive:
        for file in sorted(files):
            if file.is_file() and not file.is_symlink():
                archive.write(file, Path(RELEASE) / file.relative_to(ROOT))
    with ZipFile(output) as archive:
        if archive.testzip() or f"{RELEASE}/native/Cargo.toml" not in archive.namelist():
            raise ValueError("原生源码包校验失败")


def platform_package(args, work, payload, binary):
    if args.platform == "windows":
        portable = work / f"{RELEASE}-windows-x64-portable.zip"
        with ZipFile(portable, "w", ZIP_DEFLATED, compresslevel=7) as archive:
            for file in sorted(payload.rglob("*")):
                if file.is_file():
                    archive.write(file, Path("Quireloft") / file.relative_to(payload))
        with ZipFile(portable) as archive:
            if archive.testzip():
                raise ValueError("Windows 便携包校验失败")
        installer = work / f"{RELEASE}-windows-x64-setup.exe"
        flag = "/D" if os.name == "nt" else "-D"
        include = "/X" if os.name == "nt" else "-X"
        definitions = {
            "PAYLOAD": payload, "PATH_SEP": os.sep, "INSTALLER": installer,
            "ICON": NATIVE / "assets/icon.ico", "VERSION": VERSION,
        }
        subprocess.run([
            args.makensis, f'{include}!addincludedir "{NATIVE}"',
            *(f"{flag}{key}={value}" for key, value in definitions.items()),
            str(NATIVE / "installer.nsi"),
        ], check=True)
        app = work / f"{RELEASE}-windows-x64-app.exe"
        shutil.copy2(binary, app)
        return [portable, installer, app]
    portable = work / f"{RELEASE}-linux-x64-portable.tar.gz"
    with tarfile.open(portable, "w:gz") as archive:
        archive.add(payload, arcname="Quireloft")
    with tarfile.open(portable, "r:gz") as archive:
        if not archive.getmember("Quireloft/quireloft-native").mode & 0o111:
            raise ValueError("Linux 便携包缺少可执行权限")
    app = work / f"{RELEASE}-linux-x64-app"
    shutil.copy2(binary, app)
    return [portable, app]


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--platform", choices=["windows", "linux"], default="windows")
    parser.add_argument("--target", help="Cargo target triple for a cross-build")
    parser.add_argument("--binary", type=Path, help="Use a specific already-built binary")
    parser.add_argument("--output", type=Path, default=ROOT / "交付" / "原生")
    parser.add_argument("--makensis", default=os.environ.get("MAKENSIS", "makensis"))
    parser.add_argument("--max-glibc", help="Reject a Linux binary that needs a newer glibc")
    args = parser.parse_args()

    windows = args.platform == "windows"
    name = "quireloft-native.exe" if windows else "quireloft-native"
    target = args.target or ("x86_64-pc-windows-msvc" if windows else "x86_64-unknown-linux-gnu")
    if not target.startswith("x86_64-") or ("windows" in target) != windows:
        parser.error("This package requires an x86_64 target for the selected platform")
    binary = args.binary or ROOT / "native/target" / (args.target or "") / "release" / name
    if not binary.is_file():
        parser.error(f"Build the native desktop release first: {binary}")
    with binary.open("rb") as handle:
        signature = handle.read(4)
    if (windows and signature[:2] != b"MZ") or (not windows and signature != b"\x7fELF"):
        parser.error(f"The executable does not match {args.platform}: {binary}")
    if args.max_glibc and (windows or not re.fullmatch(r"[0-9]+(?:\.[0-9]+)+", args.max_glibc)):
        parser.error("--max-glibc requires a Linux package and a dotted version, e.g. 2.39")
    glibc = None
    if not windows:
        try:
            glibc = linux_glibc(binary)
        except FileNotFoundError:
            if args.max_glibc:
                parser.error("--max-glibc requires readelf (binutils)")
        except subprocess.CalledProcessError:
            parser.error(f"Could not inspect ELF version requirements: {binary}")
        if args.max_glibc:
            maximum = tuple(map(int, args.max_glibc.split(".")))
            if glibc and glibc > maximum:
                parser.error(f"The binary needs glibc {version_string(glibc)} (maximum {args.max_glibc})")

    args.output = args.output.resolve()
    args.output.mkdir(parents=True, exist_ok=True)
    with TemporaryDirectory(dir=args.output) as directory:
        work = Path(directory)
        payload = work / "Quireloft"
        payload.mkdir()
        shutil.copy2(binary, payload / name)
        (payload / ".quireloft-delivery").write_text(
            "windows-portable\n" if windows else "linux-portable\n", encoding="ascii"
        )
        shutil.copy2(ROOT / "LICENSE", payload / "LICENSE.txt")
        if windows:
            shutil.copy2(ROOT / "tests/windows-memory.ps1", payload / "Measure-QuireloftMemory.ps1")
        else:
            shutil.copy2(ROOT / "native/install-desktop.py", payload / "install-desktop.py")
            shutil.copy2(NATIVE / "assets/icon.png", payload / "quireloft.png")
        shutil.copytree(ROOT / "验收样本", payload / "验收样本")
        (payload / "README.txt").write_text(
            f"页间 {VERSION} 原生桌面版\n\n运行 {name}。按 Ctrl+O 打开文件，按 Ctrl+S 保存。\n"
            "可从验收样本中打开文档，保存会写回原件。\n"
            + (f"此 Linux 构建需要 glibc {version_string(glibc)} 或更新版本。\n" if glibc else "")
            + ("" if windows else "Linux 文件对话框使用 zenity 或 kdialog，也可以拖入文件。\n"
               "在保留解压目录的情况下运行 python3 install-desktop.py 注册桌面入口。\n"
               "运行 python3 install-desktop.py --uninstall 移除桌面入口。\n")
            + "\n许可证和第三方声明随本包附带。\n",
            encoding="utf-8-sig",
        )
        (payload / "THIRD-PARTY-NOTICES.txt").write_text(notices(target), encoding="utf-8")
        outputs = platform_package(args, work, payload, binary)
        sources = work / f"{RELEASE}{'-windows' if windows else ''}-source.zip"
        sources_archive(sources)
        outputs.append(sources)
        sums = work / f"SHA256SUMS-{args.platform}-x64.txt"
        with sums.open("w", encoding="utf-8") as handle:
            for path in outputs:
                with path.open("rb") as data:
                    handle.write(f"{hashlib.file_digest(data, 'sha256').hexdigest()}  {path.name}\n")
        for file in [*outputs, sums]:
            target_path = args.output / file.name
            os.replace(file, target_path)
            print(target_path)


if __name__ == "__main__":
    main()
