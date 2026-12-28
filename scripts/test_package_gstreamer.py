"""在任意平台验证媒体运行库的打包、签名和符号清理。"""

import io
import struct
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

import package_gstreamer as gst


class MacRuntimeTests(unittest.TestCase):
    def test_package_relative_libraries_and_plugins(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            lib = root / "sdk" / "lib"
            plugins = lib / "gstreamer-1.0"
            plugins.mkdir(parents=True)
            binary = root / "bin" / "drifox-servo-host"
            binary.parent.mkdir()
            play = lib / "libgstplay-1.0.0.dylib"
            core = lib / "libgstreamer-1.0.0.dylib"
            plugin = plugins / "libgstapplemedia.dylib"
            graph = {
                binary.name: [str(play), "/usr/lib/libSystem.B.dylib"],
                play.name: ["@rpath/" + core.name],
                core.name: [],
                plugin.name: ["@loader_path/../" + core.name],
            }
            for source in (binary, play, core, plugin):
                source.touch()
            signed = set()
            stripped = set()

            def output(cmd, **kwargs):
                if cmd[0] == "lipo":
                    return "arm64"
                name = cmd[-1].name
                deps = [] if "-D" in cmd else graph[name]
                return name + ":\n" + "".join(f"\t{dep} (compatibility version 1.0.0)\n" for dep in deps)

            def run(cmd, **kwargs):
                name = cmd[-1].name
                if cmd[0] == "strip":
                    self.assertEqual(cmd[1], "-x")
                    self.assertEqual(cmd[-1].parent, binary.parent / "lib")
                    self.assertNotIn(name, signed)
                    stripped.add(name)
                elif cmd[0] == "codesign":
                    signed.add(name)
                else:
                    self.assertEqual(cmd[0], "install_name_tool")
                    for i in range(1, len(cmd) - 1, 3):
                        old, new = cmd[i + 1 : i + 3]
                        graph[name][graph[name].index(old)] = new

            with (
                patch.object(gst, "_load_plugin_list", side_effect=[[], ["gstapplemedia"]]),
                patch.object(gst.subprocess, "check_output", output),
                patch.object(gst.subprocess, "run", run),
            ):
                gst.package_macos(binary, lib)
            self.assertEqual(signed, set(graph))
            self.assertEqual(stripped, set(graph) - {binary.name})
            self.assertEqual(graph[binary.name][0], "@loader_path/lib/" + play.name)
            self.assertEqual(graph[play.name], ["@loader_path/" + core.name])
            self.assertEqual(graph[plugin.name], ["@loader_path/" + core.name])
            self.assertTrue((binary.parent / "lib" / plugin.name).is_file())

    def test_missing_dependency_fails(self):
        with tempfile.TemporaryDirectory() as tmp, self.assertRaises(FileNotFoundError):
            gst._resolve_library("@rpath/libmissing.dylib", Path(tmp) / "host", Path(tmp))


def _dll(*, debug=True, signed=False, code=b"code", entry=4096):
    """最小的 PE32+ 测试数据，含一个运行段和可选的 COFF 长名称段。"""
    data = bytearray(640 if debug else 516)
    data[:2] = b"MZ"
    struct.pack_into("<I", data, 60, 64)
    struct.pack_into("<4sHHIIIHH", data, 64, b"PE\0\0", 0x8664, 1 + debug, 0, 560 if debug else 0, debug, 240, 0x2000)
    struct.pack_into("<H", data, 88, 0x20B)
    struct.pack_into("<I", data, 104, entry)
    struct.pack_into("<I", data, 196, 16)
    if signed:
        struct.pack_into("<II", data, 232, 600, 40)
    struct.pack_into("<8sIIII12xI", data, 328, b".text", 4, 4096, 4, 512, 0x60000020)
    data[512:516] = code
    if debug:
        struct.pack_into("<8sIIII12xI", data, 368, b"/4", 4, 8192, 4, 516, 0x42000040)
        struct.pack_into("<I12s", data, 578, 16, b".debug_info")
    return bytes(data)


class WindowsRuntimeTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.dll = self.root / "media.dll"
        self.enterContext(patch.object(gst, "OUT", self.root))
        self.enterContext(patch.object(gst.shutil, "which", return_value="llvm-strip"))

    def test_windows_console_logging(self):
        # Windows runner 的输出管道使用 cp1252，两条日志都必须可编码。
        with (
            io.TextIOWrapper(io.BytesIO(), encoding="cp1252") as stream,
            patch("sys.stdout", stream),
            patch.dict(gst.os.environ, {"ProgramFiles": str(self.root)}),
            patch.object(gst.shutil, "which", side_effect=["llvm-strip", None]),
        ):
            gst._compact_windows([])
            gst._compact_windows([])

    def test_strip_unsigned_dll_once(self):
        self.dll.write_bytes(_dll())

        def strip(cmd, check):
            self.assertTrue(check)
            self.assertEqual(cmd[:3], ["llvm-strip", "--strip-all", "-o"])
            self.assertEqual(cmd[-1], self.dll)
            cmd[3].write_bytes(_dll(debug=False))

        with patch.object(gst.subprocess, "run", side_effect=strip) as run:
            gst._compact_windows([self.dll])
            gst._compact_windows([self.dll])
        run.assert_called_once()
        self.assertEqual(self.dll.read_bytes(), _dll(debug=False))

    def test_missing_llvm_preserves_original(self):
        self.dll.write_bytes(_dll())
        with (
            patch.object(gst.shutil, "which", return_value=None),
            patch.dict(gst.os.environ, {"ProgramFiles": str(self.root)}),
            patch.object(gst.subprocess, "run") as run,
        ):
            gst._compact_windows([self.dll])
        run.assert_not_called()
        self.assertEqual(self.dll.read_bytes(), _dll())

    def test_skip_signed_or_unknown_files(self):
        with patch.object(gst.subprocess, "run") as run:
            for data in (_dll(signed=True), b"unknown", _dll()[:100], _dll().replace(b".debug_", b".other_")):
                self.dll.write_bytes(data)
                gst._compact_windows([self.dll])
                self.assertEqual(self.dll.read_bytes(), data)
        run.assert_not_called()

    def test_reject_modified_code_or_entry(self):
        self.dll.write_bytes(_dll())
        for data in (_dll(debug=False, code=b"oops"), _dll(debug=False, entry=1234)):
            with (
                patch.object(gst.subprocess, "run", side_effect=lambda cmd, check: cmd[3].write_bytes(data)),
                self.assertRaisesRegex(ValueError, "运行段"),
            ):
                gst._compact_windows([self.dll])
            self.assertEqual(self.dll.read_bytes(), _dll())


if __name__ == "__main__":
    unittest.main()
