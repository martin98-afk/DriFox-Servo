"""把 GStreamer 运行库和插件复制到 release 目录，供发行包随 host 分发。

列表与 Servo 官方 python/servo/gstreamer.py 保持一致（直接从 servo 源码读取）。
"""

import ast
import os
import shutil
import struct
import subprocess
import sys
import tempfile
from dataclasses import dataclass, field
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SERVO = ROOT.parent / "servo"
OUT = ROOT / "target" / "release"


def _load_plugin_list(name: str) -> list[str]:
    path = SERVO / "components" / "servo" / "gstreamer_plugin_lists" / name
    lines = [
        line.strip()
        for line in path.read_text(encoding="utf-8").splitlines()
        if line.strip() and not line.strip().startswith("//")
    ]
    return ast.literal_eval("\n".join(lines))


def _load_gstreamer_lists() -> tuple[list[str], list[str]]:
    source = (SERVO / "python" / "servo" / "gstreamer.py").read_text(encoding="utf-8")
    tree = ast.parse(source)
    values = {}
    for node in tree.body:
        if isinstance(node, ast.Assign) and isinstance(node.targets[0], ast.Name):
            if node.targets[0].id in ("GSTREAMER_BASE_LIBS", "GSTREAMER_WIN_DEPENDENCY_LIBS"):
                values[node.targets[0].id] = ast.literal_eval(node.value)
    return values["GSTREAMER_BASE_LIBS"], values["GSTREAMER_WIN_DEPENDENCY_LIBS"]


def _dependencies(binary: Path) -> list[str]:
    output = subprocess.check_output(["otool", "-arch", "arm64", "-L", binary], text=True)
    libraries = [
        line.strip().split(" (compatibility version", 1)[0] for line in output.splitlines() if line.startswith("\t")
    ]
    # dylib 第一项是自身的 LC_ID_DYLIB。插件也可能是没有此项的 Mach-O bundle。
    if binary.suffix == ".dylib":
        ids = subprocess.check_output(["otool", "-arch", "arm64", "-D", binary], text=True).splitlines()[1:]
        libraries = [lib for lib in libraries if lib not in ids]
    return [lib for lib in libraries if not lib.startswith(("/System/Library/", "/usr/lib/"))]


def _resolve_library(name: str, source: Path, lib: Path) -> Path:
    path = Path(name)
    if name.startswith(("@loader_path/", "@executable_path/")):
        path = source.parent / name.split("/", 1)[1]
    if path.is_absolute() and path.is_file():
        return path
    for folder in (lib, lib / "gstreamer-1.0"):
        candidate = folder / path.name
        if candidate.is_file():
            return candidate
    raise FileNotFoundError(f"{source} 缺少依赖 {name}")


def package_macos(binary: Path, lib: Path) -> None:
    """只打包宿主及 Servo 所选插件可达的动态库，并修正每一层加载路径。"""
    destination = binary.parent / "lib"
    destination.mkdir(exist_ok=True)
    plugins = _load_plugin_list("common.rs.in") + _load_plugin_list("macos.rs.in")
    pending = [lib / "gstreamer-1.0" / f"lib{plugin}.dylib" for plugin in plugins]
    pending.append(binary)
    copied = {}
    while pending:
        source = pending.pop()
        if source.name in copied:
            if copied[source.name] != source.resolve():
                raise RuntimeError(f"同名动态库冲突 {source} 和 {copied[source.name]}")
            continue
        copied[source.name] = source.resolve()
        target = binary if source == binary else destination / source.name
        if target != binary:
            # GStreamer 官方包为 universal，发行宿主只需要 arm64。
            archs = subprocess.check_output(["lipo", "-archs", source], text=True).split()
            if len(archs) > 1:
                subprocess.run(["lipo", source, "-thin", "arm64", "-output", target], check=True)
            else:
                shutil.copyfile(source, target)
            target.chmod(0o755)
        changes = []
        for dependency in _dependencies(target):
            resolved = _resolve_library(dependency, source, lib)
            pending.append(resolved)
            prefix = "@loader_path/lib/" if target == binary else "@loader_path/"
            if dependency != prefix + resolved.name:
                changes.extend(["-change", dependency, prefix + resolved.name])
        if changes:
            subprocess.run(["install_name_tool", *changes, target], check=True)
        if target != binary:
            subprocess.run(["strip", "-x", target], check=True)
        subprocess.run(["codesign", "--force", "--sign", "-", target], check=True)

    if not (destination / "libgstplay-1.0.0.dylib").is_file():
        raise RuntimeError("宿主缺少 libgstplay-1.0.0.dylib")
    for target in [binary, *destination.glob("*.dylib")]:
        for name in _dependencies(target):
            if (
                not name.startswith("@loader_path/")
                or not (target.parent / name.removeprefix("@loader_path/")).is_file()
            ):
                raise RuntimeError(f"{target} 未正确重定位 {name}")
    print(f"已打包 {len(copied) - 1} 个动态库和插件")


@dataclass
class _WindowsImage:
    headers: tuple[bytes, bytes]
    sections: list[tuple[bytes, int, int, int, bytes]]
    has_debug: bool = field(compare=False)


def _windows_image(dll: Path) -> _WindowsImage | None:
    """读取 x64 PE 的入口、运行段和 COFF 符号状态。跳过签名库和其他格式。"""
    data = dll.read_bytes()
    if len(data) < 64 or data[:2] != b"MZ":
        return None
    pe = struct.unpack_from("<I", data, 60)[0]
    if pe + 24 > len(data) or data[pe : pe + 6] != b"PE\0\0\x64\x86":
        return None
    count, _, symbols, entries, header_size, flags = struct.unpack_from("<HIIIHH", data, pe + 6)
    optional = pe + 24
    if optional + header_size + 40 * count > len(data):
        return None
    if not flags & 0x2000 or header_size < 152 or data[optional : optional + 2] != b"\x0b\x02":
        return None
    # PE32+ 的第 5 个数据目录为 Authenticode 证书表。
    if struct.unpack_from("<I", data, optional + 108)[0] < 5 or any(data[optional + 144 : optional + 152]):
        return None
    # 保留入口点、基址、对齐和全部数据目录（包括导入导出表）。
    headers = data[optional + 16 : optional + 40], data[optional + 108 : optional + header_size]
    strings = symbols + 18 * entries
    runtime = []
    has_debug = False
    for i in range(count):
        section = optional + header_size + 40 * i
        name, size, address, raw, start, attrs = struct.unpack_from("<8sIIII12xI", data, section)
        # MinGW 的 DWARF 段使用 COFF 长名称，且链接时标记为可丢弃。
        if name.startswith(b"/") and attrs & 0x02000000:
            offset = name[1:].rstrip(b"\0")
            if offset.isdigit() and data.startswith(b".debug_", strings + int(offset)):
                has_debug = True
                continue
        end = start + min(size, raw)
        if end > len(data):
            raise ValueError(f"{dll.name} 运行段超出文件范围")
        runtime.append((name, address, size, attrs, data[start:end]))
    return _WindowsImage(headers, runtime, bool(symbols and entries and has_debug))


def _compact_windows(dlls: list[Path]) -> None:
    """只清理发行副本的符号和调试数据，校验完成后才替换。"""
    llvm = shutil.which("llvm-strip")
    if not llvm:
        bundled = Path(os.environ.get("ProgramFiles", "C:/Program Files")) / "LLVM/bin/llvm-strip.exe"
        if not bundled.is_file():
            print("llvm-strip not found, keeping GStreamer debug information")
            return
        llvm = str(bundled)
    saved = 0
    with tempfile.TemporaryDirectory(dir=OUT) as directory:
        for dll in dlls:
            original = _windows_image(dll)
            if original is None or not original.has_debug:
                continue
            output = Path(directory) / dll.name
            subprocess.run([llvm, "--strip-all", "-o", output, dll], check=True)
            if _windows_image(output) != original:
                raise ValueError(f"清理符号改变了 {dll.name} 的入口或运行段")
            difference = dll.stat().st_size - output.stat().st_size
            if difference > 0:
                output.replace(dll)
                saved += difference
    print(f"GStreamer symbol stripping saved {saved / 2**20:.2f} MiB")


def main() -> int:
    if sys.platform == "darwin":
        package_macos(OUT / "drifox-servo-host", Path("/Library/Frameworks/GStreamer.framework/Versions/1.0/lib"))
        return 0
    if sys.platform != "win32":
        return 0
    root = os.environ.get("GSTREAMER_1_0_ROOT_MSVC_X86_64")
    if not root:
        print("GSTREAMER_1_0_ROOT_MSVC_X86_64 is not set", file=sys.stderr)
        return 1
    base_libs, dependency_libs = _load_gstreamer_lists()
    dlls = dependency_libs + [f"{lib}-1.0-0.dll" for lib in base_libs]
    plugins = _load_plugin_list("common.rs.in") + _load_plugin_list("windows.rs.in")
    missing = []
    for name in dlls:
        src = Path(root) / "bin" / name
        if not src.exists():
            missing.append(str(src))
            continue
        shutil.copy2(src, OUT / name)
    plugin_dir = Path(root) / "lib" / "gstreamer-1.0"
    for name in plugins:
        src = plugin_dir / f"{name}.dll"
        if not src.exists():
            missing.append(str(src))
            continue
        shutil.copy2(src, OUT / src.name)
    if missing:
        print("Missing GStreamer files:\n" + "\n".join(missing), file=sys.stderr)
        return 1
    _compact_windows([OUT / name for name in dlls] + [OUT / f"{name}.dll" for name in plugins])
    print(f"Copied {len(dlls)} DLLs and {len(plugins)} plugins")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
