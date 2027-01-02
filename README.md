# DriFox Servo Host

DriFox 内部页面的 Servo 渲染进程。Qt 通过 stdin 发送逐行 JSON 命令，stdout 回传带帧头的事件和像素。macOS 使用 IOSurface，Windows 使用 DXGI shared handle，Linux 使用 dma-buf。原生共享失败时回退到现有像素传输。

本仓库是 DriFox 主仓 `native/servo-host` 的发布镜像，只包含这一个 Rust crate，用于三平台构建与本地调试。

## 结构

```
Cargo.toml           # crate 定义与依赖（../servo/components/servo）
Cargo.lock
src/main.rs          # 进程入口、命令表、事件循环
src/canvas.rs        # 本地聊天分区合成、脏区读回与回执
src/canvas/raster.rs # macOS 历史短正文的 SWGL 目标和默认帧缓冲
src/frame_notice.rs  # 已协商的本地画布使用定长小端帧通知
src/controls.rs      # 表单控件状态
src/location.rs      # 地址栏状态
src/frame_buffer.rs  # Windows 共享内存帧缓冲
src/unix_frame_buffer.rs
src/iosurface.rs     # macOS 共享表面的 Mach 发送权
src/shared_surface.rs # Windows DXGI 与 Linux dma-buf 传输
vendor/surfman/      # surfman 0.14 本地副本（WGL/X11 后端）
```

## 协议

远程页面和聊天共享画布的 `geometry` 命令可选传入数字字段 `refresh_hz`。首次显示、切换屏幕或屏幕刷新率变化时，Qt 可随窗口尺寸一并发送。23 至 360 Hz 使用对应动画周期，传 0 清除该页提示，省略字段保留当前配置。共享画布按未暂停成员的最高有效刷新率驱动，无有效提示时恢复 Servo 默认时钟。自定义刷新驱动始终优先。

创建后台标签后应在导航前发送 `pause_frames`，令首次加载的文档就能读取正确的 `document.hidden`。显示时先恢复尺寸和帧映射再解除暂停。隐藏不会销毁脚本状态，显隐切换会通知页面 `visibilitychange`。

- 输入：stdin 每行一个 JSON 对象，`{"view_id": 0, "command": "...", ...}`，命令表见 `src/main.rs` 的 `Command` 枚举。
- 输出帧头为小端 u32 的负载长度、宽、高，共享进程在前面附加一个 u32 视图编号。宽高均为零表示 JSON 事件。
- 启动参数：`--remote`（外部网页模式，启用代理/地理位置/通知）、`--transparent`、`--shared`（多视图）、`--prefs <文件>` / `--prefs-json <JSON>`（覆盖 Servo Preferences）、`--dump-prefs`（打印生效偏好后退出）。
- 环境变量：`DRIFOX_SERVO_PROFILE`（存储目录）、`DRIFOX_SERVO_DEVTOOLS_PORT`（仅 `--remote`）、`DRIFOX_SERVO_PREFS`（JSON 字符串或文件路径，覆盖 Servo Preferences）。
- 偏好覆盖：键为 `servo::Preferences` 字段名（snake_case），值按字段类型校验，未知字段直接报错；`--dump-prefs` 输出全部字段与当前默认值。协议命令 `get_prefs` / `set_prefs` 可在运行时读取/更新（线程池、`layout_threads`、JS 引擎等启动时读取的偏好需重启宿主才生效）。

开发构建单独为 `webrender_api`、`webrender`、`stylo` 和 `servo-layout` 设置 `opt-level = 2`，保留调试断言。后两项从第十二阶段起启用，首次编译这些依赖会更慢。发行构建的图形依赖优化见 [v1.0.1](#v101)。

### 第 23 阶段 · macOS 短正文物理表面

第 23 阶段的渲染改动来自 Servo `3d8ba138b`，发行引擎见 [v1.0.3](#v103)。对 `--shared` 本地聊天中的已确认短正文，客户端可以在创建时请求独立的软件表面。

```json
{"view_id":1,"command":"create_view","canvas":true,"paired_canvas":true,"raster_canvas":true}
```

- 新字段可省略，默认关闭。仅 macOS、非远程、非紧凑、配对画布同时满足时启用。软件页无 WebGL 外部纹理接口，浏览器、富媒体、尚未确定内容的流式页沿用原生路径。不要把软件页交给未知类型的文档。旧宿主忽略新字段时仍走原生路径。
- 逻辑脚本仍分两组。软件页各自持有一个 WebRender 渲染器和一个 SWGL 默认帧缓冲，共用小型原生上下文提供兼容接口。只在回调内借用锁定的 BGRA 字节，按真实行距、脏区和方向写入当前页面的帧映射。锁失败时走本页标准读回。映射和提交回执不变。原生组仍按原容量配对，绝不与软件页共用目标。
- `debug_stats.views[]` 新增 `raster_canvas`。启用时 `canvas_capacity` 和 `canvas_admission_limit` 均为 1，`surface_owner` 是本页编号，`canvas_size` 取自实际绘制目标。可设置 `DRIFOX_CANVAS_VERIFY_READ=1` 逐字节比对直接读回和该目标的标准读回。不同后端的字形和透明混合会有舍入差异。
- macOS 增加 SWGL 0.70、glow、image 和 surfman 依赖。发布配置优先优化 SWGL、WebRender、排版和字体。使用同级 Servo 构建，运行 `cargo +stable test --bin drifox-servo-host` 及 `cargo +stable build --release`。在客户端用 `DRIFOX_SWGL=0` 关闭新申请。分组与回收验证见客户端 `tests/perf/test_servo_shared_canvas.py` 中的 `test_mixed_raster_canvas`。

### 桌面端本地聊天共享画布

本分支需要同级 Servo 仓库提供 `SoftwareRenderingContext::new_retained`、`WebView::paint_with_damage` 和分区接口。当前配套提交见 [v1.0.6](#v106)，共享画布与外部路径启动配置见 [v1.0.0](#v100)。

- 在 `--shared` 本地进程中发送 `{"view_id":1,"command":"create_view","canvas":true}`，以返回的 `ready.canvas` 为准。未申请、远程页、不支持的平台或画布创建失败时继续使用独立上下文。画布页不提供异步共享纹理，使用各自的帧映射。
- v1.0.0 对启用会话行的共享画布默认开放第二十一阶段，收到 `ready.compact_lines` 时启用只读原图交接。历史行预压缩仍需客户端显式设置 `DRIFOX_HISTORY_PRECOMPRESS=1`，首程尾延迟有回退风险。额外编译优化的 `target/stage21-tuned/drifox-servo-host` 仅用于对照。
- 第二十阶段回退对照可选择 `target/stage20/drifox-servo-host`，按第十九阶段配置并增加 `DRIFOX_STAGE20=1`。仅共享画布在四个阶段开关均启用时返回 `ready.session_rows`。不要与默认入口混用。显式关闭或开启 `DRIFOX_SEPARATE_STREAM` 仍优先。Windows 和 Linux 另设 `DRIFOX_SERVO_SHARED_CANVAS=1`。
- 共享表面用可见像素和页数记录高水位。布局提交与待处理帧结束后合并同一进程的空闲回收请求。动画和输入优先，消息队列连续空闲 100 毫秒后只执行一次。macOS 请求 malloc 区域释放空闲内存，glibc 使用 malloc_trim，Windows 只整理默认堆。其他平台保留运行库回收。没有丢弃页面或强制清空工作集。
- `debug_stats.allocator_idle` 的三项为累计请求数、执行批次、系统接口明确报告的累计归还字节数。后者在没有字节计量的系统为 0。该数不能代表物理内存变化。跨平台映射和空闲调度测试在 `scripts/frame_ports` 运行 `cargo +stable test --offline --locked`。
- 第十九阶段本机回退文件为 `target/stage19/drifox-servo-host`。指定 `DRIFOX_SERVO_HOST` 并同时设置 `DRIFOX_STAGE17=1`、`DRIFOX_STAGE18=1`、`DRIFOX_STAGE19=1`。共享聊天表面以 `ready.scene_rows` 告知客户端可启用静态页交接和曝光前解码。Windows 和 Linux 须构建本平台文件并设置 `DRIFOX_SERVO_SHARED_CANVAS=1`。
- 本地共享页创建时可申请 `frame_notice=true`。仅已获分区且未开启帧指标的本地视图使用 68 字节通知。原 16 字节帧头为视图号、52、0、0。其后依次为 `00 44 46 31`、两个小端 u64 的映射代次和绘制带令牌、八个小端 u32 的宽、高、上、下、左、右、读取像素数、原生行标记。下、右为开区间端点。通知只描述已写入的映射，仍须消费后回执。其余路径沿用 JSON，老客户端不必解析新格式。短控制包合并为一次写入，外层协议不变。
- 第十八阶段为本机回退。手工复现时指向 `target/stage18/drifox-servo-host`，并设置 `DRIFOX_STAGE17=1` 和 `DRIFOX_STAGE18=1`。仅共享画布在后者打开时返回 `ready.adaptive_rows=true`。首屏分配、停放图像复用和回放后正文分离均通过客户端协商。每轮只有一个物理表面有任务时跳过分组树，仍按物理表面统一提交其它逻辑组的活跃成员。单页绘制可直接使用栈上的成员引用。
- 第十七阶段为本机回退版本。手工复现时将 `DRIFOX_SERVO_HOST` 指向 `target/stage17/drifox-servo-host`，同时设置 `DRIFOX_STAGE17=1`。共享画布通过 `ready.live_tail` 告知客户端可启用短包尾段续接。客户端还需确认 `ready.stream_plan` 和既有画布能力。宿主对没有积压损伤、重排和回收的共享页直接解除回执背压，不延长原动画截止时间。`debug_stats` 的 `direct_acks` 为本进程累计直接回执数。回到默认入口时移除版本和路径覆盖并重启。Windows 和 Linux 的候选须自行构建本平台可执行文件并显式启用共享画布。
- 第十六阶段按进程读取 `DRIFOX_STREAM_PLAN=1`。只有共享画布页的 `ready.stream_plan` 为真且客户端同时确认 `settled_canvas` 时，DriFox 才为流式普通汉字提供预塑形提示。诊断时另设 `DRIFOX_STREAM_TRACE=1`，仅记录准备和复用的字数。不要将诊断输出计入性能结果。会话统一绘制由客户端独立控制，使用 `DRIFOX_SESSION_SCENE=1`。Windows 与 Linux 需另设 `DRIFOX_SERVO_SHARED_CANVAS=1`，三端共用上述协议。关闭实验开关并重启即可回退。新启动的 DriFox 默认在本地共享子进程启用预塑形，按能力协商启用会话绘制。显式设为 0 可分别关闭。
- 第十五阶段增加 `ready.settled_canvas`。客户端同时确认 `incremental_canvas` 才为已落高的离屏紧凑页保留一次同代首帧等待。回调退出后再次确认尺寸和代次。窗口内的输入、流式、图表与预留行沿用原路径。各平台先收缩读回工作区再申请归还空闲内存。只在几何改变时收集全部页面，常规帧的刷新率与损伤分发仅处理活跃分区。
- 第十四阶段在共享画布上返回 `ready.incremental_canvas`，由客户端同时检查 `sparse_canvas`。离屏短页按剩余实际像素额度扩容，冷滚保留整组预热，已覆盖方向按需恢复。Windows、Linux 仍需显式开启共享画布。独立页面和原始像素格式不变。
- 调试时在宿主启动前设置 `DRIFOX_CANVAS_GPU_STATS=1`。通过 `debug_stats` 的 `gpu_stats` 获取累计绘制采样数 `samples`、最近计量 `live`、总和最大一拍的分项 `peak`。六项单位均为字节，依次为 WebRender 图块、图集和独立纹理、渲染和深度目标、上传缓冲、顶点等其他纹理、宿主 RGBA 画布。物理表面每次绘制后替换自身贡献，销毁时扣除。停放且不再绘制的表面可能保留上次样本。统计不含驱动内部资源和短时分配，不能与系统进程占用相加。默认关闭，关闭时计数为零。
- 开发机的第二十阶段对照文件为 `target/stage20/drifox-servo-host`。第十九阶段保留在 `target/stage19/drifox-servo-host`，可用 `DRIFOX_SERVO_HOST` 指向该文件回退测试。已启动的进程需退出并重启后才会加载新版本。两版 macOS arm64 调试构建均未启用 GStreamer。
- 第十三阶段在共享画布上返回 `ready.sparse_canvas`。客户端同时确认 `retained_frontier` 后才启用离屏扩容回执、快照分状态计量和普通正文增量进度。停放只归还物理区域，输入、流式与导出可以恢复原页面。资源更新通知与真实帧分开计数。
- `src/frame_rows.rs` 统一处理各平台映射的行比较与脏区。独立视图以实际发布的宽高为基准，换行距必须全量交付，短输入和尺寸溢出不能更新基准。共享画布仍按各页首帧与分区变化标记决定全量交付。Windows 使用分页文件映射，Unix 使用独占临时文件映射，映射内容与回执按页面隔离。
- 第十二阶段返回 `ready.retained_frontier`。客户端用一次事件循环回调提交已排队的交接命令。Windows 和 Linux 只通过 `DRIFOX_SERVO_SHARED_CANVAS=1` 显式请求，使用 GL 分带读回，分别写入分页文件映射和临时文件映射。macOS 默认开启，设置 `DRIFOX_CANVAS_GL_READ=1` 可对照通用 RGBA 路径。驱动纹理、附件或视口边长上限不足 16000 时走独立视图。Windows、Linux 仍需原机编译和实测。
- `create_view` 的 `quad_canvas` 仅与 `compact_canvas` 和 `dense_canvas` 同时生效，以 `ready.quad_canvas` 确认。四个八页组共用两条脚本线程和一张原分辨率物理画布。宽度不超过 4000、8000、16000 时高度上限依次为 1600、800、400。只在所有屏幕物理尺寸不超过 4000 × 1600 时申请，保留双组兼容路径。每个页面仍独立握手、回执和暂停。
- 第十一阶段共享画布返回 `ready.retained_handoff`。DriFox 据此启用按手势路程预取、已核验短页复用、常驻邻页停放和纯正文行预留。整组停放且已提交的帧和几何事务都完成后，宿主向 macOS 分配器请求归还空闲内存，不回收文档。物理画布只有布局、重绘或补发时才组装成员。
- macOS 本地客户端可在 `create_view` 同时请求 `canvas: true` 和 `native_rows: true`。每次映射只按该帧的 `canvas` 和 `native_rows` 同时为真来识别预乘 BGRA，左上原点，紧密排列。两者未同时返回、截图和管道仍按预乘 RGBA 处理。映射大小、代次、脏矩形和 `presented` 语义不变。宿主可从 IOSurface 直接逐行比较并复制变化区，也可按相同字节序经 GL 读回。GL 对照模式下调试字段 `verified_native_reads` 按物理画布累计成功比对的原生页数，跨页按 `surface_owner` 去重。
- 第十阶段另在共享画布 ready 中返回 `script_batch: true`。新命令 `{"command":"evaluate_batch","view_id":1,"scripts":["reset()","paint()"]}` 只适用于不需要结果的脚本。一次解析目标文档，按序分别编译，编译错误或异常不会阻断后面的脚本。空批或无文档时忽略，不回传结果。没有事务回滚能力。DriFox 仅在混排短正文同步复用同一网页时合批，遇到查询或其他协议命令先发出已有脚本。单条静默脚本也走这条路径，无需向 Servo 注册回调。
- 第十阶段共享画布在 ready 中返回 `frame_budget: true`。支持 `evaluate` 的可选 `silent: true`，仍须带 id，执行顺序不变，不向客户端回复 result。客户端只对无回调请求使用。单页脚本组与同表面其他脚本组共享重绘节奏。宿主负责在每次就绪时消费画布，最后一页停放时关闭帧调度。调试统计 `script_frames` 按表面列出延后、合并、提交请求次数。
- 第十阶段以及未申请原生行的客户端在 macOS 多页同时有脏区时先尝试同步只读访问当前 IOSurface，在持锁回调内按原倍率转换 BGRA 行带并写入独立映射。单页或不兼容时使用 GL。`DRIFOX_CANVAS_GL_READ=1` 强制兼容路径。离屏验证时可另用 `DRIFOX_CANVAS_VERIFY_READ=1` 做逐字节对照，失败会中止测试进程。两个变量均以存在为准，正常运行请取消设置。第十二阶段起支持第十一阶段引入的可选原生行交付。
- 第九阶段的本地紧凑页可同时请求 `canvas`、`compact_canvas` 与 `dense_canvas`。两组各八页共用物理画布，虚拟列表仍为两组各四页，二者禁止混组。宽度不超过 4000、8000、16000 物理像素时，紧凑双组的绘制带高度分别不超过 3200、1600、800，单页面积仍不超过 1250 万像素。宽屏客户端可不请求双组。调试字段 `surface_owner` 是同一上下文当前最小页面编号，只能在同一份快照中用于分组。
- 第九阶段共享画布声明 `ready.scene_replay`。DriFox 据此启用静态正文无损行带重放、首屏历史预备与同一事件内的映射交接。绘制数据留在客户端，协议不转移 DOM 或 WebRender 资源键。几何变动后等 `WebView::shared_geometry_pending()` 放行再读回。各页仍独立确认 `presented`，映射失效或要求完整帧时按倒序行直接写入。一个物理画布每轮有可读脏区才绑定读回上下文。
- 第八阶段的虚拟列表发送 `canvas: true` 和 `paired_canvas: true`。确认 `ready.paired_canvas` 后，两个各至多四页的脚本组可共用一张物理画布，单页遵守下述紧凑页面积上限。与 `compact_canvas` 同传时后者优先。独立物理画布可共用绘图设备，各自保留独立上下文。调试统计中 `canvas_count` 表示逻辑组数，`surface_count` 表示物理画布数。
- 第八阶段通过 `ready.paired_canvas` 触发历史页的提前准备，配对虚拟列表还需确认 `ready.retained_scene` 才无损压缩停放帧，常驻紧凑页保留原图。逐页调试统计里的 `retained_scene` 依次为根列表未变、根列表重放、根列表新建、内容复用和内容检查次数。同一物理画布上的页面共享这些计数，不能按页求和。映射读回以不超过 2 MiB 的完整行分带，合并后只发布一次。更换映射或恢复后补交首帧。未声明能力时使用原来的按需加载和回执协议。
- 第七阶段通过 `ready.shared_script_thread` 声明本地共享画布支持脚本线程复用。只有同画布、宿主主动加入的初始本地文件文档参与。各页仍有各自的 Window 和 DOM，同组长任务可能拖慢其他卡片。此选项只适用于同一信任边界内的聊天模板。远程页面与独立上下文不参加。客户端收到能力声明后启用历史页的提前分区、原始像素交接和首帧确认。
- 第六阶段在 `ready.canvas` 和 `ready.composite_band` 同时为真时支持 `{"view_id":1,"command":"composite_band","offset":800,"extent":12000,"token":1}`。偏移和合成高度均为物理像素，高度最大 2²⁴，非零偏移须小于高度。两个零撤销位移。客户端按页递增序号，使用本命令期间不要同时移动网页正文。
- 等待在途合成结束后，即使颜色相同也会发送完整分区帧，`frame.band_token` 标识已应用的位置。连续请求可合并，客户端仅显示当前序号，丢弃的帧也要回送 `presented`。越界等失败通过 `band_rejected` 交回原 `token`。超时或被拒时先撤销合成位移，再切回网页标记帧。旧宿主未声明能力时直接沿用旧协议。
- 默认同一画布最多四页。客户端在 `create_view` 同时声明 `canvas: true` 和 `compact_canvas: true` 时，使用独立分组，每组最多八页。两种模式单页上限均为宽 16000、高 4000 物理像素，紧凑页还须保证最多 1250 万像素。长卡由客户端移动原分辨率绘制带，超限的尺寸请求会被拒绝。
- `src/canvas/layout.rs` 仅排布未暂停的页面。等宽且未超高时按视图编号纵排，其余情况按高度降序，枚举最多 128 种分行方案，优先使用面积最小、最长边最短的方案。分区按原页面顺序返回，布局生效后再分发像素。
- 成员关闭后，该组此后按四页上限接收新成员。已有页面保留到自然退出，不强制拆组。暂停与恢复不触发该限制。
- 一次合成后按相交区域读回，按行翻转和比较，在共享映射内保留其余像素。映射更换或页面尺寸变化时交付完整快照。无映射时按原协议回退完整像素包。事件 `frame` 的行列范围为页内左闭右开区间，`read_pixels` 是本次发布对应的读回像素数。每页各自等待 `presented`，等待中合并脏区，收到旧代次或已暂停帧也要回执。
- 共享画布使用 Servo 的 `sync_shared_viewports` 一次提交可见列表和分区。队列内连续到达的画布映射、尺寸、位置和暂停命令最多合并 16 条，不额外等待，遇到输入、脚本、唤醒或帧回执先完成本批处理。
- 共享画布与独立视图的 GL 读回共用差分逻辑。发布前按四通道像素比较变化行，用二分查找扩展左右边界，映射内只复制各变化行的必要列区间，向 Qt 报告包围全部变化的矩形。映射和回执仍按页面隔离。
- `pause_frames` 释放该页映射，组内最后一页暂停时表面缩为 1×1。恢复先发送帧映射和尺寸再解除暂停。所有组串行共用一个临时读回区，每次只借用所需前缀。容量至少 1 MiB 且最大活动页所需字节减半时回收，全部暂停时直接释放。
- 调试命令 `debug_stats` 的顶层 `canvas_scratch_bytes` 统计共享画布与持久独立页共用的读回区，普通交换链视图的 `readback_bytes` 按页统计。顶层 `canvas_count` 为存活画布数。每页另有 `shared_canvas`、`canvas_size`、`viewport`，以及分组容量 `canvas_capacity` 和当前接纳上限 `canvas_admission_limit`。启用帧统计时同一次画布合成用时只计入首个发布的页面。

### macOS 纹理协商

`ready.iosurface=true` 表示支持共享纹理。配套的 Servo 源码需要提供 `SoftwareRenderingContext::present_iosurface`。默认输出像素帧，兼容旧客户端。

1. Qt 按视图注册随机命名的 `org.drifox.surface.*` 接收端口，通过 `surface_stream` 发送 `service`。宿主成功连接后释放该页的读回缓冲和 mmap。
2. 宿主完成 GPU 绘制，交换前后缓冲，先发送带 IOSurface 端口的 Mach 消息，再发送 `surface_frame` 事件。事件包含 `width`、`height` 和可选的 `pixel`。仅在 `surface_probe.enabled` 开启时采样左上角一个 RGBA 像素。
3. 每个视图限制一帧在途。Qt 必须消费对应的 Mach 消息，完成 GPU 读取或丢弃过期帧后发送 `presented`。暂停也需要确认在途的共享帧。
4. 连接或发送出错时宿主通知 `surface_failed`，此事件无需回执。接收或合成失败时 Qt 同样可以主动回退。Qt 先发新的 `frame_buffer`，再发 `surface_stream` 并将 `service` 置为 null，触发完整重绘。有在途帧时还需确认该帧。

通过 `debug_stats` 的 `views[].iosurface` 检查是否已经启用。普通共享帧不会产生整帧 CPU 读回。显式截图沿用原有协议。

### Windows 与 Linux 原生共享

`ready.shared_texture` 在允许纹理交付的 Windows 视图返回 `dxgi`，在 Linux 返回 `dmabuf`，共享画布与本地持久像素页返回空串。Qt 按视图创建私有接收端，使用 `surface_stream` 协商。Windows 事件携带 `handle`，Qt ANGLE 通过 `eglCreatePbufferFromClientBuffer` 导入。Linux 事件携带 `fourcc`、`stride`、`offset` 和 `modifier`，文件描述符通过 Unix datagram 的 `SCM_RIGHTS` 传递，Qt 使用 dma-buf EGL image 导入。只支持单平面 32 位 RGBA/BGRA surface。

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

### 发行体积与兼容性

v1.0.2 延续 v1.0.1 的发行配置。宿主与引擎保留 `opt-level = "s"`，网络、SVG 和滤镜相关依赖保留 `opt-level = 3`，启用完整 LTO、单编译单元和符号清理。

- Windows 构建后运行 `python scripts/package_gstreamer.py`。脚本从 PATH 或 Program Files 下的 LLVM 目录查找 `llvm-strip`，只对发行副本中带 DWARF 段的未签名 x64 DLL 清理符号。替换前核对入口、映像基址、数据目录和运行段，无法找到工具时保留原库。Windows 打包进度采用 ASCII 输出，兼容使用 CP1252 的构建环境。
- macOS 本地打包在提取 arm64 架构、修正加载路径后执行 `strip -x`，再对每个库签名。CI 只上传 macOS 宿主可执行文件，应用随附的媒体库由 DriFox 另行收集。
- Linux 原生 x86_64 GNU 发行构建在检测到 [glibc 2.36 及以上](https://sourceware.org/pipermail/glibc-cvs/2022q2/078146.html) 时启用 [紧凑相对重定位](https://sourceware.org/binutils/docs/ld.html)。交叉编译、旧版 glibc 和无法确认版本的环境保留原链接行为。可用 `readelf -d target/release/drifox-servo-host` 检查 RELR 条目。

在 `scripts` 目录运行 `python -m unittest -v test_package_gstreamer` 检查签名、运行段和重复打包。验证实际发行包时还需在目标系统加载插件、播放视频并回读 HTML 画面。

## CI

`.github/workflows/build.yml` 在三个 runner 上并行构建：

| 产物名 | runner | 二进制 |
|---|---|---|
| `drifox-servo-host-windows-x86_64` | windows-latest | `drifox-servo-host.exe` |
| `drifox-servo-host-linux-x86_64` | ubuntu-24.04 | `drifox-servo-host` |
| `drifox-servo-host-macos-arm64` | macos-latest | `drifox-servo-host` |

- PR 和手动 `workflow_dispatch` 只构建，产物在 Actions 运行的 Artifacts 区。
- push tag `v*`：构建完成后自动创建同名 Release，上传三平台二进制。
- 资产缺失或需要重发：运行 `Publish release` workflow，可指定 tag 与构建 run ID，会从该 run 取产物补传并校验数量为 3。

当前版本下载：<https://github.com/martin98-afk/DriFox-Servo/releases>

## 在 DriFox 里使用发布产物

下载后按平台放到主仓：

- Windows：将 ZIP 中的 `drifox-servo-host.exe` 和所有配套 DLL 一并解压到 `native/bin/`。
- Linux：`native/bin/drifox-servo-host`（加可执行权限）
- macOS：发布资产为 arm64 可执行文件。DriFox 打包时将配套的 GStreamer 运行库放在 `native/bin/lib/`。单独使用时请保留同级 `lib/` 目录，或安装官方 GStreamer 1.22.3 universal 运行包。

或直接指向任意路径：

```bash
DRIFOX_SERVO_HOST=/path/to/drifox-servo-host
```

主仓 `plugins/qt_frontend/widgets/servo_view.py` 会优先读取 `DRIFOX_SERVO_HOST`，其次找 `native/bin`。

## v1.0.6

- 配套 [Servo 引擎 0461eb1df](https://github.com/martin98-afk/servo/commit/0461eb1df4f89c99020258e1be7f9d3e49610aa4)。Windows 可见本地页在宿主脚本更新内容后缩短绘制等待，保留动画调度和帧回执。
- Windows 本地 ANGLE 软件独立页按变化区域分带读回，减少大页面的常驻像素缓冲。共享画布在最后一页关闭后仍可复用设备，减少反复切换会话的句柄和内存增长。
- 详见 [Windows 离屏对照](https://github.com/martin98-afk/servo/blob/0461eb1df4f89c99020258e1be7f9d3e49610aa4/docs/components/rendering-performance.md) 和下方的设备生命周期测试。开发构建对照不代表正式包在所有机器上的表现。

## v1.0.5

- 配套 [Servo 引擎 7c856d5d8](https://github.com/martin98-afk/servo/commit/7c856d5d8e4c1874a65fa0601a938f65974c493d)。本地消息减少存活的历史文档，按画布通道轮换脚本组，降低短生命周期脚本的垃圾回收阈值。远程浏览仍保留八步历史。
- 本地视图替换、关闭、暂停和画布收缩后的回收请求合并处理。宿主空闲 100 毫秒后释放读回暂存区，并请求分配器回收空闲内存，保留前端仍持有的帧。
- 可通过 `debug_stats` 的 `retired_documents` 和 `script_group` 检查视图替换和脚本分组情况。

## v1.0.3

- 配套 [Servo 引擎 59c148703](https://github.com/martin98-afk/servo/commit/59c148703f5e45c346b6d12eabf588fbda58b197)，合入第 22 阶段的文档来源、模块脚本、WebGL 和字体排版更新，保留顶层 `await` 异常上报及回归用例。
- 第 23 阶段允许 macOS 客户端按页申请独立 SWGL 短正文目标和直接读回。继续支持原生共享画布与 GStreamer。未请求新字段的客户端保持原有路径。
- 保留 v1.0.2 的三平台打包流程。发布配置对 WebRender、SWGL、排版和字体相关包使用速度优化。DriFox 集成时需同步更新 `plugins/qt_frontend/resources/servo/VERSION` 和 `native/servo-host/VERSION`。

## v1.0.2

- 继续使用 [Servo 引擎 6f9a3fc8d](https://github.com/martin98-afk/servo/commit/6f9a3fc8db5ee1e87d429901f277d675fdc87f11)，保留 v1.0.1 的编译优化等级、GStreamer 和共享画布协议。
- Windows 发行 ZIP 清理未签名媒体库中的调试信息和 COFF 符号，保留原有插件清单。Linux x86_64 在满足条件的本机构建中启用紧凑相对重定位。
- macOS 本地打包脚本在签名前清理媒体库的本地符号。GitHub Release 仍提供独立的 arm64 宿主文件。

## v1.0.1

- [配套 Servo 引擎和验证说明](https://github.com/martin98-afk/servo/blob/6f9a3fc8db5ee1e87d429901f277d675fdc87f11/docs/components/svg-images.md) 对应提交 `6f9a3fc8db5ee1e87d429901f277d675fdc87f11`。本地复现请将该提交签出到同级目录 `../servo`，发行构建保留 GStreamer。
- 本地交互组件可申请 WebGL2 上下文，启用容器查询、宽高比、可变字体、书写模式和文字填充色。沿用 v1.0.0 的共享画布协商和回退设置。
- 修复 SVG 单轴变换、几何边界、`paint-order` 与混合动画，补齐 CSS 多边形和路径裁剪、命中测试及 `:has()` 的属性变化更新。改善网页资源加载、沙箱本地 Blob、WebGL 缓冲和多视图关闭行为。
- 发行配置沿用高分屏实测的优化参数。`servo-net`、`resvg`、`usvg`、`tiny-skia` 及滤镜相关依赖使用 `opt-level = 3`，其他包保留体积优化。复杂动态 SVG 的绘制速度仍受路径数量、滤镜和分辨率影响。

## v1.0.0

- 发布第二十一阶段的共享画布、局部重绘和流式正文续排。默认保持原始倍率。处于同一个排版段的简单字形可在封闭行内合并，未封闭行继续按真实输入更新。复杂字形、选区和命中测试使用原有语义。
- [配套 Servo 引擎与接口说明](https://github.com/martin98-afk/servo/blob/c228416791c1ca217f6e25afa9683113212bc568/docs/components/drifox-host-v1.md) 对应提交 `c228416791c1ca217f6e25afa9683113212bc568`。本地复现请将该提交签出到同级目录 `../servo`。发行构建保留 GStreamer。
- 在 DriFox 内部使用已启用第十七至二十阶段的共享聊天页时，v1.0.0 默认启用第二十一阶段，客户端仍应核验 `ready.compact_lines`。设 `DRIFOX_STAGE21=0` 后重启可单独关闭。历史行预压缩属于客户端的可选实验，默认关闭。
- 外部路径启动可使用下面的配置。Windows 请使用对应的环境变量和解压后的程序。独立页面和远程页面不要求这些选项。

```bash
export DRIFOX_SERVO_HOST=/path/to/drifox-servo-host
export DRIFOX_SERVO_SHARED_CANVAS=1 DRIFOX_STREAM_PLAN=1 DRIFOX_SESSION_SCENE=1
export DRIFOX_STAGE17=1 DRIFOX_STAGE18=1 DRIFOX_STAGE19=1 DRIFOX_STAGE20=1 DRIFOX_STAGE21=1
```

在 `scripts/frame_ports` 中运行 `cargo +stable test` 可检查映射和行带。第一次运行会生成该独立测试包的本地锁文件。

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

Windows 使用 ANGLE 时，独立视图和共享画布各复用一个 D3D11 设备，允许两类视图选择不同适配器。最后一张画布关闭后，进程只保留画布设备供下次建页使用。复用失败时回退独立页。WGL 和其他平台保留原来的设备选择方式。

Windows 本地独立页在 ANGLE 软件档下默认使用持久表面。按绘制损伤分带读回，映射有效时各页共用最多 2 MiB 暂存区。首帧、尺寸变化、映射换代和恢复显示重新交付完整像素。每页仍独立确认 `presented`，不加入共享脚本组，帧事件的 `canvas` 为假。无可用映射时通过管道发送整帧。显式 `DRIFOX_SERVO_GRAPHICS=accelerated`、远程页及持久表面创建失败的页面沿用交换链。

使用已安装 psutil 的 Python，设置 `DRIFOX_SERVO_HOST` 为待测可执行文件路径，将 Qt 的 ANGLE 库目录加入 PATH 后运行 `python scripts/test_retained_pixels.py`。测试强制 WARP，使用临时目录验证整幅 RGBA、局部更新、换映射、暂停恢复、管道回退，以及同进程反复销毁最后一张画布后的句柄数。

在 DriFox 主仓把 `DRIFOX_SERVO_HOST` 指向待测程序后执行 `pytest tests/perf/test_servo_view_churn.py -s`。测试会强制使用 WARP，保留一页并反复开关其他页，比较预热后的私有内存与句柄数，并验证保留页能继续重绘。

## 帧缓冲可移植性测试

在 `scripts/frame_ports/` 运行下列命令。这个小型测试包直接引用宿主的两个平台后端、定长帧通知和公共行带源码，验证同面积换行距、非法输入、奇数宽度和单通道变化。第一次需要安装对应 Rust 目标和依赖。交叉检查只编译目标的测试代码，实际文件映射和图形驱动仍需在目标系统验证。

```bash
cargo +stable test --lib
cargo +stable check --tests --target x86_64-pc-windows-msvc
cargo +stable check --tests --target x86_64-unknown-linux-gnu
```

## 帧缓冲内存管理

共享帧映射按视口 RGBA 像素所需的字节数分配，最大仍为每视图 128 MiB。暂停页面会释放映射与 GPU 读回缓冲，并将渲染 surface 缩至 1 × 1。恢复时主程序先下发当前映射和视口，再解除暂停。视口收缩到旧读回容量的一半或更小时，宿主会丢弃高水位分配并按当前帧重建。

共享帧事件额外包含变化矩形的首尾行列，Qt 只复制和更新这一区域，完整图像与颜色输出保持一致。这些调整不改变帧回执和 RGBA 输出。进程 RSS 与 phys_footprint 的变化需在目标平台上单独测量。

本地消息不保留旧导航的存活历史管线。共享画布的每条通道每六次文档替换切换一次脚本组，两组交替，仍在显示的文档保留原组。远程浏览页仍保留八步历史，沿用原脚本堆设置。

文档替换、关闭、暂停和画布收缩触发合并回收。宿主事件队列连续空闲 100 毫秒时先归还临时读回区，保留仍在使用的帧映射和待确认帧，再向分配器申请归还空闲块。macOS 使用 `malloc_zone_pressure_relief`，Windows 合并进程默认堆，glibc Linux 调用 `malloc_trim`，其他 libc 仅释放持有的缓冲。各平台均不强制清空工作集。

`debug_stats` 的 `retired_documents` 累计已关闭或替换的视图，不能据此推算已回收的字节数。`allocator_idle` 依次记录请求数、合并后批数、分配器报告的字节数。后者在不报告字节数时为零。实际效果应结合 RSS、物理占用、存活视图和临时读回区观察。

## 同步

主仓 `native/servo-host` 改动后，把 `Cargo.toml`、`Cargo.lock`、`src/`、`vendor/` 同步到本仓库，提交后 CI 重新出三平台产物。

## 本地消息与远程页面的可视化能力

本地消息中的交互组件可按需申请 WebGL2 上下文。宿主同时开启宽高比、容器查询、可变字体、书写模式和 WebKit 文字填充色。组件应检查上下文是否创建成功，失败时保留读数或二维视图。消息沙箱与资源访问策略维持原设置。

WebGPU、Web Animations 脚本接口及背景模糊仍按远程模式启用。本地动画可使用 CSS 关键帧、声明式 SVG 或 widget 内的 requestAnimationFrame。更换可执行文件后，新建的宿主进程加载新版本，既有进程保持原版本。DriFox 主仓的 `tests/widgets/test_visualization_skill.py` 从内置技能提取示例，经消息控件验证窄列排版和控件反馈。
