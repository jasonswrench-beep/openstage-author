// SPDX-License-Identifier: Apache-2.0
//! Screen capture on a Mac: Apple's ScreenCaptureKit (macOS 13 or later), the same service the Mac's own
//! screenshot tool uses. It hands over pictures of a display or of one window, which are copied into the
//! same picture queue the Windows capture uses, so everything after this point is shared.
//!
//! Positions are in pixels on the whole desktop, like on Windows: a display's corner is its position in
//! points times the main display's scale (2 on a Retina screen). Every picture is stamped on the Mac's host
//! clock, the clock its sound is stamped on too, so pictures and sound line up the same way they do on Windows.

use crate::queue::FrameQueue;
use crate::{
    number_displays, CaptureWork, DisplayInfo, Frame, FrameSource, HideProvider, HideRect, Platform, ScreenError,
    WindowInfo, WindowsVersion,
};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchQueueAttr, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass};
use objc2_core_foundation::{CFArray, CFRetained};
use objc2_core_graphics::{
    kCGNullWindowID, kCGWindowBounds, kCGWindowLayer, kCGWindowName, kCGWindowNumber, kCGWindowOwnerName,
    kCGWindowOwnerPID, CGDirectDisplayID, CGDisplayBounds, CGDisplayPixelsWide, CGGetActiveDisplayList,
    CGMainDisplayID, CGPreflightScreenCaptureAccess, CGWindowListCopyWindowInfo, CGWindowListOption,
};
use objc2_core_media::{CMSampleBuffer, CMTime};
use objc2_core_video::{
    kCVPixelFormatType_32BGRA, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight,
    CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
};
use objc2_foundation::{NSArray, NSDictionary, NSError, NSNumber, NSObject, NSObjectProtocol, NSString};
use objc2_screen_capture_kit::{
    SCContentFilter, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamDelegate, SCStreamOutput,
    SCStreamOutputType, SCWindow,
};
use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How many pictures may wait to be taken; older ones are replaced, as on Windows.
const QUEUE_DEPTH: usize = 3;
/// How long to wait for the Mac to answer a question about what can be captured.
const ASK_WAIT: Duration = Duration::from_secs(10);
/// How often the list of windows to hide is looked at again.
const RESCAN: Duration = Duration::from_millis(500);

/// What to tell the author when the Mac has not given this program permission to record the screen.
pub(crate) const SCREEN_PERMISSION: &str = "The Mac has not allowed OpenStage Recorder to record the screen. Open System Settings, choose Privacy and Security, then Screen and System Audio Recording, turn on OpenStage Recorder, then quit and open OpenStage Recorder again.";

/// Something made by Apple's frameworks that is handed from the thread it was made on to the waiting one.
/// The objects passed this way are only read after the hand-over, never by two threads at once.
pub(crate) struct Handed<T>(pub T);
unsafe impl<T> Send for Handed<T> {}

/// The message in an error the Mac gave.
pub(crate) fn error_words(error: *mut NSError) -> Option<String> {
    let error = unsafe { error.as_ref() }?;
    Some(error.localizedDescription().to_string())
}

/// Ask the Mac what displays and windows can be captured right now.
pub(crate) fn shareable_content() -> Result<Retained<SCShareableContent>, ScreenError> {
    let (tx, rx) = mpsc::channel::<Result<Handed<Retained<SCShareableContent>>, String>>();
    let handler = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
        let answer = match unsafe { Retained::retain(content) } {
            Some(content) => Ok(Handed(content)),
            None => Err(error_words(error).unwrap_or_else(|| "the Mac gave no answer".to_string())),
        };
        let _ = tx.send(answer);
    });
    unsafe { SCShareableContent::getShareableContentWithCompletionHandler(&handler) };
    match rx.recv_timeout(ASK_WAIT) {
        Ok(Ok(content)) => Ok(content.0),
        Ok(Err(words)) => {
            if !CGPreflightScreenCaptureAccess() {
                Err(ScreenError::Failed(SCREEN_PERMISSION.to_string()))
            } else {
                Err(ScreenError::Failed(format!("The Mac would not say what can be recorded: {words}")))
            }
        }
        Err(_) => Err(ScreenError::Failed("The Mac did not say in time what can be recorded.".to_string())),
    }
}

/// How many pixels there are to a point on the main display (2 on a Retina screen, 1 otherwise).
pub(crate) fn main_scale() -> f64 {
    let main = CGMainDisplayID();
    scale_of(main)
}

fn scale_of(display: CGDirectDisplayID) -> f64 {
    let bounds = CGDisplayBounds(display);
    let pixels = CGDisplayPixelsWide(display) as f64;
    // CGDisplayPixelsWide gives points on newer systems; the display mode knows the real pixels.
    let real = objc2_core_graphics::CGDisplayCopyDisplayMode(display)
        .map(|mode| objc2_core_graphics::CGDisplayMode::pixel_width(Some(&mode)) as f64)
        .unwrap_or(pixels);
    if bounds.size.width > 0.0 {
        (real / bounds.size.width).max(1.0)
    } else {
        1.0
    }
}

pub struct MacPlatform;

impl Platform for MacPlatform {
    fn windows_version(&self) -> Result<WindowsVersion, ScreenError> {
        // Not Windows; the checks that ask only want to know the capture service exists, which macOS 13 has.
        Err(ScreenError::Failed(format!("This is a Mac ({}), not Windows.", mac_version())))
    }

    fn capture_supported(&self) -> bool {
        mac_major() >= 13
    }

    fn list_displays(&self) -> Result<Vec<DisplayInfo>, ScreenError> {
        let mut ids = [0 as CGDirectDisplayID; 16];
        let mut count = 0u32;
        let status = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
        if status.0 != 0 {
            return Err(ScreenError::Failed(format!("The Mac would not list the displays (code {}).", status.0)));
        }
        let main = CGMainDisplayID();
        let scale = main_scale();
        let found = ids[..count as usize]
            .iter()
            .map(|&id| {
                let bounds = CGDisplayBounds(id);
                let own = scale_of(id);
                DisplayInfo {
                    number: 0,
                    x: (bounds.origin.x * scale).round() as i32,
                    y: (bounds.origin.y * scale).round() as i32,
                    width: (bounds.size.width * own).round().max(0.0) as u32,
                    height: (bounds.size.height * own).round().max(0.0) as u32,
                    main: id == main,
                    system_name: format!("display {id}"),
                    handle: id as isize,
                }
            })
            .collect();
        Ok(number_displays(found))
    }

    fn start_display_capture(
        &self,
        display: &DisplayInfo,
        with_cursor: bool,
    ) -> Result<Box<dyn FrameSource>, ScreenError> {
        let content = shareable_content()?;
        let displays = unsafe { content.displays() };
        let wanted = display.handle as CGDirectDisplayID;
        let sc_display = displays
            .iter()
            .find(|d| unsafe { d.displayID() } == wanted)
            .ok_or_else(|| ScreenError::Failed(format!("{} is no longer connected.", display.describe())))?;
        // This program's own windows (the recorder's controls) are left out of the picture.
        let own: Vec<Retained<SCWindow>> = own_windows(&content);
        let excluded = NSArray::from_retained_slice(&own);
        let filter = unsafe {
            SCContentFilter::initWithDisplay_excludingWindows(SCContentFilter::alloc(), &sc_display, &excluded)
        };
        let source = MacCapture::start(&filter, display.width, display.height, with_cursor, None)?;
        Ok(Box::new(source))
    }

    fn list_windows(&self) -> Result<Vec<WindowInfo>, ScreenError> {
        list_windows()
    }

    fn start_window_capture(
        &self,
        window: &WindowInfo,
        with_cursor: bool,
    ) -> Result<Box<dyn FrameSource>, ScreenError> {
        let content = shareable_content()?;
        let windows = unsafe { content.windows() };
        let wanted = window.handle as u32;
        let sc_window = windows
            .iter()
            .find(|w| unsafe { w.windowID() } == wanted)
            .ok_or_else(|| ScreenError::Failed(format!("The window {} is no longer open.", window.title)))?;
        let filter = unsafe { SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &sc_window) };
        let source =
            MacCapture::start(&filter, window.width, window.height, with_cursor, Some((wanted, window.title.clone())))?;
        Ok(Box::new(source))
    }

    fn pick_window(&self, wait: Duration) -> Result<crate::WindowPick, ScreenError> {
        crate::mac_pick_window::pick_window(wait)
    }

    fn hide_windows(&self, words: &[String]) -> Result<HideProvider, ScreenError> {
        let words = words.to_vec();
        let looked: RefCell<(Option<Instant>, Vec<HideRect>)> = RefCell::new((None, Vec::new()));
        Ok(Rc::new(move || {
            let mut looked = looked.borrow_mut();
            if looked.0.is_none_or(|at| at.elapsed() >= RESCAN) {
                let found = on_screen_windows()
                    .into_iter()
                    .filter(|w| w.pid != std::process::id() as i32)
                    .filter(|w| crate::matches_any(&words, &w.title, &w.owner))
                    .map(|w| w.rect)
                    .collect();
                *looked = (Some(Instant::now()), found);
            }
            looked.1.clone()
        }))
    }
}

/// This program's own windows that ScreenCaptureKit knows, so they can be left out of a recording.
fn own_windows(content: &SCShareableContent) -> Vec<Retained<SCWindow>> {
    let me = std::process::id() as i32;
    unsafe { content.windows() }
        .iter()
        .filter(|w| unsafe { w.owningApplication() }.is_some_and(|app| unsafe { app.processID() } == me))
        .collect()
}

/// One window that is on the screen, as the window list says.
#[derive(Debug, Clone)]
pub(crate) struct ShownWindow {
    pub id: u32,
    pub pid: i32,
    pub title: String,
    pub owner: String,
    /// Where it is on the desktop, in pixels.
    pub rect: HideRect,
}

/// The windows on the screen in front-to-back order, at the normal level (no menu bar, Dock or desktop).
/// Titles are only given to a program the author has allowed to record the screen.
pub(crate) fn on_screen_windows() -> Vec<ShownWindow> {
    let options = CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements;
    let Some(list) = CGWindowListCopyWindowInfo(options, kCGNullWindowID) else { return Vec::new() };
    describe_window_list(&list)
}

/// Whether a window with this number is still open.
pub(crate) fn window_exists(id: u32) -> bool {
    CGWindowListCopyWindowInfo(CGWindowListOption::OptionIncludingWindow, id)
        .map(|list| !describe_window_list(&list).is_empty())
        .unwrap_or(true)
}

fn describe_window_list(list: &CFRetained<CFArray>) -> Vec<ShownWindow> {
    // A CFArray of CFDictionary is the same object as an NSArray of NSDictionary.
    let list: &NSArray<NSDictionary<NSString, AnyObject>> =
        unsafe { &*(CFRetained::as_ptr(list).as_ptr() as *const NSArray<NSDictionary<NSString, AnyObject>>) };
    let key =
        |k: &'static objc2_core_foundation::CFString| -> &NSString { unsafe { &*(k as *const _ as *const NSString) } };
    let scale = main_scale();
    let mut found = Vec::new();
    for info in list.iter() {
        let number = |k| info.objectForKey(key(k)).and_then(|v| v.downcast::<NSNumber>().ok());
        let text = |k| {
            info.objectForKey(key(k))
                .and_then(|v| v.downcast::<NSString>().ok())
                .map(|s| s.to_string())
                .unwrap_or_default()
        };
        let layer = unsafe { number(kCGWindowLayer) }.map(|n| n.intValue()).unwrap_or(1);
        if layer != 0 {
            continue;
        }
        let Some(id) = (unsafe { number(kCGWindowNumber) }).map(|n| n.unsignedIntValue()) else { continue };
        let pid = unsafe { number(kCGWindowOwnerPID) }.map(|n| n.intValue()).unwrap_or(0);
        let bounds = unsafe { info.objectForKey(key(kCGWindowBounds)) }
            .and_then(|v| v.downcast::<NSDictionary>().ok())
            .map(|d| unsafe { Retained::cast_unchecked::<NSDictionary<NSString, AnyObject>>(d) });
        let side = |name: &str| -> f64 {
            bounds
                .as_ref()
                .and_then(|b| b.objectForKey(&NSString::from_str(name)))
                .and_then(|v| v.downcast::<NSNumber>().ok())
                .map(|n| n.doubleValue())
                .unwrap_or(0.0)
        };
        let (x, y, w, h) = (side("X"), side("Y"), side("Width"), side("Height"));
        found.push(ShownWindow {
            id,
            pid,
            title: unsafe { text(kCGWindowName) },
            owner: unsafe { text(kCGWindowOwnerName) },
            rect: HideRect {
                left: (x * scale).round() as i32,
                top: (y * scale).round() as i32,
                right: ((x + w) * scale).round() as i32,
                bottom: ((y + h) * scale).round() as i32,
            },
        });
    }
    found
}

/// The windows that can be recorded, front one first: those with a title, not this program's own.
pub(crate) fn list_windows() -> Result<Vec<WindowInfo>, ScreenError> {
    if !CGPreflightScreenCaptureAccess() {
        return Err(ScreenError::Failed(SCREEN_PERMISSION.to_string()));
    }
    let me = std::process::id() as i32;
    let windows = on_screen_windows()
        .into_iter()
        .filter(|w| w.pid != me && !w.title.trim().is_empty())
        .filter(|w| w.rect.right - w.rect.left >= 32 && w.rect.bottom - w.rect.top >= 32)
        .map(|w| WindowInfo {
            number: 0,
            handle: w.id as isize,
            title: w.title,
            process: w.owner,
            width: (w.rect.right - w.rect.left) as u32,
            height: (w.rect.bottom - w.rect.top) as u32,
        })
        .collect();
    Ok(crate::number_windows(windows))
}

/// The version of macOS, such as "macOS 15.2".
pub(crate) fn mac_version() -> String {
    let info = objc2_foundation::NSProcessInfo::processInfo();
    let v = info.operatingSystemVersion();
    format!("macOS {}.{}.{}", v.majorVersion, v.minorVersion, v.patchVersion)
}

pub(crate) fn mac_major() -> isize {
    objc2_foundation::NSProcessInfo::processInfo().operatingSystemVersion().majorVersion
}

/// What the picture callback shares with the recording thread.
struct Shared {
    queue: FrameQueue,
    first_100ns: Mutex<Option<i64>>,
    pictures: AtomicU64,
    memory_ns: AtomicU64,
    rows_ns: AtomicU64,
    /// Set when the Mac stops the capture by itself (the window closed, or permission was taken away).
    stopped: Mutex<Option<String>>,
}

define_class!(
    /// Receives the pictures ScreenCaptureKit takes, on a queue of its own.
    #[unsafe(super(NSObject))]
    #[name = "OpenStageCaptureScreenOutput"]
    #[ivars = Arc<Shared>]
    struct ScreenOutput;

    unsafe impl NSObjectProtocol for ScreenOutput {}

    unsafe impl SCStreamOutput for ScreenOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            if kind == SCStreamOutputType::Screen {
                // A problem with one picture must not stop the capture; the next one may be fine.
                take_picture(self.ivars(), sample);
            }
        }
    }

    unsafe impl SCStreamDelegate for ScreenOutput {
        #[unsafe(method(stream:didStopWithError:))]
        fn did_stop(&self, _stream: &SCStream, error: &NSError) {
            let words = error.localizedDescription().to_string();
            *self.ivars().stopped.lock().unwrap_or_else(|e| e.into_inner()) = Some(words);
        }
    }
);

impl ScreenOutput {
    fn new(shared: Arc<Shared>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(shared);
        unsafe { msg_send![super(this), init] }
    }
}

/// The time of a picture or of sound on the clock [`crate::timing::now_100ns`] reads, in units of 100 nanoseconds.
pub(crate) fn host_100ns(time: CMTime) -> Option<i64> {
    let seconds = unsafe { time.seconds() };
    seconds.is_finite().then(|| (seconds * 10_000_000.0).round() as i64)
}

/// Whether ScreenCaptureKit says this picture is a new, complete one (it also sends "nothing changed" notes).
fn is_complete(sample: &CMSampleBuffer) -> bool {
    let Some(attachments) = (unsafe { sample.sample_attachments_array(false) }) else { return true };
    let list: &NSArray<NSDictionary<NSString, AnyObject>> =
        unsafe { &*(CFRetained::as_ptr(&attachments).as_ptr() as *const NSArray<NSDictionary<NSString, AnyObject>>) };
    let Some(first) = list.firstObject() else { return true };
    let key = unsafe { objc2_screen_capture_kit::SCStreamFrameInfoStatus };
    match first.objectForKey(key).and_then(|v| v.downcast::<NSNumber>().ok()) {
        Some(status) => status.integerValue() == objc2_screen_capture_kit::SCFrameStatus::Complete.0,
        None => true,
    }
}

fn take_picture(shared: &Shared, sample: &CMSampleBuffer) {
    if !is_complete(sample) {
        return;
    }
    let Some(pixels) = (unsafe { sample.image_buffer() }) else { return };
    let arrived_100ns = crate::timing::now_100ns();
    let captured = host_100ns(unsafe { sample.presentation_time_stamp() }).unwrap_or(arrived_100ns);
    let t_ms = {
        let mut first = shared.first_100ns.lock().unwrap_or_else(|e| e.into_inner());
        let base = *first.get_or_insert(captured);
        (captured.saturating_sub(base) / 10_000).max(0) as u64
    };
    let width = CVPixelBufferGetWidth(&pixels) as u32;
    let height = CVPixelBufferGetHeight(&pixels) as u32;
    if width == 0 || height == 0 {
        return;
    }
    let memory_started = Instant::now();
    let mut bgra = shared.queue.take_buffer(width as usize * height as usize * 4);
    let memory = memory_started.elapsed();
    let rows_started = Instant::now();
    unsafe {
        if CVPixelBufferLockBaseAddress(&pixels, CVPixelBufferLockFlags::ReadOnly) != 0 {
            shared.queue.recycle_memory(bgra);
            return;
        }
        let base = CVPixelBufferGetBaseAddress(&pixels) as *const u8;
        let pitch = CVPixelBufferGetBytesPerRow(&pixels);
        let row_bytes = width as usize * 4;
        if !base.is_null() && pitch >= row_bytes {
            for y in 0..height as usize {
                std::ptr::copy_nonoverlapping(base.add(y * pitch), bgra.as_mut_ptr().add(y * row_bytes), row_bytes);
            }
        }
        CVPixelBufferUnlockBaseAddress(&pixels, CVPixelBufferLockFlags::ReadOnly);
    }
    let rows = rows_started.elapsed();
    shared.pictures.fetch_add(1, Ordering::Relaxed);
    shared.memory_ns.fetch_add(memory.as_nanos() as u64, Ordering::Relaxed);
    shared.rows_ns.fetch_add(rows.as_nanos() as u64, Ordering::Relaxed);
    shared.queue.push(Frame {
        width,
        height,
        t_ms,
        captured_100ns: Some(captured),
        arrived_100ns: Some(arrived_100ns),
        bgra,
    });
}

/// Start a stream and wait until the Mac says it has started.
pub(crate) fn start_stream(stream: &SCStream) -> Result<(), ScreenError> {
    let (tx, rx) = mpsc::channel::<Option<String>>();
    let done = RcBlock::new(move |error: *mut NSError| {
        let _ = tx.send(error_words(error));
    });
    unsafe { stream.startCaptureWithCompletionHandler(Some(&done)) };
    match rx.recv_timeout(ASK_WAIT) {
        Ok(None) => Ok(()),
        Ok(Some(words)) => {
            if !CGPreflightScreenCaptureAccess() {
                Err(ScreenError::Failed(SCREEN_PERMISSION.to_string()))
            } else {
                Err(ScreenError::Failed(format!("The Mac would not start the capture: {words}")))
            }
        }
        Err(_) => Err(ScreenError::Failed("The Mac did not start the capture in time.".to_string())),
    }
}

/// Stop a stream and wait a moment for the Mac to finish.
pub(crate) fn stop_stream(stream: &SCStream) {
    let (tx, rx) = mpsc::channel::<()>();
    let done = RcBlock::new(move |_error: *mut NSError| {
        let _ = tx.send(());
    });
    unsafe { stream.stopCaptureWithCompletionHandler(Some(&done)) };
    let _ = rx.recv_timeout(Duration::from_secs(3));
}

/// A serial queue for a stream's callbacks.
pub(crate) fn callback_queue(label: &str) -> DispatchRetained<DispatchQueue> {
    DispatchQueue::new(label, DispatchQueueAttr::SERIAL)
}

struct MacCapture {
    shared: Arc<Shared>,
    stream: Retained<SCStream>,
    _output: Retained<ScreenOutput>,
    _queue: DispatchRetained<DispatchQueue>,
    window: Option<(u32, String)>,
    /// When the window was last looked for, and whether it was there.
    window_seen: Mutex<(Instant, bool)>,
    stopped_flag: AtomicBool,
}

impl MacCapture {
    fn start(
        filter: &SCContentFilter,
        width: u32,
        height: u32,
        with_cursor: bool,
        window: Option<(u32, String)>,
    ) -> Result<Self, ScreenError> {
        let config = unsafe { SCStreamConfiguration::new() };
        unsafe {
            config.setWidth(width.max(2) as usize);
            config.setHeight(height.max(2) as usize);
            config.setPixelFormat(kCVPixelFormatType_32BGRA);
            config.setShowsCursor(with_cursor);
            // At most 60 pictures a second, as many as Windows' capture service sends.
            config.setMinimumFrameInterval(CMTime::new(1, 60));
            config.setQueueDepth(5);
        }
        let shared = Arc::new(Shared {
            queue: FrameQueue::new(QUEUE_DEPTH),
            first_100ns: Mutex::new(None),
            pictures: AtomicU64::new(0),
            memory_ns: AtomicU64::new(0),
            rows_ns: AtomicU64::new(0),
            stopped: Mutex::new(None),
        });
        let output = ScreenOutput::new(Arc::clone(&shared));
        let delegate = ProtocolObject::from_ref(&*output);
        let stream = unsafe {
            SCStream::initWithFilter_configuration_delegate(SCStream::alloc(), filter, &config, Some(delegate))
        };
        let queue = callback_queue("org.openstage.capture.screen");
        unsafe {
            stream.addStreamOutput_type_sampleHandlerQueue_error(
                ProtocolObject::from_ref(&*output),
                SCStreamOutputType::Screen,
                Some(&queue),
            )
        }
        .map_err(|e| ScreenError::Failed(format!("Could not listen for pictures: {}", e.localizedDescription())))?;
        start_stream(&stream)?;
        Ok(Self {
            shared,
            stream,
            _output: output,
            _queue: queue,
            window,
            window_seen: Mutex::new((Instant::now(), true)),
            stopped_flag: AtomicBool::new(false),
        })
    }
}

impl FrameSource for MacCapture {
    fn next_frame(&mut self, timeout: Duration) -> Option<Frame> {
        self.shared.queue.pop(timeout)
    }

    fn dropped(&self) -> u64 {
        self.shared.queue.replaced()
    }

    fn received(&self) -> u64 {
        self.shared.queue.pushed()
    }

    fn recycle(&mut self, frame: Frame) {
        self.shared.queue.recycle(frame);
    }

    fn work(&self) -> CaptureWork {
        CaptureWork {
            pictures: self.shared.pictures.load(Ordering::Relaxed),
            reused: self.shared.queue.reused(),
            memory: Duration::from_nanos(self.shared.memory_ns.load(Ordering::Relaxed)),
            readback: Duration::ZERO,
            rows: Duration::from_nanos(self.shared.rows_ns.load(Ordering::Relaxed)),
        }
    }

    fn ended(&self) -> Option<String> {
        let stopped = self.shared.stopped.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some((id, title)) = &self.window {
            let mut seen = self.window_seen.lock().unwrap_or_else(|e| e.into_inner());
            if seen.0.elapsed() >= RESCAN {
                *seen = (Instant::now(), window_exists(*id));
            }
            if !seen.1 || stopped.is_some() {
                return Some(format!("The window {title} was closed. Everything recorded until then has been kept."));
            }
            return None;
        }
        stopped.map(|words| {
            format!("The Mac stopped the screen capture ({words}). Everything recorded until then has been kept.")
        })
    }
}

impl Drop for MacCapture {
    fn drop(&mut self) {
        if !self.stopped_flag.swap(true, Ordering::SeqCst) {
            stop_stream(&self.stream);
        }
    }
}
