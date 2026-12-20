"""在非 macOS 环境用模拟的 Mach-O 依赖图检查递归打包。"""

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

            def output(cmd, **kwargs):
                if cmd[0] == "lipo":
                    return "arm64"
                name = cmd[-1].name
                deps = [] if "-D" in cmd else graph[name]
                return name + ":\n" + "".join(f"\t{dep} (compatibility version 1.0.0)\n" for dep in deps)

            def run(cmd, **kwargs):
                name = cmd[-1].name
                if cmd[0] == "codesign":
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
            self.assertEqual(graph[binary.name][0], "@loader_path/lib/" + play.name)
            self.assertEqual(graph[play.name], ["@loader_path/" + core.name])
            self.assertEqual(graph[plugin.name], ["@loader_path/" + core.name])
            self.assertTrue((binary.parent / "lib" / plugin.name).is_file())

    def test_missing_dependency_fails(self):
        with tempfile.TemporaryDirectory() as tmp, self.assertRaises(FileNotFoundError):
            gst._resolve_library("@rpath/libmissing.dylib", Path(tmp) / "host", Path(tmp))


if __name__ == "__main__":
    unittest.main()
