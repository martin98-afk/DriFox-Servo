//! 只在持久画布完成合成后借用当前物理表面。跨进程仍只交付各页的独立映射。
use servo::{DeviceIntRect, RenderingContext, SoftwareRenderingContext};
use std::ffi::c_void;

#[repr(C)]
struct Buffer {
    data: *mut c_void,
    height: usize,
    width: usize,
    stride: usize,
}

#[link(name = "Accelerate", kind = "framework")]
unsafe extern "C" {
    fn vImagePermuteChannels_ARGB8888(
        src: &Buffer,
        dst: &Buffer,
        order: *const u8,
        flags: u32,
    ) -> isize;
}

#[link(name = "IOSurface", kind = "framework")]
unsafe extern "C" {
    fn IOSurfaceLock(surface: *const c_void, flags: u32, seed: *mut u32) -> i32;
    fn IOSurfaceUnlock(surface: *const c_void, flags: u32, seed: *mut u32) -> i32;
}

const READ_ONLY: u32 = 1;

pub(super) struct Pixels {
    owner: *const c_void,
    buffer: Buffer,
}

impl Drop for Pixels {
    fn drop(&mut self) {
        // 与唯一一次成功的只读锁配对，回调退出前不归还表面。
        unsafe { IOSurfaceUnlock(self.owner, READ_ONLY, std::ptr::null_mut()) };
    }
}

impl Pixels {
    pub(super) fn read(&self, rect: DeviceIntRect, dest: &mut [u8]) -> bool {
        self.buffer.read(rect, dest)
    }

    pub(super) fn rows(
        &self,
        rect: DeviceIntRect,
    ) -> Option<impl DoubleEndedIterator<Item = &[u8]> + '_> {
        let buffer = &self.buffer;
        if !buffer.contains(rect) {
            return None;
        }
        let offset =
            (buffer.height - rect.max.y as usize) * buffer.stride + rect.min.x as usize * 4;
        let len = rect.width() as usize * 4;
        // visit 已验证分配长度和行距。逐行借用有效字节，不读行尾填充，切片不越过读锁。
        Some((0..rect.height() as usize).map(move |row| unsafe {
            std::slice::from_raw_parts(
                buffer.data.cast::<u8>().add(offset + row * buffer.stride),
                len,
            )
        }))
    }
}

impl Buffer {
    fn contains(&self, rect: DeviceIntRect) -> bool {
        !rect.is_empty()
            && rect.min.x >= 0
            && rect.min.y >= 0
            && rect.max.x as usize <= self.width
            && rect.max.y as usize <= self.height
    }

    fn read(&self, rect: DeviceIntRect, dest: &mut [u8]) -> bool {
        let surface = self;
        if !self.contains(rect) {
            return false;
        }
        let width = rect.width() as usize;
        let height = rect.height() as usize;
        if dest.len() != width * height * 4 {
            return false;
        }
        // CGL 的第零行在底部，与 glReadPixels 的方向一致。跳过行尾对齐区。
        let offset =
            (surface.height - rect.max.y as usize) * surface.stride + rect.min.x as usize * 4;
        let src = Buffer {
            data: surface.data.wrapping_byte_add(offset),
            width,
            height,
            stride: surface.stride,
        };
        let dst = Buffer {
            data: dest.as_mut_ptr().cast(),
            width,
            height,
            stride: width * 4,
        };
        // 上面已检查矩形和连续目标大小。仅交换红蓝，不做色彩或预乘转换。
        unsafe { vImagePermuteChannels_ARGB8888(&src, &dst, [2, 1, 0, 3].as_ptr(), 0) == 0 }
    }
}

pub(super) fn visit<T>(
    ctx: &SoftwareRenderingContext,
    consume: impl FnOnce(&Pixels) -> T,
) -> Option<T> {
    let size = ctx.size();
    let mut result = None;
    ctx.with_current_iosurface(|native| {
        let surface = &*native.0;
        let width = surface.width();
        let height = surface.height();
        let stride = surface.bytes_per_row();
        if width != size.width as usize
            || height != size.height as usize
            || surface.pixel_format() != u32::from_be_bytes(*b"BGRA")
            || surface.bytes_per_element() != 4
            || surface.plane_count() != 0
            || stride < width * 4
            || !stride
                .checked_mul(height)
                .is_some_and(|n| n <= surface.alloc_size())
        {
            return;
        }
        let owner = std::ptr::from_ref(surface).cast();
        // 原生引用在本次回调内存活。Servo 在借出前已等待 GPU 写入完成。
        if unsafe { IOSurfaceLock(owner, READ_ONLY, std::ptr::null_mut()) } != 0 {
            return;
        }
        let pixels = Pixels {
            owner,
            buffer: Buffer {
                data: surface.base_address().as_ptr(),
                height,
                width,
                stride,
            },
        };
        result = Some(consume(&pixels));
    })
    .ok()?;
    result
}

#[test]
fn padded_bgra_region_preserves_alpha_and_canvas_origin() {
    use servo::{DeviceIntPoint, DeviceIntSize};

    let mut src = [0u8; 48];
    src[20..28].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
    src[36..44].copy_from_slice(&[9, 10, 11, 12, 13, 14, 15, 16]);
    let buffer = Buffer {
        data: src.as_mut_ptr().cast(),
        height: 3,
        width: 3,
        stride: 16,
    };
    let rect =
        DeviceIntRect::from_origin_and_size(DeviceIntPoint::new(1, 0), DeviceIntSize::new(2, 2));
    let mut dest = [0; 16];
    assert!(buffer.read(rect, &mut dest));
    assert_eq!(
        dest,
        [3, 2, 1, 4, 7, 6, 5, 8, 11, 10, 9, 12, 15, 14, 13, 16]
    );
    assert!(!buffer.read(rect, &mut dest[..15]));
    assert!(!buffer.read(
        rect.translate(servo::DeviceIntPoint::new(1, 0).to_vector()),
        &mut dest
    ));
}
