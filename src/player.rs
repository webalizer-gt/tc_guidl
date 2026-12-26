//! Embedded video player based on libmpv.
//!
//! libmpv is loaded at runtime, so the app still starts without it (the
//! preview then falls back to an external VLC/mpv). Frames are rendered with
//! mpv's software render API into a pixel buffer, which works the same way on
//! Linux and Windows and does not depend on the GPU driver.
//!
//! - Linux: `libmpv.so.2` from the distribution (e.g. `sudo apt install libmpv2`)
//! - Windows: `libmpv-2.dll` next to `tc_guidl.exe`

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::mpsc::{Receiver, Sender, channel, sync_channel};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use libloading::Library;
use slint::{Rgba8Pixel, SharedPixelBuffer};

// ------------------------------------------------------------------ libmpv ABI

type Handle = c_void;
type RenderContext = c_void;
type Callback = Option<unsafe extern "C" fn(*mut c_void)>;

#[repr(C)]
struct RenderParam {
    kind: c_int,
    data: *mut c_void,
}

#[repr(C)]
struct Event {
    event_id: c_int,
    error: c_int,
    reply_userdata: u64,
    data: *mut c_void,
}

#[repr(C)]
struct EventProperty {
    name: *const c_char,
    format: c_int,
    data: *mut c_void,
}

#[repr(C)]
struct EventEndFile {
    reason: c_int,
    error: c_int,
}

const RENDER_PARAM_INVALID: c_int = 0;
const RENDER_PARAM_API_TYPE: c_int = 1;
const RENDER_PARAM_SW_SIZE: c_int = 17;
const RENDER_PARAM_SW_FORMAT: c_int = 18;
const RENDER_PARAM_SW_STRIDE: c_int = 19;
const RENDER_PARAM_SW_POINTER: c_int = 20;
const RENDER_UPDATE_FRAME: u64 = 1;

const EVENT_NONE: c_int = 0;
const EVENT_SHUTDOWN: c_int = 1;
const EVENT_END_FILE: c_int = 7;
const EVENT_FILE_LOADED: c_int = 8;
const EVENT_PROPERTY_CHANGE: c_int = 22;
const END_FILE_REASON_ERROR: c_int = 4;

const FORMAT_FLAG: c_int = 3;
const FORMAT_DOUBLE: c_int = 5;

const PROP_TIME_POS: u64 = 1;
const PROP_DURATION: u64 = 2;
const PROP_PAUSE: u64 = 3;
const PROP_EOF: u64 = 4;
const PROP_IDLE: u64 = 5;

/// Largest frame that is rendered; the preview panel is never bigger.
const MAX_FRAME: (u32, u32) = (1280, 720);

struct Api {
    create: unsafe extern "C" fn() -> *mut Handle,
    initialize: unsafe extern "C" fn(*mut Handle) -> c_int,
    terminate_destroy: unsafe extern "C" fn(*mut Handle),
    set_option_string: unsafe extern "C" fn(*mut Handle, *const c_char, *const c_char) -> c_int,
    command: unsafe extern "C" fn(*mut Handle, *mut *const c_char) -> c_int,
    set_property: unsafe extern "C" fn(*mut Handle, *const c_char, c_int, *mut c_void) -> c_int,
    observe_property: unsafe extern "C" fn(*mut Handle, u64, *const c_char, c_int) -> c_int,
    wait_event: unsafe extern "C" fn(*mut Handle, f64) -> *mut Event,
    set_wakeup_callback: unsafe extern "C" fn(*mut Handle, Callback, *mut c_void),
    error_string: unsafe extern "C" fn(c_int) -> *const c_char,
    render_context_create: unsafe extern "C" fn(*mut *mut RenderContext, *mut Handle, *mut RenderParam) -> c_int,
    render_context_set_update_callback: unsafe extern "C" fn(*mut RenderContext, Callback, *mut c_void),
    render_context_update: unsafe extern "C" fn(*mut RenderContext) -> u64,
    render_context_render: unsafe extern "C" fn(*mut RenderContext, *mut RenderParam) -> c_int,
    render_context_free: unsafe extern "C" fn(*mut RenderContext),
    // Keeps the function pointers above valid.
    _lib: Library,
    // Bundled Vulkan loader, if it had to be loaded; must outlive libmpv.
    _vulkan: Option<Library>,
}

impl Api {
    fn load() -> Result<Self> {
        let exe_dir = std::env::current_exe().ok().and_then(|p| p.parent().map(PathBuf::from));
        let names: &[&str] = if cfg!(windows) {
            &["libmpv-2.dll", "mpv-2.dll", "mpv-1.dll"]
        } else {
            &["libmpv.so.2", "libmpv.so.1", "libmpv.so"]
        };
        // Next to the executable first, then the system search path.
        let candidates = names
            .iter()
            .filter_map(|n| exe_dir.as_ref().map(|d| d.join(n)))
            .filter(|p| p.is_file())
            .map(|p| p.into_os_string())
            .chain(names.iter().map(|n| (*n).into()));

        let vulkan = if cfg!(windows) { Self::load_vulkan(exe_dir.as_deref()) } else { None };

        // The first error is the useful one: for a DLL that exists next to the
        // executable it usually means that one of its dependencies is missing.
        let mut first_error = None;
        for candidate in candidates {
            // SAFETY: loading libmpv only runs its (side effect free) initialisers.
            match unsafe { Library::new(candidate.as_os_str()) } {
                Ok(lib) => return Self::from_library(lib, vulkan),
                Err(e) => {
                    first_error.get_or_insert(format!("{}: {e}", PathBuf::from(&candidate).display()));
                }
            }
        }
        if cfg!(windows) && vulkan.is_none() && unsafe { Library::new("vulkan-1.dll") }.is_err() {
            bail!("vulkan-1.dll is missing (neither installed with the graphics driver nor in the vulkan folder)");
        }
        Err(anyhow!("libmpv could not be loaded ({})", first_error.unwrap_or_default()))
    }

    /// The Windows builds of libmpv link against the Vulkan loader
    /// (`vulkan-1.dll`), which comes with the graphics driver. Without it (e.g. in
    /// a VM) libmpv does not load at all, although software rendering needs no
    /// Vulkan. In that case the loader bundled in `vulkan\` is loaded first:
    /// Windows then resolves libmpv's import to that already loaded module. It is
    /// kept out of the executable's folder so that it never shadows the system's.
    fn load_vulkan(exe_dir: Option<&std::path::Path>) -> Option<Library> {
        // SAFETY: the Vulkan loader has no side effects when loaded.
        if unsafe { Library::new("vulkan-1.dll") }.is_ok() {
            return None;
        }
        let bundled = exe_dir?.join("vulkan").join("vulkan-1.dll");
        // SAFETY: as above.
        unsafe { Library::new(bundled.as_os_str()) }.ok()
    }

    fn from_library(lib: Library, vulkan: Option<Library>) -> Result<Self> {
        macro_rules! sym {
            ($name:literal) => {
                // SAFETY: the signatures match libmpv's client.h / render.h.
                *unsafe { lib.get($name) }.map_err(|e| anyhow!("libmpv: {} missing: {e}", $name))?
            };
        }
        Ok(Self {
            create: sym!("mpv_create"),
            initialize: sym!("mpv_initialize"),
            terminate_destroy: sym!("mpv_terminate_destroy"),
            set_option_string: sym!("mpv_set_option_string"),
            command: sym!("mpv_command"),
            set_property: sym!("mpv_set_property"),
            observe_property: sym!("mpv_observe_property"),
            wait_event: sym!("mpv_wait_event"),
            set_wakeup_callback: sym!("mpv_set_wakeup_callback"),
            error_string: sym!("mpv_error_string"),
            render_context_create: sym!("mpv_render_context_create"),
            render_context_set_update_callback: sym!("mpv_render_context_set_update_callback"),
            render_context_update: sym!("mpv_render_context_update"),
            render_context_render: sym!("mpv_render_context_render"),
            render_context_free: sym!("mpv_render_context_free"),
            _lib: lib,
            _vulkan: vulkan,
        })
    }

    fn error(&self, code: c_int) -> String {
        // SAFETY: mpv_error_string returns a static string for every code.
        unsafe { CStr::from_ptr((self.error_string)(code)) }.to_string_lossy().into_owned()
    }
}

// ------------------------------------------------------------------ public API

#[derive(Debug, Clone, Default, PartialEq)]
pub struct State {
    pub position: f64,
    pub duration: f64,
    pub paused: bool,
    pub eof: bool,
    /// No file loaded.
    pub idle: bool,
}

pub enum Update {
    Frame(SharedPixelBuffer<Rgba8Pixel>),
    State(State),
    Error(String),
}

enum Command {
    Load(String),
    TogglePause,
    Pause,
    Seek(f64),
    Stop,
    Resize(u32, u32),
    Quit,
}

/// Wakes the player thread; signalled by mpv callbacks and by new commands.
#[derive(Default)]
struct Wake {
    pending: Mutex<bool>,
    cond: Condvar,
}

impl Wake {
    fn notify(&self) {
        *self.pending.lock().unwrap() = true;
        self.cond.notify_one();
    }

    fn wait(&self) {
        let mut pending = self.pending.lock().unwrap();
        while !*pending {
            pending = self.cond.wait_timeout(pending, Duration::from_millis(250)).unwrap().0;
            if !*pending {
                break; // periodic wake-up as a safety net
            }
        }
        *pending = false;
    }
}

unsafe extern "C" fn wake_callback(data: *mut c_void) {
    // SAFETY: `data` points to the `Wake` owned by the player thread, which
    // outlives the mpv handle and render context.
    unsafe { &*(data as *const Wake) }.notify();
}

/// Handle to the player thread. Cheap to share; commands are queued.
pub struct Player {
    commands: Sender<Command>,
    wake: Arc<Wake>,
}

impl Player {
    /// Loads libmpv and starts the player thread. `on_update` is called from
    /// that thread for every new frame and state change.
    pub fn start(on_update: impl Fn(Update) + Send + 'static) -> Result<Self> {
        let (commands, rx) = channel();
        let wake = Arc::new(Wake::default());
        let (ready_tx, ready_rx) = sync_channel(1);
        let thread_wake = wake.clone();
        std::thread::Builder::new()
            .name("mpv".into())
            .spawn(move || match Mpv::new(thread_wake) {
                Ok(mpv) => {
                    let _ = ready_tx.send(Ok(()));
                    mpv.run(rx, on_update);
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                }
            })?;
        ready_rx.recv().map_err(|_| anyhow!("mpv thread died"))??;
        Ok(Self { commands, wake })
    }

    fn send(&self, cmd: Command) {
        let _ = self.commands.send(cmd);
        self.wake.notify();
    }

    pub fn load(&self, url: impl Into<String>) {
        self.send(Command::Load(url.into()));
    }

    pub fn toggle_pause(&self) {
        self.send(Command::TogglePause);
    }

    pub fn pause(&self) {
        self.send(Command::Pause);
    }

    pub fn seek(&self, seconds: f64) {
        self.send(Command::Seek(seconds));
    }

    pub fn stop(&self) {
        self.send(Command::Stop);
    }

    /// Size of the video area in physical pixels.
    pub fn resize(&self, width: u32, height: u32) {
        self.send(Command::Resize(width, height));
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        self.send(Command::Quit);
    }
}

// ------------------------------------------------------------------ player thread

struct Mpv {
    api: Api,
    handle: *mut Handle,
    render: *mut RenderContext,
    wake: Arc<Wake>,
}

impl Mpv {
    fn new(wake: Arc<Wake>) -> Result<Self> {
        let api = Api::load()?;

        // mpv refuses to run with a non-C numeric locale.
        #[cfg(unix)]
        // SAFETY: called before mpv starts any threads.
        unsafe {
            libc::setlocale(libc::LC_NUMERIC, c"C".as_ptr());
        }

        // SAFETY: plain libmpv calls on a handle owned by this struct.
        let handle = unsafe { (api.create)() };
        if handle.is_null() {
            bail!("mpv_create failed");
        }
        let mut mpv = Self { api, handle, render: null_mut(), wake };

        for (name, value) in [
            ("vo", "libmpv"),
            ("hwdec", "auto-copy-safe"),
            ("keep-open", "yes"),
            ("idle", "yes"),
            ("ytdl", "no"),
            ("osc", "no"),
            ("input-default-bindings", "no"),
            ("terminal", "no"),
            ("audio-client-name", "tc_guidl"),
        ] {
            mpv.option(name, value);
        }
        let rc = unsafe { (mpv.api.initialize)(mpv.handle) };
        if rc < 0 {
            bail!("mpv_initialize failed: {}", mpv.api.error(rc));
        }

        let mut params = [
            RenderParam { kind: RENDER_PARAM_API_TYPE, data: c"sw".as_ptr() as *mut c_void },
            RenderParam { kind: RENDER_PARAM_INVALID, data: null_mut() },
        ];
        let rc = unsafe { (mpv.api.render_context_create)(&mut mpv.render, mpv.handle, params.as_mut_ptr()) };
        if rc < 0 {
            bail!("mpv software rendering not available: {}", mpv.api.error(rc));
        }

        let wake_ptr = Arc::as_ptr(&mpv.wake) as *mut c_void;
        unsafe {
            (mpv.api.set_wakeup_callback)(mpv.handle, Some(wake_callback), wake_ptr);
            (mpv.api.render_context_set_update_callback)(mpv.render, Some(wake_callback), wake_ptr);
        }
        for (id, name, format) in [
            (PROP_TIME_POS, c"time-pos", FORMAT_DOUBLE),
            (PROP_DURATION, c"duration", FORMAT_DOUBLE),
            (PROP_PAUSE, c"pause", FORMAT_FLAG),
            (PROP_EOF, c"eof-reached", FORMAT_FLAG),
            (PROP_IDLE, c"idle-active", FORMAT_FLAG),
        ] {
            unsafe { (mpv.api.observe_property)(mpv.handle, id, name.as_ptr(), format) };
        }
        Ok(mpv)
    }

    fn option(&self, name: &str, value: &str) {
        let (n, v) = (CString::new(name).unwrap(), CString::new(value).unwrap());
        unsafe { (self.api.set_option_string)(self.handle, n.as_ptr(), v.as_ptr()) };
    }

    fn command(&self, args: &[&str]) {
        let owned: Vec<CString> = args.iter().map(|a| CString::new(*a).unwrap_or_default()).collect();
        let mut ptrs: Vec<*const c_char> = owned.iter().map(|a| a.as_ptr()).collect();
        ptrs.push(null());
        unsafe { (self.api.command)(self.handle, ptrs.as_mut_ptr()) };
    }

    fn set_flag(&self, name: &CStr, value: bool) {
        let mut v: c_int = value.into();
        unsafe { (self.api.set_property)(self.handle, name.as_ptr(), FORMAT_FLAG, &mut v as *mut c_int as *mut c_void) };
    }

    fn run(self, commands: Receiver<Command>, on_update: impl Fn(Update)) {
        let mut state = State { idle: true, ..State::default() };
        let mut reported = state.clone();
        let mut size = (0u32, 0u32);
        let mut force_render = false;

        loop {
            self.wake.wait();

            while let Ok(cmd) = commands.try_recv() {
                match cmd {
                    Command::Load(url) => {
                        self.command(&["loadfile", &url, "replace"]);
                        self.set_flag(c"pause", false);
                    }
                    Command::TogglePause if state.eof => {
                        self.command(&["seek", "0", "absolute"]);
                        self.set_flag(c"pause", false);
                    }
                    Command::TogglePause => self.set_flag(c"pause", !state.paused),
                    Command::Pause => self.set_flag(c"pause", true),
                    Command::Seek(seconds) => self.command(&["seek", &format!("{seconds:.3}"), "absolute"]),
                    Command::Stop => self.command(&["stop"]),
                    Command::Resize(w, h) => {
                        // Keep 16:9 and limit the size: rendering is done on the CPU.
                        let scale = (MAX_FRAME.0 as f64 / w.max(1) as f64).min(MAX_FRAME.1 as f64 / h.max(1) as f64).min(1.0);
                        size = (((w as f64) * scale) as u32, ((h as f64) * scale) as u32);
                        force_render = true;
                    }
                    Command::Quit => return,
                }
            }

            loop {
                // SAFETY: timeout 0 never blocks; the event stays valid until the next call.
                let event = unsafe { &*(self.api.wait_event)(self.handle, 0.0) };
                match event.event_id {
                    EVENT_NONE => break,
                    EVENT_SHUTDOWN => return,
                    EVENT_FILE_LOADED => state.eof = false,
                    EVENT_END_FILE if !event.data.is_null() => {
                        let end = unsafe { &*(event.data as *const EventEndFile) };
                        if end.reason == END_FILE_REASON_ERROR {
                            on_update(Update::Error(self.api.error(end.error)));
                        }
                    }
                    EVENT_PROPERTY_CHANGE if !event.data.is_null() => {
                        let prop = unsafe { &*(event.data as *const EventProperty) };
                        let double = || match (prop.format, prop.data.is_null()) {
                            (FORMAT_DOUBLE, false) => unsafe { *(prop.data as *const f64) },
                            _ => 0.0,
                        };
                        let flag = || match (prop.format, prop.data.is_null()) {
                            (FORMAT_FLAG, false) => unsafe { *(prop.data as *const c_int) != 0 },
                            _ => false,
                        };
                        match event.reply_userdata {
                            PROP_TIME_POS => state.position = double(),
                            PROP_DURATION => state.duration = double(),
                            PROP_PAUSE => state.paused = flag(),
                            PROP_EOF => state.eof = flag(),
                            PROP_IDLE => state.idle = flag(),
                            _ => {}
                        }
                    }
                    _ => {}
                }
            }

            // Position updates arrive with every frame; a tenth of a second is enough for the UI.
            let changed = state.paused != reported.paused
                || state.eof != reported.eof
                || state.idle != reported.idle
                || (state.duration - reported.duration).abs() > 0.05
                || (state.position - reported.position).abs() >= 0.1;
            if changed {
                reported = state.clone();
                on_update(Update::State(state.clone()));
            }

            let flags = unsafe { (self.api.render_context_update)(self.render) };
            if (flags & RENDER_UPDATE_FRAME != 0 || force_render) && !state.idle && size.0 > 0 && size.1 > 0 {
                force_render = false;
                if let Some(frame) = self.render_frame(size) {
                    on_update(Update::Frame(frame));
                }
            }
        }
    }

    fn render_frame(&self, (w, h): (u32, u32)) -> Option<SharedPixelBuffer<Rgba8Pixel>> {
        let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
        let mut sw_size: [c_int; 2] = [w as c_int, h as c_int];
        let mut stride: usize = w as usize * 4;
        let pixels = buffer.make_mut_bytes();
        let mut params = [
            RenderParam { kind: RENDER_PARAM_SW_SIZE, data: sw_size.as_mut_ptr() as *mut c_void },
            RenderParam { kind: RENDER_PARAM_SW_FORMAT, data: c"rgb0".as_ptr() as *mut c_void },
            RenderParam { kind: RENDER_PARAM_SW_STRIDE, data: &mut stride as *mut usize as *mut c_void },
            RenderParam { kind: RENDER_PARAM_SW_POINTER, data: pixels.as_mut_ptr() as *mut c_void },
            RenderParam { kind: RENDER_PARAM_INVALID, data: null_mut() },
        ];
        // SAFETY: the buffer is w*h*4 bytes with the given stride.
        let rc = unsafe { (self.api.render_context_render)(self.render, params.as_mut_ptr()) };
        if rc < 0 {
            return None;
        }
        // "rgb0" leaves the 4th byte undefined; make the frame opaque.
        for px in pixels.as_chunks_mut::<4>().0 {
            px[3] = 255;
        }
        Some(buffer)
    }
}

impl Drop for Mpv {
    fn drop(&mut self) {
        // SAFETY: the render context must be freed before the handle.
        unsafe {
            if !self.render.is_null() {
                (self.api.render_context_free)(self.render);
            }
            (self.api.terminate_destroy)(self.handle);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Needs libmpv: `LD_LIBRARY_PATH=<dir with libmpv.so.2> cargo test -- --ignored player`
    #[test]
    #[ignore]
    fn plays_a_generated_video() {
        let (tx, rx) = channel();
        let player = Player::start(move |u| {
            let _ = tx.send(u);
        })
        .expect("libmpv");
        player.resize(320, 180);
        // A real MP4 file like a downloaded clip (needs ffmpeg). No audio track, so the test stays silent.
        let file = std::env::temp_dir().join(format!("tc_guidl_player_test_{}.mp4", std::process::id()));
        let status = std::process::Command::new("ffmpeg")
            .args(["-y", "-loglevel", "error", "-f", "lavfi", "-i", "testsrc=duration=2:size=640x360:rate=25"])
            .args(["-an", "-c:v", "libx264"])
            .arg(&file)
            .status()
            .expect("ffmpeg");
        assert!(status.success());
        player.load(file.display().to_string());

        let (mut frames, mut duration, mut error) = (0, 0.0, None);
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        while std::time::Instant::now() < deadline && frames < 5 {
            match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(Update::Frame(f)) => {
                    assert_eq!((f.width(), f.height()), (320, 180));
                    // The first frames can be black until the video is decoded.
                    if f.as_bytes().chunks(4).any(|p| p[0] > 0 || p[1] > 0 || p[2] > 0) {
                        frames += 1;
                    }
                }
                Ok(Update::State(s)) => duration = s.duration,
                Ok(Update::Error(e)) => error = Some(e),
                Err(_) => {}
            }
        }
        let _ = std::fs::remove_file(&file);
        assert!(error.is_none(), "{error:?}");
        assert!(frames >= 5, "only {frames} non-black frames");
        assert!((duration - 2.0).abs() < 0.2, "duration {duration}");
    }
}
