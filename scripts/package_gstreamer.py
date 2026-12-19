"""把 GStreamer 运行时 DLL 和插件复制到 release 目录，供发行包随 host 分发。

列表与 Servo 官方 python/servo/gstreamer.py 保持一致（直接从 servo 源码读取）。
"""

import ast
import os
import shutil
import sys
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


def main() -> int:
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
    print(f"Copied {len(dlls)} DLLs and {len(plugins)} plugins to {OUT}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
