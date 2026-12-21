//! Cross-process GPU surface transport for Windows and Linux.

#[cfg(windows)]
mod platform {
    use servo::SharedSurface;

    pub struct SendRight;

    #[derive(Clone, Copy)]
    pub struct Frame {
        pub handle: u64,
    }

    impl SendRight {
        pub fn connect(service: &str) -> Option<Self> {
            (service.starts_with("drifox.surface.") && service.len() < 128).then_some(Self)
        }

        pub fn publish(&self, surface: SharedSurface) -> Option<Frame> {
            match surface {
                SharedSurface::Dxgi { handle } => Some(Frame {
                    handle: handle as u64,
                }),
            }
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod platform {
    use std::ffi::CString;
    use std::mem::{size_of, zeroed};
    use std::os::fd::{FromRawFd, OwnedFd, RawFd};
    use std::os::unix::net::UnixDatagram;

    use servo::SharedSurface;

    type EGLDisplay = *mut std::ffi::c_void;
    type EGLImage = *mut std::ffi::c_void;
    type Query = unsafe extern "C" fn(EGLDisplay, EGLImage, *mut i32, *mut i32, *mut i64) -> u32;
    type Export = unsafe extern "C" fn(EGLDisplay, EGLImage, *mut i32, *mut i32, *mut i32) -> u32;

    #[derive(Clone, Copy)]
    pub struct Frame {
        pub fourcc: u32,
        pub stride: u32,
        pub offset: u32,
        pub modifier: u64,
    }

    pub struct SendRight {
        socket: UnixDatagram,
    }

    impl SendRight {
        pub fn connect(service: &str) -> Option<Self> {
            if !service.starts_with('/') || service.len() > 100 {
                return None;
            }
            let socket = UnixDatagram::unbound().ok()?;
            socket.connect(service).ok()?;
            Some(Self { socket })
        }

        pub fn publish(&self, surface: SharedSurface) -> Option<Frame> {
            let SharedSurface::EglImage { image } = surface;
            let display = unsafe {
                let egl = load_symbol("eglGetCurrentDisplay")?;
                let get_display: unsafe extern "C" fn() -> EGLDisplay = std::mem::transmute(egl);
                get_display()
            };
            if display.is_null() {
                return None;
            }
            let query: Query =
                unsafe { std::mem::transmute(load_symbol("eglExportDMABUFImageQueryMESA")?) };
            let export: Export =
                unsafe { std::mem::transmute(load_symbol("eglExportDMABUFImageMESA")?) };
            let mut fourcc = 0;
            let mut planes = 0;
            let mut modifier = 0i64;
            if unsafe {
                query(
                    display,
                    image as EGLImage,
                    &mut fourcc,
                    &mut planes,
                    &mut modifier,
                )
            } == 0
                || planes != 1
            {
                return None;
            }
            let mut fd = -1;
            let mut stride = 0;
            let mut offset = 0;
            if unsafe {
                export(
                    display,
                    image as EGLImage,
                    &mut fd,
                    &mut stride,
                    &mut offset,
                )
            } == 0
                || fd < 0
            {
                return None;
            }
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            if !send_fd(&self.socket, fd.as_raw_fd()) {
                return None;
            }
            Some(Frame {
                fourcc: fourcc as u32,
                stride: stride as u32,
                offset: offset as u32,
                modifier: modifier as u64,
            })
        }
    }

    fn load_symbol(name: &str) -> Option<*mut std::ffi::c_void> {
        let name = CString::new(name).ok()?;
        let library = CString::new("libEGL.so.1").ok()?;
        let handle = unsafe { libc::dlopen(library.as_ptr(), libc::RTLD_LAZY) };
        if handle.is_null() {
            return None;
        }
        let symbol = unsafe { libc::dlsym(handle, name.as_ptr()) };
        (!symbol.is_null()).then_some(symbol)
    }

    fn send_fd(socket: &UnixDatagram, fd: RawFd) -> bool {
        let payload = [0u8; 1];
        let mut iov = libc::iovec {
            iov_base: payload.as_ptr() as *mut _,
            iov_len: payload.len(),
        };
        let space = unsafe { libc::CMSG_SPACE(size_of::<RawFd>() as u32) as usize };
        let mut control = vec![0u8; space];
        let mut message: libc::msghdr = unsafe { zeroed() };
        message.msg_iov = &mut iov;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr() as *mut _;
        message.msg_controllen = control.len();
        unsafe {
            let header = libc::CMSG_FIRSTHDR(&message);
            if header.is_null() {
                return false;
            }
            (*header).cmsg_level = libc::SOL_SOCKET;
            (*header).cmsg_type = libc::SCM_RIGHTS;
            (*header).cmsg_len = libc::CMSG_LEN(size_of::<RawFd>() as u32) as usize;
            std::ptr::copy_nonoverlapping(
                &fd as *const RawFd as *const u8,
                libc::CMSG_DATA(header) as *mut u8,
                size_of::<RawFd>(),
            );
            libc::sendmsg(socket.as_raw_fd(), &message, libc::MSG_NOSIGNAL) == 1
        }
    }

    use std::os::fd::AsRawFd;
}

pub use platform::{Frame, SendRight};
