//! 已卸下的画布在最后一帧提交后才报账。所有表面共用一次空闲归还机会。
//! 只处理分配器的空闲块，不清空工作集，不替换仍可显示的页面。
use std::time::Duration;

#[derive(Default)]
pub(crate) struct IdleRelease {
    pub pending: bool,
    pub batches: u64,
    pub requests: u64,
    pub released: u64,
}

pub(crate) const QUIET: Duration = Duration::from_millis(100);

impl IdleRelease {
    pub fn request(&mut self, deferred: bool) {
        // 未启用本阶段的旧路径仍只在 macOS 请求释放。
        if !deferred && !cfg!(target_os = "macos") {
            return;
        }
        self.requests += 1;
        self.pending = true;
        if !deferred {
            self.flush();
        }
    }

    pub fn flush(&mut self) {
        if std::mem::take(&mut self.pending) {
            self.batches += 1;
            self.released = self.released.saturating_add(relieve() as u64);
        }
    }
}

#[cfg(target_os = "macos")]
fn relieve() -> usize {
    unsafe extern "C" {
        fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
    }
    // 空区指针代表所有区域，返回值是分配器报告的字节数，并非进程物理内存差值。
    unsafe { malloc_zone_pressure_relief(std::ptr::null_mut(), 0) }
}

#[cfg(all(target_os = "linux", target_env = "gnu"))]
fn relieve() -> usize {
    unsafe extern "C" {
        fn malloc_trim(pad: usize) -> std::ffi::c_int;
    }
    // glibc 只返回是否成功，不能当作字节数。
    unsafe { malloc_trim(0) };
    0
}

#[cfg(windows)]
fn relieve() -> usize {
    use std::ffi::c_void;
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetProcessHeap() -> *mut c_void;
        fn HeapCompact(heap: *mut c_void, flags: u32) -> usize;
    }
    // 仅请求进程默认堆合并空闲块。返回值是可用块大小，不能算作释放量。
    let heap = unsafe { GetProcessHeap() };
    if !heap.is_null() {
        unsafe { HeapCompact(heap, 0) };
    }
    0
}

#[cfg(not(any(
    windows,
    target_os = "macos",
    all(target_os = "linux", target_env = "gnu")
)))]
fn relieve() -> usize {
    0
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn idle_batches_once_and_never_repeats() {
        let mut idle = IdleRelease::default();
        for _ in 0..32 {
            idle.request(true);
        }
        assert!(idle.pending && QUIET > Duration::ZERO);
        assert_eq!((idle.requests, idle.batches), (32, 0));
        idle.flush();
        idle.flush();
        assert!(!idle.pending);
        assert_eq!(idle.batches, 1);
        idle.request(false);
        assert_eq!(idle.batches, if cfg!(target_os = "macos") { 2 } else { 1 });
    }
}
