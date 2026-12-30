//! 短正文共享画布的 WebRender 软件目标。只替换光栅化和最终读回，
//! 脚本、布局、命中测试和帧代次仍走相同的 Servo 管线。
use dpi::PhysicalSize;
use gleam::gl::{self, Gl};
use servo::{DeviceIntRect, RenderingContext, SoftwareRenderingContext};
use std::cell::Cell;
use std::rc::Rc;
use std::sync::Arc;

pub(super) struct Raster {
    size: Cell<PhysicalSize<u32>>,
    pub(super) gl: Rc<swgl::Context>,
    native: Rc<SoftwareRenderingContext>,
}

impl Raster {
    pub(super) fn new(native: Rc<SoftwareRenderingContext>) -> Self {
        let gl = Rc::new(swgl::Context::create());
        let target = Self {
            gl,
            native,
            size: Cell::new(PhysicalSize::new(0, 0)),
        };
        target.resize(PhysicalSize::new(1, 1));
        target
    }
}
impl Drop for Raster {
    fn drop(&mut self) {
        self.gl.destroy();
    }
}

impl RenderingContext for Raster {
    fn use_compact_texture_cache(&self) -> bool {
        true
    }
    fn retains_back_buffer(&self) -> bool {
        true
    }
    fn size(&self) -> PhysicalSize<u32> {
        self.size.get()
    }
    fn make_current(&self) -> Result<(), surfman::Error> {
        self.gl.make_current();
        Ok(())
    }
    fn resize(&self, size: PhysicalSize<u32>) {
        if size == self.size.get()
            || size.width == 0
            || size.height == 0
            || size.width.max(size.height) > super::layout::EDGE
        {
            return;
        }
        self.gl.make_current();
        self.gl.init_default_framebuffer(
            0,
            0,
            size.width as i32,
            size.height as i32,
            0,
            std::ptr::null_mut(),
        );
        self.size.set(size);
    }
    fn prepare_for_rendering(&self) {
        self.gl.make_current();
        self.gl.bind_framebuffer(gl::FRAMEBUFFER, 0);
    }
    fn present(&self) {}
    fn gleam_gl_api(&self) -> Rc<dyn Gl> {
        self.gl.clone()
    }
    fn glow_gl_api(&self) -> Arc<glow::Context> {
        self.native.glow_gl_api()
    }
    fn read_to_image(&self, r: DeviceIntRect) -> Option<image::RgbaImage> {
        if r.is_empty()
            || r.min.x < 0
            || r.min.y < 0
            || r.max.x as u32 > self.size().width
            || r.max.y as u32 > self.size().height
        {
            return None;
        }
        self.prepare_for_rendering();
        let data = self.gl.read_pixels(
            r.min.x,
            r.min.y,
            r.width(),
            r.height(),
            gl::RGBA,
            gl::UNSIGNED_BYTE,
        );
        let mut image = image::RgbaImage::from_raw(r.width() as u32, r.height() as u32, data)?;
        image::imageops::flip_vertical_in_place(&mut image);
        Some(image)
    }
}
