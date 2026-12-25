//! Qt 创建独占临时文件，渲染器仅映射已分配的容量。
use std::fs::OpenOptions;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

pub struct FrameBuffer {
    pixels: memmap2::MmapMut,
    generation: u64,
    published: bool,
}

impl FrameBuffer {
    pub fn open(name: &str, capacity: usize, generation: u64) -> Option<Self> {
        let path = Path::new(name);
        if !path.file_name()?.to_str()?.starts_with("DriFox-Servo-")
            || !(1..=128 * 1024 * 1024).contains(&capacity)
        {
            return None;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .ok()?;
        let metadata = file.metadata().ok()?;
        if !metadata.is_file() || metadata.len() != capacity as u64 {
            return None;
        }
        // Qt 在尺寸变化时创建新文件，旧文件只解除链接，已存在的映射不会缩短。
        let pixels = unsafe { memmap2::MmapMut::map_mut(&file) }.ok()?;
        Some(Self {
            pixels,
            generation,
            published: false,
        })
    }

    pub fn publish(&mut self, view: u32, width: u32, height: u32, pixels: &[u8]) -> bool {
        let Some(target) = self.pixels.get_mut(..pixels.len()) else {
            return false;
        };
        super::publish_rows(view, width, height, self.generation, target, pixels);
        true
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn capacity(&self) -> usize {
        self.pixels.len()
    }

    pub fn canvas_pixels(&mut self, len: usize) -> &mut [u8] {
        &mut self.pixels[..len]
    }

    pub fn publish_from_gl(
        &mut self,
        width: u32,
        height: u32,
        pixels: &[u8],
    ) -> super::FramePublish {
        let Some(target) = self.pixels.get_mut(..pixels.len()) else {
            return super::FramePublish::Unavailable;
        };
        let first_frame = !self.published;
        let Ok(dirty_rect) =
            super::changed_rect_from_gl(width, height, target, pixels, first_frame)
        else {
            return super::FramePublish::Unavailable;
        };
        self.published = true;
        match dirty_rect {
            Some((first_row, end_row, first_col, end_col)) => super::FramePublish::Published {
                first_row,
                end_row,
                first_col,
                end_col,
            },
            None => super::FramePublish::Unchanged,
        }
    }
}
