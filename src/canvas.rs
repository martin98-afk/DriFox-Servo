//! 聊天卡片在同一个持久画布分区合成。Qt 仍各自持有映射和回执，
//! 不向单个卡片发送整张画布。坐标始终使用左上角原点，仅读回时翻转。
mod layout;
#[cfg(target_os = "macos")]
mod raster;
use crate::frame_rows::write_patch;
#[cfg(any(test, target_os = "macos"))]
use crate::frame_rows::write_rows;
#[cfg(target_os = "macos")]
mod surface;
use super::{Command, Event, HostGraphics, HostView, message, packet_rows};
use dpi::PhysicalSize;
use gleam::gl;
use serde_json::json;
use servo::{DeviceIntRect, RenderingContext, SoftwareRenderingContext};
use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::error::Error;
use std::rc::{Rc, Weak};

/// 在接收页面之前验证整张画布所需的纹理、附件和视口上限。
/// 拒绝时调用者仍可使用独立视图，不必迁移已提交的页面。
fn supports_retained_extent(context: &SoftwareRenderingContext, edge: u32) -> bool {
    if edge == 0 || context.make_current().is_err() {
        return false;
    }
    let gl = context.gleam_gl_api();
    let mut limits = [0; 4];
    // SAFETY: 前两次查询各写一个整数，最后一次写两个。
    unsafe {
        gl.get_integer_v(gl::MAX_TEXTURE_SIZE, &mut limits[0..1]);
        gl.get_integer_v(gl::MAX_RENDERBUFFER_SIZE, &mut limits[1..2]);
        gl.get_integer_v(gl::MAX_VIEWPORT_DIMS, &mut limits[2..]);
    }
    gl.get_error() == gl::NO_ERROR && limits.iter().all(|&max| i64::from(max) >= i64::from(edge))
}

fn occupied_pixels(entries: &[(servo::WebViewId, Option<PhysicalSize<u32>>)]) -> u64 {
    entries
        .iter()
        .filter_map(|(_, size)| *size)
        .map(|p| u64::from(p.width) * u64::from(p.height))
        .sum()
}

const LEGACY_PAGES: usize = 4;
const STRIP_BYTES: usize = 2 * 1024 * 1024;
pub(super) struct Canvas {
    surface: Rc<Surface>,
    compact: bool,
    pub(super) isolated: bool,
    pub lane: Option<u32>,
    pub quad: bool,
    recycling: Cell<bool>,
}

// 两个独立脚本组共享同一份字形、图像缓存和帧缓冲。只有持有
// 紧凑面积契约的虚拟列表参与，最后一个逻辑组退出时销毁。
pub(super) struct Surface {
    pub context: Rc<SoftwareRenderingContext>,
    pub target: Rc<dyn RenderingContext>,
    #[cfg(target_os = "macos")]
    raster: Option<Rc<raster::Raster>>,
    layout_dirty: Cell<bool>,
    committed: RefCell<Vec<(servo::WebViewId, Option<PhysicalSize<u32>>)>>,
    waiting: Cell<bool>,
    paint_ns: Cell<u64>,
    refresh_hz: Cell<f64>,
    reclaim: Cell<bool>,
    occupied_peak: Cell<usize>,
    pixel_peak: Cell<u64>,
    document_counts: [Cell<u32>; 2],
    scheduled: Cell<bool>,
    pub verified_rows: Cell<u64>,
    probe: Option<ResourceProbe>,
}

// 同一宿主线程串行合成。每个物理表面只替换自己的贡献，记录同一时刻的分项。
#[derive(Default)]
struct ResourceProbe(Cell<[u64; 6]>);

#[derive(Default)]
struct ResourceTotals {
    live: [u64; 6],
    peak: [u64; 6],
    samples: u64,
}

impl ResourceTotals {
    fn replace(&mut self, before: [u64; 6], after: [u64; 6]) {
        for i in 0..6 {
            self.live[i] = self.live[i] - before[i] + after[i];
        }
        if self.live.iter().sum::<u64>() > self.peak.iter().sum::<u64>() {
            self.peak = self.live;
        }
    }
}

thread_local! {
    static TOTALS: RefCell<ResourceTotals> = RefCell::default();
}

impl ResourceProbe {
    fn record(&self, bytes: [u64; 6]) {
        TOTALS.with_borrow_mut(|stats| {
            stats.replace(self.0.replace(bytes), bytes);
            stats.samples += 1;
        });
    }
}

impl Drop for ResourceProbe {
    fn drop(&mut self) {
        TOTALS.with_borrow_mut(|stats| stats.replace(self.0.get(), [0; 6]));
    }
}

pub(super) fn gpu_stats() -> serde_json::Value {
    TOTALS.with_borrow(|stats| json!({"samples":stats.samples,"live":stats.live,"peak":stats.peak}))
}

#[test]
fn simultaneous_surface_peak() {
    let mut stats = ResourceTotals::default();
    let a = [10, 0, 0, 0, 0, 2];
    let b = [0, 8, 0, 0, 0, 1];
    stats.replace([0; 6], a);
    stats.replace([0; 6], b);
    stats.replace(a, [0; 6]);
    stats.replace(b, [0, 15, 0, 0, 0, 2]);
    assert_eq!(stats.peak, [10, 8, 0, 0, 0, 3]);
    assert_eq!(stats.live, [0, 15, 0, 0, 0, 2]);
}

// 所有同步读回均在宿主线程串行完成，跨页存活的只有各自的映射。
// 只借出本次需要的前缀，不反复截短、清零或保留每页的峰值内存。
#[derive(Default)]
pub(super) struct Readback(Vec<u8>);

impl Readback {
    pub(super) fn bytes(&self) -> usize {
        self.0.len()
    }

    fn patch(&mut self, len: usize) -> &mut [u8] {
        if self.bytes() < len {
            self.0 = vec![0; len];
        }
        &mut self.0[..len]
    }

    fn trim(&mut self, visible_limit: usize) {
        if visible_limit == 0
            || self.bytes() > STRIP_BYTES
            || super::should_release_readback_capacity(self.bytes(), visible_limit)
        {
            self.0 = Vec::new();
        }
    }
}

pub(super) fn can_batch(event: &Event, views: &BTreeMap<u32, HostView>) -> bool {
    let Event::Command(request) = event else {
        return false;
    };
    matches!(
        request.command,
        Command::Evaluate { silent: true, .. }
            | Command::EvaluateBatch { .. }
            | Command::FrameBuffer { .. }
            | Command::Resize { .. }
            | Command::PauseFrames { .. }
            | Command::Geometry { .. }
    ) && views
        .get(&request.view_id)
        .is_some_and(|view| view.canvas.is_some())
}

fn script_group(lane: u32, document_index: u32) -> u32 {
    lane + 2 * ((document_index / 6) % 2)
}

#[test]
fn document_groups_are_bounded_and_keep_lanes_separate() {
    for index in 0..48 {
        assert_eq!(script_group(0, index) % 2, 0);
        assert_eq!(script_group(1, index) % 2, 1);
        assert_ne!(script_group(0, index), script_group(0, index + 6));
        assert_eq!(script_group(1, index), script_group(1, index + 12));
    }
}

impl std::ops::Deref for Canvas {
    type Target = Surface;
    fn deref(&self) -> &Surface {
        &self.surface
    }
}

impl HostGraphics {
    fn create_canvas_context(&mut self) -> Option<SoftwareRenderingContext> {
        let size = PhysicalSize::new(1, 1);
        // Qt ANGLE 会保留已创建的 D3D11 设备。最后一张画布关闭后，
        // 仅留设备供下轮复用，不保留页面、上下文、帧缓冲或纹理。
        #[cfg(windows)]
        if let Some(device) = &self.canvas_device {
            return device.create_retained_context(size).ok();
        }
        let context = self
            .canvases
            .iter()
            .find_map(Weak::upgrade)
            .and_then(|c| {
                c.context
                    .rendering_device()
                    .create_retained_context(size)
                    .ok()
            })
            .or_else(|| SoftwareRenderingContext::new_retained(size).ok())?;
        #[cfg(windows)]
        if context.gleam_gl_api().get_type() == gl::GlType::Gles {
            self.canvas_device = Some(context.rendering_device());
        }
        Some(context)
    }

    pub(super) fn surface_count(&self) -> usize {
        self.canvases
            .iter()
            .filter_map(Weak::upgrade)
            .map(|c| Rc::as_ptr(&c.surface))
            .collect::<std::collections::BTreeSet<_>>()
            .len()
    }

    pub(super) fn acquire_canvas(
        &mut self,
        compact: bool,
        paired: bool,
        quad: bool,
        raster_canvas: bool,
    ) -> Option<Rc<Canvas>> {
        self.canvases.retain(|group| group.strong_count() > 0);
        // 每张软件页面独立保留像素，避免热页引起整列的重绘。脚本仍分两组。
        let isolated = cfg!(target_os = "macos") && paired && !compact && raster_canvas;
        if let Some(group) = self
            .canvases
            .iter()
            .filter_map(Weak::upgrade)
            .find(|group| {
                !isolated
                    && !group.isolated
                    && group.lane.is_some() == paired
                    && group.quad == quad
                    && group.compact == compact
                    && Rc::strong_count(group) <= group.admission_limit()
            })
        {
            group.invalidate();
            return Some(group);
        }
        // 四组共享时，任意一组都可能先退出。按活跃成员找空号，避免回收后重号。
        let peer = self.canvases.iter().filter_map(Weak::upgrade).find(|c| {
            paired
                && !isolated
                && !c.isolated
                && c.compact == compact
                && c.quad == quad
                && c.lane.is_some()
                && Rc::strong_count(&c.surface) < if quad { 4 } else { 2 }
        });
        let (surface, lane) = if let Some(peer) = peer {
            let used = self
                .canvases
                .iter()
                .filter_map(Weak::upgrade)
                .filter(|c| Rc::ptr_eq(&peer.surface, &c.surface))
                .filter_map(|c| c.lane)
                .fold(0u32, |mask, id| mask | (1 << id));
            peer.invalidate();
            (peer.surface.clone(), Some(used.trailing_ones()))
        } else {
            let context = if isolated
                && let Some(peer) = self
                    .canvases
                    .iter()
                    .filter_map(Weak::upgrade)
                    .find(|c| c.isolated)
            {
                peer.context.clone()
            } else {
                let context = self.create_canvas_context()?;
                if !supports_retained_extent(&context, layout::EDGE) {
                    return None;
                }
                Rc::new(context)
            };
            #[cfg(target_os = "macos")]
            let raster = isolated.then(|| Rc::new(raster::Raster::new(context.clone())));
            #[cfg(target_os = "macos")]
            let target: Rc<dyn RenderingContext> = match &raster {
                Some(gl) => gl.clone(),
                None => context.clone(),
            };
            #[cfg(not(target_os = "macos"))]
            let target: Rc<dyn RenderingContext> = context.clone();
            (
                Rc::new(Surface {
                    context,
                    target,
                    #[cfg(target_os = "macos")]
                    raster,
                    layout_dirty: Cell::new(true),
                    committed: RefCell::default(),
                    waiting: Cell::new(false),
                    paint_ns: Cell::new(0),
                    refresh_hz: Cell::new(0.0),
                    reclaim: Cell::new(false),
                    occupied_peak: Cell::new(0),
                    pixel_peak: Cell::new(0),
                    document_counts: Default::default(),
                    scheduled: Cell::new(false),
                    verified_rows: Cell::new(0),
                    probe: (std::env::var("DRIFOX_CANVAS_GPU_STATS").as_deref() == Ok("1"))
                        .then(ResourceProbe::default),
                }),
                paired.then_some(if isolated {
                    (self.canvases.len() % 2) as u32
                } else {
                    0
                }),
            )
        };
        let group = Rc::new(Canvas {
            surface,
            lane,
            quad,
            compact,
            isolated,
            recycling: Cell::new(false),
        });
        self.canvases.push(Rc::downgrade(&group));
        Some(group)
    }

    pub(super) fn paint_canvases(
        &mut self,
        views: &mut BTreeMap<u32, HostView>,
    ) -> Result<(), Box<dyn Error>> {
        self.canvases.retain(|group| group.strong_count() > 0);
        if self.canvases.is_empty() && self.canvas_scratch.bytes() == 0 {
            return Ok(());
        }
        let mut limit = 0;
        // 收集本轮真正有任务的表面。静态历史仍可驻留在第二个表面。
        let mut work: Option<Rc<Canvas>> = None;
        let mut multiple = false;
        let mut reclaim = false;
        for v in views.values() {
            if !v.frames_paused && (v.canvas.is_some() || v.context.retains_back_buffer()) {
                limit = limit.max(v.viewport.width as usize * v.viewport.height as usize * 4);
            }
            let Some(canvas) = &v.canvas else {
                continue;
            };
            // 同一表面只回收一次。必须等最后一次布局与合成提交都结束，重排可取消。
            if canvas.reclaim.get() {
                if canvas.layout_dirty.get() {
                    canvas.reclaim.set(false);
                } else if !v.view.has_pending_frames() && !v.view.shared_geometry_pending() {
                    canvas.reclaim.set(false);
                    canvas.occupied_peak.set(
                        canvas
                            .committed
                            .borrow()
                            .iter()
                            .filter(|(_, size)| size.is_some())
                            .count(),
                    );
                    canvas
                        .pixel_peak
                        .set(occupied_pixels(&canvas.committed.borrow()));
                    reclaim = true;
                }
            }
            if canvas.layout_dirty.get()
                || (!v.frames_paused
                    && (v.page.dirty.get() || (!v.awaiting_frame && v.pending_damage.is_some())))
            {
                canvas.scheduled.set(true);
                if let Some(first) = &work {
                    multiple |= !Rc::ptr_eq(&first.surface, &canvas.surface);
                } else {
                    work = Some(canvas.clone());
                }
            }
        }
        // 先归还暂存区，再向分配器申请释放。避免恰好错过最大的一块空闲内存。
        self.canvas_scratch.trim(limit);
        if reclaim {
            self.idle_release.request(true);
        }
        let Some(first) = work else {
            return Ok(());
        };
        if !multiple {
            let layout = first.layout_dirty.get();
            first.scheduled.set(false);
            // 重排必须保留该表面所有停放页。日常绘制只取未停放页，不能漏掉同表面其它组。
            let mut members = views.values_mut().filter(|v| {
                (layout || !v.frames_paused)
                    && v.canvas
                        .as_ref()
                        .is_some_and(|group| Rc::ptr_eq(&first.surface, &group.surface))
            });
            let Some(one) = members.next() else {
                return Ok(());
            };
            let Some(two) = members.next() else {
                return first.paint(&mut [one], &mut self.canvas_scratch);
            };
            let mut active = Vec::with_capacity(first.capacity());
            active.extend([one, two]);
            active.extend(members);
            return first.paint(&mut active, &mut self.canvas_scratch);
        }
        let mut groups = BTreeMap::new();
        for v in views.values_mut() {
            if let Some(canvas) = &v.canvas
                && canvas.scheduled.get()
                && (canvas.layout_dirty.get() || !v.frames_paused)
            {
                let (_, members) = groups
                    .entry(Rc::as_ptr(&canvas.surface))
                    .or_insert_with(|| (canvas.clone(), Vec::with_capacity(canvas.capacity())));
                members.push(v);
            }
        }
        for (group, mut members) in groups.into_values() {
            group.scheduled.set(false);
            group.paint(&mut members, &mut self.canvas_scratch)?;
        }
        Ok(())
    }
}

impl Canvas {
    pub(super) fn can_release_frame(&self) -> bool {
        !self.layout_dirty.get()
            && !self.waiting.get()
            && !self.reclaim.get()
            && !self.scheduled.get()
    }

    // 本地卡片在同一表面共享脚本线程。给后续文档轮换分组，让旧组最后一个
    // 文档关闭时能销毁整个 JS 堆。每个通道最多两组，不迁移仍可见的文档。
    pub(super) fn next_script_group(&self) -> u32 {
        let lane = self.lane.unwrap_or(0) % 2;
        let count = &self.document_counts[lane as usize];
        let index = count.get();
        count.set(index.wrapping_add(1));
        script_group(lane, index)
    }

    pub(super) fn capacity(&self) -> usize {
        if self.isolated {
            1
        } else if self.compact {
            layout::COMPACT_PAGES
        } else {
            LEGACY_PAGES
        }
    }

    // 虚拟列表开始淘汰成员后，减少同组重排影响的页面数。存量成员自然
    // 退出，不迁移 WebView，不重建脚本上下文。整组释放后新画布可重新装满。
    pub(super) fn member_closed(&self) {
        self.recycling.set(true);
        self.invalidate();
    }

    pub(super) fn admission_limit(&self) -> usize {
        if self.recycling.get() && !self.isolated {
            LEGACY_PAGES
        } else {
            self.capacity()
        }
    }

    pub(super) fn accepts(&self, size: PhysicalSize<u32>) -> bool {
        layout::fits(size, self.compact || self.lane.is_some())
            && (!self.compact || self.lane.is_none() || layout::dense_fits(size))
            && (!self.quad || layout::quad_fits(size))
    }

    pub(super) fn wait_for_band(&self) {
        self.waiting.set(true);
    }

    pub(super) fn invalidate(&self) {
        self.layout_dirty.set(true);
    }

    fn arrange(&self, members: &mut [&mut HostView]) -> Result<(), servo::SharedViewportError> {
        // 对照实际 WebView 身份，复用同一槽位的新文档也会重新提交。
        // 未变更的停放页不参与尺寸比较，映射换代仍须补发首帧。
        let signature = |v: &&mut HostView| (v.view.id(), (!v.frames_paused).then_some(v.viewport));
        if self
            .committed
            .borrow()
            .iter()
            .copied()
            .eq(members.iter().map(signature))
        {
            for v in members
                .iter_mut()
                .filter(|v| !v.frames_paused && v.need_snapshot)
            {
                v.pending_damage = Some(v.view.viewport_rect());
                v.page.dirty.set(true);
            }
            self.layout_dirty.set(false);
            return Ok(());
        }
        let visible = members.iter().filter(|v| !v.frames_paused);
        let sizes: Vec<_> = visible.clone().map(|v| v.viewport).collect();
        let (size, regions) =
            layout::arrange(&sizes).ok_or(servo::SharedViewportError::SurfaceTooLarge)?;
        let layout: Vec<_> = visible.map(|v| &v.view).zip(regions).collect();
        members[0].view.sync_shared_viewports(size, &layout)?;
        members[0].view.set_shared_frame_pacing(!layout.is_empty());
        let mut committed = self.committed.borrow_mut();
        let active = layout.len();
        let peak = self.occupied_peak.get().max(active);
        self.occupied_peak.set(peak);
        // 已交接的页面不再持有原映射。即便最后一屏常驻，也可让分配器归还空闲页。
        // 高窄混排会在页数不变时卸下大块像素。按实际视口面积建立高水位。
        let contracted = if self.compact && *super::SESSION_ROWS {
            let pixels = sizes
                .iter()
                .map(|p| u64::from(p.width) * u64::from(p.height))
                .sum::<u64>();
            let high = self.pixel_peak.get().max(pixels);
            self.pixel_peak.set(high);
            high >= 1024 * 1024 && pixels <= high / 2
        } else {
            false
        };
        self.reclaim.set(
            contracted
                || (self.compact
                    && active == 0
                    && committed.iter().any(|(_, size)| size.is_some()))
                || (self.lane.is_some() && peak >= 8 && active <= peak / 3),
        );
        committed.clear();
        committed.extend(members.iter().map(signature));
        for v in members {
            v.pending_damage = (!v.frames_paused).then(|| v.view.viewport_rect());
            v.page.dirty.set(!v.frames_paused);
        }
        self.layout_dirty.set(false);
        self.waiting.set(true);
        Ok(())
    }

    fn paint(
        &self,
        members: &mut [&mut HostView],
        scratch: &mut Readback,
    ) -> Result<(), Box<dyn Error>> {
        if self.layout_dirty.get() {
            if let Err(error) = self.arrange(members) {
                // 不可按未生效的新区域读旧画布。关闭中的旧文档移除后再尝试。
                if error != servo::SharedViewportError::MissingView {
                    for v in members {
                        message(
                            v.page.id,
                            json!({"event":"error","text":format!("共享画布布局失败 {error:?}")}),
                        );
                    }
                }
                return Ok(());
            }
        }
        let Some(first) = members.iter().find(|v| !v.frames_paused) else {
            return Ok(());
        };
        // 多窗口共用一个画布时服从最快的可见屏幕，后台页面不拉高刷新率。
        let hz = members
            .iter()
            .filter(|v| !v.frames_paused)
            .map(|v| v.canvas_hz)
            .fold(0.0, f64::max);
        if self.refresh_hz.replace(hz) != hz {
            first.view.set_refresh_rate(hz);
        }
        if self.waiting.get() && first.view.shared_geometry_pending() {
            return Ok(());
        }
        self.waiting.set(false);
        if members
            .iter()
            .any(|v| !v.frames_paused && v.page.dirty.get())
        {
            for v in members.iter() {
                v.page.dirty.set(false);
            }
            let started = first.frame_metrics.enabled.then(std::time::Instant::now);
            let damage = first.view.paint_with_damage();
            if let Some(probe) = &self.probe {
                let size = self.target.size();
                let mut bytes = [0; 6];
                bytes[..5].copy_from_slice(&first.view.renderer_bytes());
                bytes[5] = u64::from(size.width) * u64::from(size.height) * 4;
                probe.record(bytes);
            }
            self.paint_ns
                .set(started.map_or(0, |t| t.elapsed().as_nanos() as u64));
            if let Some(damage) = damage {
                for v in members.iter_mut().filter(|v| !v.frames_paused) {
                    if let Some(rect) = v.view.viewport_rect().intersection(&damage) {
                        v.pending_damage =
                            Some(v.pending_damage.map_or(rect, |prev| prev.union(&rect)));
                    }
                }
            }
        }
        // 同一物理画布连续读回，不为每页切换一次 GL 上下文。
        if !members
            .iter()
            .any(|v| !v.frames_paused && !v.awaiting_frame && v.pending_damage.is_some())
        {
            return Ok(());
        }
        self.target
            .make_current()
            .map_err(|e| format!("无法切换共享画布 {e:?}"))?;
        self.target.prepare_for_rendering();
        #[cfg(target_os = "macos")]
        {
            // 一个物理表面只同步一次。无映射页保留原管道交付方式。
            let eligible = |v: &HostView| {
                !v.frames_paused
                    && !v.awaiting_frame
                    && v.pending_damage.is_some()
                    && v.frame_buffer.as_ref().is_some_and(|buf| {
                        let region = v.view.viewport_rect();
                        buf.capacity() >= region.width() as usize * region.height() as usize * 4
                    })
            };
            // 单页脏带直接交给 GL。跨页时共享一次同步，避免逐页阻塞。
            let verify = std::env::var_os("DRIFOX_CANVAS_VERIFY_READ").is_some();
            if (verify
                || members.iter().any(|v| v.native_rows && eligible(v))
                || members.iter().filter(|v| eligible(v)).nth(1).is_some())
                && std::env::var_os("DRIFOX_CANVAS_GL_READ").is_none()
            {
                if verify {
                    let ctx = &self.target;
                    for v in members.iter().filter(|v| eligible(v)) {
                        let rect = v.view.viewport_rect();
                        let mut reference =
                            vec![0; rect.width() as usize * rect.height() as usize * 4];
                        ctx.gleam_gl_api().read_pixels_into_buffer(
                            rect.min.x,
                            ctx.size().height as i32 - rect.max.y,
                            rect.width(),
                            rect.height(),
                            if v.native_rows {
                                gleam::gl::BGRA
                            } else {
                                gleam::gl::RGBA
                            },
                            gleam::gl::UNSIGNED_BYTE,
                            &mut reference,
                        );
                        let mut direct = vec![0; reference.len()];
                        assert_eq!(
                            self.visit_pixels(|source| {
                                if !v.native_rows {
                                    return source.read(rect, &mut direct);
                                }
                                let Some(rows) = source.rows(rect) else {
                                    return false;
                                };
                                for (dst, row) in
                                    direct.chunks_exact_mut(rect.width() as usize * 4).zip(rows)
                                {
                                    dst.copy_from_slice(row);
                                }
                                true
                            }),
                            Some(true)
                        );
                        assert!(direct == reference, "直读像素与 GL 不同");
                        if v.native_rows {
                            self.verified_rows.set(self.verified_rows.get() + 1);
                        }
                        eprintln!("画布逐字节一致 {}", reference.len());
                        ctx.prepare_for_rendering();
                    }
                }
                let completed = self.visit_pixels(|source| -> Result<(), Box<dyn Error>> {
                    for v in members.iter_mut().filter(|v| eligible(v)) {
                        if let Some(rect) = v.pending_damage.take() {
                            scratch.publish(
                                &*self.target,
                                &self.paint_ns,
                                v,
                                rect,
                                Some(source),
                            )?;
                        }
                    }
                    Ok(())
                });
                if let Some(result) = completed {
                    result?;
                }
                self.target.prepare_for_rendering();
            }
        }
        // 某一页尚未回执，不阻塞同组其他页面。积累该页脏区，从最新画面补读。
        for v in members
            .iter_mut()
            .filter(|v| !v.frames_paused && !v.awaiting_frame)
        {
            if let Some(rect) = v.pending_damage.take() {
                scratch.publish(
                    &*self.target,
                    &self.paint_ns,
                    v,
                    rect,
                    #[cfg(target_os = "macos")]
                    None,
                )?;
            }
        }
        Ok(())
    }

    #[cfg(target_os = "macos")]
    fn visit_pixels<T>(&self, consume: impl FnOnce(&surface::Pixels) -> T) -> Option<T> {
        if let Some(target) = &self.raster {
            return surface::visit_raster(target, consume);
        }
        surface::visit(&self.context, consume)
    }
}

impl Readback {
    // 独立持久表面和多页画布使用相同的读回、行翻转与回执规则。
    pub(super) fn publish(
        &mut self,
        ctx: &dyn RenderingContext,
        paint_ns: &Cell<u64>,
        v: &mut HostView,
        rect: DeviceIntRect,
        #[cfg(target_os = "macos")] source: Option<&surface::Pixels>,
    ) -> Result<(), Box<dyn Error>> {
        let region = v.view.viewport_rect();
        let Some(mut patch) = region.intersection(&rect) else {
            return Ok(());
        };
        let w = region.width() as usize;
        let h = region.height() as usize;
        let mapped = v
            .frame_buffer
            .as_ref()
            .is_some_and(|buf| buf.capacity() >= w * h * 4);
        if !mapped || v.need_snapshot {
            patch = region;
        }
        let enabled = v.frame_metrics.enabled;
        let mut readback_ns = 0;
        let mut dirty_compare_ns = 0;
        let mut damage: Option<(usize, usize, usize, usize)> = None;
        let total = patch.width() as usize * patch.height() as usize;
        let target = v.frame_buffer.as_mut().filter(|_| mapped);
        let mut target = target.map(|buf| buf.canvas_pixels(w * h * 4));
        let native = v.native_rows && mapped;
        // 整页只遍历一次，裁剪后直接在两种行距之间比较和复制。读锁在发送回执前有效。
        #[cfg(not(target_os = "macos"))]
        let direct = false;
        #[cfg(target_os = "macos")]
        let direct = if native
            && let Some(source) = source
            && let Some(dest) = target.as_deref_mut()
        {
            let Some(rows) = source.rows(patch) else {
                v.need_snapshot = true;
                v.pending_damage = Some(region);
                return Ok(());
            };
            let compare = enabled.then(std::time::Instant::now);
            damage = write_rows(
                dest,
                w,
                patch.translate(-region.min.to_vector()),
                rows,
                v.need_snapshot,
            );
            dirty_compare_ns = compare.map_or(0, |t| t.elapsed().as_nanos() as u64);
            true
        } else {
            false
        };
        if !direct {
            for strip in strips(patch, mapped) {
                let pixels = self.patch(strip.width() as usize * strip.height() as usize * 4);
                let read = enabled.then(std::time::Instant::now);
                #[cfg(not(target_os = "macos"))]
                let copied = false;
                #[cfg(target_os = "macos")]
                let copied = if let Some(source) = source {
                    if !source.read(strip, pixels) {
                        // 本次仍在持有表面，退出借用后从头走兼容读回。
                        v.need_snapshot = true;
                        v.pending_damage = Some(region);
                        return Ok(());
                    }
                    true
                } else {
                    false
                };
                if !copied {
                    let gl = ctx.gleam_gl_api();
                    gl.read_pixels_into_buffer(
                        strip.min.x,
                        ctx.size().height as i32 - strip.max.y,
                        strip.width(),
                        strip.height(),
                        if native {
                            gleam::gl::BGRA
                        } else {
                            gleam::gl::RGBA
                        },
                        gleam::gl::UNSIGNED_BYTE,
                        pixels,
                    );
                    if gl.get_error() != gleam::gl::NO_ERROR {
                        // 前几带可能已经写入共享映射。禁止发布半帧，下次强制整页重新交接。
                        v.need_snapshot = true;
                        v.pending_damage = Some(region);
                        v.page.dirty.set(true);
                        return Ok(());
                    }
                }
                readback_ns += read.map_or(0, |t| t.elapsed().as_nanos() as u64);
                let Some(dest) = target.as_deref_mut() else {
                    packet_rows(v.page.id, w as u32, h as u32, pixels)?;
                    // 切换映射时临时走整帧管道，不能让大图常驻共享读回区。
                    self.trim(w * h * 4);
                    v.awaiting_frame = true;
                    v.need_snapshot = false;
                    return Ok(());
                };
                let compare = enabled.then(std::time::Instant::now);
                if let Some((t, b, l, r)) = write_patch(
                    dest,
                    w,
                    strip.translate(-region.min.to_vector()),
                    pixels,
                    v.need_snapshot,
                ) {
                    damage = Some(match damage {
                        None => (t, b, l, r),
                        Some((top, bottom, left, right)) => {
                            (top.min(t), bottom.max(b), left.min(l), right.max(r))
                        }
                    });
                }
                dirty_compare_ns += compare.map_or(0, |t| t.elapsed().as_nanos() as u64);
            }
        }
        if let Some(buf) = v.frame_buffer.as_ref() {
            if let Some((top, bottom, left, right)) = damage {
                // 计时模式保留旧时间戳，未协商的旧客户端继续读 JSON。
                if v.frame_notice && !enabled {
                    let notice = crate::frame_notice::Notice {
                        width: w,
                        height: h,
                        generation: buf.generation(),
                        damage: (top, bottom, left, right),
                        band: v.band_token,
                        pixels: total,
                        native,
                    };
                    super::send_notice(&notice.packet(v.page.id))?;
                    v.awaiting_frame = true;
                    v.need_snapshot = false;
                    return Ok(());
                }
                let mut event = json!({"event":"frame","width":w,"height":h,"generation":buf.generation(),
                    "first_row":top,"end_row":bottom,"first_col":left,"end_col":right,
                    "canvas":v.canvas.is_some(),"native_rows":native,"band_token":v.band_token,"read_pixels":total});
                if enabled {
                    event["sent_at_unix_ns"] = json!(super::unix_time_ns());
                }
                let send = enabled.then(std::time::Instant::now);
                message(v.page.id, event);
                if let Some(send) = send {
                    let sample = super::FrameSample {
                        // 整组合成时间只记在首个发布的页面，避免重复计时。
                        servo_paint_ns: paint_ns.replace(0),
                        readback_ns,
                        dirty_compare_ns,
                        ipc_send_ns: send.elapsed().as_nanos() as u64,
                        dirty_rows: (bottom - top) as u64,
                        dirty_pixels: ((bottom - top) * (right - left)) as u64,
                        ..Default::default()
                    };
                    if let Some(summary) = v.frame_metrics.record(v.page.id, sample) {
                        message(v.page.id, summary);
                    }
                }
                v.awaiting_frame = true;
            } else {
                v.frame_metrics.record_unchanged();
            }
        }
        v.need_snapshot = false;
        Ok(())
    }
}

// 有共享映射时，按完整扫描线分带翻转写入，同一帧只确认一次。
// 没有映射时管道协议需要完整连续帧。
fn strips(rect: DeviceIntRect, mapped: bool) -> impl Iterator<Item = DeviceIntRect> {
    let rows = if mapped {
        (STRIP_BYTES as i32 / (4 * rect.width())).max(1)
    } else {
        rect.height()
    };
    (rect.min.y..rect.max.y)
        .step_by(rows as usize)
        .map(move |y| {
            let mut strip = rect;
            strip.min.y = y;
            strip.max.y = (y + rows).min(rect.max.y);
            strip
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use servo::{DeviceIntPoint, DeviceIntSize};

    #[test]
    fn native_rows_ignore_padding_and_preserve_unmodified_columns() {
        let rect = DeviceIntRect::from_origin_and_size(
            DeviceIntPoint::new(1, 1),
            DeviceIntSize::new(2, 2),
        );
        let mut dest = [0; 4 * 4 * 4];
        let mut src = [0; 24];
        src[8..12].fill(200);
        src[16..20].copy_from_slice(&[7, 11, 23, 80]);
        let rows = || src.chunks_exact(12).map(|row| &row[..8]);
        assert_eq!(
            write_rows(&mut dest, 4, rect, rows(), false),
            Some((1, 2, 2, 3))
        );
        assert_eq!(&dest[24..28], &[7, 11, 23, 80]);
        assert_eq!(dest.iter().filter(|&&b| b != 0).count(), 4);
        assert_eq!(write_rows(&mut dest, 4, rect, rows(), false), None);
        assert_eq!(
            write_rows(&mut dest, 4, rect, rows(), true),
            Some((1, 3, 1, 3))
        );
    }

    #[test]
    fn mapped_strips_keep_offsets_and_bound_memory() {
        let rect = DeviceIntRect::from_origin_and_size(
            DeviceIntPoint::new(13, 57),
            DeviceIntSize::new(2561, 1441),
        );
        assert_eq!(strips(rect, false).collect::<Vec<_>>(), vec![rect]);
        let mut y = rect.min.y;
        for band in strips(rect, true) {
            assert_eq!(band.min.y, y);
            assert_eq!(band.min.x, rect.min.x);
            assert_eq!(band.width(), rect.width());
            assert!(band.height() * band.width() * 4 <= 2 * 1024 * 1024);
            y = band.max.y;
        }
        assert_eq!(y, rect.max.y);
    }

    #[test]
    fn scratch_reuses_prefix_and_releases_when_parked() {
        let mut scratch = Readback::default();
        const MIB: usize = 1024 * 1024;
        scratch.patch(2 * MIB)[MIB] = 77;
        assert_eq!(scratch.patch(4).len(), 4);
        assert_eq!(scratch.patch(2 * MIB)[MIB], 77);
        scratch.trim(MIB);
        assert_eq!(scratch.bytes(), 0);
        scratch.patch(STRIP_BYTES + 4);
        scratch.trim(3 * MIB);
        assert_eq!(scratch.bytes(), 0);
        scratch.patch(256);
        scratch.trim(0);
        assert_eq!(scratch.bytes(), 0);
    }

    #[test]
    fn dirty_columns_match_full_copy_for_odd_widths_and_offsets() {
        for columns in [1, 7, 8, 9, 17, 127, 256, 801] {
            let width = columns + 7;
            let rect = DeviceIntRect::from_origin_and_size(
                DeviceIntPoint::new(3, 1),
                DeviceIntSize::new(columns as i32, 5),
            );
            for x in 0..columns {
                let mut target = vec![19; width * 7 * 4];
                let mut expected = target.clone();
                let mut src = vec![19; columns * 5 * 4];
                let other = columns - 1 - x;
                for (row, col, channel) in [(0, x, 3), (2, other, 0), (3, x, 1)] {
                    src[(row * columns + col) * 4 + channel] = 117;
                    expected[((5 - row) * width + 3 + col) * 4 + channel] = 117;
                }
                assert_eq!(
                    write_patch(&mut target, width, rect, &src, false),
                    Some((2, 6, 3 + x.min(other), 4 + x.max(other)))
                );
                assert_eq!(target, expected);
                assert_eq!(write_patch(&mut target, width, rect, &src, false), None);
            }
        }
    }

    #[test]
    fn patch_flips_and_preserves_surrounding_pixels() {
        let rect = DeviceIntRect::from_origin_and_size(
            DeviceIntPoint::new(1, 1),
            DeviceIntSize::new(2, 2),
        );
        let mut target = [17; 4 * 4 * 4];
        let source = [[20; 8], [30; 8]].concat();
        assert_eq!(
            write_patch(&mut target, 4, rect, &source, false),
            Some((1, 3, 1, 3))
        );
        assert_eq!(&target[20..28], &[30; 8]);
        assert_eq!(&target[36..44], &[20; 8]);
        assert!(
            target[..20]
                .iter()
                .chain(&target[28..36])
                .chain(&target[44..])
                .all(|x| *x == 17)
        );
        assert_eq!(write_patch(&mut target, 4, rect, &source, false), None);
        assert_eq!(
            write_patch(&mut target, 4, rect, &source, true),
            Some((1, 3, 1, 3))
        );
    }
}
