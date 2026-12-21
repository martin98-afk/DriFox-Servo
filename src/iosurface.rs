//! 每个视图拥有独立的接收端口。只传 IOSurface 的发送权，不发布全局表面 ID。
use std::ffi::CString;
use std::mem::size_of;

#[repr(C)]
struct Header {
    bits: u32,
    size: u32,
    remote: u32,
    local: u32,
    voucher: u32,
    id: i32,
}

unsafe extern "C" {
    static bootstrap_port: u32;
    static mach_task_self_: u32;
    fn bootstrap_look_up(bootstrap: u32, name: *const libc::c_char, port: *mut u32) -> i32;
    fn mach_port_deallocate(task: u32, port: u32) -> i32;
    fn mach_msg(
        header: *mut Header,
        options: u32,
        send_size: u32,
        receive_size: u32,
        receive_port: u32,
        timeout: u32,
        notify: u32,
    ) -> i32;
}

pub struct SendRight(u32);

impl SendRight {
    pub fn connect(service: &str) -> Option<Self> {
        if !service.starts_with("org.drifox.surface.") || service.len() >= 128 {
            return None;
        }
        let name = CString::new(service).ok()?;
        let mut port = 0;
        // SAFETY: 名称以 NUL 结尾，输出指针在同步调用期间有效。
        let status = unsafe { bootstrap_look_up(bootstrap_port, name.as_ptr(), &mut port) };
        (status == 0 && port != 0).then(|| Self(port))
    }

    pub fn send_surface(&self, port: u32) -> bool {
        if port == 0 {
            return false;
        }
        let surface = Self(port);
        const COPY_SEND: u32 = 19;
        const SEND_WITH_TIMEOUT: u32 = 1 | 0x10;
        let mut header = Header {
            // 借用消息的回复端口携带 IOSurface。内核将它转换成接收进程的本地名称。
            bits: COPY_SEND | (COPY_SEND << 8),
            size: size_of::<Header>() as u32,
            remote: self.0,
            local: surface.0,
            voucher: 0,
            id: 0x44465831,
        };
        // SAFETY: 无消息体，两个发送权均在本次同步发送期间存活。队列满时立即回退。
        unsafe { mach_msg(&mut header, SEND_WITH_TIMEOUT, header.size, 0, 0, 0, 0) == 0 }
    }
}

impl Drop for SendRight {
    fn drop(&mut self) {
        // SAFETY: 每次查找或创建成功仅持有一个发送权，COPY_SEND 不消耗它。
        unsafe { mach_port_deallocate(mach_task_self_, self.0) };
    }
}
