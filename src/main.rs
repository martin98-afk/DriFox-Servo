#![cfg_attr(windows, windows_subsystem = "windows")]
//! DriFox 内部页面的 Servo 渲染进程。仅通过父进程管道接收输入和返回画面。
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, VecDeque};
use std::error::Error;
use std::io::{self, BufRead, Write};
use std::rc::{Rc, Weak};
use std::sync::mpsc::{self, Sender};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

#[cfg(windows)]
surfman::declare_surfman!();

use base64::Engine as _;
use cookie::{Cookie, SameSite};
use dpi::PhysicalSize;
use serde::Deserialize;
use serde_json::{Value, json};
use servo::{
    DeviceIntPoint, DeviceIntRect, DevicePoint, EventLoopWaker, InputEvent, JSValue, Key, KeyState,
    KeyboardEvent, LoadStatus, Modifiers, MouseButton, MouseButtonAction, MouseButtonEvent,
    MouseMoveEvent, NavigationRequest, RenderingContext, ServoBuilder, SoftwareRenderingContext,
    WebView, WebViewBuilder, WebViewDelegate, WheelDelta, WheelEvent, WheelMode,
};
use url::Url;

mod canvas;
mod frame_notice;
mod frame_rows;
mod idle_release;
use frame_rows::FramePublish;
#[cfg(test)]
use frame_rows::changed_rect_from_gl;
mod controls;
#[cfg(windows)]
mod frame_buffer;
#[cfg(unix)]
#[path = "unix_frame_buffer.rs"]
mod frame_buffer;
#[cfg(target_os = "macos")]
mod iosurface;
mod location;
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
mod shared_surface;

/// Python 侧的输入法组词阶段（与 servo 0.8 的 CompositionState 协议保持一致）。
#[derive(Deserialize, Clone, Copy)]
enum CompositionPhase {
    Start,
    Update,
    End,
}

#[derive(Deserialize)]
#[serde(tag = "command", rename_all = "snake_case")]
enum Command {
    CreateView {
        #[serde(default)]
        canvas: bool,
        #[serde(default)]
        compact_canvas: bool,
        #[serde(default)]
        paired_canvas: bool,
        #[serde(default)]
        dense_canvas: bool,
        #[serde(default)]
        quad_canvas: bool,
        #[serde(default)]
        raster_canvas: bool,
        #[serde(default)]
        native_rows: bool,
        #[serde(default)]
        frame_notice: bool,
    },
    CloseView,
    Load {
        url: Url,
        zoom: Option<f32>,
    },
    SetZoom {
        factor: f32,
    },
    Back,
    Forward,
    Reload,
    OutlineSvg {
        svg: String,
        id: u64,
    },
    Resize {
        width: u32,
        height: u32,
        scale: f32,
    },
    EvaluateBatch {
        scripts: Vec<String>,
    },
    Evaluate {
        script: String,
        id: u64,
        #[serde(default)]
        silent: bool,
    },
    GetCookies {
        url: Url,
        #[serde(default)]
        source: Option<String>,
        id: u64,
    },
    SetCookie {
        url: Url,
        #[serde(default)]
        cookie: Option<String>,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        value: Option<String>,
        #[serde(default)]
        domain: Option<String>,
        #[serde(default)]
        path: Option<String>,
        #[serde(default)]
        secure: Option<bool>,
        #[serde(default)]
        http_only: Option<bool>,
        #[serde(default)]
        same_site: Option<String>,
        #[serde(default)]
        max_age: Option<i64>,
        #[serde(default)]
        expires: Option<i64>,
        #[serde(default)]
        partitioned: Option<bool>,
        id: u64,
    },
    DeleteCookie {
        url: Url,
        name: String,
        #[serde(default)]
        domain: Option<String>,
        #[serde(default)]
        path: Option<String>,
        id: u64,
    },
    ClearCookies {
        id: u64,
    },
    ClearSessionCookies {
        id: u64,
    },
    ControlReply {
        key: u64,
        value: Value,
    },
    Composition {
        state: CompositionPhase,
        data: String,
    },
    SetTheme {
        dark: bool,
    },
    Touch {
        phase: servo::TouchEventType,
        id: i32,
        x: f32,
        y: f32,
        pen: bool,
    },
    MediaAction {
        action: servo::MediaSessionActionType,
    },
    ExitFullscreen,
    Accessibility {
        active: bool,
    },
    AccessibilityAction {
        action: servo::accesskit::ActionRequest,
    },
    Geometry {
        size: [i32; 2],
        available: [i32; 2],
        rect: [i32; 4],
        refresh_hz: Option<f64>,
    },
    Inspector {
        enabled: bool,
    },
    DevtoolsReply {
        key: u64,
        allow: bool,
    },
    Position {
        key: u64,
        position: Option<servo::GeolocationPositionData>,
    },
    SiteData {
        id: u64,
    },
    ClearSiteData {
        site: String,
        id: u64,
    },
    CacheEntries {
        id: u64,
    },
    ClearCache,
    SetOnline {
        online: bool,
    },
    ClearHistory,
    UserContent {
        scripts: Vec<String>,
        styles: Vec<String>,
    },
    Screenshot {
        id: u64,
    },
    MemoryReport {
        id: u64,
    },
    DebugStats {
        id: u64,
    },
    GetPrefs {
        id: u64,
    },
    SetPrefs {
        id: u64,
        prefs: serde_json::Map<String, Value>,
    },
    ExportSvg {
        svg: String,
        background: [u8; 3],
        id: u64,
    },
    Move {
        x: f32,
        y: f32,
        movement: Option<(i32, i32)>,
    },
    Button {
        x: f32,
        y: f32,
        button: i16,
        down: bool,
    },
    Wheel {
        x: f32,
        y: f32,
        dx: f64,
        dy: f64,
    },
    Key {
        key: String,
        code: Option<String>,
        paste_text: Option<String>,
        down: bool,
        repeat: bool,
        ctrl: bool,
        shift: bool,
        alt: bool,
        meta: bool,
    },
    Focus {
        focused: bool,
    },
    ZoomPage {
        factor: f32,
    },
    PauseFrames {
        paused: bool,
    },
    FrameBuffer {
        name: String,
        capacity: usize,
        generation: u64,
    },
    #[cfg(any(target_os = "macos", windows, all(unix, not(target_os = "macos"))))]
    SurfaceStream {
        service: Option<String>,
    },
    #[cfg(any(target_os = "macos", windows, all(unix, not(target_os = "macos"))))]
    SurfaceProbe {
        enabled: bool,
    },
    Presented,
    CompositeBand {
        offset: u32,
        extent: u32,
        token: u64,
    },
    Close,
}

#[derive(Deserialize)]
struct Request {
    #[serde(default)]
    view_id: u32,
    #[serde(flatten)]
    command: Command,
}

enum Event {
    Wake,
    Command(Request),
}

#[derive(Clone)]
struct Waker {
    tx: Sender<Event>,
    queued: Arc<AtomicBool>,
}

impl EventLoopWaker for Waker {
    fn clone_box(&self) -> Box<dyn EventLoopWaker> {
        Box::new(self.clone())
    }
    fn wake(&self) {
        if !self.queued.swap(true, Ordering::AcqRel) {
            let _ = self.tx.send(Event::Wake);
        }
    }
}

// 长度、像素宽、像素高均为小端 u32。控制消息宽高为零，图像是紧密 RGBA8。
static OUTPUT: std::sync::OnceLock<std::sync::Mutex<std::fs::File>> = std::sync::OnceLock::new();

const CONSOLE_QUEUE_CAPACITY: usize = 128;
const CONSOLE_TEXT_LIMIT: usize = 4096;

fn redact_sensitive_console_text(text: &str) -> String {
    const KEYS: &[&str] = &[
        "access_token",
        "accesstoken",
        "refresh_token",
        "refreshtoken",
        "authorization",
        "api_key",
        "apikey",
        "auth_token",
        "authtoken",
        "client_secret",
        "private_key",
        "password",
        "passwd",
        "secret",
        "session",
        "cookie",
        "email",
        "token",
        "otp",
    ];

    let mut sanitized = text.to_owned();
    for key in KEYS {
        let mut cursor = 0;
        loop {
            let lower = sanitized.to_ascii_lowercase();
            let Some(relative) = lower.get(cursor..).and_then(|tail| tail.find(key)) else {
                break;
            };
            let start = cursor + relative;
            let end = start + key.len();
            let bytes = sanitized.as_bytes();
            let is_word = |byte: u8| byte.is_ascii_alphanumeric() || byte == b'_';
            if (start > 0 && is_word(bytes[start - 1]))
                || (end < bytes.len() && is_word(bytes[end]))
            {
                cursor = end;
                continue;
            }
            let mut value_start = end;
            while value_start < bytes.len()
                && (bytes[value_start].is_ascii_whitespace() || bytes[value_start] == b'"')
            {
                value_start += 1;
            }
            if value_start >= bytes.len() || !matches!(bytes[value_start], b'=' | b':') {
                cursor = end;
                continue;
            }
            value_start += 1;
            while value_start < bytes.len()
                && (bytes[value_start].is_ascii_whitespace()
                    || matches!(bytes[value_start], b'"' | b'\''))
            {
                value_start += 1;
            }
            if value_start >= bytes.len() {
                break;
            }
            let quote = if value_start > 0 && matches!(bytes[value_start - 1], b'"' | b'\'') {
                bytes[value_start - 1]
            } else {
                0
            };
            let value_end = if quote != 0 {
                sanitized[value_start..]
                    .as_bytes()
                    .iter()
                    .position(|byte| *byte == quote)
                    .map_or(bytes.len(), |offset| value_start + offset)
            } else if *key == "authorization" {
                sanitized[value_start..]
                    .as_bytes()
                    .iter()
                    .position(|byte| matches!(*byte, b',' | b';' | b'\n' | b'\r' | b'}' | b']'))
                    .map_or(bytes.len(), |offset| value_start + offset)
            } else {
                sanitized[value_start..]
                    .as_bytes()
                    .iter()
                    .position(|byte| {
                        matches!(
                            *byte,
                            b'&' | b',' | b';' | b' ' | b'\n' | b'\r' | b'}' | b']' | b')'
                        )
                    })
                    .map_or(bytes.len(), |offset| value_start + offset)
            };
            if value_end == value_start {
                cursor = end;
                continue;
            }
            sanitized.replace_range(value_start..value_end, "[REDACTED]");
            cursor = value_start + "[REDACTED]".len();
        }
    }

    let lower = sanitized.to_ascii_lowercase();
    if let Some(start) = lower.find("bearer ") {
        let value_start = start + "bearer ".len();
        let value_end = sanitized[value_start..]
            .as_bytes()
            .iter()
            .position(u8::is_ascii_whitespace)
            .map_or(sanitized.len(), |offset| value_start + offset);
        if value_start < value_end {
            sanitized.replace_range(value_start..value_end, "[REDACTED]");
        }
    }
    sanitized.chars().take(CONSOLE_TEXT_LIMIT).collect()
}

#[derive(Clone, Copy, Default)]
struct FrameSample {
    servo_paint_ns: u64,
    surface_present_ns: u64,
    readback_ns: u64,
    dirty_compare_ns: u64,
    ipc_send_ns: u64,
    dirty_rows: u64,
    dirty_pixels: u64,
}

struct FrameMetrics {
    enabled: bool,
    unchanged_frames: u64,
    samples: Vec<FrameSample>,
}

impl FrameMetrics {
    fn new() -> Self {
        let enabled = std::env::var("DRIFOX_SERVO_FRAME_METRICS")
            .is_ok_and(|value| matches!(value.as_str(), "1" | "true" | "yes"));
        Self {
            enabled,
            unchanged_frames: 0,
            samples: Vec::with_capacity(120),
        }
    }

    fn record_unchanged(&mut self) {
        if self.enabled {
            self.unchanged_frames += 1;
        }
    }

    fn record(&mut self, view_id: u32, sample: FrameSample) -> Option<Value> {
        if !self.enabled {
            return None;
        }
        self.samples.push(sample);
        if self.samples.len() < 120 {
            return None;
        }

        let summary = |mut values: Vec<u64>| {
            values.sort_unstable();
            let total = values.iter().sum::<u64>();
            json!({
                "avg_us": total / values.len() as u64 / 1_000,
                "p95_us": values[(values.len() - 1) * 95 / 100] / 1_000,
                "max_us": values[values.len() - 1] / 1_000,
            })
        };
        let samples = std::mem::take(&mut self.samples);
        let unchanged_frames = std::mem::take(&mut self.unchanged_frames);
        Some(json!({
            "event": "frame_metrics",
            "view_id": view_id,
            "frames": samples.len(),
            "unchanged_frames": unchanged_frames,
            "servo_paint": summary(samples.iter().map(|s| s.servo_paint_ns).collect()),
            "iosurface_present": summary(samples.iter().map(|s| s.surface_present_ns).collect()),
            "gpu_readback": summary(samples.iter().map(|s| s.readback_ns).collect()),
            "dirty_compare_and_copy": summary(samples.iter().map(|s| s.dirty_compare_ns).collect()),
            "ipc_write_and_flush": summary(samples.iter().map(|s| s.ipc_send_ns).collect()),
            "dirty_rows_avg": samples.iter().map(|s| s.dirty_rows).sum::<u64>() / samples.len() as u64,
            "dirty_pixels_avg": samples.iter().map(|s| s.dirty_pixels).sum::<u64>() / samples.len() as u64,
        }))
    }
}

fn unix_time_ns() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos()
}

static COMPACT_LINES: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
    // v1.0.0 对支持会话行的客户端默认启用，显式关闭时与引擎一同回退。
    *SESSION_ROWS && std::env::var_os("DRIFOX_STAGE21").is_none_or(|value| value == "1")
});

static SESSION_ROWS: std::sync::LazyLock<bool> = std::sync::LazyLock::new(|| {
    [
        "DRIFOX_STAGE17",
        "DRIFOX_STAGE18",
        "DRIFOX_STAGE19",
        "DRIFOX_STAGE20",
    ]
    .iter()
    .all(|key| std::env::var(key).as_deref() == Ok("1"))
});

fn init_output() -> io::Result<()> {
    // 引擎及 DevTools 的文本日志不能混入 Qt 的二进制帧协议。
    #[cfg(unix)]
    let output = {
        use std::os::fd::AsFd;
        let output = io::stdout().as_fd().try_clone_to_owned()?;
        if unsafe { libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO) } < 0 {
            return Err(io::Error::last_os_error());
        }
        std::fs::File::from(output)
    };
    #[cfg(windows)]
    let output = {
        use std::os::windows::io::{AsHandle, AsRawHandle};
        let output = io::stdout().as_handle().try_clone_to_owned()?;
        if unsafe {
            winapi::um::processenv::SetStdHandle(
                winapi::um::winbase::STD_OUTPUT_HANDLE,
                io::stderr().as_raw_handle().cast(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        std::fs::File::from(output)
    };
    OUTPUT
        .set(std::sync::Mutex::new(output))
        .map_err(|_| io::Error::other("重复初始化输出"))
}

fn send_notice(packet: &[u8]) -> io::Result<()> {
    OUTPUT
        .get()
        .expect("已初始化输出")
        .lock()
        .map_err(|_| io::Error::other("输出管道不可用"))?
        .write_all(packet)
}

fn packet(view_id: u32, width: u32, height: u32, bytes: &[u8]) -> io::Result<()> {
    // 聊天进度等短控制包直接在栈上拼成单次写入，避免分别唤醒五次 Qt 管道。
    if view_id != 0 && width == 0 && height == 0 && bytes.len() <= 496 {
        let mut frame = [0; 512];
        frame[..4].copy_from_slice(&view_id.to_le_bytes());
        frame[4..8].copy_from_slice(&(bytes.len() as u32).to_le_bytes());
        frame[16..16 + bytes.len()].copy_from_slice(bytes);
        return send_notice(&frame[..16 + bytes.len()]);
    }
    let mut output = OUTPUT
        .get()
        .expect("已初始化输出")
        .lock()
        .map_err(|_| io::Error::other("输出管道不可用"))?;
    if view_id != 0 {
        output.write_all(&view_id.to_le_bytes())?;
    }
    output.write_all(
        &u32::try_from(bytes.len())
            .map_err(io::Error::other)?
            .to_le_bytes(),
    )?;
    output.write_all(&width.to_le_bytes())?;
    output.write_all(&height.to_le_bytes())?;
    output.write_all(bytes)?;
    output.flush()
}

fn packet_rows(view_id: u32, width: u32, height: u32, pixels: &[u8]) -> io::Result<()> {
    let row_bytes = (width as usize)
        .checked_mul(4)
        .ok_or_else(|| io::Error::other("图像尺寸溢出"))?;
    let image_bytes = row_bytes
        .checked_mul(height as usize)
        .ok_or_else(|| io::Error::other("图像尺寸溢出"))?;
    if pixels.len() < image_bytes {
        return Err(io::Error::other("图像缓冲区不足"));
    }
    let mut output = OUTPUT
        .get()
        .expect("已初始化输出")
        .lock()
        .map_err(|_| io::Error::other("输出管道不可用"))?;
    if view_id != 0 {
        output.write_all(&view_id.to_le_bytes())?;
    }
    output.write_all(
        &u32::try_from(image_bytes)
            .map_err(io::Error::other)?
            .to_le_bytes(),
    )?;
    output.write_all(&width.to_le_bytes())?;
    output.write_all(&height.to_le_bytes())?;
    for row in (0..height as usize).rev() {
        let start = row * row_bytes;
        output.write_all(&pixels[start..start + row_bytes])?;
    }
    output.flush()
}

#[test]
fn gl_sparse_rows_preserve_exact_columns_and_padding() {
    let mut target = [0; 64];
    let mut pixels = [0; 64];
    pixels[7] = 9;
    pixels[52] = 7;
    pixels[60] = 1;
    assert_eq!(
        changed_rect_from_gl(5, 3, &mut target, &pixels, false),
        Ok(Some((0, 3, 1, 4)))
    );
    assert_eq!((target[47], target[12], target[60]), (9, 7, 0));
    assert_eq!(
        changed_rect_from_gl(5, 3, &mut target, &pixels, false),
        Ok(None)
    );
    assert_eq!(
        changed_rect_from_gl(0, 3, &mut target, &pixels, true),
        Ok(None)
    );
    assert_eq!(
        changed_rect_from_gl(5, 3, &mut target, &pixels[..59], true),
        Err(())
    );
}

#[cfg(test)]
fn initialize_test_output() {
    let sink = if cfg!(windows) { "NUL" } else { "/dev/null" };
    let _ = OUTPUT.get_or_init(|| {
        std::sync::Mutex::new(std::fs::File::create(sink).expect("test output sink"))
    });
}

#[cfg(test)]
#[test]
fn publish_rows_from_gl_flips_rows_without_changing_pixels() {
    initialize_test_output();
    let mut target = vec![0; 3 * 2 * 4];
    let pixels = [
        2, 2, 2, 255, 2, 2, 2, 255, 1, 1, 1, 255, 1, 1, 1, 255, 0, 0, 0, 255, 0, 0, 0, 255,
    ];
    assert_eq!(
        changed_rect_from_gl(2, 3, &mut target, &pixels, true),
        Ok(Some((0, 3, 0, 2)))
    );
    assert_eq!(
        target,
        [
            0, 0, 0, 255, 0, 0, 0, 255, 1, 1, 1, 255, 1, 1, 1, 255, 2, 2, 2, 255, 2, 2, 2, 255,
        ]
    );
}

fn should_release_readback_capacity(capacity: usize, requested: usize) -> bool {
    capacity >= 1024 * 1024 && requested.saturating_mul(2) <= capacity
}

#[cfg(test)]
#[test]
fn unchanged_frames_are_suppressed_after_the_initial_full_frame() {
    let mut target = vec![0; 3 * 2 * 4];
    let pixels = vec![0; target.len()];
    assert_eq!(
        changed_rect_from_gl(2, 3, &mut target, &pixels, true),
        Ok(Some((0, 3, 0, 2)))
    );
    assert_eq!(
        changed_rect_from_gl(2, 3, &mut target, &pixels, false),
        Ok(None)
    );

    let stride = 2 * 4;
    let mut changed = pixels;
    changed[stride..2 * stride].fill(7);
    assert_eq!(
        changed_rect_from_gl(2, 3, &mut target, &changed, false),
        Ok(Some((1, 2, 0, 2)))
    );
    assert_eq!(&target[stride..2 * stride], &changed[stride..2 * stride]);
}

#[cfg(test)]
#[test]
fn readback_capacity_is_released_after_a_large_surface_shrink() {
    let mib = 1024 * 1024;
    assert!(should_release_readback_capacity(48 * mib, 24 * mib));
    assert!(should_release_readback_capacity(48 * mib, 20 * mib));
    assert!(!should_release_readback_capacity(48 * mib, 32 * mib));
    assert!(!should_release_readback_capacity(512 * 1024, 128 * 1024));
}

#[cfg(test)]
#[test]
fn console_stream_redacts_sensitive_fields_and_bearer_tokens() {
    assert_eq!(
        redact_sensitive_console_text(
            r#"{"email":"person@example.com","access_token":"abc123","safe":"ok"} Bearer xyz987"#
        ),
        r#"{"email":"[REDACTED]","access_token":"[REDACTED]","safe":"ok"} Bearer [REDACTED]"#
    );
    let sanitized = redact_sensitive_console_text(
        r#"{"refreshToken":"rt-456","apiKey":"key-123"} Authorization: Basic dXNlcjpwYXNz"#,
    );
    assert!(!sanitized.contains("rt-456"));
    assert!(!sanitized.contains("key-123"));
    assert!(!sanitized.contains("dXNlcjpwYXNz"));
}

#[cfg(test)]
#[test]
fn console_stream_is_bounded_and_reports_dropped_events() {
    let page = Page {
        id: 7,
        ..Page::default()
    };
    page.inspecting.set(true);
    for index in 0..=CONSOLE_QUEUE_CAPACITY {
        page.queue_console_event(servo::ConsoleLogLevel::Log, &index.to_string());
    }
    let batch = page.take_console_events().expect("queued console events");
    assert_eq!(batch["view_id"], 7);
    assert_eq!(
        batch["events"].as_array().unwrap().len(),
        CONSOLE_QUEUE_CAPACITY
    );
    assert_eq!(batch["dropped"], 1);
    assert_eq!(batch["events"][0]["text"], "1");
}

#[cfg(test)]
#[test]
fn dirty_rectangle_reuses_unchanged_columns() {
    let mut target = vec![0; 3 * 4 * 4];
    let mut pixels = vec![0; target.len()];
    pixels[(4 + 1) * 4..(4 + 2) * 4].fill(9);
    assert_eq!(
        changed_rect_from_gl(4, 3, &mut target, &pixels, false),
        Ok(Some((1, 1 + 1, 1, 2)))
    );
    assert_eq!(&target[(4 + 1) * 4..(4 + 2) * 4], &[9, 9, 9, 9]);
}

fn cookie_json(cookie: &Cookie<'static>) -> Value {
    json!({
        "name": cookie.name(),
        "value": cookie.value(),
        "domain": cookie.domain(),
        "path": cookie.path(),
        "secure": cookie.secure().unwrap_or(false),
        "http_only": cookie.http_only().unwrap_or(false),
        "same_site": cookie.same_site().map(|value| value.to_string().to_ascii_lowercase()),
        "expires": cookie.expires_datetime().map(|time| time.unix_timestamp()),
        "max_age": cookie.max_age().map(|duration| duration.whole_seconds()),
        "partitioned": cookie.partitioned().unwrap_or(false),
    })
}

/// 构造待写入的 cookie：可以传入整串 Set-Cookie 文本，或用结构化字段逐项指定。
#[allow(clippy::too_many_arguments)]
fn build_cookie(
    raw: Option<String>,
    name: Option<String>,
    value: Option<String>,
    domain: Option<String>,
    path: Option<String>,
    secure: Option<bool>,
    http_only: Option<bool>,
    same_site: Option<String>,
    max_age: Option<i64>,
    expires: Option<i64>,
    partitioned: Option<bool>,
) -> Result<Cookie<'static>, String> {
    if let Some(raw) = raw {
        if name.is_some()
            || value.is_some()
            || domain.is_some()
            || path.is_some()
            || secure.is_some()
            || http_only.is_some()
            || same_site.is_some()
            || max_age.is_some()
            || expires.is_some()
            || partitioned.is_some()
        {
            return Err("cookie 字符串与结构化字段不能同时传入".to_string());
        }
        return Cookie::parse(raw)
            .map(Cookie::into_owned)
            .map_err(|error| format!("cookie 解析失败：{error}"));
    }
    let name = name.ok_or_else(|| "缺少 cookie 名称".to_string())?;
    if name.is_empty() {
        return Err("cookie 名称不能为空".to_string());
    }
    let mut builder = Cookie::build((name, value.unwrap_or_default()));
    if let Some(domain) = domain {
        builder = builder.domain(domain);
    }
    if let Some(path) = path {
        builder = builder.path(path);
    }
    if let Some(secure) = secure {
        builder = builder.secure(secure);
    }
    if let Some(http_only) = http_only {
        builder = builder.http_only(http_only);
    }
    if let Some(same_site) = same_site {
        let same_site = match same_site.to_ascii_lowercase().as_str() {
            "strict" => SameSite::Strict,
            "lax" => SameSite::Lax,
            "none" => SameSite::None,
            _ => return Err(format!("无效的 same_site：{same_site}")),
        };
        builder = builder.same_site(same_site);
    }
    if let Some(max_age) = max_age {
        builder = builder.max_age(cookie::time::Duration::seconds(max_age));
    }
    if let Some(expires) = expires {
        let expires = cookie::time::OffsetDateTime::from_unix_timestamp(expires)
            .map_err(|_| format!("无效的 expires：{expires}"))?;
        builder = builder.expires(expires);
    }
    if let Some(partitioned) = partitioned {
        builder = builder.partitioned(partitioned);
    }
    Ok(builder.build())
}

fn message(view_id: u32, value: Value) {
    if packet(view_id, 0, 0, value.to_string().as_bytes()).is_err() {
        // 父进程退出后管道失效，连同当前页面退出。
        std::process::exit(0);
    }
}

/// servo 0.9 之后 Cursor 拆成 Named/Image 两类，Python 侧按名字映射 Qt 光标。
fn cursor_shape(cursor: servo::Cursor) -> Value {
    match cursor {
        servo::Cursor::Named(named) => serde_json::to_value(named).unwrap_or(json!("Default")),
        // 自定义图片光标没有对应的 Qt 形状，退回默认箭头。
        servo::Cursor::Image(_) => json!("Default"),
    }
}

#[derive(Default)]
struct Page {
    paired_canvas: bool,
    quad_canvas: bool,
    script_group: Cell<u32>,
    shared_canvas: bool,
    id: u32,
    document: RefCell<Option<Url>>,
    remote: bool,
    ready: Cell<bool>,
    navigated: Cell<bool>,
    can_go_back: Cell<bool>,
    loading: Cell<bool>,
    pending_local_completion: Cell<bool>,
    dirty: Cell<bool>,
    context: RefCell<Option<Rc<dyn RenderingContext>>>,
    popups: Rc<RefCell<Vec<WebView>>>,
    controls: RefCell<controls::Controls>,
    inspecting: Cell<bool>,
    console_events: RefCell<VecDeque<Value>>,
    console_events_dropped: Cell<u64>,
    screen: Cell<Option<servo::ScreenGeometry>>,
    location: Rc<location::Location>,
}
struct PopupPage {
    parent: u32,
    pending: Weak<RefCell<Vec<WebView>>>,
}

impl Page {
    fn queue_console_event(&self, level: servo::ConsoleLogLevel, text: &str) {
        if !self.inspecting.get() {
            return;
        }
        let mut queue = self.console_events.borrow_mut();
        if queue.len() == CONSOLE_QUEUE_CAPACITY {
            queue.pop_front();
            self.console_events_dropped
                .set(self.console_events_dropped.get().saturating_add(1));
        }
        let bounded_text: String = text.chars().take(CONSOLE_TEXT_LIMIT).collect();
        queue.push_back(json!({
            "timestamp_ms": unix_time_ns() / 1_000_000,
            "level": format!("{level:?}"),
            "text": redact_sensitive_console_text(&bounded_text),
        }));
    }

    fn take_console_events(&self) -> Option<Value> {
        if !self.inspecting.get() {
            self.console_events.borrow_mut().clear();
            self.console_events_dropped.set(0);
            return None;
        }
        let mut queue = self.console_events.borrow_mut();
        if queue.is_empty() {
            return None;
        }
        let events: Vec<_> = queue.drain(..).collect();
        let dropped = self.console_events_dropped.replace(0);
        Some(json!({
            "event": "console_events",
            "view_id": self.id,
            "events": events,
            "dropped": dropped,
        }))
    }
}

impl WebViewDelegate for PopupPage {
    fn request_navigation(&self, view: WebView, request: NavigationRequest) {
        if request.url.as_str() == "about:blank" {
            // window.open() 可以先创建空窗口，再由脚本设置目标地址。
            request.allow();
            return;
        }
        let url = request.url.clone();
        request.deny();
        if let Some(pending) = self.pending.upgrade() {
            let mut pending = pending.borrow_mut();
            if let Some(index) = pending.iter().position(|popup| popup == &view) {
                pending.remove(index);
                if matches!(url.scheme(), "http" | "https") {
                    message(self.parent, json!({"event":"popup","url":url}));
                }
            }
        }
    }
}

impl WebViewDelegate for Page {
    fn request_navigation(&self, _: WebView, request: NavigationRequest) {
        let allowed = if self.remote {
            matches!(request.url.scheme(), "http" | "https")
                || request.url.as_str() == "about:blank"
        } else {
            self.document.borrow().as_ref() == Some(&request.url)
        };
        if allowed {
            request.allow();
        } else {
            request.deny();
        }
    }
    fn request_create_new(&self, _: WebView, request: servo::CreateNewWebViewRequest) {
        // 新窗口请求（target=_blank / window.open）只取 URL 交给 Python 开标签，
        // 弹出的 WebView 不渲染，仅保持存活以接收首次导航。
        let Some(context) = self.context.borrow().clone() else {
            return;
        };
        let view = request
            .builder(context)
            .delegate(Rc::new(PopupPage {
                parent: self.id,
                pending: Rc::downgrade(&self.popups),
            }))
            .build();
        if self.shared_canvas {
            view.hide();
        }
        let mut popups = self.popups.borrow_mut();
        if popups.len() >= 16 {
            popups.remove(0);
        }
        popups.push(view);
    }

    fn show_embedder_control(&self, _: WebView, control: servo::EmbedderControl) {
        self.controls.borrow_mut().show(self.id, control);
    }
    fn hide_embedder_control(&self, _: WebView, id: servo::EmbedderControlId) {
        self.controls.borrow_mut().hide(self.id, id);
    }

    fn request_permission(&self, _: WebView, request: servo::PermissionRequest) {
        if self.remote {
            self.controls.borrow_mut().permission(self.id, request);
        } else {
            request.deny();
        }
    }
    fn request_authentication(&self, _: WebView, request: servo::AuthenticationRequest) {
        if self.remote {
            self.controls.borrow_mut().authenticate(self.id, request);
        }
    }
    fn show_notification(&self, _: WebView, note: servo::Notification) {
        if self.remote {
            message(
                self.id,
                json!({"event":"notification","title":note.title,"body":note.body}),
            );
        }
    }
    fn notify_accessibility_tree_update(&self, _: WebView, update: servo::accesskit::TreeUpdate) {
        message(self.id, json!({"event":"accessibility","update":update}));
    }
    fn screen_geometry(&self, _: WebView) -> Option<servo::ScreenGeometry> {
        self.screen.get()
    }
    fn notify_media_session_event(&self, _: WebView, event: servo::MediaSessionEvent) {
        message(self.id, json!({"event":"media_session","value":event}));
    }
    fn notify_favicon_changed(&self, view: WebView) {
        let Some(image) = view.favicon() else {
            message(self.id, json!({"event":"favicon","empty":true}));
            return;
        };
        let format = match image.format {
            servo::PixelFormat::K8 => "k8",
            servo::PixelFormat::KA8 => "ka8",
            servo::PixelFormat::RGB8 => "rgb8",
            servo::PixelFormat::RGBA8 => "rgba8",
            servo::PixelFormat::BGRA8 => "bgra8",
        };
        let data = base64::engine::general_purpose::STANDARD.encode(image.data());
        message(
            self.id,
            json!({"event":"favicon","width":image.width,"height":image.height,"format":format,"data":data}),
        );
    }
    fn notify_pointer_lock_changed(&self, _: WebView, locked: bool) {
        message(self.id, json!({"event":"pointer_lock","value":locked}));
    }
    fn notify_fullscreen_state_changed(&self, _: WebView, fullscreen: bool) {
        message(self.id, json!({"event":"fullscreen","value":fullscreen}));
    }
    fn notify_status_text_changed(&self, _: WebView, text: Option<String>) {
        message(
            self.id,
            json!({"event":"status","text":text.unwrap_or_default()}),
        );
    }
    fn load_web_resource(&self, _: WebView, load: servo::WebResourceLoad) {
        if self.inspecting.get() {
            message(
                self.id,
                json!({"event":"diagnostic","level":"network","text":load.request().url.to_string()}),
            );
        }
    }
    fn notify_cursor_changed(&self, _: WebView, cursor: servo::Cursor) {
        message(
            self.id,
            json!({"event":"cursor","shape":cursor_shape(cursor)}),
        );
    }

    fn notify_new_frame_ready(&self, _: WebView) {
        self.dirty.set(true);
    }

    fn notify_history_changed(&self, _: WebView, entries: Vec<Url>, current: usize) {
        if !self.navigated.get() {
            return;
        }
        if let Some(url) = entries.get(current) {
            // 首次导航前的 about:blank 只是宿主初始化页面。
            let first = usize::from(entries.first().is_some_and(|u| u.as_str() == "about:blank"));
            self.can_go_back.set(self.remote && current > first);
            message(
                self.id,
                json!({"event":"url","url":url,"can_back":self.can_go_back.get(),
                           "can_forward":self.remote && current + 1 < entries.len()}),
            );
            if self.pending_local_completion.get() && self.document.borrow().as_ref() == Some(url) {
                self.pending_local_completion.set(false);
                message(self.id, json!({"event":"loaded","url":url,"ok":true}));
            }
        }
    }

    fn notify_page_title_changed(&self, _: WebView, title: Option<String>) {
        if self.navigated.get() {
            message(
                self.id,
                json!({"event":"title","title":title.unwrap_or_default()}),
            );
        }
    }

    fn notify_load_status_changed(&self, view: WebView, status: LoadStatus) {
        if self.navigated.get()
            && matches!(status, LoadStatus::Started | LoadStatus::HeadParsed)
            && !self.loading.replace(true)
        {
            self.controls.borrow_mut().clear(self.id);
            self.location.clear();
            message(self.id, json!({"event":"load_started"}));
        }
        if matches!(status, LoadStatus::Complete | LoadStatus::Stopped) {
            if !self.ready.replace(true) {
                message(
                    self.id,
                    json!({
                        "event":"ready",
                        "canvas":self.shared_canvas,
                        "composite_band":self.shared_canvas,
                        "shared_script_thread":self.shared_canvas,
                        "paired_canvas":self.paired_canvas,
                        "quad_canvas":self.quad_canvas,
                        "retained_scene":self.shared_canvas,
                        "scene_replay":self.shared_canvas,
                        "frame_budget":self.shared_canvas,
                        "retained_handoff":self.shared_canvas,
                        "retained_frontier":self.shared_canvas,
                        "sparse_canvas":self.shared_canvas,
                        "incremental_canvas":self.shared_canvas,
                        "settled_canvas":self.shared_canvas,
                        "stream_plan":self.shared_canvas && std::env::var("DRIFOX_STREAM_PLAN").as_deref() == Ok("1"),
                        "live_tail":self.shared_canvas && std::env::var("DRIFOX_STAGE17").as_deref() == Ok("1"),
                        "adaptive_rows":self.shared_canvas && std::env::var("DRIFOX_STAGE18").as_deref() == Ok("1"),
                        "scene_rows":self.shared_canvas && std::env::var("DRIFOX_STAGE19").as_deref() == Ok("1"),
                        "session_rows":self.shared_canvas && *SESSION_ROWS,
                        "compact_lines":self.shared_canvas && *COMPACT_LINES,
                        "script_batch":self.shared_canvas,
                        "iosurface":!self.shared_canvas && cfg!(target_os = "macos"),
                        "shared_texture": if self.shared_canvas || self.context.borrow().as_ref().is_some_and(|c| c.retains_back_buffer()) {
                            ""
                        } else if cfg!(target_os = "macos") {
                            "iosurface"
                        } else if cfg!(windows) {
                            "dxgi"
                        } else if cfg!(unix) {
                            "dmabuf"
                        } else {
                            ""
                        },
                    }),
                );
                return;
            }
            self.loading.set(false);
            // Servo 初始光标也是 Pointer；首次命中链接时可能没有变化通知。
            message(
                self.id,
                json!({"event":"cursor","shape":cursor_shape(view.cursor())}),
            );
            let url = view.url();
            // 多页同时加载时 Complete 可能先于该页的 history 通知。
            if !self.remote
                && status == LoadStatus::Complete
                && url.as_ref() != self.document.borrow().as_ref()
            {
                self.pending_local_completion.set(true);
                return;
            }
            self.pending_local_completion.set(false);
            message(
                self.id,
                json!({"event":"loaded", "url":url,
                           "ok":status == LoadStatus::Complete}),
            );
        }
    }

    fn show_console_message(&self, _: WebView, level: servo::ConsoleLogLevel, text: String) {
        self.queue_console_event(level, &text);
        if !self.remote {
            message(self.id, json!({"event":"console", "text":text}));
        }
    }

    fn notify_crashed(&self, _: WebView, reason: String, _: Option<String>) {
        message(self.id, json!({"event":"error", "text":reason}));
    }
}

fn js_value(value: JSValue) -> Value {
    match value {
        JSValue::Boolean(v) => json!(v),
        JSValue::Number(v) => json!(v),
        JSValue::String(v) => json!(v),
        JSValue::Array(v) => Value::Array(v.into_iter().map(js_value).collect()),
        JSValue::Object(v) => Value::Object(v.into_iter().map(|(k, v)| (k, js_value(v))).collect()),
        _ => Value::Null,
    }
}

fn parse_chart_svg(svg: &str) -> Result<resvg::usvg::Tree, Box<dyn Error>> {
    use resvg::usvg;
    use std::sync::OnceLock;
    static FONTS: OnceLock<Arc<usvg::fontdb::Database>> = OnceLock::new();
    if svg.len() > 8 * 1024 * 1024 {
        return Err("SVG exceeds chart size limit".into());
    }
    let mut options = usvg::Options::default();
    // 离线导出只接受文档内的数据，禁用文件路径解析。
    options.image_href_resolver.resolve_string = Box::new(|_, _| None);
    options.fontdb = FONTS
        .get_or_init(|| {
            let mut db = usvg::fontdb::Database::new();
            db.load_system_fonts();
            Arc::new(db)
        })
        .clone();
    Ok(usvg::Tree::from_str(svg, &options)?)
}

fn export_svg(svg: &str, background: [u8; 3]) -> Result<String, Box<dyn Error>> {
    use resvg::tiny_skia;
    let tree = parse_chart_svg(svg)?;
    let width = (tree.size().width() * 3.0).round() as u32;
    let height = (tree.size().height() * 3.0).round() as u32;
    if u64::from(width) * u64::from(height) > 32 * 1024 * 1024 {
        return Err("PNG exceeds chart pixel limit".into());
    }
    let mut image = tiny_skia::Pixmap::new(width, height).ok_or("Invalid chart size")?;
    image.fill(tiny_skia::Color::from_rgba8(
        background[0],
        background[1],
        background[2],
        255,
    ));
    resvg::render(
        &tree,
        tiny_skia::Transform::from_scale(3.0, 3.0),
        &mut image.as_mut(),
    );
    let png = image.encode_png()?;
    if png.len() > 6 * 1024 * 1024 {
        return Err("PNG exceeds chart transfer limit".into());
    }
    Ok(base64::engine::general_purpose::STANDARD.encode(png))
}

/// 读取 Windows 系统代理（Internet Settings）。环境变量未提供代理时作为兜底。
#[cfg(windows)]
fn system_proxy() -> Option<(String, String, String)> {
    use winapi::shared::minwindef::{DWORD, HKEY};
    use winapi::um::winnt::{KEY_READ, REG_DWORD, REG_SZ};
    use winapi::um::winreg::{HKEY_CURRENT_USER, RegCloseKey, RegOpenKeyExW, RegQueryValueExW};

    unsafe fn query_string(key: HKEY, name: &str) -> Option<String> {
        let name: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        let mut ty: DWORD = 0;
        let mut size: DWORD = 0;
        if RegQueryValueExW(
            key,
            name.as_ptr(),
            std::ptr::null_mut(),
            &mut ty,
            std::ptr::null_mut(),
            &mut size,
        ) != 0
            || ty != REG_SZ
            || size == 0
        {
            return None;
        }
        let mut buf = vec![0u16; (size as usize + 1) / 2];
        if RegQueryValueExW(
            key,
            name.as_ptr(),
            std::ptr::null_mut(),
            &mut ty,
            buf.as_mut_ptr().cast(),
            &mut size,
        ) != 0
        {
            return None;
        }
        let len = (size as usize / 2).saturating_sub(1);
        Some(String::from_utf16_lossy(&buf[..len]))
    }

    let normalize = |addr: &str| {
        let addr = addr.trim();
        if addr.contains("://") {
            addr.to_string()
        } else {
            format!("http://{addr}")
        }
    };

    unsafe {
        let subkey: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Internet Settings"
            .encode_utf16()
            .chain(Some(0))
            .collect();
        let mut key: HKEY = std::ptr::null_mut();
        if RegOpenKeyExW(HKEY_CURRENT_USER, subkey.as_ptr(), 0, KEY_READ, &mut key) != 0 {
            return None;
        }
        let mut enable: DWORD = 0;
        let mut ty: DWORD = 0;
        let mut size = std::mem::size_of::<DWORD>() as DWORD;
        let name: Vec<u16> = "ProxyEnable".encode_utf16().chain(Some(0)).collect();
        let rc = RegQueryValueExW(
            key,
            name.as_ptr(),
            std::ptr::null_mut(),
            &mut ty,
            (&mut enable as *mut DWORD).cast(),
            &mut size,
        );
        if rc != 0 || ty != REG_DWORD || enable == 0 {
            RegCloseKey(key);
            return None;
        }
        let server = query_string(key, "ProxyServer").unwrap_or_default();
        let override_ = query_string(key, "ProxyOverride").unwrap_or_default();
        RegCloseKey(key);
        if server.is_empty() {
            return None;
        }

        let mut http = String::new();
        let mut https = String::new();
        for part in server.split(';') {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            if let Some((scheme, addr)) = part.split_once('=') {
                match scheme.trim().to_ascii_lowercase().as_str() {
                    "http" => http = normalize(addr),
                    "https" => https = normalize(addr),
                    _ => {}
                }
            } else {
                let url = normalize(part);
                if http.is_empty() {
                    http = url.clone();
                }
                if https.is_empty() {
                    https = url;
                }
            }
        }
        let bypass = override_
            .split(';')
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .flat_map(|item| {
                if item.eq_ignore_ascii_case("<local>") {
                    vec![
                        "localhost".to_string(),
                        "127.0.0.1".to_string(),
                        "::1".to_string(),
                    ]
                } else {
                    vec![item.to_string()]
                }
            })
            .collect::<Vec<_>>()
            .join(",");
        Some((http, https, bypass))
    }
}

#[cfg(windows)]
fn font_preferences() -> servo::Preferences {
    let collection = dwrote::FontCollection::system();
    let family = ["Microsoft YaHei", "Noto Sans SC", "SimSun"]
        .iter()
        .find_map(|name| {
            collection
                .font_family_by_name(name)
                .ok()
                .flatten()?
                .family_name()
                .ok()
        });
    // Servo 的系统字体缓存以 DirectWrite 返回的本地化名称为键。
    servo::Preferences {
        fonts_default: family.unwrap_or_default(),
        ..servo::Preferences::default()
    }
}

struct HostView {
    native_rows: bool,
    frame_notice: bool,
    canvas: Option<Rc<canvas::Canvas>>,
    viewport: PhysicalSize<u32>,
    pending_damage: Option<DeviceIntRect>,
    band_token: u64,
    canvas_hz: f64,
    need_snapshot: bool,
    view: WebView,
    page: Rc<Page>,
    context: Rc<SoftwareRenderingContext>,
    engine: servo::Servo,
    user_content: Rc<servo::UserContentManager>,
    scripts: Vec<Rc<servo::UserScript>>,
    styles: Vec<Rc<servo::user_contents::UserStyleSheet>>,
    frames_paused: bool,
    awaiting_frame: bool,
    #[cfg(target_os = "macos")]
    surface_stream: Option<iosurface::SendRight>,
    #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
    surface_stream: Option<shared_surface::SendRight>,
    #[cfg(any(target_os = "macos", windows, all(unix, not(target_os = "macos"))))]
    surface_probe: bool,
    frame_buffer: Option<frame_buffer::FrameBuffer>,
    readback: Vec<u8>,
    frame_metrics: FrameMetrics,
    scale: f32,
    zoom: f32,
    focused: bool,
    dark_theme: Option<bool>,
    accessibility_active: bool,
}

#[cfg(target_os = "macos")]
fn connect_surface_stream(service: &str) -> Option<iosurface::SendRight> {
    iosurface::SendRight::connect(service)
}

#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
fn connect_surface_stream(service: &str) -> Option<shared_surface::SendRight> {
    shared_surface::SendRight::connect(service)
}

// 只有 WGL 仍在使用时才切换；显式软件档或 WARP 自身的错误直接返回。
#[cfg(any(windows, test))]
fn with_graphics_fallback<T, E: std::fmt::Debug>(
    mut initialize: impl FnMut() -> Result<T, E>,
    switch_to_warp: impl FnOnce() -> bool,
) -> Result<T, E> {
    match initialize() {
        Err(error) if switch_to_warp() => {
            eprintln!("Servo: WGL initialization failed ({error:?}); retrying with ANGLE");
            initialize()
        }
        result => result,
    }
}

#[cfg(test)]
#[test]
fn graphics_backend_retries_only_after_switching() {
    let success = with_graphics_fallback(|| Ok::<_, &str>(1), || panic!("unexpected switch"));
    assert_eq!(success, Ok(1));

    let mut attempts = [Err("pixel format"), Ok(2)].into_iter();
    assert_eq!(
        with_graphics_fallback(|| attempts.next().unwrap(), || true),
        Ok(2)
    );
    let mut attempts = [Err("WGL"), Err("WARP")].into_iter();
    assert_eq!(
        with_graphics_fallback(|| attempts.next().unwrap(), || true),
        Err::<(), _>("WARP")
    );
    let mut attempts = [Err("software initialization")].into_iter();
    assert_eq!(
        with_graphics_fallback(|| attempts.next().unwrap(), || false),
        Err::<(), _>("software initialization")
    );
}

// Qt 5 的 ANGLE 保留外部 D3D11 设备直到进程退出。独立页和画布分别
// 复用设备，最后一页关闭后不保留 GL 上下文和帧缓冲。
#[derive(Default)]
struct HostGraphics {
    canvases: Vec<Weak<canvas::Canvas>>,
    canvas_scratch: canvas::Readback,
    idle_release: idle_release::IdleRelease,
    #[cfg(windows)]
    device: Option<servo::SoftwareRenderingDevice>,
    // 硬件档的独立页与画布可能选中不同适配器，不能相互覆盖。
    #[cfg(windows)]
    canvas_device: Option<servo::SoftwareRenderingDevice>,
}

impl HostGraphics {
    // 本地 WARP 使用像素交付，不需要给 Qt 保留交换链前缓冲。
    // WGL 初始化失败后也会重走这里。硬件和远程页面仍支持共享纹理。
    #[cfg(windows)]
    fn use_retained_pixels(remote: bool) -> bool {
        !remote
            && std::env::var("DRIFOX_SERVO_GRAPHICS").as_deref() != Ok("accelerated")
            && surfman::Connection::new().is_ok_and(|c| c.gl_api() == surfman::GLApi::GLES)
    }

    fn create_context(&mut self, remote: bool) -> Result<SoftwareRenderingContext, Box<dyn Error>> {
        #[cfg(not(windows))]
        let _ = remote;
        let size = PhysicalSize::new(1, 1);
        #[cfg(windows)]
        if let Some(device) = &self.device {
            let context = if Self::use_retained_pixels(remote) {
                device
                    .create_retained_context(size)
                    .or_else(|_| device.create_context(size))
            } else {
                device.create_context(size)
            }
            .map_err(|e| format!("Servo graphics initialization: {e:?}"))?;
            context
                .make_current()
                .map_err(|e| format!("Servo context: {e:?}"))?;
            return Ok(context);
        }
        let initialize = || {
            #[cfg(windows)]
            let context = {
                let setting = std::env::var("DRIFOX_SERVO_GRAPHICS");
                let setting = setting.as_deref();
                // 硬件 ANGLE 档要求本地页面也用硬件 D3D11，才能与 Qt ANGLE 共享 DXGI 纹理。
                let accelerated = (remote || setting == Ok("accelerated")) && setting != Ok("warp");
                if accelerated {
                    SoftwareRenderingContext::new_accelerated(size).or_else(|err| {
                        eprintln!(
                            "Servo: accelerated surface failed ({err:?}), retrying default adapter"
                        );
                        SoftwareRenderingContext::new(size)
                    })
                } else if Self::use_retained_pixels(remote) {
                    SoftwareRenderingContext::new_retained(size)
                        .or_else(|_| SoftwareRenderingContext::new(size))
                } else {
                    SoftwareRenderingContext::new(size)
                }
            };
            #[cfg(not(windows))]
            let context = SoftwareRenderingContext::new(size);
            context.and_then(|context| {
                context.make_current()?;
                Ok(context)
            })
        };
        #[cfg(windows)]
        let context = with_graphics_fallback(
            initialize,
            surfman::wgl::connection::Connection::disable_after_initialization_failure,
        );
        #[cfg(not(windows))]
        let context = initialize();
        let context = context.map_err(|e| format!("Servo graphics initialization: {e:?}"))?;
        #[cfg(windows)]
        if context.gleam_gl_api().get_type() == gleam::gl::GlType::Gles {
            self.device = Some(context.rendering_device());
        }
        Ok(context)
    }
}

impl HostView {
    fn new(
        id: u32,
        remote: bool,
        engine: &servo::Servo,
        graphics: &mut HostGraphics,
        shared_canvas: bool,
        compact_canvas: bool,
        paired_canvas: bool,
        dense_canvas: bool,
        quad_canvas: bool,
        raster_canvas: bool,
        native_rows: bool,
    ) -> Result<Self, Box<dyn Error>> {
        let canvas = if shared_canvas
            && !remote
            && cfg!(any(target_os = "macos", windows, target_os = "linux"))
        {
            graphics.acquire_canvas(
                compact_canvas,
                if compact_canvas {
                    dense_canvas
                } else {
                    paired_canvas
                },
                compact_canvas && dense_canvas && quad_canvas,
                raster_canvas,
            )
        } else {
            None
        };
        let context = match &canvas {
            Some(canvas) => canvas.context.clone(),
            None => Rc::new(graphics.create_context(remote)?),
        };
        #[cfg(windows)]
        if remote {
            let gl = context.gleam_gl_api();
            eprintln!(
                "Servo graphics: {} / {}",
                gl.get_string(gleam::gl::RENDERER),
                gl.get_string(gleam::gl::VERSION)
            );
        }
        let mut location = location::Location::default();
        location.view = id;
        let target: Rc<dyn RenderingContext> = match &canvas {
            Some(group) => group.target.clone(),
            None => context.clone(),
        };
        let page = Rc::new(Page {
            location: Rc::new(location),
            document: RefCell::new(Some(Url::parse("about:blank")?)),
            remote,
            id,
            paired_canvas: !compact_canvas && canvas.as_ref().is_some_and(|c| c.lane.is_some()),
            quad_canvas: canvas.as_ref().is_some_and(|c| c.quad),
            script_group: Cell::new(0),
            shared_canvas: canvas.is_some(),
            context: RefCell::new(Some(target.clone())),
            ..Page::default()
        });
        let user_content = Rc::new(servo::UserContentManager::new(engine));
        let view = Self::build_webview(engine, target, &page, &user_content, 1.0, None);
        Ok(Self {
            native_rows: native_rows && cfg!(target_os = "macos"),
            frame_notice: false,
            canvas,
            viewport: PhysicalSize::new(1, 1),
            pending_damage: None,
            band_token: 0,
            canvas_hz: 0.0,
            need_snapshot: true,
            view,
            page,
            context,
            engine: engine.clone(),
            user_content,
            scripts: Vec::new(),
            styles: Vec::new(),
            frames_paused: false,
            awaiting_frame: false,
            #[cfg(target_os = "macos")]
            surface_stream: None,
            #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
            surface_stream: None,
            #[cfg(any(target_os = "macos", windows, all(unix, not(target_os = "macos"))))]
            surface_probe: false,
            frame_buffer: None,
            readback: Vec::new(),
            frame_metrics: FrameMetrics::new(),
            scale: 1.0,
            zoom: 1.0,
            focused: true,
            dark_theme: None,
            accessibility_active: false,
        })
    }
    fn build_webview(
        engine: &servo::Servo,
        context: Rc<dyn RenderingContext>,
        page: &Rc<Page>,
        user_content: &Rc<servo::UserContentManager>,
        scale: f32,
        initial_url: Option<Url>,
    ) -> WebView {
        let mut builder = WebViewBuilder::new(engine, context)
            .delegate(page.clone())
            .user_content_manager(user_content.clone())
            .hidpi_scale_factor(euclid::Scale::new(scale));
        if page.shared_canvas {
            builder = builder.local_script_group(page.script_group.get());
        }
        if let Some(url) = initial_url {
            builder = builder.url(url);
        }
        if page.remote {
            builder = builder.geolocation_delegate(page.location.clone());
        }
        builder.build()
    }
    // 本地页面不走前进/后退，而 Servo 的 `load` 会把旧文档留在会话历史里并保持其 pipeline
    // 存活；重复加载因此线性堆积。重建 WebView 并丢弃旧实例，让 `CloseWebView` 一起关闭
    // 旧浏览上下文中保留的所有 pipeline。
    fn replace_webview(&mut self, initial_url: Option<Url>) {
        if let Some(canvas) = &self.canvas {
            self.page.script_group.set(canvas.next_script_group());
        }
        let new_view = Self::build_webview(
            &self.engine,
            self.canvas
                .as_ref()
                .map(|canvas| canvas.target.clone())
                .unwrap_or_else(|| self.context.clone()),
            &self.page,
            &self.user_content,
            self.scale,
            initial_url,
        );
        let old_view = std::mem::replace(&mut self.view, new_view);
        self.band_token = 0;
        if let Some(canvas) = &self.canvas {
            old_view.hide();
            canvas.invalidate();
        }
        drop(old_view);
        self.page.popups.borrow_mut().clear();
        self.view.set_page_zoom(self.zoom);
        self.view.set_focused(self.focused);
        if let Some(dark) = self.dark_theme {
            self.view.notify_theme_change(if dark {
                servo::Theme::Dark
            } else {
                servo::Theme::Light
            });
        }
        if self.accessibility_active {
            self.view.set_accessibility_active(true);
        }
        if self.frames_paused {
            self.view.hide();
        }
        self.page.dirty.set(true);
    }
    fn command(&mut self, command: Command) -> Result<(), Box<dyn Error>> {
        let view = &self.view;
        let page = &self.page;
        let engine = &self.engine;
        let view_id = page.id;
        match command {
            Command::DevtoolsReply { .. }
            | Command::Close
            | Command::CreateView { .. }
            | Command::CloseView
            | Command::MemoryReport { .. }
            | Command::DebugStats { .. }
            | Command::GetPrefs { .. }
            | Command::SetPrefs { .. } => {}
            Command::PauseFrames { paused } => {
                self.frames_paused = paused;
                if let Some(canvas) = &self.canvas {
                    canvas.invalidate();
                    self.pending_damage = None;
                }
                if paused {
                    self.need_snapshot = true;
                    // Hidden pages no longer need a full-size readback buffer, frame map, or
                    // software surface. Drop their CPU-side pixel storage immediately.
                    // 共享纹理仍可能由 Qt 使用，暂停期间也必须等到它的回执。
                    self.awaiting_frame &= self.canvas.is_some() || self.using_iosurface();
                    self.readback = Vec::new();
                    self.frame_buffer = None;
                    if self.canvas.is_none() {
                        view.resize(PhysicalSize::new(1, 1));
                    }
                }
                // 隐藏视图让 Servo 停掉动画、把定时器下限降到 1s、display list 跳过绘制。
                // 与 frames_paused 是同一处状态切换，不另设标志：两者语义都是「本页不可见」。
                // 两个分支都置脏：set_hidden 只提交 display list，不碰本宿主的 page.dirty，
                // 恢复时靠这一位触发回读，否则隐藏期间的内容变化不会上屏。
                page.dirty.set(true);
                // 共享画布在分区提交时统一显隐，避免先后生成两份根显示列表。
                if self.canvas.is_none() {
                    if paused {
                        view.hide();
                    } else {
                        view.show();
                    }
                }
            }
            Command::FrameBuffer {
                name,
                capacity,
                generation,
            } => {
                self.frame_buffer = frame_buffer::FrameBuffer::open(&name, capacity, generation);
                if self.canvas.is_some() && capacity > 0 {
                    self.need_snapshot = true;
                    self.pending_damage = Some(view.viewport_rect());
                    page.dirty.set(true);
                } else if self.context.retains_back_buffer() {
                    self.need_snapshot = true;
                    // 调整尺寸时映射可能先到。新容量与当前视口不匹配时，
                    // 等下一次绘制再交付，避免把旧尺寸的画面写入新映射。
                    let size = self.context.size();
                    if capacity == size.width as usize * size.height as usize * 4 {
                        page.dirty.set(true);
                    }
                }
            }
            #[cfg(any(target_os = "macos", windows, all(unix, not(target_os = "macos"))))]
            Command::SurfaceStream { service } => {
                if self.canvas.is_some() || self.context.retains_back_buffer() {
                    if service.is_some() {
                        message(view_id, json!({"event":"surface_failed"}));
                    }
                    return Ok(());
                }
                let previous = self.using_iosurface();
                self.surface_stream = service.as_deref().and_then(connect_surface_stream);
                if previous != self.using_iosurface() {
                    // 避免启动期间或回退前的另一种传输方式混入本轮统计。
                    self.frame_metrics.samples.clear();
                    self.frame_metrics.unchanged_frames = 0;
                }
                self.surface_probe = false;
                if self.surface_stream.is_some() {
                    self.readback = Vec::new();
                    self.frame_buffer = None;
                } else if service.is_some() {
                    message(view_id, json!({"event":"surface_failed"}));
                }
                page.dirty.set(true);
            }
            #[cfg(any(target_os = "macos", windows, all(unix, not(target_os = "macos"))))]
            Command::SurfaceProbe { enabled } => self.surface_probe = enabled,
            Command::Presented => self.awaiting_frame = false,
            Command::CompositeBand {
                offset,
                extent,
                token,
            } => {
                let Some(canvas) = &self.canvas else {
                    return Ok(());
                };
                if !view.set_shared_band(offset, extent) {
                    message(view_id, json!({"event":"band_rejected","token":token}));
                    return Ok(());
                }
                // 在合成器确认新变换前，不给旧像素附上新序号。同色区域也要回执。
                self.band_token = token;
                self.need_snapshot = true;
                self.pending_damage = Some(view.viewport_rect());
                canvas.wait_for_band();
                page.dirty.set(true);
            }
            Command::Load { url, zoom } => {
                let allowed = if page.remote {
                    matches!(url.scheme(), "http" | "https")
                } else {
                    url.scheme() == "file"
                };
                if !allowed && url.as_str() != "about:blank" {
                    message(view_id, json!({"event":"loaded","url":url,"ok":false}));
                    return Ok(());
                }
                page.pending_local_completion.set(false);
                page.navigated.set(true);
                *page.document.borrow_mut() = Some(url.clone());
                self.zoom = zoom.unwrap_or(1.0).clamp(0.25, 5.0);
                if page.remote {
                    view.set_page_zoom(self.zoom);
                    view.load(url);
                } else {
                    self.replace_webview(Some(url));
                }
            }
            Command::ControlReply { key, value } => page.controls.borrow_mut().answer(key, value),
            Command::Composition { state, data } => {
                // Python 侧协议是 {state, data}；servo 0.9 起改用 ImeEvent 枚举。
                let event = match state {
                    CompositionPhase::Start => servo::ImeEvent::Update(String::new(), None),
                    CompositionPhase::Update => servo::ImeEvent::Update(data, None),
                    CompositionPhase::End => servo::ImeEvent::Commit(data),
                };
                view.notify_input_event(InputEvent::Ime(event));
            }
            Command::SetTheme { dark } => {
                self.dark_theme = Some(dark);
                view.notify_theme_change(if dark {
                    servo::Theme::Dark
                } else {
                    servo::Theme::Light
                })
            }
            Command::Touch {
                phase,
                id,
                x,
                y,
                pen,
            } => {
                let pointer = if pen {
                    servo::TouchPointerType::Pen
                } else {
                    servo::TouchPointerType::Touch
                };
                let event = servo::TouchEvent::new(
                    phase,
                    servo::TouchId(id),
                    DevicePoint::new(x, y).into(),
                    pointer,
                );
                view.notify_input_event(InputEvent::Touch(event));
            }
            Command::Accessibility { active } => {
                self.accessibility_active = active;
                view.set_accessibility_active(active);
            }
            Command::AccessibilityAction { action } => {
                if view.accesskit_tree_id().is_some() {
                    engine.forward_accessibility_action(action);
                }
            }
            Command::Geometry {
                size,
                available,
                rect,
                refresh_hz,
            } => {
                if let Some(hz) = refresh_hz {
                    if page.remote {
                        view.set_refresh_rate(hz);
                    } else if self.canvas.is_some() {
                        self.canvas_hz = if (23.0..=360.0).contains(&hz) {
                            hz
                        } else {
                            0.0
                        };
                    }
                }
                page.screen.set(Some(servo::ScreenGeometry {
                    size: servo::DeviceIntSize::new(size[0], size[1]),
                    available_size: servo::DeviceIntSize::new(available[0], available[1]),
                    window_rect: DeviceIntRect::from_origin_and_size(
                        DeviceIntPoint::new(rect[0], rect[1]),
                        servo::DeviceIntSize::new(rect[2], rect[3]),
                    ),
                }));
            }
            Command::Inspector { enabled } => {
                page.inspecting.set(enabled);
                if !enabled {
                    page.console_events.borrow_mut().clear();
                    page.console_events_dropped.set(0);
                }
            }
            Command::ExitFullscreen => view.exit_fullscreen(),
            Command::MediaAction { action } => view.notify_media_session_action_event(action),
            Command::UserContent { scripts, styles } => {
                if let Some(manager) = view.user_content_manager() {
                    for script in self.scripts.drain(..) {
                        manager.remove_script(script);
                    }
                    for style in self.styles.drain(..) {
                        manager.remove_stylesheet(style);
                    }
                    for source in scripts {
                        let script = Rc::new(servo::UserScript::from(source));
                        manager.add_script(script.clone());
                        self.scripts.push(script);
                    }
                    for source in styles {
                        let style = Rc::new(servo::user_contents::UserStyleSheet::new(
                            source,
                            Url::parse("about:blank")?,
                        ));
                        manager.add_stylesheet(style.clone());
                        self.styles.push(style);
                    }
                }
            }
            Command::ClearHistory => view.clear_session_history(),
            Command::Position { key, position } => page.location.answer(key, position),
            Command::SiteData { id } => {
                let sites: Vec<_> = engine.site_data_manager().site_data(servo::StorageType::all()).iter()
                    .map(|s| json!({"name": s.name(), "cookies": s.storage_types().contains(servo::StorageType::Cookies),
                        "local": s.storage_types().contains(servo::StorageType::Local),
                        "session": s.storage_types().contains(servo::StorageType::Session)})).collect();
                message(view_id, json!({"event":"result","id":id,"value":sites}));
            }
            Command::ClearSiteData { site, id } => {
                engine
                    .site_data_manager()
                    .clear_site_data(&[&site], servo::StorageType::all());
                message(view_id, json!({"event":"result","id":id,"value":true}));
            }
            Command::CacheEntries { id } => {
                let urls: Vec<_> = engine
                    .network_manager()
                    .cache_entries()
                    .iter()
                    .map(|e| e.key().to_owned())
                    .collect();
                message(view_id, json!({"event":"result","id":id,"value":urls}));
            }
            Command::ClearCache => engine.network_manager().clear_cache(),
            Command::SetOnline { online } => engine.network_manager().set_online_state(online),
            Command::Back => {
                if page.can_go_back.get() && view.can_go_back() {
                    view.go_back(1);
                }
            }
            Command::Forward => {
                if page.remote && view.can_go_forward() {
                    view.go_forward(1);
                }
            }
            Command::SetZoom { factor } => {
                if factor.is_finite() {
                    let zoom = factor.clamp(0.25, 5.0);
                    self.zoom = zoom;
                    view.set_page_zoom(zoom);
                }
            }
            Command::Reload => view.reload(),
            Command::OutlineSvg { svg, id } => {
                let outlined = if page.remote {
                    None
                } else {
                    parse_chart_svg(&svg).ok().and_then(|tree| {
                        let xml = tree.to_string(&resvg::usvg::WriteOptions::default());
                        (xml.len() <= 8 * 1024 * 1024)
                            .then(|| base64::engine::general_purpose::STANDARD.encode(xml))
                    })
                };
                message(view_id, json!({"event":"result","id":id,"value":outlined}));
            }
            Command::Resize {
                width,
                height,
                scale,
            } => {
                if width == 0
                    || height == 0
                    || u64::from(width) * u64::from(height) > 32 * 1024 * 1024
                    || self
                        .canvas
                        .as_ref()
                        .is_some_and(|c| !c.accepts(PhysicalSize::new(width, height)))
                    || !scale.is_finite()
                    || scale <= 0.0
                {
                    return Err("Invalid viewport".into());
                }
                let required = width as usize * height as usize * 4;
                if should_release_readback_capacity(self.readback.capacity(), required) {
                    // Vec::resize keeps its old capacity on smaller viewports. Release a
                    // high-water allocation once it is at least twice the current frame.
                    self.readback = Vec::new();
                }
                self.scale = scale;
                view.set_hidpi_scale_factor(euclid::Scale::new(scale));
                self.need_snapshot |= self.viewport != PhysicalSize::new(width, height);
                self.viewport = PhysicalSize::new(width, height);
                if let Some(canvas) = &self.canvas {
                    canvas.invalidate();
                } else {
                    view.resize(self.viewport);
                }
            }
            Command::ZoomPage { factor } => {
                if factor.is_finite() && factor > 0.0 {
                    let zoom = (view.page_zoom() * factor).clamp(0.4, 8.0);
                    self.zoom = zoom;
                    view.set_page_zoom(zoom);
                }
            }
            Command::Focus { focused } => {
                self.focused = focused;
                view.set_focused(focused);
            }
            Command::EvaluateBatch { scripts } => view.run_javascript_batch(scripts),
            Command::Evaluate {
                script,
                silent: true,
                ..
            } => view.run_javascript_batch(vec![script]),
            Command::Evaluate { script, id, .. } => {
                view.evaluate_javascript(script, move |result| {
                    message(
                        view_id,
                        json!({"event":"result","id":id,"value":result.ok().map(js_value)}),
                    );
                });
            }
            Command::GetCookies { url, source, id } => {
                let source = match source.as_deref() {
                    None | Some("http") => servo::CookieSource::HTTP,
                    Some("non_http") => servo::CookieSource::NonHTTP,
                    Some(other) => {
                        eprintln!("Servo: get_cookies rejected (invalid source: {other})");
                        message(view_id, json!({"event":"result","id":id,"value":null}));
                        return Ok(());
                    }
                };
                // 异步版本：同步接口在渲染线程上阻塞等回复，会卡住当前帧。
                // CookieSource::HTTP 不过滤 HttpOnly，登录态 cookie 需要它。
                engine
                    .site_data_manager()
                    .cookies_for_url_async(url, source, move |cookies| {
                        let list: Vec<Value> = cookies.iter().map(cookie_json).collect();
                        message(view_id, json!({"event":"result","id":id,"value":list}));
                    });
            }
            Command::SetCookie {
                url,
                cookie,
                name,
                value,
                domain,
                path,
                secure,
                http_only,
                same_site,
                max_age,
                expires,
                partitioned,
                id,
            } => match build_cookie(
                cookie,
                name,
                value,
                domain,
                path,
                secure,
                http_only,
                same_site,
                max_age,
                expires,
                partitioned,
            ) {
                Ok(cookie) => {
                    let callback: Box<dyn FnOnce()> = Box::new(move || {
                        message(view_id, json!({"event":"result","id":id,"value":true}));
                    });
                    engine
                        .site_data_manager()
                        .set_cookie_for_url(url, cookie, Some(callback));
                }
                Err(error) => {
                    eprintln!("Servo: set_cookie rejected ({error})");
                    message(view_id, json!({"event":"result","id":id,"value":false}));
                }
            },
            Command::DeleteCookie {
                url,
                name,
                domain,
                path,
                id,
            } => {
                if name.is_empty() {
                    eprintln!("Servo: delete_cookie rejected (empty name)");
                    message(view_id, json!({"event":"result","id":id,"value":false}));
                    return Ok(());
                }
                let mut builder = Cookie::build((name, "")).removal();
                if let Some(domain) = domain {
                    builder = builder.domain(domain);
                }
                if let Some(path) = path {
                    builder = builder.path(path);
                }
                let callback: Box<dyn FnOnce()> = Box::new(move || {
                    message(view_id, json!({"event":"result","id":id,"value":true}));
                });
                engine
                    .site_data_manager()
                    .set_cookie_for_url(url, builder.build(), Some(callback));
            }
            Command::ClearCookies { id } => {
                let callback: Box<dyn FnOnce()> = Box::new(move || {
                    message(view_id, json!({"event":"result","id":id,"value":true}));
                });
                engine.site_data_manager().clear_cookies(Some(callback));
            }
            Command::ClearSessionCookies { id } => {
                let callback: Box<dyn FnOnce()> = Box::new(move || {
                    message(view_id, json!({"event":"result","id":id,"value":true}));
                });
                engine
                    .site_data_manager()
                    .clear_session_cookies(Some(callback));
            }
            Command::Screenshot { id } => {
                view.take_screenshot(None, move |result| match result {
                    Ok(image) => {
                        message(view_id, json!({"event":"screenshot","id":id}));
                        if packet(view_id, image.width(), image.height(), image.as_raw()).is_err() {
                            std::process::exit(0);
                        }
                    }
                    Err(_) => message(view_id, json!({"event":"result","id":id,"value":null})),
                });
            }
            Command::ExportSvg {
                svg,
                background,
                id,
            } => {
                let result = if page.remote {
                    Err("SVG export requires a local chart".into())
                } else {
                    export_svg(&svg, background)
                };
                match result {
                    Ok(png) => message(
                        view_id,
                        json!({"event":"result","id":id,"value":{"png":png}}),
                    ),
                    Err(error) => message(
                        view_id,
                        json!({"event":"result","id":id,"value":{"error":error.to_string()}}),
                    ),
                }
            }
            Command::Move { x, y, movement } => {
                let mut event = MouseMoveEvent::new(DevicePoint::new(x, y).into());
                event.movement = movement;
                view.notify_input_event(InputEvent::MouseMove(event));
            }
            Command::Button { x, y, button, down } => {
                let action = if down {
                    MouseButtonAction::Down
                } else {
                    MouseButtonAction::Up
                };
                view.notify_input_event(InputEvent::MouseButton(MouseButtonEvent::new(
                    action,
                    MouseButton::from(button),
                    DevicePoint::new(x, y).into(),
                )));
            }
            Command::Wheel { x, y, dx, dy } => {
                view.notify_input_event(InputEvent::Wheel(WheelEvent::new(
                    WheelDelta {
                        x: dx,
                        y: dy,
                        z: 0.0,
                        mode: WheelMode::DeltaPixel,
                    },
                    DevicePoint::new(x, y).into(),
                    Modifiers::empty(),
                )));
            }
            Command::Key {
                key,
                code,
                paste_text,
                down,
                repeat,
                ctrl,
                shift,
                alt,
                meta,
            } => {
                if let Ok(key) = key.parse::<Key>() {
                    let state = if down { KeyState::Down } else { KeyState::Up };
                    let mut event = KeyboardEvent::from_state_and_key(state, key);
                    if let Some(code) = code.and_then(|name| name.parse().ok()) {
                        event.event.code = code;
                    }
                    event.paste_text = paste_text;
                    event.event.repeat = repeat;
                    event.event.modifiers.set(Modifiers::CONTROL, ctrl);
                    event.event.modifiers.set(Modifiers::SHIFT, shift);
                    event.event.modifiers.set(Modifiers::ALT, alt);
                    event.event.modifiers.set(Modifiers::META, meta);
                    view.notify_input_event(InputEvent::Keyboard(event));
                }
            }
        }
        Ok(())
    }
    fn using_iosurface(&self) -> bool {
        #[cfg(target_os = "macos")]
        return self.surface_stream.is_some();
        #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
        return self.surface_stream.is_some();
    }

    fn shared_texture_kind(&self) -> Option<&'static str> {
        if !self.using_iosurface() {
            return None;
        }
        #[cfg(target_os = "macos")]
        return Some("iosurface");
        #[cfg(windows)]
        return Some("dxgi");
        #[cfg(all(unix, not(target_os = "macos")))]
        return Some("dmabuf");
    }

    fn paint(&mut self, scratch: &mut canvas::Readback) -> Result<(), Box<dyn Error>> {
        if !self.frames_paused && !self.awaiting_frame && self.page.dirty.replace(false) {
            let metrics_enabled = self.frame_metrics.enabled;
            let context = &self.context;
            context
                .make_current()
                .map_err(|e| format!("Servo context: {e:?}"))?;
            context.prepare_for_rendering();
            let paint_started = metrics_enabled.then(Instant::now);
            let damage = self.view.paint_with_damage();
            let servo_paint_ns =
                paint_started.map_or(0, |started| started.elapsed().as_nanos() as u64);
            let size = context.size();
            // `prepare_for_rendering` binds Servo's current framebuffer. Rebind after painting
            // because page rendering may leave another framebuffer selected.
            context.prepare_for_rendering();
            if context.retains_back_buffer() {
                // 首帧、恢复和更换映射都要重建完整基准，不能只交付本次变化。
                let rect = if self.need_snapshot {
                    self.view.viewport_rect()
                } else if let Some(rect) = damage {
                    rect
                } else {
                    self.frame_metrics.record_unchanged();
                    return Ok(());
                };
                let target = context.clone();
                return scratch.publish(
                    &*target,
                    &Cell::new(servo_paint_ns),
                    self,
                    rect,
                    #[cfg(target_os = "macos")]
                    None,
                );
            }
            #[cfg(target_os = "macos")]
            if let Some(stream) = &self.surface_stream {
                // 仅在长卡片切换可见带时检查左上角的标记。
                let probe_started = (metrics_enabled && self.surface_probe).then(Instant::now);
                let pixel = self.surface_probe.then(|| {
                    let mut rgba = [0; 4];
                    context.gleam_gl_api().read_pixels_into_buffer(
                        0,
                        size.height as i32 - 1,
                        1,
                        1,
                        gleam::gl::RGBA,
                        gleam::gl::UNSIGNED_BYTE,
                        &mut rgba,
                    );
                    rgba
                });
                let readback_ns =
                    probe_started.map_or(0, |start| start.elapsed().as_nanos() as u64);
                let present_started = metrics_enabled.then(Instant::now);
                if context
                    .present_iosurface()
                    .is_ok_and(|surface| stream.send_surface(surface.0.create_mach_port()))
                {
                    self.awaiting_frame = true;
                    let mut event = json!({
                        "event":"surface_frame", "width":size.width, "height":size.height,
                        "pixel":pixel,
                    });
                    if metrics_enabled {
                        event["sent_at_unix_ns"] = json!(unix_time_ns());
                    }
                    message(self.page.id, event);
                    if let Some(start) = present_started {
                        let sample = FrameSample {
                            servo_paint_ns,
                            readback_ns,
                            surface_present_ns: start.elapsed().as_nanos() as u64,
                            ..Default::default()
                        };
                        if let Some(summary) = self.frame_metrics.record(self.page.id, sample) {
                            message(self.page.id, summary);
                        }
                    }
                } else {
                    self.surface_stream = None;
                    message(self.page.id, json!({"event":"surface_failed"}));
                }
                return Ok(());
            }
            #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
            if let Some(stream) = &self.surface_stream {
                let probe_started = (metrics_enabled && self.surface_probe).then(Instant::now);
                let pixel = self.surface_probe.then(|| {
                    let mut rgba = [0; 4];
                    context.gleam_gl_api().read_pixels_into_buffer(
                        0,
                        size.height as i32 - 1,
                        1,
                        1,
                        gleam::gl::RGBA,
                        gleam::gl::UNSIGNED_BYTE,
                        &mut rgba,
                    );
                    rgba
                });
                let readback_ns =
                    probe_started.map_or(0, |start| start.elapsed().as_nanos() as u64);
                let present_started = metrics_enabled.then(Instant::now);
                let frame = context
                    .present_shared_surface()
                    .ok()
                    .and_then(|surface| stream.publish(surface));
                if let Some(frame) = frame {
                    self.awaiting_frame = true;
                    let mut event = json!({
                        "event": "surface_frame",
                        "width": size.width,
                        "height": size.height,
                        "pixel": pixel,
                    });
                    #[cfg(windows)]
                    {
                        event["handle"] = json!(frame.handle);
                    }
                    #[cfg(all(unix, not(target_os = "macos")))]
                    {
                        event["fourcc"] = json!(frame.fourcc);
                        event["stride"] = json!(frame.stride);
                        event["offset"] = json!(frame.offset);
                        event["modifier"] = json!(frame.modifier);
                    }
                    if metrics_enabled {
                        event["sent_at_unix_ns"] = json!(unix_time_ns());
                    }
                    message(self.page.id, event);
                    if let Some(start) = present_started {
                        let sample = FrameSample {
                            servo_paint_ns,
                            readback_ns,
                            surface_present_ns: start.elapsed().as_nanos() as u64,
                            ..Default::default()
                        };
                        if let Some(summary) = self.frame_metrics.record(self.page.id, sample) {
                            message(self.page.id, summary);
                        }
                    }
                } else {
                    self.surface_stream = None;
                    message(self.page.id, json!({"event":"surface_failed"}));
                }
                return Ok(());
            }
            let width = size.width as usize;
            let height = size.height as usize;
            let len = width
                .checked_mul(height)
                .and_then(|value| value.checked_mul(4));
            if let Some(len) = len {
                self.readback.resize(len, 0);
                let gl = context.gleam_gl_api();
                let readback_started = metrics_enabled.then(Instant::now);
                gl.read_pixels_into_buffer(
                    0,
                    0,
                    size.width as i32,
                    size.height as i32,
                    gleam::gl::RGBA,
                    gleam::gl::UNSIGNED_BYTE,
                    &mut self.readback,
                );
                let readback_ns =
                    readback_started.map_or(0, |started| started.elapsed().as_nanos() as u64);
                if gl.get_error() == gleam::gl::NO_ERROR {
                    let compare_started = metrics_enabled.then(Instant::now);
                    let publication = self
                        .frame_buffer
                        .as_mut()
                        .map_or(FramePublish::Unavailable, |buffer| {
                            buffer.publish_from_gl(size.width, size.height, &self.readback)
                        });
                    let dirty_compare_ns =
                        compare_started.map_or(0, |started| started.elapsed().as_nanos() as u64);
                    match publication {
                        FramePublish::Unchanged => {
                            self.frame_metrics.record_unchanged();
                        }
                        FramePublish::Published {
                            first_row,
                            end_row,
                            first_col,
                            end_col,
                        } => {
                            let mut event = json!({
                                "event":"frame",
                                "width":size.width,
                                "height":size.height,
                                "generation":self.frame_buffer.as_ref().map_or(0, |buffer| buffer.generation()),
                                "first_row":first_row,
                                "end_row":end_row,
                                "first_col":first_col,
                                "end_col":end_col,
                            });
                            if metrics_enabled {
                                event["sent_at_unix_ns"] = json!(unix_time_ns());
                            }
                            let ipc_started = metrics_enabled.then(Instant::now);
                            message(self.page.id, event);
                            let ipc_send_ns = ipc_started
                                .map_or(0, |started| started.elapsed().as_nanos() as u64);
                            if let Some(summary) = self.frame_metrics.record(
                                self.page.id,
                                FrameSample {
                                    servo_paint_ns,
                                    readback_ns,
                                    dirty_compare_ns,
                                    ipc_send_ns,
                                    surface_present_ns: 0,
                                    dirty_rows: (end_row - first_row) as u64,
                                    dirty_pixels: ((end_row - first_row) * (end_col - first_col))
                                        as u64,
                                },
                            ) {
                                message(self.page.id, summary);
                            }
                            self.awaiting_frame = true;
                        }
                        FramePublish::Unavailable => {
                            let ipc_started = metrics_enabled.then(Instant::now);
                            packet_rows(self.page.id, size.width, size.height, &self.readback)?;
                            let ipc_send_ns = ipc_started
                                .map_or(0, |started| started.elapsed().as_nanos() as u64);
                            if let Some(summary) = self.frame_metrics.record(
                                self.page.id,
                                FrameSample {
                                    servo_paint_ns,
                                    readback_ns,
                                    dirty_compare_ns,
                                    ipc_send_ns,
                                    surface_present_ns: 0,
                                    dirty_rows: size.height as u64,
                                    dirty_pixels: (size.width as u64) * (size.height as u64),
                                },
                            ) {
                                message(self.page.id, summary);
                            }
                            self.awaiting_frame = true;
                        }
                    }
                }
            }
            context.present();
        }
        Ok(())
    }
}

#[derive(Default)]
struct DebugServer {
    next: Cell<u64>,
    connections: RefCell<BTreeMap<u64, servo::AllowOrDenyRequest>>,
}

impl servo::ServoDelegate for DebugServer {
    fn notify_devtools_server_started(&self, port: u16, _: String) {
        message(0, json!({"event":"devtools_started","port":port}));
    }
    fn request_devtools_connection(&self, request: servo::AllowOrDenyRequest) {
        let key = self.next.get() + 1;
        self.next.set(key);
        self.connections.borrow_mut().insert(key, request);
        message(0, json!({"event":"devtools_connection","id":key}));
    }
}

/// 把 JSON 覆盖项合并进 Servo Preferences；未知字段或类型不符时报错且不改动原值。
fn apply_pref_overrides(
    preferences: &mut servo::Preferences,
    overrides: &serde_json::Map<String, Value>,
) -> Result<Vec<String>, String> {
    if overrides.is_empty() {
        return Ok(Vec::new());
    }
    let mut base =
        serde_json::to_value(&*preferences).map_err(|e| format!("偏好序列化失败: {e}"))?;
    let map = base
        .as_object_mut()
        .ok_or_else(|| "偏好序列化结果不是对象".to_string())?;
    for key in overrides.keys() {
        if !map.contains_key(key) {
            return Err(format!(
                "未知偏好 {key}（可用 --dump-prefs 查看全部可配置项）"
            ));
        }
    }
    let mut applied = Vec::with_capacity(overrides.len());
    for (key, value) in overrides {
        map.insert(key.clone(), value.clone());
        applied.push(key.clone());
    }
    *preferences = serde_json::from_value(base).map_err(|e| format!("偏好覆盖无效: {e}"))?;
    Ok(applied)
}

/// 读取偏好覆盖：DRIFOX_SERVO_PREFS（JSON 字符串或文件路径）、--prefs <文件>、
/// --prefs-json <JSON>；后面的来源覆盖前面的。
fn load_pref_overrides(args: &[String]) -> Result<serde_json::Map<String, Value>, String> {
    let mut overrides = serde_json::Map::new();
    let mut merge = |text: &str, source: &str| -> Result<(), String> {
        let value: Value =
            serde_json::from_str(text).map_err(|e| format!("{source} 不是有效 JSON: {e}"))?;
        let object = value
            .as_object()
            .ok_or_else(|| format!("{source} 必须是 JSON 对象"))?;
        for (key, value) in object {
            overrides.insert(key.clone(), value.clone());
        }
        Ok(())
    };
    if let Ok(raw) = std::env::var("DRIFOX_SERVO_PREFS") {
        let raw = raw.trim();
        if !raw.is_empty() {
            if raw.starts_with('{') {
                merge(raw, "DRIFOX_SERVO_PREFS")?;
            } else {
                let text = std::fs::read_to_string(raw)
                    .map_err(|e| format!("读取 DRIFOX_SERVO_PREFS 文件 {raw} 失败: {e}"))?;
                merge(&text, raw)?;
            }
        }
    }
    let mut index = 0;
    while index < args.len() {
        let flag = args[index].as_str();
        if flag == "--prefs" || flag == "--prefs-json" {
            let value = args
                .get(index + 1)
                .ok_or_else(|| format!("{flag} 缺少参数"))?;
            if flag == "--prefs" {
                let text = std::fs::read_to_string(value)
                    .map_err(|e| format!("读取偏好文件 {value} 失败: {e}"))?;
                merge(&text, value)?;
            } else {
                merge(value, "--prefs-json")?;
            }
            index += 2;
        } else {
            index += 1;
        }
    }
    Ok(overrides)
}

fn build_preferences(
    args: &[String],
    remote: bool,
    debug_port: Option<u16>,
) -> Result<servo::Preferences, String> {
    #[cfg(windows)]
    let mut preferences = font_preferences();
    #[cfg(not(windows))]
    let mut preferences = servo::Preferences::default();
    // 本地可视化在现有脚本沙箱内按需创建 WebGL2 上下文。WebGPU 和设备权限仍限远程页。
    preferences.dom_webgl2_enabled = true;
    preferences.dom_pointer_lock_enabled = remote;
    preferences.dom_intersection_observer_enabled = remote;
    preferences.dom_offscreen_canvas_enabled = remote;
    preferences.dom_fontface_enabled = remote;
    preferences.dom_visual_viewport_enabled = remote;
    preferences.dom_indexeddb_enabled = remote;
    preferences.layout_css_backdrop_filter_enabled = remote;
    preferences.dom_exec_command_enabled = remote;
    preferences.dom_webgpu_enabled = remote;
    preferences.dom_geolocation_enabled = remote;
    preferences.dom_notification_enabled = remote;
    // 现代网页常用的 CSS 能力（映射到 stylo prefs）。
    preferences.layout_css_aspect_ratio_enabled = true;
    preferences.layout_css_columns_enabled = remote;
    preferences.layout_css_container_queries_enabled = true;
    preferences.layout_css_font_variations_enabled = true;
    preferences.layout_css_webkit_text_fill_color_enabled = true;
    preferences.layout_css_writing_mode_enabled = true;
    preferences.layout_css_anchor_positioning_enabled = remote;
    preferences.layout_css_ellipse_corners_enabled = remote;
    // 现代网页常用的 DOM 能力（script 侧已实现）。
    preferences.dom_serviceworker_enabled = remote;
    preferences.dom_adoptedstylesheet_enabled = remote;
    // Element.animate() 未暴露时调用会抛 TypeError 中断整段脚本（如 3D 场景卡在加载遮罩）。
    preferences.dom_web_animations_enabled = remote;
    preferences.mathml_core_enabled = remote;
    preferences.viewport_meta_enabled = remote;
    preferences.network_http_disk_cache_enabled = remote;
    preferences.dom_allow_scripts_to_close_windows = remote;
    preferences.dom_allow_preloading_module_descendants = remote;
    preferences.dom_script_asynch = remote;
    preferences.dom_servoparser_async_html_tokenizer_enabled = remote;
    preferences.media_glvideo_enabled = remote;
    // Servo 已实现 IntersectionObserver，但默认关闭；GitHub 等站点依赖它加载懒加载区块。
    preferences.dom_intersection_observer_enabled = true;
    preferences.accessibility_enabled = true;
    // 会话历史会把旧页面 pipeline 留在内存里供前进/后退即时恢复，Servo 默认最多 20 份活页面。
    // 内置浏览器等远程页按整页体量太重，收紧到 8 步：更早的条目仍可后退，但 trim_history 已把
    // 其 pipeline 淘汰成待重载，退到那里会整页重载。本地页靠重建 WebView 已不保留历史。
    preferences.session_history_max_length = if remote { 8 } else { 0 };
    if !remote {
        // 卡片脚本的 DOM 生命周期短，不让空闲块与上一个大文档的分配门槛长驻。
        preferences.js_mem_gc_empty_chunk_count_min = 0;
        preferences.js_mem_gc_malloc_threshold_base_mb = 12;
        preferences.js_mem_gc_urgent_threshold_mb = 6;
        preferences.js_mem_gc_high_frequency_heap_growth_max = 180;
    }
    if let Some(port) = debug_port {
        preferences.devtools_server_enabled = true;
        preferences.devtools_server_listen_address = format!("127.0.0.1:{port}");
    }
    if remote {
        // 外部网页沿用启动环境的 HTTP CONNECT 代理；本地消息渲染不经过代理。
        let env_proxy = |key: &str| {
            std::env::var(key.to_ascii_lowercase())
                .or_else(|_| std::env::var(key))
                .unwrap_or_default()
        };
        let mut http_proxy = env_proxy("HTTP_PROXY");
        let mut https_proxy = env_proxy("HTTPS_PROXY");
        let mut bypass = env_proxy("NO_PROXY");
        if http_proxy.is_empty() && https_proxy.is_empty() {
            #[cfg(windows)]
            if let Some((http, https, no_proxy)) = system_proxy() {
                http_proxy = http;
                https_proxy = https;
                if bypass.is_empty() {
                    bypass = no_proxy;
                }
            }
        }
        preferences.network_http_proxy_uri = http_proxy;
        preferences.network_https_proxy_uri = https_proxy;
        preferences.network_http_no_proxy = format!("localhost,127.0.0.1,::1,{bypass}");
    }
    if args.iter().any(|arg| arg == "--transparent") {
        preferences.shell_background_color_rgba = [0.0; 4];
    }
    let overrides = load_pref_overrides(args)?;
    let applied = apply_pref_overrides(&mut preferences, &overrides)?;
    if !applied.is_empty() {
        eprintln!(
            "Servo: 应用偏好覆盖 {} 项: {}",
            applied.len(),
            applied.join(", ")
        );
    }
    Ok(preferences)
}

fn run() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().collect();
    let remote = args.get(1).map(String::as_str) == Some("--remote");
    let debug_port = if remote {
        std::env::var("DRIFOX_SERVO_DEVTOOLS_PORT")
            .ok()
            .and_then(|p| p.parse::<u16>().ok())
            .filter(|p| *p > 0)
    } else {
        None
    };
    let preferences = build_preferences(&args, remote, debug_port)?;
    if args.iter().any(|arg| arg == "--dump-prefs") {
        println!("{}", serde_json::to_string_pretty(&preferences)?);
        return Ok(());
    }
    init_output()?;
    let (tx, rx) = mpsc::channel();
    let waker = Waker {
        tx: tx.clone(),
        queued: Default::default(),
    };
    std::thread::spawn(move || {
        for line in io::stdin().lock().lines().map_while(Result::ok) {
            match serde_json::from_str(&line) {
                Ok(cmd) => {
                    if tx.send(Event::Command(cmd)).is_err() {
                        return;
                    }
                }
                Err(err) => eprintln!("Invalid host command: {err}"),
            }
        }
        let _ = tx.send(Event::Command(Request {
            view_id: 0,
            command: Command::Close,
        }));
    });
    // GStreamer 的 downloadbuffer 用 g_get_user_cache_dir() 放临时文件；低完整性宿主
    // 写不进默认的 INetCache，改指向 profile 内的可写目录（需在 GStreamer 初始化前设置）。
    if std::env::var_os("XDG_CACHE_HOME").is_none() {
        let cache_dir = std::env::var_os("DRIFOX_SERVO_PROFILE")
            .map(|profile| std::path::PathBuf::from(profile).join("tmp"))
            .or_else(|| std::env::var_os("TEMP").map(std::path::PathBuf::from));
        if let Some(cache_dir) = cache_dir {
            let _ = std::fs::create_dir_all(&cache_dir);
            unsafe { std::env::set_var("XDG_CACHE_HOME", &cache_dir) };
        }
    }
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let opts = servo::Opts {
        storage_directory: std::env::var_os("DRIFOX_SERVO_PROFILE").map(Into::into),
        ..servo::Opts::default()
    };
    let builder = ServoBuilder::default().preferences(preferences);
    if let Some(profile) = &opts.storage_directory {
        for store in ["clientstorage", "cachestorage"] {
            std::fs::create_dir_all(profile.join(store).join("default_v1"))
                .map_err(|e| format!("无法创建 Servo 存储目录 {}（{e}）", profile.display()))?;
        }
    }
    let engine = builder
        .opts(opts)
        .event_loop_waker(Box::new(waker.clone()))
        .build();
    let debug_server = Rc::new(DebugServer::default());
    if debug_port.is_some() {
        engine.set_delegate(debug_server.clone());
    }
    let shared = args.iter().any(|arg| arg == "--shared");
    let mut graphics = HostGraphics::default();
    let mut views = BTreeMap::new();
    let mut retired_documents = 0u64;
    if !shared {
        views.insert(
            0,
            HostView::new(
                0,
                remote,
                &engine,
                &mut graphics,
                false,
                false,
                false,
                false,
                false,
                false,
                false,
            )?,
        );
    }
    let mut queued = None;
    let mut batched = 0;
    let direct_ack = shared && std::env::var("DRIFOX_STAGE17").as_deref() == Ok("1");
    let mut ack_count = 0u64;
    let mut animation_deadline = None;
    loop {
        let event = if let Some(event) = queued.take() {
            event
        } else if views
            .values()
            .any(|v| !v.frames_paused && v.view.animating())
        {
            // 纯回执不会重启动画的等候窗口。连续收到回执也必须准时交回事件循环。
            let period = Duration::from_millis(16);
            let timeout = if direct_ack {
                let due = animation_deadline.get_or_insert_with(|| Instant::now() + period);
                due.saturating_duration_since(Instant::now())
            } else {
                period
            };
            match rx.recv_timeout(timeout) {
                Ok(ev) => ev,
                Err(mpsc::RecvTimeoutError::Timeout) => Event::Wake,
                Err(_) => break,
            }
        } else if graphics.idle_release.pending {
            // 来自任何页面的输入或唤醒都优先。只有连续空闲时才归还一次，不设周期定时器。
            match rx.recv_timeout(idle_release::QUIET) {
                Ok(ev) => ev,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    // 帧映射和可见像素仍由前端持有。这里只释放同步读回已用完的暂存区。
                    graphics.canvas_scratch = canvas::Readback::default();
                    for view in views.values_mut() {
                        if !view.page.remote && !view.awaiting_frame {
                            view.readback = Vec::new();
                        }
                    }
                    graphics.idle_release.flush();
                    continue;
                }
                Err(_) => break,
            }
        } else {
            rx.recv()?
        };
        // Qt 已完成拷贝时，仅解除该分区的背压。积压损伤、重排和脚本唤醒仍走原顺序。
        if direct_ack
            && let Event::Command(Request {
                view_id,
                command: Command::Presented,
            }) = &event
            && let Some(view) = views.get_mut(view_id)
            && view.awaiting_frame
            && view.pending_damage.is_none()
            && !view.page.dirty.get()
            && view
                .canvas
                .as_ref()
                .is_some_and(|canvas| canvas.can_release_frame())
            && animation_deadline.is_none_or(|due| Instant::now() < due)
        {
            view.awaiting_frame = false;
            ack_count += 1;
            continue;
        }
        animation_deadline = None;
        let layout_command = canvas::can_batch(&event, &views);
        match event {
            Event::Wake => waker.queued.store(false, Ordering::Release),
            Event::Command(Request { view_id, command }) => match command {
                Command::Close => break,
                Command::DevtoolsReply { key, allow } => {
                    if let Some(request) = debug_server.connections.borrow_mut().remove(&key) {
                        if allow {
                            request.allow();
                        } else {
                            request.deny();
                        }
                    }
                }
                Command::MemoryReport { id } => {
                    let callback = servo_base::generic_channel::GenericCallback::<
                        servo::profile_traits::mem::MemoryReportResult,
                    >::new(move |result| {
                        let event = match result {
                            Ok(report) => {
                                let results: Vec<Value> = report
                                    .results
                                    .iter()
                                    .map(|process| {
                                        json!({
                                            "pid": process.pid,
                                            "is_main_process": process.is_main_process,
                                            "reports": process
                                                .reports
                                                .iter()
                                                .map(|report| json!({
                                                    "path": report.path,
                                                    "kind": format!("{:?}", report.kind),
                                                    "size": report.size,
                                                }))
                                                .collect::<Vec<_>>(),
                                        })
                                    })
                                    .collect();
                                json!({"event":"memory_report","id":id,"results":results})
                            }
                            Err(error) => {
                                json!({"event":"memory_report","id":id,"error":format!("{error:?}")})
                            }
                        };
                        message(view_id, event);
                    });
                    match callback {
                        Ok(callback) => engine.create_memory_report(callback),
                        Err(error) => message(
                            view_id,
                            json!({"event":"memory_report","id":id,"error":format!("{error:?}")}),
                        ),
                    }
                }
                Command::DebugStats { id } => {
                    let view_stats: Vec<Value> = views
                        .values()
                        .map(|view| {
                            let page = &view.page;
                            let size = view.canvas.as_ref().map_or_else(||view.context.size(), |c| c.target.size());
                            json!({
                                "view_id": page.id,
                                "remote": page.remote,
                                "shared_canvas": page.shared_canvas,
                                "script_group": page.script_group.get(),
                                "retained_scene": view.view.retained_scene_stats(),
                                "script_frames": view.view.shared_frame_stats(),
                                "engine_byte_reuse": view.view.shared_byte_stats(),
                                "canvas_capacity": view.canvas.as_ref().map_or(0, |canvas| canvas.capacity()),
                                "canvas_admission_limit": view.canvas.as_ref().map_or(0, |canvas| canvas.admission_limit()),
                                "surface_owner": views.values().find(|peer| match (&peer.canvas, &view.canvas) {
                                    (Some(a), Some(b)) => Rc::ptr_eq(&a.target, &b.target),
                                    (None, None) => Rc::ptr_eq(&peer.context, &view.context),
                                    _ => false,
                                }).map(|peer| peer.page.id),
                                "canvas_size": [size.width, size.height],
                                "raster_canvas": view.canvas.as_ref().is_some_and(|c| c.isolated),
                                "verified_native_reads": view.canvas.as_ref().map(|canvas| canvas.verified_rows.get()),
                                "viewport": [view.view.viewport_rect().min.x, view.view.viewport_rect().min.y, view.view.viewport_rect().width(), view.view.viewport_rect().height()],
                                "paused": view.frames_paused,
                                "awaiting_frame": view.awaiting_frame,
                                "iosurface": view.using_iosurface(),
                                "shared_texture": view.shared_texture_kind(),
                                "readback_bytes": view.readback.len(),
                                "frame_buffer_bytes": view
                                    .frame_buffer
                                    .as_ref()
                                    .map_or(0, |buffer| buffer.capacity()),
                                "popups": page.popups.borrow().len(),
                                "document": page
                                    .document
                                    .borrow()
                                    .as_ref()
                                    .map(|url| url.as_str().to_string()),
                                "zoom": view.zoom,
                                "scale": view.scale,
                                "scripts": view.scripts.len(),
                                "styles": view.styles.len(),
                            })
                        })
                        .collect();
                    message(
                        view_id,
                        json!({
                            "event": "result",
                            "id": id,
                            "value": {
                                "pid": std::process::id(),
                                "gpu_stats": canvas::gpu_stats(),
                                "retired_documents": retired_documents,
                                "canvas_scratch_bytes": graphics.canvas_scratch.bytes(),
                                "direct_acks": ack_count,
                                "allocator_idle": [graphics.idle_release.requests, graphics.idle_release.batches, graphics.idle_release.released],
                                "surface_count": graphics.surface_count(),
                                "canvas_count": graphics.canvases.iter().filter(|c| c.strong_count() > 0).count(),
                                "views": view_stats,
                            },
                        }),
                    );
                }
                Command::GetPrefs { id } => {
                    let value = serde_json::to_value(&*servo::prefs::get()).unwrap_or(Value::Null);
                    message(view_id, json!({"event":"result","id":id,"value":value}));
                }
                Command::SetPrefs { id, prefs } => {
                    let mut current = (*servo::prefs::get()).clone();
                    match apply_pref_overrides(&mut current, &prefs) {
                        Ok(applied) => {
                            servo::prefs::set(current);
                            message(
                                view_id,
                                json!({"event":"result","id":id,"value":{"applied":applied}}),
                            );
                        }
                        Err(error) => message(
                            view_id,
                            json!({"event":"result","id":id,"value":{"error":error}}),
                        ),
                    }
                }
                Command::CreateView {
                    canvas,
                    compact_canvas,
                    paired_canvas,
                    dense_canvas,
                    quad_canvas,
                    raster_canvas,
                    native_rows,
                    frame_notice,
                } if shared && view_id != 0 => {
                    if let std::collections::btree_map::Entry::Vacant(entry) = views.entry(view_id)
                    {
                        match HostView::new(
                            view_id,
                            remote,
                            &engine,
                            &mut graphics,
                            canvas,
                            compact_canvas,
                            paired_canvas,
                            dense_canvas,
                            quad_canvas,
                            raster_canvas,
                            native_rows,
                        ) {
                            Ok(mut view) => {
                                view.frame_notice =
                                    frame_notice && !remote && view.canvas.is_some();
                                entry.insert(view);
                            }
                            Err(error) => {
                                message(view_id, json!({"event":"error","text":error.to_string()}))
                            }
                        }
                    }
                }
                Command::CloseView if shared => {
                    if let Some(removed) = views.remove(&view_id) {
                        if let Some(canvas) = &removed.canvas {
                            removed.view.hide();
                            canvas.member_closed();
                        }
                        drop(removed);
                        retired_documents += 1;
                        graphics.idle_release.request(true);
                    }
                }
                command => {
                    if let Some(view) = views.get_mut(&view_id) {
                        let previous = view.view.id();
                        let parked = !view.frames_paused
                            && matches!(command, Command::PauseFrames { paused: true });
                        if let Err(error) = view.command(command) {
                            message(view_id, json!({"event":"error","text":error.to_string()}));
                        }
                        if shared && !view.page.remote {
                            if previous != view.view.id() {
                                retired_documents += 1;
                                graphics.idle_release.request(true);
                            } else if parked {
                                graphics.idle_release.request(true);
                            }
                        }
                    }
                }
            },
        }
        // 映射、尺寸与暂停通常成组抵达。只合并已到达的布局命令，
        // 不跨越输入、脚本、唤醒或回执，也不为了凑批延迟当前帧。
        if layout_command && batched < 15 {
            queued = rx.try_recv().ok();
            if queued
                .as_ref()
                .is_some_and(|next| canvas::can_batch(next, &views))
            {
                batched += 1;
                continue;
            }
        }
        batched = 0;
        engine.spin_event_loop();
        graphics.paint_canvases(&mut views)?;
        for view in views.values_mut().filter(|v| v.canvas.is_none()) {
            view.paint(&mut graphics.canvas_scratch)?;
        }
        for view in views.values().filter(|v| v.page.inspecting.get()) {
            if let Some(events) = view.page.take_console_events() {
                message(view.page.id, events);
            }
        }
    }
    Ok(())
}

#[test]
fn pref_overrides_apply_and_reject_unknown_keys() {
    let mut preferences = servo::Preferences::default();
    let mut overrides = serde_json::Map::new();
    overrides.insert("thread_pool_webrender_workers_max".into(), json!(1));
    overrides.insert("dom_fontface_enabled".into(), json!(true));
    let applied = apply_pref_overrides(&mut preferences, &overrides).unwrap();
    assert_eq!(applied.len(), 2);
    assert!(
        applied
            .iter()
            .any(|key| key == "thread_pool_webrender_workers_max")
    );
    assert_eq!(preferences.thread_pool_webrender_workers_max, 1);
    assert!(preferences.dom_fontface_enabled);

    let mut unknown = serde_json::Map::new();
    unknown.insert("no_such_pref".into(), json!(true));
    assert!(apply_pref_overrides(&mut preferences, &unknown).is_err());

    let mut wrong_type = serde_json::Map::new();
    wrong_type.insert("thread_pool_webrender_workers_max".into(), json!("many"));
    assert!(apply_pref_overrides(&mut preferences, &wrong_type).is_err());
    assert_eq!(preferences.thread_pool_webrender_workers_max, 1);
}

#[test]
fn pref_overrides_parse_from_cli_json() {
    let args = vec![
        "drifox-servo-host".to_string(),
        "--prefs-json".to_string(),
        r#"{"js_mem_max":64}"#.to_string(),
    ];
    let overrides = load_pref_overrides(&args).unwrap();
    assert_eq!(overrides.get("js_mem_max"), Some(&json!(64)));
}

fn main() {
    if let Err(error) = run() {
        eprintln!("{error}");
        std::process::exit(1);
    }
}
