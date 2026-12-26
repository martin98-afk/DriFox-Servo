//! 共享映射与独立视图共用的行带比较。仅平台映射的创建和释放由系统后端实现。
use super::frame_buffer::FrameBuffer;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FramePublish {
    Unavailable,
    Unchanged,
    Published {
        first_row: usize,
        end_row: usize,
        first_col: usize,
        end_col: usize,
    },
}

impl FrameBuffer {
    pub fn publish_from_gl(&mut self, width: u32, height: u32, pixels: &[u8]) -> FramePublish {
        let Some(len) = (width as usize)
            .checked_mul(height as usize)
            .and_then(|n| n.checked_mul(4))
        else {
            return FramePublish::Unavailable;
        };
        if len > self.capacity() || len > pixels.len() {
            return FramePublish::Unavailable;
        }
        // 容量不变也可能换了行距。旧排版的相同字节不能用作新排版的增量基准。
        let full = self.published_size != Some((width, height));
        let target = self.canvas_pixels(len);
        let Ok(damage) = changed_rect_from_gl(width, height, target, pixels, full) else {
            return FramePublish::Unavailable;
        };
        self.published_size = Some((width, height));
        match damage {
            Some((first_row, end_row, first_col, end_col)) => FramePublish::Published {
                first_row,
                end_row,
                first_col,
                end_col,
            },
            None => FramePublish::Unchanged,
        }
    }
}
pub(crate) fn changed_rect_from_gl(
    width: u32,
    height: u32,
    target: &mut [u8],
    pixels: &[u8],
    force_full: bool,
) -> Result<Option<(usize, usize, usize, usize)>, ()> {
    let stride = (width as usize).checked_mul(4).ok_or(())?;
    let image_bytes = stride.checked_mul(height as usize).ok_or(())?;
    if target.len() < image_bytes || pixels.len() < image_bytes {
        return Err(());
    }
    if image_bytes == 0 {
        return Ok(None);
    }
    let size = euclid::default::Size2D::new(
        i32::try_from(width).map_err(|_| ())?,
        i32::try_from(height).map_err(|_| ())?,
    );
    Ok(write_patch(
        target,
        width as usize,
        euclid::default::Box2D::from_size(size),
        &pixels[..image_bytes],
        force_full,
    ))
}

// 大段相等像素用切片比较，二分跳过整段相同前缀或后缀。
// 返回第一个不同像素距指定边界的距离，任一颜色通道变化都算。
fn equal_edge(mut a: &[u8], mut b: &[u8], reverse: bool) -> usize {
    let mut skipped = 0;
    while a.len() > 32 {
        let half = (a.len() / 8) * 4;
        let split = if reverse { a.len() - half } else { half };
        let (al, ar) = a.split_at(split);
        let (bl, br) = b.split_at(split);
        let (near, far) = if reverse {
            ((ar, br), (al, bl))
        } else {
            ((al, bl), (ar, br))
        };
        if near.0 == near.1 {
            skipped += half;
            (a, b) = far;
        } else {
            (a, b) = near;
        }
    }
    let pixels = a.chunks_exact(4).zip(b.chunks_exact(4));
    let delta = if reverse {
        pixels.rev().take_while(|(x, y)| x == y).count()
    } else {
        pixels.take_while(|(x, y)| x == y).count()
    };
    skipped / 4 + delta
}

// 各行共用一个只扩不缩的变化列区间。只检查已有边界之外的列，
// 省去逐像素遍历和第二次纵向扫描，Qt 只复制最终变化矩形。
pub(crate) fn write_patch<U>(
    target: &mut [u8],
    width: usize,
    rect: euclid::Box2D<i32, U>,
    source: &[u8],
    force: bool,
) -> Option<(usize, usize, usize, usize)> {
    write_rows(
        target,
        width,
        rect,
        source.chunks_exact(rect.width() as usize * 4),
        force,
    )
}

pub(crate) fn write_rows<'a, U>(
    target: &mut [u8],
    width: usize,
    rect: euclid::Box2D<i32, U>,
    rows: impl DoubleEndedIterator<Item = &'a [u8]>,
    force: bool,
) -> Option<(usize, usize, usize, usize)> {
    let x = rect.min.x as usize;
    let columns = rect.width() as usize;
    if force {
        // 新映射必然需要所有行。整行覆盖时让切片迭代器负责倒序，不做逐像素比较。
        for (row, data) in rows.rev().enumerate() {
            let start = ((rect.min.y as usize + row) * width + x) * 4;
            target[start..start + data.len()].copy_from_slice(data);
        }
        return Some((rect.min.y as usize, rect.max.y as usize, x, x + columns));
    }
    let (mut left, mut right) = (columns, 0);
    let mut top = rect.max.y as usize;
    let mut bottom = 0;
    for (row, data) in rows.enumerate() {
        let y = rect.max.y as usize - 1 - row;
        let start = (y * width + x) * 4;
        let dest = &mut target[start..start + data.len()];
        if dest == data {
            continue;
        }
        // 首个不同的行已经做过整行检查。只在已找到的左界之后找右界，
        // 避免对长段透明背景再做两次完整比较。
        if right == 0 {
            left = equal_edge(dest, data, false);
            let tail = (left + 1) * 4;
            right = columns - equal_edge(&dest[tail..], &data[tail..], true);
        } else if left > 0 && dest[..left * 4] != data[..left * 4] {
            left = equal_edge(&dest[..left * 4], &data[..left * 4], false);
        }
        if bottom != 0 && right < columns && dest[right * 4..] != data[right * 4..] {
            right = columns - equal_edge(&dest[right * 4..], &data[right * 4..], true);
        }
        let bytes = left * 4..right * 4;
        dest[bytes.clone()].copy_from_slice(&data[bytes]);
        top = y;
        bottom = bottom.max(y + 1);
    }
    (bottom > top).then_some((top, bottom, x + left, x + right))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dirty_edges_expand_in_both_directions_across_strided_rows() {
        let mut target = vec![0; 157 * 8 * 4];
        let mut source = vec![0; 137 * 5 * 4];
        let rect = euclid::default::Box2D::new(euclid::point2(7, 1), euclid::point2(144, 6));
        for (row, left, right) in [(0, 98, 99), (1, 0, 98), (4, 33, 137)] {
            source[(row * 137 + left) * 4 + 3] = 45;
            source[(row * 137 + right) * 4 - 1] = 78;
        }
        assert_eq!(
            write_patch(&mut target, 157, rect, &source, false),
            Some((1, 6, 7, 144))
        );
        assert_eq!(write_patch(&mut target, 157, rect, &source, false), None);
        let mut expected = vec![0; target.len()];
        for (row, data) in source.chunks_exact(137 * 4).rev().enumerate() {
            let start = ((row + 1) * 157 + 7) * 4;
            expected[start..start + data.len()].copy_from_slice(data);
        }
        assert_eq!(target, expected);
    }

    #[test]
    fn reshape_requires_full_publication_after_rejected_frame() {
        let name = format!("DriFox-Servo-{}-resize", std::process::id());
        #[cfg(unix)]
        let path = std::env::temp_dir().join(&name);
        #[cfg(unix)]
        std::fs::File::create_new(&path)
            .unwrap()
            .set_len(24)
            .unwrap();
        #[cfg(unix)]
        let name = path.to_str().unwrap();
        let mut b = FrameBuffer::open(&name, 24, 7).unwrap();
        #[cfg(unix)]
        std::fs::remove_file(path).unwrap();
        assert_eq!(b.generation(), 7);
        assert!(matches!(
            b.publish_from_gl(2, 3, &[0; 32]),
            FramePublish::Published { .. }
        ));
        assert_eq!(b.publish_from_gl(2, 3, &[0; 24]), FramePublish::Unchanged);
        assert_eq!(
            b.publish_from_gl(u32::MAX, u32::MAX, &[]),
            FramePublish::Unavailable
        );
        assert_eq!(b.publish_from_gl(3, 2, &[0; 23]), FramePublish::Unavailable);
        assert_eq!(
            b.publish_from_gl(3, 2, &[0; 24]),
            FramePublish::Published {
                first_row: 0,
                end_row: 2,
                first_col: 0,
                end_col: 3,
            }
        );
    }
}
