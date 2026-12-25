# DriFox Servo Host

DriFox 内部页面的 Servo 渲染进程。Qt 通过 stdin 发送逐行 JSON 命令，stdout 回传带帧头的事件和像素。macOS 使用 IOSurface，Windows 使用 DXGI shared handle，Linux 使用 dma-buf。原生共享失败时回退到现有像素传输。

本仓库是 DriFox 主仓 `native/servo-host` 的发布镜像，只包含这一个 Rust crate，用于三平台构建与本地调试。

## 结构

```
Cargo.toml           # crate 定义与依赖（../servo/components/servo）
Cargo.lock
src/main.rs          # 进程入口、命令表、事件循环
src/canvas.rs        # macOS 聊天分区合成、脏区读回与回执
src/controls.rs      # 表单控件状态
src/location.rs      # 地址栏状态
src/frame_buffer.rs  # Windows 共享内存帧缓冲
src/unix_frame_buffer.rs
src/iosurface.rs     # macOS 共享表面的 Mach 发送权
src/shared_surface.rs # Windows DXGI 与 Linux dma-buf 传输
vendor/surfman/      # surfman 0.14 本地副本（WGL/X11 后端）
```

## 协议

- 输入：stdin 每行一个 JSON 对象，`{"view_id": 0, "command": "...", ...}`，命令表见 `src/main.rs` 的 `Command` 枚举。
- 输出帧头为小端 u32 的负载长度、宽、高，共享进程在前面附加一个 u32 视图编号。宽高均为零表示 JSON 事件。
- 启动参数：`--remote`（外部网页模式，启用代理/地理位置/通知）、`--transparent`、`--shared`（多视图）、`--prefs <文件>` / `--prefs-json <JSON>`（覆盖 Servo Preferences）、`--dump-prefs`（打印生效偏好后退出）。
- 环境变量：`DRIFOX_SERVO_PROFILE`（存储目录）、`DRIFOX_SERVO_DEVTOOLS_PORT`（仅 `--remote`）、`DRIFOX_SERVO_PREFS`（JSON 字符串或文件路径，覆盖 Servo Preferences）。
- 偏好覆盖：键为 `servo::Preferences` 字段名（snake_case），值按字段类型校验，未知字段直接报错；`--dump-prefs` 输出全部字段与当前默认值。协议命令 `get_prefs` / `set_prefs` 可在运行时读取/更新（线程池、`layout_threads`、JS 引擎等启动时读取的偏好需重启宿主才生效）。

### macOS 本地聊天共享画布

本分支需要同级 Servo 仓库提供 `SoftwareRenderingContext::new_retained`、`WebView::paint_with_damage` 和分区接口。与 Servo 和 DriFox 两仓的 `feat/shared-viewport-compositor` 分支配套。

- 在 `--shared` 本地进程中发送 `{"view_id":1,"command":"create_view","canvas":true}`，以返回的 `ready.canvas` 为准。未申请、远程页、不支持的平台或画布创建失败时继续使用独立上下文。画布页不提供异步共享纹理，使用各自的帧映射。
- 同一画布最多四页，按视图编号纵向排列未暂停页，宽取最大值、高取总和。每页上限为宽 16000、高 4000 物理像素，仍受引擎纹理和原有像素面积限制。长卡由客户端在文档中移动原分辨率绘制带。重新排布期间先等待引擎完成布局再分发。
- 一次合成后按相交区域读回，按行翻转和比较，在共享映射内保留其余像素。映射更换或页面尺寸变化时交付完整快照。无映射时按原协议回退完整像素包。事件 `frame` 的行列范围为页内左闭右开区间，`read_pixels` 是本次发布对应的读回像素数。每页各自等待 `presented`，等待中合并脏区，收到旧代次或已暂停帧也要回执。
- `pause_frames` 释放该页读回缓冲和映射，最后一页暂停时表面缩为 1×1。恢复先发送帧映射和尺寸再解除暂停。调试命令 `debug_stats` 的每页记录增加 `shared_canvas`、`canvas_size`、`viewport`。启用帧统计时同一次画布合成用时只计入首个发布的页面。

### macOS 纹理协商

`ready.iosurface=true` 表示支持共享纹理。配套的 Servo 源码需要提供 `SoftwareRenderingContext::present_iosurface`。默认输出像素帧，兼容旧客户端。

1. Qt 按视图注册随机命名的 `org.drifox.surface.*` 接收端口，通过 `surface_stream` 发送 `service`。宿主成功连接后释放该页的读回缓冲和 mmap。
2. 宿主完成 GPU 绘制，交换前后缓冲，先发送带 IOSurface 端口的 Mach 消息，再发送 `surface_frame` 事件。事件包含 `width`、`height` 和可选的 `pixel`。仅在 `surface_probe.enabled` 开启时采样左上角一个 RGBA 像素。
3. 每个视图限制一帧在途。Qt 必须消费对应的 Mach 消息，完成 GPU 读取或丢弃过期帧后发送 `presented`。暂停也需要确认在途的共享帧。
4. 连接或发送出错时宿主通知 `surface_failed`，此事件无需回执。接收或合成失败时 Qt 同样可以主动回退。Qt 先发新的 `frame_buffer`，再发 `surface_stream` 并将 `service` 置为 null，触发完整重绘。有在途帧时还需确认该帧。

通过 `debug_stats` 的 `views[].iosurface` 检查是否已经启用。普通共享帧不会产生整帧 CPU 读回。显式截图沿用原有协议。

### Windows 与 Linux 原生共享

`ready.shared_texture` 在 Windows 返回 `dxgi`，在 Linux 返回 `dmabuf`。Qt 按视图创建私有接收端，使用 `surface_stream` 协商。Windows 事件携带 `handle`，Qt ANGLE 通过 `eglCreatePbufferFromClientBuffer` 导入。Linux 事件携带 `fourcc`、`stride`、`offset` 和 `modifier`，文件描述符通过 Unix datagram 的 `SCM_RIGHTS` 传递，Qt 使用 dma-buf EGL image 导入。只支持单平面 32 位 RGBA/BGRA surface。

Windows WARP、Linux 软件 rasterizer、缺少 EGL/ANGLE 导入扩展或导入失败时会自动回退像素帧。设置 `DRIFOX_SERVO_SHARED_TEXTURE=0` 可在启动前关闭所有平台的共享纹理。当前平台无法提供 native GPU surface 时，协议仍保持原有 `frame` 和共享内存路径。

## 构建

三平台都需要 Rust stable（edition 2024）。首次构建会从 `servo/mozjs` 的 GitHub Release 下载对应平台的预编译 SpiderMonkey 归档（15~90 MB）。

### Windows

- Visual Studio 2022 Build Tools（MSVC 工具链）
- LLVM ≥ 19，设置 `LIBCLANG_PATH` 与 `CLANG_PATH`
- curl 在 PATH（mozjs 下载用）

```powershell
$env:LIBCLANG_PATH = "C:\Program Files\LLVM\bin\libclang.dll"
$env:CLANG_PATH = "C:\Program Files\LLVM\bin\clang.exe"
$env:BINDGEN_EXTRA_CLANG_ARGS = "-D_ALLOW_COMPILER_AND_STL_VERSION_MISMATCH"
cargo build --release --locked -j 4
```

### Linux

```bash
sudo apt-get install -y --no-install-recommends \
  build-essential pkg-config cmake ninja-build curl git \
  clang libclang-dev llvm libssl-dev \
  libfontconfig1-dev libharfbuzz-dev libunwind-dev liblzma-dev libdbus-1-dev \
  libx11-dev libxcb1-dev libxkbcommon-dev libwayland-dev libxshmfence-dev \
  libegl1-mesa-dev libgl1-mesa-dev libgles2-mesa-dev libgl1-mesa-dri mesa-common-dev \
  python3 python3-venv
cargo rustc --release --locked --bin drifox-servo-host -j 4 -- -C strip=symbols
```

需要视频解码时加 `--features media-gstreamer`，并额外安装 `libgstreamer1.0-dev libgstreamer-plugins-base1.0-dev libgstreamer-plugins-bad1.0-dev`。

### macOS

安装 Xcode Command Line Tools 及 GStreamer 1.22.3 universal 的运行包和开发包。使用同级 Servo 源码构建 arm64 宿主后，运行打包脚本收集动态库与插件。

```bash
cargo build --release -j 3
python3 scripts/package_gstreamer.py
```

## CI

`.github/workflows/build.yml` 在三个 runner 上并行构建：

| 产物名 | runner | 二进制 |
|---|---|---|
| `drifox-servo-host-windows-x86_64` | windows-latest | `drifox-servo-host.exe` |
| `drifox-servo-host-linux-x86_64` | ubuntu-24.04 | `drifox-servo-host` |
| `drifox-servo-host-macos-arm64` | macos-latest | `drifox-servo-host` |

- push 到 `main`、PR、手动 `workflow_dispatch`：只构建，产物在 Actions 运行的 Artifacts 区。
- push tag `v*`：构建完成后自动创建同名 Release，上传三平台二进制。
- 资产缺失或需要重发：运行 `Publish release` workflow，可指定 tag 与构建 run ID，会从该 run 取产物补传并校验数量为 3。

当前版本下载：<https://github.com/martin98-afk/DriFox-Servo/releases>

## 在 DriFox 里使用发布产物

下载后按平台放到主仓：

- Windows：`native/bin/drifox-servo-host.exe`
- Linux：`native/bin/drifox-servo-host`（加可执行权限）
- macOS：发布资产为 arm64 可执行文件。DriFox 打包时将配套的 GStreamer 运行库放在 `native/bin/lib/`。单独使用时请保留同级 `lib/` 目录，或安装官方 GStreamer 1.22.3 universal 运行包。

或直接指向任意路径：

```bash
DRIFOX_SERVO_HOST=/path/to/drifox-servo-host
```

主仓 `app/widgets/servo_view.py` 会优先读取 `DRIFOX_SERVO_HOST`，其次找 `native/bin`。

## v0.9.20
- 支持 CSS 容器查询长度单位 `cqw`/`cqh`/`cqi`/`cqb`/`cqmin`/`cqmax`：stylo 开放 Servo 构建的解析，布局层按容器计算样式（border-box 扣 padding/border）或上次布局的内容盒尺寸解析容器尺寸，修复大量使用 `cqw` 的页面 HUD 定位/尺寸塌缩、Canvas 布局计算失真导致画面只渲染一部分的问题。
- 沙箱 iframe 带 `allow-pointer-lock` 时可正常请求指针锁定：仅检查 `SANDBOXED_POINTER_LOCK` 标志并允许聚焦的嵌套浏览上下文，修复点击无反馈、无法攻击/转动视角的问题。
- 修复克隆内联 SVG 时 `viewBox` 缓存丢失与无 viewBox 时 fallback 尺寸未按 DPR 折算导致的图标放大问题；克隆时改用带命名空间的属性读取，避免调试断言 panic。
## v0.9.19

- 修复 WebGL2 顶点属性类型校验漏掉矩阵类型（`FLOAT_MAT2/3/4` 及非方阵矩阵）：含 mat4 顶点属性（如 three.js InstancedMesh 的 `instanceMatrix`）的 draw 不再被判 INVALID_OPERATION，实例化网格恢复渲染。
- 修复 `uniform1i`/`uniform1iv`/`uniform1uiv` 的 sampler 白名单漏掉阴影与整数 sampler（`SAMPLER_2D_SHADOW`、`SAMPLER_2D_ARRAY_SHADOW`、`SAMPLER_CUBE_SHADOW`、`*_SAMPLER_*`）：阴影贴图 sampler uniform 可正常设置，带阴影的内置材质恢复渲染。

## v0.9.18

- 开放完整 cookie 接口：协议新增 `set_cookie`（支持整串 Set-Cookie 文本或 `name`、`value`、`domain`、`path`、`secure`、`http_only`、`same_site`、`max_age`、`expires`、`partitioned` 结构化字段）、`delete_cookie`、`clear_cookies`、`clear_session_cookies`；`get_cookies` 新增 `source`（`http`/`non_http`）并返回 `secure`、`http_only`、`same_site`、`expires`、`max_age`、`partitioned` 属性。

## v0.9.17

- 修复内联 SVG 属性值含 `<` 时整张 SVG 不绘制：patch xml5ever 0.40.0 的 XML 属性转义（原本属性模式只转义 `&` `'` `"`，漏了 XML AttValue 禁止的字面 `<`，序列化出的 data URL SVG 成了非法 XML，resvg 解析失败）。

## v0.9.13

- Windows 使用 DXGI shared handle，Linux 使用 dma-buf，通过 Qt 原生 GPU surface 合成，减少小控件变化时的整帧 CPU 读回。
- 共享纹理导入失败、软件渲染或缺少图形扩展时自动回退现有像素帧协议，并在 `debug_stats` 报告 `shared_texture` 类型。

## v0.9.14

- macOS 共享宿主每关闭五个 WebView 后，在 Servo 完成事件循环清理后调用系统 allocator pressure relief，归还空闲堆页，减少大页面反复开关时的 RSS 高水位累积。
- Windows 和 Linux 保持现有 allocator 行为。

## v0.9.12

- 开放全部 Servo 偏好配置：`--prefs <文件>` / `--prefs-json <JSON>` / 环境变量 `DRIFOX_SERVO_PREFS` 覆盖任意 `servo::Preferences` 字段，`--dump-prefs` 输出生效值，协议新增 `get_prefs` / `set_prefs`。
- 同步官方 servo main 最新更新：GStreamer 后端懒初始化、WebGL 像素解包去冗余拷贝、磁盘缓存按插入顺序删除、FontFaceSet 字体清理修复、XR GlWindow Windows 修复、布局 `IndefiniteContainingBlock` 重构。

## v0.9.11

- Windows 的共享 ANGLE 宿主复用同一图形设备，减少频繁开关视图后的内存和句柄增长。
- macOS 增加宿主目录及其 `lib/` 子目录的动态库搜索路径，同时兼容系统安装的 GStreamer。修复 `@rpath/libgstplay-1.0.0.dylib` 找不到导致的启动失败。

## v0.9.10

- 新增 `memory_report` 与 `debug_stats` 诊断命令：回传 Servo 内存分项报告、共享宿主视图与缓冲统计。
- 本地页面 `load` 重建 WebView，释放会话历史保留的旧文档；远程页面会话历史存活上限收紧到 8 步。
- 低完整性宿主兜底设置 `XDG_CACHE_HOME`，修复 GStreamer 临时文件不可写。
- 同步官方 servo main 最新更新：WebRTC ICE server URL 校验、WebGL packed format 尺寸修复与 `bytes_per_pixel` 复用、stream transfer 错误消息、XR GlWindow 会话退出、布局 `WritingMode` 辅助函数重构、urlpattern 0.6 升级及多项依赖升级。

## v0.9.8
- 修复 GIF 解码：宽容处理使用 TIFF 风格 LZW 码宽切换的 GIF 流（Chromium 等浏览器可正常显示的流），并支持帧合成、透明索引、隔行扫描与循环次数。
## v0.9.7
- 同步官方 servo main 最新修复：布局 `writing-mode` 与行内流、WebGL 模板缓冲校验、`<details>` 与 radio 组更新、ServiceWorker `/fetch` 等。
- SVG 图片支持 CSS/SMIL 声明式动画，修复 CSS 值分割嵌套块并加固动画解析与字体族规范化。
- 推进 WebRTC、布局、存储与图像编解码等多模块实现并同步 WPT 期望。
## v0.9.6

- 新增 favicon 变更事件通知：通过 `notify_favicon_changed` 将图标尺寸、像素格式与 base64 数据发给前端，无图标时发送 empty 标记（网页 tab 显示站点自身图标）。
- select 控制事件新增 `rect` 字段，传递控件坐标与尺寸供前端定位页面内下拉浮层。

## v0.9.5

- 修复 WGL 下 WebGL 上下文创建/销毁时未切换当前 GL context 导致 DX 锁/解锁失败、surface 未销毁 panic 的问题（表现为 WebGL 页面空白、刷新出现 `Send failed (Disconnected)`）。
- 初始 surface 绑定失败时销毁 surface，避免 Drop panic 杀死 WebGL 线程。
- 同步官方 servo 最新更新（含 SVG 字体缓存采用官方 `FontDataAndIndex` 实现等）。

## v0.9.4

- 隐藏暂停页面时释放其共享帧映射和 GPU 读回缓冲，并缩小渲染 surface。
- 视口大幅缩小时释放高水位读回分配。
- 帧事件携带变化矩形边界，减少无变化像素的复制和 Qt 更新。

## Windows 共享宿主的设备生命周期

构建时请把 [DriFox 使用的 Servo 分支](https://github.com/martin98-afk/servo/tree/main) 放在同级 `../servo`，需要其中的 `SoftwareRenderingContext::rendering_device()` 接口。

Windows 使用 ANGLE 时，每个宿主在渲染线程复用一个 D3D11 设备。视图各自拥有 GL 上下文、交换链和帧映射，关闭时独立销毁。设备句柄不保留首个视图，空闲复用期间也能用于新页面。WGL 与其他平台保持原有路径。

在 DriFox 主仓把 `DRIFOX_SERVO_HOST` 指向待测程序后执行 `pytest tests/perf/test_servo_view_churn.py -s`。测试会强制使用 WARP，保留一页并反复开关其他页，比较预热后的私有内存与句柄数，并验证保留页能继续重绘。

## 帧缓冲内存管理

共享帧映射按视口 RGBA 像素所需的字节数分配，最大仍为每视图 128 MiB。暂停页面会释放映射与 GPU 读回缓冲，并将渲染 surface 缩至 1 × 1。恢复时主程序先下发当前映射和视口，再解除暂停。视口收缩到旧读回容量的一半或更小时，宿主会丢弃高水位分配并按当前帧重建。

共享帧事件额外包含变化矩形的首尾行列，Qt 只复制和更新这一区域，完整图像与颜色输出保持一致。这些调整不改变帧回执和 RGBA 输出。进程 RSS 与 phys_footprint 的变化需在目标平台上单独测量。

## 同步

主仓 `native/servo-host` 改动后，把 `Cargo.toml`、`Cargo.lock`、`src/`、`vendor/` 同步到本仓库，提交后 CI 重新出三平台产物。
