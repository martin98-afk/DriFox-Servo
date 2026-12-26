//! 已协商的本地画布只发送映射变化范围。外层仍为原来的四个小端整数。
pub(crate) struct Notice {
    pub width: usize,
    pub height: usize,
    pub generation: u64,
    pub damage: (usize, usize, usize, usize),
    pub band: u64,
    pub pixels: usize,
    pub native: bool,
}

impl Notice {
    pub fn packet(&self, id: u32) -> [u8; 68] {
        // 宽高均为零表示控制消息。前四字节不能与合法 JSON 混淆。
        let mut bytes = [0; 68];
        bytes[..4].copy_from_slice(&id.to_le_bytes());
        bytes[4..8].copy_from_slice(&52u32.to_le_bytes());
        bytes[16..20].copy_from_slice(b"\0DF1");
        bytes[20..28].copy_from_slice(&self.generation.to_le_bytes());
        bytes[28..36].copy_from_slice(&self.band.to_le_bytes());
        let (top, bottom, left, right) = self.damage;
        // 表面上限 16000²，所有几何和读取像素数均可用 u32 无损表示。
        for (dst, n) in bytes[36..].chunks_exact_mut(4).zip([
            self.width,
            self.height,
            top,
            bottom,
            left,
            right,
            self.pixels,
            self.native as usize,
        ]) {
            dst.copy_from_slice(&u32::try_from(n).expect("画布维度超限").to_le_bytes());
        }
        bytes
    }
}

#[test]
fn notice_preserves_generations_and_edges() {
    let notice = Notice {
        width: 16000,
        height: 16000,
        generation: (1 << 56) + 2,
        band: u64::MAX,
        damage: (75, 120, 35, 13000),
        pixels: 256000000,
        native: true,
    };
    let bytes = notice.packet(37);
    assert_eq!(&bytes[0..4], &37u32.to_le_bytes());
    assert_eq!(&bytes[4..8], &52u32.to_le_bytes());
    assert_eq!(&bytes[8..16], &[0; 8]);
    assert_eq!(&bytes[16..20], b"\0DF1");
    assert_eq!(&bytes[20..28], &notice.generation.to_le_bytes());
    assert_eq!(&bytes[28..36], &[255; 8]);
    let fields = bytes[36..]
        .chunks_exact(4)
        .map(|p| u32::from_le_bytes(p.try_into().unwrap()));
    assert!(fields.eq([16000, 16000, 75, 120, 35, 13000, 256000000, 1]));
}
