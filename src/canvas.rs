//! 聊天卡片在同一个持久画布分区合成。Qt 仍各自持有映射和回执，
//! 不向单个卡片发送整张画布。坐标始终使用左上角原点，仅读回时翻转。
use super::{HostGraphics, HostView, message, packet_rows};
use dpi::PhysicalSize;
use serde_json::json;
use servo::{
    DeviceIntPoint, DeviceIntRect, DeviceIntSize, RenderingContext, SoftwareRenderingContext,
    WebView,
};
use std::cell::Cell;
use std::collections::BTreeMap;
use std::error::Error;
use std::rc::Rc;

// 与 Qt 长卡的 4000 物理像素绘制带配对，避免竖排超过 CGL 的纹理上限。
const GROUP_SIZE: usize = 4;
pub(super) struct Canvas {
    pub context: Rc<SoftwareRenderingContext>,
    layout_dirty: Cell<bool>,
    waiting: Cell<bool>,
    paint_ns: Cell<u64>,
}

impl HostGraphics {
    pub(super) fn acquire_canvas(&mut self) -> Option<Rc<Canvas>> {
        self.canvases.retain(|group| group.strong_count() > 0);
        if let Some(group) = self
            .canvases
            .iter()
            .find(|group| group.strong_count() < GROUP_SIZE)
            .and_then(|g| g.upgrade())
        {
            group.invalidate();
            return Some(group);
        }
        let context = SoftwareRenderingContext::new_retained(PhysicalSize::new(1, 1)).ok()?;
        let group = Rc::new(Canvas {
            context: Rc::new(context),
            layout_dirty: Cell::new(true),
            waiting: Cell::new(false),
            paint_ns: Cell::new(0),
        });
        self.canvases.push(Rc::downgrade(&group));
        Some(group)
    }

    pub(super) fn paint_canvases(
        &mut self,
        views: &mut BTreeMap<u32, HostView>,
    ) -> Result<(), Box<dyn Error>> {
        self.canvases.retain(|group| group.strong_count() > 0);
        if self.canvases.is_empty() {
            return Ok(());
        }
        // 每轮只遍历一次页面，避免逐组扫描整个会话。
        let mut groups = BTreeMap::new();
        for v in views.values_mut() {
            if let Some(canvas) = &v.canvas {
                let (_, members) = groups
                    .entry(Rc::as_ptr(canvas))
                    .or_insert_with(|| (canvas.clone(), Vec::with_capacity(GROUP_SIZE)));
                members.push(v);
            }
        }
        for (group, mut members) in groups.into_values() {
            group.paint(&mut members)?;
        }
        Ok(())
    }
}

impl Canvas {
    pub(super) fn invalidate(&self) {
        self.layout_dirty.set(true);
    }

    fn arrange(&self, members: &mut [&mut HostView]) -> Result<(), servo::SharedViewportError> {
        let mut width = 0;
        let mut height = 0;
        let mut layout = Vec::new();
        for v in members.iter().filter(|v| !v.frames_paused) {
            let size = v.viewport;
            let rect = DeviceIntRect::from_origin_and_size(
                DeviceIntPoint::new(0, height as i32),
                DeviceIntSize::new(size.width as i32, size.height as i32),
            );
            layout.push((&v.view, rect));
            width = width.max(size.width);
            height += size.height;
        }
        if layout.is_empty() {
            members[0].view.park_shared_viewports()?;
        } else {
            WebView::set_shared_viewports(PhysicalSize::new(width, height), &layout)?;
        }
        for v in members {
            v.pending_damage = (!v.frames_paused).then(|| v.view.viewport_rect());
            v.page.dirty.set(!v.frames_paused);
        }
        self.layout_dirty.set(false);
        self.waiting.set(true);
        Ok(())
    }

    fn paint(&self, members: &mut [&mut HostView]) -> Result<(), Box<dyn Error>> {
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
        if self.waiting.get() && first.view.has_pending_frames() {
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
        // 某一页尚未回执，不阻塞同组其他页面。积累该页脏区，从最新画面补读。
        for v in members
            .iter_mut()
            .filter(|v| !v.frames_paused && !v.awaiting_frame)
        {
            if let Some(rect) = v.pending_damage.take() {
                self.read(v, rect)?;
            }
        }
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    fn read(&self, _: &mut HostView, _: DeviceIntRect) -> Result<(), Box<dyn Error>> {
        unreachable!("当前平台不启用共享画布")
    }

    #[cfg(target_os = "macos")]
    fn read(&self, v: &mut HostView, rect: DeviceIntRect) -> Result<(), Box<dyn Error>> {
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
        let started = enabled.then(std::time::Instant::now);
        let ctx = &self.context;
        ctx.make_current()
            .map_err(|e| format!("无法切换共享画布 {e:?}"))?;
        ctx.prepare_for_rendering();
        let gl = ctx.gleam_gl_api();
        v.readback
            .resize(patch.width() as usize * patch.height() as usize * 4, 0);
        gl.read_pixels_into_buffer(
            patch.min.x,
            ctx.size().height as i32 - patch.max.y,
            patch.width(),
            patch.height(),
            gleam::gl::RGBA,
            gleam::gl::UNSIGNED_BYTE,
            &mut v.readback,
        );
        if gl.get_error() != gleam::gl::NO_ERROR {
            v.pending_damage = Some(region);
            v.page.dirty.set(true);
            return Ok(());
        }
        let readback_ns = started.map_or(0, |t| t.elapsed().as_nanos() as u64);
        if let Some(buf) = v.frame_buffer.as_mut().filter(|_| mapped) {
            let compare = enabled.then(std::time::Instant::now);
            let local = patch.translate(-region.min.to_vector());
            if let Some((top, bottom, left, right)) = write_patch(
                buf.canvas_pixels(w * h * 4),
                w,
                local,
                &v.readback,
                v.need_snapshot,
            ) {
                let dirty_compare_ns = compare.map_or(0, |t| t.elapsed().as_nanos() as u64);
                let mut event = json!({"event":"frame","width":w,"height":h,"generation":buf.generation(),
                    "first_row":top,"end_row":bottom,"first_col":left,"end_col":right,
                    "canvas":true,"read_pixels":v.readback.len()/4});
                if enabled {
                    event["sent_at_unix_ns"] = json!(super::unix_time_ns());
                }
                let send = enabled.then(std::time::Instant::now);
                message(v.page.id, event);
                if let Some(send) = send {
                    let sample = super::FrameSample {
                        // 整组合成时间只记在首个发布的页面，避免重复计时。
                        servo_paint_ns: self.paint_ns.replace(0),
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
        } else {
            packet_rows(v.page.id, w as u32, h as u32, &v.readback)?;
            v.awaiting_frame = true;
        }
        v.need_snapshot = false;
        Ok(())
    }
}

// 共享映射保留未变化的像素。每行单独比较，只复制变化行，跳过相同帧。
fn write_patch(
    target: &mut [u8],
    width: usize,
    rect: DeviceIntRect,
    source: &[u8],
    force: bool,
) -> Option<(usize, usize, usize, usize)> {
    let (left, right) = (rect.min.x as usize, rect.max.x as usize);
    let mut top = rect.max.y as usize;
    let mut bottom = 0;
    for (row, data) in source.chunks_exact((right - left) * 4).enumerate() {
        let y = rect.max.y as usize - 1 - row;
        let start = (y * width + left) * 4;
        let dest = &mut target[start..start + data.len()];
        if force || dest != data {
            dest.copy_from_slice(data);
            top = top.min(y);
            bottom = bottom.max(y + 1);
        }
    }
    (bottom > top).then_some((top, bottom, left, right))
}

#[cfg(test)]
mod tests {
    use super::*;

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
