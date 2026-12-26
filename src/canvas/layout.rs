//! 只为可见页分配像素，按高度排序后枚举连续行的分界。
//! 紧凑页上限为 1250 万像素。高至 1600、2400、4000 的三档分别
//! 每行至少能容纳 1、2、3 页。八页任意组合均能放在 16000² 内。
use dpi::PhysicalSize;
use servo::{DeviceIntPoint, DeviceIntRect, DeviceIntSize};

pub(super) const COMPACT_PAGES: usize = 8;
pub(super) const EDGE: u32 = 16000;
const COMPACT_PIXELS: u64 = 12_500_000;

pub(super) fn fits(size: PhysicalSize<u32>, compact: bool) -> bool {
    size.width > 0
        && size.height > 0
        && size.width <= EDGE
        && size.height <= 4000
        && (!compact || u64::from(size.width) * u64::from(size.height) <= COMPACT_PIXELS)
}

// 两组八页按宽度分档。每档独立装行，按页折算最多 800 像素高。
// 尾行最多浪费四个空槽，(16+4)×800 正好不超过设备上限。
pub(super) fn dense_fits(size: PhysicalSize<u32>) -> bool {
    size.height <= 800 * lanes(size.width)
}

// 四个八页组按每页 400 像素折算，三档尾行合计至多浪费四个空槽。
pub(super) fn quad_fits(size: PhysicalSize<u32>) -> bool {
    size.height <= 400 * lanes(size.width)
}

fn lanes(width: u32) -> u32 {
    if width <= 4000 {
        4
    } else if width <= 8000 {
        2
    } else {
        1
    }
}

type Layout = (PhysicalSize<u32>, Vec<DeviceIntRect>);

pub(super) fn arrange(sizes: &[PhysicalSize<u32>]) -> Option<Layout> {
    if sizes.len() <= COMPACT_PAGES {
        return pack(sizes);
    }
    let fits_band = if sizes.len() > 2 * COMPACT_PAGES {
        quad_fits
    } else {
        dense_fits
    };
    if sizes.len() > 4 * COMPACT_PAGES || sizes.iter().any(|&s| !fits(s, true) || !fits_band(s)) {
        return None;
    }
    // 同宽短卡纵排没有空洞，避免切换到横排引起整张画布变宽。
    let height: u32 = sizes.iter().map(|s| s.height).sum();
    let mut order: Vec<_> = (0..sizes.len()).collect();
    let single = height <= EDGE && sizes.iter().all(|s| s.width == sizes[0].width);
    if !single {
        order.sort_unstable_by_key(|&i| {
            (lanes(sizes[i].width), std::cmp::Reverse(sizes[i].height), i)
        });
    }
    let mut regions = vec![DeviceIntRect::zero(); sizes.len()];
    let (mut width, mut y, mut start) = (0, 0, 0);
    while start < order.len() {
        let n = lanes(sizes[order[start]].width);
        let mut x = 0;
        let mut row = 0;
        let mut limit = if single { 1 } else { n };
        while limit > 0 && start < order.len() && lanes(sizes[order[start]].width) == n {
            let i = order[start];
            let s = sizes[i];
            regions[i] = DeviceIntRect::from_origin_and_size(
                DeviceIntPoint::new(x as i32, y as i32),
                DeviceIntSize::new(s.width as i32, s.height as i32),
            );
            x += s.width;
            row = row.max(s.height);
            start += 1;
            limit -= 1;
        }
        width = width.max(x);
        y += row;
    }
    Some((PhysicalSize::new(width, y), regions))
}

pub(super) fn pack(sizes: &[PhysicalSize<u32>]) -> Option<(PhysicalSize<u32>, Vec<DeviceIntRect>)> {
    let count = sizes.len();
    if count == 0 {
        return Some((PhysicalSize::new(1, 1), Vec::new()));
    }
    if count > COMPACT_PAGES || sizes.iter().any(|&s| !fits(s, false)) {
        return None;
    }
    let mut order: Vec<_> = (0..count).collect();
    let height: u32 = sizes.iter().map(|s| s.height).sum();
    let width = sizes[0].width;
    let (size, breaks) = if height <= EDGE && sizes.iter().all(|s| s.width == width) {
        // 等宽消息的纵排已达面积下界，同时保持已有卡片的顺序。
        (PhysicalSize::new(width, height), usize::MAX)
    } else {
        order.sort_unstable_by_key(|&i| (std::cmp::Reverse(sizes[i].height), i));
        let mut best = None;
        let mut score = (u32::MAX, u32::MAX);
        // 八页只有七个分界。先最小化纹理面积，面积相同时优先较短的最长边。
        for mask in 0..(1 << (count - 1)) {
            let (mut width, mut height, mut row) = (0, 0, 0);
            for (slot, &i) in order.iter().enumerate() {
                if slot == 0 || mask & (1 << (slot - 1)) != 0 {
                    row = 0;
                    height += sizes[i].height;
                }
                row += sizes[i].width;
                width = width.max(row);
            }
            if width.max(height) <= EDGE && (width * height, width.max(height)) < score {
                score = (width * height, width.max(height));
                best = Some((PhysicalSize::new(width, height), mask));
            }
        }
        best?
    };
    let mut regions = vec![DeviceIntRect::zero(); count];
    let (mut x, mut y, mut row_height) = (0, 0, 0);
    for (slot, &i) in order.iter().enumerate() {
        if slot == 0 || breaks & (1 << (slot - 1)) != 0 {
            x = 0;
            y += row_height;
            row_height = sizes[i].height;
        }
        regions[i] = DeviceIntRect::from_origin_and_size(
            DeviceIntPoint::new(x as i32, y as i32),
            DeviceIntSize::new(sizes[i].width as i32, sizes[i].height as i32),
        );
        x += sizes[i].width;
    }
    Some((size, regions))
}

#[cfg(test)]
mod tests {
    use super::*;
    fn check(sizes: &[PhysicalSize<u32>]) -> PhysicalSize<u32> {
        let (size, rects) = pack(sizes).unwrap();
        assert_eq!(rects.len(), sizes.len());
        assert!(size.width <= EDGE && size.height <= EDGE);
        for (i, r) in rects.iter().enumerate() {
            assert_eq!(r.width() as u32, sizes[i].width);
            assert_eq!(r.height() as u32, sizes[i].height);
            assert!(r.min.x >= 0 && r.min.y >= 0);
            assert!(r.max.x <= size.width as i32 && r.max.y <= size.height as i32);
            assert!(!rects[..i].iter().any(|other| r.intersects(other)));
        }
        size
    }

    #[test]
    fn all_compact_size_classes_fit_at_their_joint_upper_bounds() {
        for a in 0..=COMPACT_PAGES {
            for b in 0..=COMPACT_PAGES - a {
                let c = COMPACT_PAGES - a - b;
                // 以各档最大宽、高组成更大的外接矩形，覆盖所有实际尺寸。
                let mut sizes = vec![PhysicalSize::new(EDGE, 1600); a];
                sizes.extend(vec![PhysicalSize::new(8000, 2400); b]);
                sizes.extend(vec![PhysicalSize::new(5333, 4000); c]);
                check(&sizes);
            }
        }
    }

    #[test]
    fn dense_groups_fit_every_width_mix() {
        for a in 0..=16 {
            for b in 0..=16 - a {
                let mut sizes = vec![PhysicalSize::new(15625, 800); a];
                sizes.extend(vec![PhysicalSize::new(7812, 1600); b]);
                sizes.extend(vec![PhysicalSize::new(3906, 3200); 16 - a - b]);
                let (size, rects) = arrange(&sizes).unwrap();
                assert!(size.width <= EDGE && size.height <= EDGE);
                for (i, r) in rects.iter().enumerate() {
                    assert_eq!(
                        (r.width() as u32, r.height() as u32),
                        (sizes[i].width, sizes[i].height)
                    );
                    assert!(!rects[..i].iter().any(|a| a.intersects(r)));
                }
            }
        }
        assert!(arrange(&[PhysicalSize::new(8100, 900); 9]).is_none());
    }

    #[test]
    fn four_groups_preserve_all_width_combinations() {
        for wide in 0..=32 {
            for medium in 0..=32 - wide {
                let mut sizes = vec![PhysicalSize::new(16000, 400); wide];
                sizes.extend(vec![PhysicalSize::new(8000, 800); medium]);
                sizes.extend(vec![PhysicalSize::new(4000, 1600); 32 - wide - medium]);
                let (size, rects) = arrange(&sizes).unwrap();
                assert!(size.width <= EDGE && size.height <= EDGE);
                for (i, r) in rects.iter().enumerate() {
                    assert_eq!(
                        (r.width() as u32, r.height() as u32),
                        (sizes[i].width, sizes[i].height)
                    );
                    assert!(!rects[..i].iter().any(|other| other.intersects(r)));
                }
            }
        }
        assert!(arrange(&[PhysicalSize::new(4000, 1601); 17]).is_none());
        assert!(arrange(&[PhysicalSize::new(4000, 1600); 33]).is_none());
    }

    #[test]
    fn geometry_is_exact_across_wraps_and_legacy_sizes() {
        assert_eq!(check(&[]), PhysicalSize::new(1, 1));
        assert_eq!(
            check(&[PhysicalSize::new(751, 101); 8]),
            PhysicalSize::new(751, 808)
        );
        let wide = PhysicalSize::new(16000, 4000);
        assert!(fits(wide, false) && !fits(wide, true));
        assert_eq!(check(&[wide; 4]), PhysicalSize::new(16000, 16000));
        assert!(pack(&[wide; 5]).is_none());
        let size = check(&[PhysicalSize::new(3125, 4000); 8]);
        assert_eq!(size.width * size.height, 100_000_000);
    }
}
