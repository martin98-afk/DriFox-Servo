//! 直接编译宿主的映射和行带实现，不依赖图形驱动、Servo 构建脚本或媒体库。
#![cfg(test)]

#[cfg(windows)]
#[path = "../../src/frame_buffer.rs"]
mod frame_buffer;
#[cfg(unix)]
#[path = "../../src/unix_frame_buffer.rs"]
mod frame_buffer;
#[path = "../../src/frame_notice.rs"]
mod frame_notice;
#[path = "../../src/frame_rows.rs"]
mod frame_rows;
#[path = "../../src/idle_release.rs"]
mod idle_release;

#[test]
fn odd_width_gl_rows_preserve_pixels_and_report_smallest_damage() {
    // 宽度跨越二分比较边界，分别覆盖红、绿、蓝和透明度。
    for width in [1, 7, 8, 9, 17, 127] {
        let stride = width * 4;
        let mut source = vec![0; stride * 3];
        let mut target = source.clone();
        for i in 0..source.len() {
            source[i] = 255;
            let col = i % stride / 4;
            let row = 2 - i / stride;
            assert_eq!(
                frame_rows::changed_rect_from_gl(width as u32, 3, &mut target, &source, false),
                Ok(Some((row, row + 1, col, col + 1)))
            );
            assert_eq!(target[row * stride + i % stride], 255);
        }
        assert_eq!(target, source);
    }
}
