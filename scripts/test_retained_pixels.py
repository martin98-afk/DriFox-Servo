"""Windows 本地独立页的像素、映射换代和暂停恢复回归。"""

import json
import mmap
import os
import queue
import struct
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import uuid
from pathlib import Path


@unittest.skipUnless(sys.platform == "win32" and os.getenv("DRIFOX_SERVO_HOST"), "需指定 Windows 宿主")
class RetainedPixels(unittest.TestCase):
    def setUp(self) -> None:
        profile = tempfile.TemporaryDirectory(dir=Path.home() / "AppData/LocalLow")
        self.addCleanup(profile.cleanup)
        self.page = Path(profile.name) / "probe.html"
        self.page.write_text(
            '<!doctype html><body style="margin:0;background:#123456">'
            '<div id="mark" style="position:absolute;left:9px;top:17px;width:13px;height:7px"></div>',
            encoding="utf-8",
        )
        env = dict(
            os.environ,
            DRIFOX_SERVO_PROFILE=profile.name,
            DRIFOX_SERVO_GRAPHICS="warp",
            TEMP=profile.name,
            TMP=profile.name,
            GST_PLUGIN_SYSTEM_PATH_1_0="",
        )
        self.host = subprocess.Popen(
            [Path(env["DRIFOX_SERVO_HOST"]).resolve(), "--shared", "--transparent"],
            cwd=profile.name,
            env=env,
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
        )
        self.events = queue.Queue()
        reader = threading.Thread(target=self.read_events, daemon=True)
        reader.start()
        self.addCleanup(self.stop, reader)
        self.send("create_view")
        ready = self.wait("ready")
        self.assertFalse(ready["canvas"])
        self.assertFalse(ready["shared_texture"])

    def stop(self, reader: threading.Thread) -> None:
        self.host.kill()
        self.host.wait(timeout=10)
        reader.join(timeout=5)
        self.host.stdout.close()
        self.host.stdin.close()

    def read_events(self) -> None:
        while header := self.host.stdout.read(16):
            view_id, size, width, height = struct.unpack("<4I", header)
            data = self.host.stdout.read(size)
            if width and height:
                event = {"event": "pixels", "data": data}
            else:
                event = json.loads(data)
            self.events.put((view_id, event))

    def send(self, command: str, view_id: int = 1, **fields: object) -> None:
        data = json.dumps(dict(view_id=view_id, command=command, **fields))
        self.host.stdin.write(data.encode() + b"\n")
        self.host.stdin.flush()

    def wait(self, kind: str, view_id: int = 1) -> dict:
        deadline = time.monotonic() + 15
        while True:
            sender, event = self.events.get(timeout=max(0, deadline - time.monotonic()))
            name = event["event"]
            if name == "error":
                self.fail(event)
            if name == kind and sender == view_id:
                return event
            if name in ("frame", "pixels"):
                self.send("presented", sender)

    def test_last_canvas_reuses_device(self) -> None:
        import psutil

        process = psutil.Process(self.host.pid)
        expected = bytes.fromhex("123456ff") * (320 * 240)
        # 保持独立页存活，确保每轮确实销毁了最后一个画布。
        for i in range(1, 25):
            self.send("create_view", 2, canvas=True, paired_canvas=True)
            self.assertTrue(self.wait("ready", 2)["canvas"])
            self.send("resize", 2, width=320, height=240, scale=1)
            self.send("load", 2, url=self.page.as_uri())
            for _ in range(12):
                image = self.wait("pixels", 2)["data"]
                self.send("presented", 2)
                if image == expected:
                    break
            else:
                self.fail("未收到新画布的完整页面")
            self.send("close_view", 2)
            if i in (4, 24):
                self.send("debug_stats", id=i)
                self.assertEqual(self.wait("result")["value"]["canvas_count"], 0)
                time.sleep(0.3)
                if i == 4:
                    warm_handles = process.num_handles()
                else:
                    self.assertLess(process.num_handles() - warm_handles, 64)

    def map_frame(self, generation: int) -> None:
        self.name = "DriFox-Servo-" + uuid.uuid4().hex
        self.send("frame_buffer", name=self.name, capacity=self.size, generation=generation)

    def pixels(self, generation: int) -> tuple[dict, bytes]:
        for _ in range(12):
            frame = self.wait("frame")
            try:
                if frame["generation"] == generation and frame["width"] == self.width:
                    self.assertFalse(frame["canvas"])
                    with mmap.mmap(-1, self.size, tagname=self.name, access=mmap.ACCESS_READ) as mapping:
                        return frame, mapping[:]
            finally:
                self.send("presented")
        self.fail("未收到当前映射和尺寸的帧")

    def expect_image(self, generation: int, expected: bytearray) -> None:
        for _ in range(12):
            if self.pixels(generation)[1] == expected:
                return
        self.fail("页面出帧后没有恢复预期像素")

    def marked_image(self) -> bytearray:
        expected = bytearray.fromhex("123456ff") * (self.width * self.height)
        for row in range(17, 24):
            start = (row * self.width + 9) * 4
            expected[start : start + 52] = bytes.fromhex("ab3412ff") * 13
        return expected

    def test_partial_frame_and_new_mapping(self) -> None:
        self.width, self.height = 1281, 901
        self.size = self.width * self.height * 4
        self.map_frame(1)
        self.send("resize", width=self.width, height=self.height, scale=1)
        self.send("load", url=self.page.as_uri())
        expected = bytearray.fromhex("123456ff") * (self.width * self.height)
        self.expect_image(1, expected)

        self.send("evaluate", id=2, silent=True, script="document.getElementById('mark').style.background = '#ab3412'")
        frame, image = self.pixels(1)
        expected = self.marked_image()
        self.assertTrue(image == expected, "局部更新后的映射与预期像素不一致")
        self.assertLess(frame["read_pixels"], self.width * self.height)
        self.assertEqual([frame[k] for k in ("first_col", "end_col", "first_row", "end_row")], [9, 22, 17, 24])

        self.send("debug_stats", id=3)
        stats = self.wait("result")["value"]
        self.assertLessEqual(stats["canvas_scratch_bytes"], 2 * 1024 * 1024)
        self.assertEqual(stats["views"][0]["readback_bytes"], 0)
        self.map_frame(2)
        frame, image = self.pixels(2)
        self.assertEqual(frame["read_pixels"], self.width * self.height)
        self.assertTrue(image == expected, "新映射没有完整复制已绘制的像素")

        self.send("pause_frames", paused=True)
        self.send("debug_stats", id=4)
        stats = self.wait("result")["value"]
        self.assertEqual(stats["canvas_scratch_bytes"], 0)
        self.assertEqual(stats["views"][0]["frame_buffer_bytes"], 0)
        self.map_frame(3)
        self.send("resize", width=self.width, height=self.height, scale=1)
        self.send("pause_frames", paused=False)
        self.expect_image(3, expected)

        # 像素总数不变时也必须按新的行距重建整幅映射。
        self.width, self.height = self.height, self.width
        self.send("resize", width=self.width, height=self.height, scale=1)
        self.expect_image(3, self.marked_image())

        self.send("frame_buffer", name="", capacity=0, generation=4)
        self.send("evaluate_batch", scripts=["document.getElementById('mark').remove()"])
        self.assertTrue(self.wait("pixels")["data"] == bytes.fromhex("123456ff") * (self.width * self.height))


if __name__ == "__main__":
    unittest.main()
