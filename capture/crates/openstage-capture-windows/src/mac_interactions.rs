// SPDX-License-Identifier: Apache-2.0
//! Noting what the author does, on a Mac (story A6). The same rules as on Windows (`interactions.rs`); only the way
//! of seeing differs:
//!
//! * An **event tap** that only listens (it can never change or block what the author does). It is told about mouse
//!   button presses always, and about key presses only at `--interactions on`. With `no-keys` it is not given keys at
//!   all, so not one key press is ever seen by this program. Listening to the keyboard needs the author's permission
//!   (System Settings, Privacy and Security, Input Monitoring).
//! * The Mac's **accessibility information**, which names the item under a click and says whether the keyboard is in
//!   a password field. It needs the author's permission too (Privacy and Security, Accessibility). Without it clicks,
//!   the cursor and windows are still noted, but nothing is named and no typed characters are noted.
//!
//! The shared rules speak Windows' language (Windows key codes and UI Automation control kinds), so the Mac's key codes
//! and accessibility roles are translated into those here. The Command key is noted in the place of the Windows key,
//! the key a system's shortcuts are made with. A key pressed with Option alone types a character on a Mac (Option+E,
//! for example), so it is never noted as a shortcut: it is left out unless it is not a character key.
//!
//! Positions are pixels on the whole desktop, like the screen capture's: the Mac's points times the main display's scale.
//!
//! Unproven until the owner runs it: written and type-checked without a Mac.

use crate::interactions::{
    classify_focus, clicked_item, is_character_key, is_content_only, Button, Drained, FocusKind, InteractionFilter,
    InteractionPlatform, InteractionSetup, InteractionSource, Lookups, Mods, Raw, SharedTimeline, WindowState,
    CLICK_PARENT_STEPS,
};
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2_application_services::{AXError, AXIsProcessTrusted, AXUIElement};
use objc2_core_foundation::{kCFRunLoopCommonModes, CFMachPort, CFRetained, CFRunLoop, CFString, CFType};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventFlags, CGEventMask, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement,
    CGEventTapProxy, CGEventType, CGPreflightListenEventAccess, CGRequestListenEventAccess,
};
use objc2_foundation::NSString;
use openstage_capture_project::LogEvent;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TrySendError};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How many happenings the tap may have handed over and not yet been dealt with before more are thrown away.
const QUEUE: usize = 8192;
/// How often the cursor is looked at.
const CURSOR_EVERY: Duration = Duration::from_millis(10);
/// How often the window in front is looked at.
const WINDOW_EVERY: Duration = Duration::from_millis(100);

/// What to tell the author when the Mac does not let this program see key presses.
const KEYS_PERMISSION: &str = "The Mac has not allowed OpenStage Recorder to note key presses. Open System Settings, choose Privacy and Security, then Input Monitoring, turn on OpenStage Recorder, then quit and open OpenStage Recorder again. Or record without noting keys.";
/// What to tell the author when the Mac does not let this program see clicks.
const CLICKS_PERMISSION: &str = "The Mac has not allowed OpenStage Recorder to note clicks. Open System Settings, choose Privacy and Security, then Accessibility, turn on OpenStage Recorder, then quit and open OpenStage Recorder again.";

#[derive(Default)]
pub struct MacInteractions;

/// Something the tap saw, already placed in recording time.
struct Stamped {
    ms: u64,
    raw: Raw,
}

/// What the tap's callback needs. It lives on the tap thread, boxed, and the tap is given its address.
struct TapState {
    tx: SyncSender<Stamped>,
    timeline: SharedTimeline,
    dropped: Arc<AtomicU64>,
    scale: f64,
    /// The tap itself, so it can be switched on again if the Mac switches it off for being slow.
    port: Option<CFRetained<CFMachPort>>,
}

impl TapState {
    /// Hand a happening on, placed in recording time. Nothing while recording is paused. Never waits.
    fn hand_over(&self, raw: Raw) {
        let ms = self.timeline.lock().unwrap_or_else(|e| e.into_inner()).media_ms_at(Instant::now());
        let Some(ms) = ms else { return };
        match self.tx.try_send(Stamped { ms, raw }) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                self.dropped.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Disconnected(_)) => {}
        }
    }
}

/// Which modifier keys an event says are held. Command is noted where the Windows key would be.
fn mods_of(flags: CGEventFlags) -> Mods {
    Mods {
        ctrl: flags.contains(CGEventFlags::MaskControl),
        alt: flags.contains(CGEventFlags::MaskAlternate),
        shift: flags.contains(CGEventFlags::MaskShift),
        win: flags.contains(CGEventFlags::MaskCommand),
    }
}

/// The Windows key code for a Mac key code (Apple's `kVK_` numbers, the same on every keyboard layout, like Windows'
/// codes name the key and not the character). `None` for keys the shared rules have no name for.
pub(crate) fn windows_key(mac: u16) -> Option<u32> {
    let vk = match mac {
        0x00 => 0x41, // A
        0x0B => 0x42, // B
        0x08 => 0x43, // C
        0x02 => 0x44, // D
        0x0E => 0x45, // E
        0x03 => 0x46, // F
        0x05 => 0x47, // G
        0x04 => 0x48, // H
        0x22 => 0x49, // I
        0x26 => 0x4A, // J
        0x28 => 0x4B, // K
        0x25 => 0x4C, // L
        0x2E => 0x4D, // M
        0x2D => 0x4E, // N
        0x1F => 0x4F, // O
        0x23 => 0x50, // P
        0x0C => 0x51, // Q
        0x0F => 0x52, // R
        0x01 => 0x53, // S
        0x11 => 0x54, // T
        0x20 => 0x55, // U
        0x09 => 0x56, // V
        0x0D => 0x57, // W
        0x07 => 0x58, // X
        0x10 => 0x59, // Y
        0x06 => 0x5A, // Z
        0x1D => 0x30, // 0
        0x12 => 0x31,
        0x13 => 0x32,
        0x14 => 0x33,
        0x15 => 0x34,
        0x17 => 0x35,
        0x16 => 0x36,
        0x1A => 0x37,
        0x1C => 0x38,
        0x19 => 0x39,        // 9
        0x24 | 0x4C => 0x0D, // return, the number pad's enter
        0x30 => 0x09,        // tab
        0x31 => 0x20,        // space
        0x33 => 0x08,        // delete (backspace)
        0x35 => 0x1B,        // escape
        0x39 => 0x14,        // caps lock
        0x75 => 0x2E,        // forward delete
        0x72 => 0x2D,        // help, where Insert is on a PC keyboard
        0x73 => 0x24,        // home
        0x77 => 0x23,        // end
        0x74 => 0x21,        // page up
        0x79 => 0x22,        // page down
        0x7B => 0x25,        // left
        0x7E => 0x26,        // up
        0x7C => 0x27,        // right
        0x7D => 0x28,        // down
        0x29 => 0xBA,        // semicolon
        0x18 => 0xBB,        // equals
        0x2B => 0xBC,        // comma
        0x1B => 0xBD,        // minus
        0x2F => 0xBE,        // period
        0x2C => 0xBF,        // slash
        0x32 => 0xC0,        // backtick
        0x21 => 0xDB,        // left bracket
        0x2A => 0xDC,        // backslash
        0x1E => 0xDD,        // right bracket
        0x27 => 0xDE,        // quote
        0x52 => 0x60,        // number pad 0
        0x53 => 0x61,
        0x54 => 0x62,
        0x55 => 0x63,
        0x56 => 0x64,
        0x57 => 0x65,
        0x58 => 0x66,
        0x59 => 0x67,
        0x5B => 0x68,
        0x5C => 0x69, // number pad 9
        0x43 => 0x6A, // number pad multiply
        0x45 => 0x6B, // number pad add
        0x4E => 0x6D, // number pad subtract
        0x41 => 0x6E, // number pad decimal
        0x4B => 0x6F, // number pad divide
        0x47 => 0x90, // number pad clear, where Num Lock is on a PC keyboard
        0x7A => 0x70, // F1
        0x78 => 0x71,
        0x63 => 0x72,
        0x76 => 0x73,
        0x60 => 0x74,
        0x61 => 0x75,
        0x62 => 0x76,
        0x64 => 0x77,
        0x65 => 0x78,
        0x6D => 0x79,
        0x67 => 0x7A,
        0x6F => 0x7B, // F12
        0x69 => 0x7C, // F13
        0x6B => 0x7D,
        0x71 => 0x7E,
        0x6A => 0x7F,
        0x40 => 0x80,
        0x4F => 0x81,
        0x50 => 0x82,
        0x5A => 0x83, // F20
        _ => return None,
    };
    Some(vk)
}

/// Whether a key pressed with these modifiers is left out: Option alone (or with Shift) on a character key types a
/// character on a Mac, which the shared rules would otherwise take for a shortcut.
pub(crate) fn option_types_a_character(vk: u32, mods: Mods) -> bool {
    mods.alt && !mods.ctrl && !mods.win && is_character_key(vk)
}

unsafe extern "C-unwind" fn tap_callback(
    _proxy: CGEventTapProxy,
    kind: CGEventType,
    event: NonNull<CGEvent>,
    user_info: *mut c_void,
) -> *mut CGEvent {
    let state = unsafe { &*(user_info as *const TapState) };
    let event_ref = unsafe { event.as_ref() };
    if kind == CGEventType::TapDisabledByTimeout || kind == CGEventType::TapDisabledByUserInput {
        // The Mac switches a slow tap off; switch it straight back on.
        if let Some(port) = &state.port {
            CGEvent::tap_enable(port, true);
        }
        return event.as_ptr();
    }
    let at = CGEvent::location(Some(event_ref));
    let (x, y) = ((at.x * state.scale).round() as i32, (at.y * state.scale).round() as i32);
    let button = if kind == CGEventType::LeftMouseDown {
        Some(Button::Left)
    } else if kind == CGEventType::RightMouseDown {
        Some(Button::Right)
    } else if kind == CGEventType::OtherMouseDown {
        match CGEvent::integer_value_field(Some(event_ref), CGEventField::MouseEventButtonNumber) {
            2 => Some(Button::Middle),
            3 => Some(Button::Back),
            4 => Some(Button::Forward),
            _ => None,
        }
    } else {
        None
    };
    if let Some(button) = button {
        state.hand_over(Raw::Click { x, y, button });
    } else if kind == CGEventType::KeyDown || kind == CGEventType::KeyUp {
        let code = CGEvent::integer_value_field(Some(event_ref), CGEventField::KeyboardEventKeycode) as u16;
        if let Some(vk) = windows_key(code) {
            if kind == CGEventType::KeyDown {
                let mods = mods_of(CGEvent::flags(Some(event_ref)));
                if !option_types_a_character(vk, mods) {
                    state.hand_over(Raw::KeyDown { vk, mods });
                }
            } else {
                state.hand_over(Raw::KeyUp { vk });
            }
        }
    }
    // A listening tap's answer is ignored; the event goes on unchanged.
    event.as_ptr()
}

fn mask(kind: CGEventType) -> CGEventMask {
    1u64 << kind.0
}

/// What the tap thread is given to make its [`TapState`] from (the tap itself is made on that thread).
struct TapParts {
    tx: SyncSender<Stamped>,
    timeline: SharedTimeline,
    dropped: Arc<AtomicU64>,
    scale: f64,
}

/// The run loop of the tap thread, to stop it from another thread.
struct LoopHandle(CFRetained<CFRunLoop>);
unsafe impl Send for LoopHandle {}

/// The thread that owns the tap. A tap works only while its thread's run loop runs.
fn run_tap(keys: bool, parts: TapParts, ready: Sender<Result<LoopHandle, String>>) {
    let TapParts { tx, timeline, dropped, scale } = parts;
    let mut state = Box::new(TapState { tx, timeline, dropped, scale, port: None });
    let mut events =
        mask(CGEventType::LeftMouseDown) | mask(CGEventType::RightMouseDown) | mask(CGEventType::OtherMouseDown);
    if keys {
        events |= mask(CGEventType::KeyDown) | mask(CGEventType::KeyUp);
    }
    let user_info = &mut *state as *mut TapState as *mut c_void;
    let port = unsafe {
        CGEvent::tap_create(
            CGEventTapLocation::SessionEventTap,
            CGEventTapPlacement::HeadInsertEventTap,
            CGEventTapOptions::ListenOnly,
            events,
            Some(tap_callback),
            user_info,
        )
    };
    let Some(port) = port else {
        let _ = ready.send(Err(if keys { KEYS_PERMISSION } else { CLICKS_PERMISSION }.to_string()));
        return;
    };
    let Some(source) = CFMachPort::new_run_loop_source(None, Some(&port), 0) else {
        let _ = ready.send(Err("The Mac would not let the program listen for clicks.".to_string()));
        return;
    };
    let Some(run_loop) = CFRunLoop::current() else {
        let _ = ready.send(Err("The Mac would not let the program listen for clicks.".to_string()));
        return;
    };
    run_loop.add_source(Some(&source), unsafe { kCFRunLoopCommonModes });
    CGEvent::tap_enable(&port, true);
    state.port = Some(port.clone());
    let _ = ready.send(Ok(LoopHandle(run_loop)));
    CFRunLoop::run();
    CGEvent::tap_enable(&port, false);
    // `state` (and with it the sender) is let go here, which tells the other thread nothing more will come.
    drop(state);
}

/// An accessibility attribute's value, owned.
fn attribute(element: &AXUIElement, name: &str) -> Option<Retained<AnyObject>> {
    let name = CFString::from_str(name);
    let mut value: *const CFType = std::ptr::null();
    let error = unsafe { element.copy_attribute_value(&name, NonNull::from(&mut value)) };
    if error != AXError::Success || value.is_null() {
        return None;
    }
    // A CFType is an Objective-C object; the copy is ours to release.
    unsafe { Retained::from_raw(value as *mut AnyObject) }
}

fn text_attribute(element: &AXUIElement, name: &str) -> Option<String> {
    attribute(element, name)?.downcast::<NSString>().ok().map(|s| s.to_string())
}

fn element_attribute(element: &AXUIElement, name: &str) -> Option<CFRetained<AXUIElement>> {
    let value = attribute(element, name)?;
    let raw = Retained::into_raw(value) as *mut AXUIElement;
    NonNull::new(raw).map(|raw| unsafe { CFRetained::from_raw(raw) })
}

/// The UI Automation control kind the shared rules use for a Mac accessibility role (and subrole).
pub(crate) fn control_type(role: &str, subrole: &str) -> i32 {
    match (role, subrole) {
        ("AXRadioButton", "AXTabButton") => 50019, // a tab
        ("AXButton" | "AXDisclosureTriangle" | "AXMenuButton", _) => 50000,
        ("AXCheckBox", _) => 50002,
        ("AXComboBox" | "AXPopUpButton", _) => 50003,
        ("AXTextField" | "AXSearchField" | "AXSecureTextField", _) => 50004,
        ("AXTextArea", _) => 50030,
        ("AXLink", _) => 50005,
        ("AXImage", _) => 50006,
        ("AXRow", "AXOutlineRow") => 50024,
        ("AXRow" | "AXListItem", _) => 50007,
        ("AXList", _) => 50008,
        ("AXMenu", _) => 50009,
        ("AXMenuBar", _) => 50010,
        ("AXMenuItem" | "AXMenuBarItem", _) => 50011,
        ("AXProgressIndicator" | "AXBusyIndicator", _) => 50012,
        ("AXRadioButton", _) => 50013,
        ("AXScrollBar", _) => 50014,
        ("AXSlider", _) => 50015,
        ("AXIncrementor", _) => 50016,
        ("AXTabGroup", _) => 50018,
        ("AXStaticText", _) => 50020,
        ("AXToolbar", _) => 50021,
        ("AXHelpTag", _) => 50022,
        ("AXOutline", _) => 50023,
        ("AXGroup" | "AXLayoutArea" | "AXLayoutItem", _) => 50026,
        ("AXCell", _) => 50029,
        ("AXWebArea", _) => 50030,
        ("AXWindow" | "AXSheet" | "AXDrawer", _) => 50032,
        ("AXSplitGroup" | "AXScrollArea", _) => 50033,
        ("AXTable", _) => 50036,
        ("AXSplitter", _) => 50038,
        _ => 50025, // custom
    }
}

/// The questions put to the Mac's accessibility information.
struct MacLookups {
    system: Option<CFRetained<AXUIElement>>,
    scale: f64,
}

impl MacLookups {
    fn describe(element: &AXUIElement) -> Option<(String, i32)> {
        let role = text_attribute(element, "AXRole")?;
        let subrole = text_attribute(element, "AXSubrole").unwrap_or_default();
        let name = ["AXTitle", "AXDescription", "AXValue"]
            .iter()
            .filter_map(|a| text_attribute(element, a))
            .find(|n| !n.trim().is_empty())
            .unwrap_or_default();
        // A password field's value is never read: its name comes from its title or description only.
        let name = if role == "AXSecureTextField" || subrole == "AXSecureTextField" {
            ["AXTitle", "AXDescription"].iter().filter_map(|a| text_attribute(element, a)).next().unwrap_or_default()
        } else {
            name
        };
        Some((name, control_type(&role, &subrole)))
    }
}

impl Lookups for MacLookups {
    fn focus(&mut self) -> FocusKind {
        let Some(system) = &self.system else { return FocusKind::Unknown };
        let Some(focused) = element_attribute(system, "AXFocusedUIElement") else { return FocusKind::Unknown };
        let Some(role) = text_attribute(&focused, "AXRole") else { return FocusKind::Unknown };
        let subrole = text_attribute(&focused, "AXSubrole").unwrap_or_default();
        let password = role == "AXSecureTextField" || subrole == "AXSecureTextField";
        classify_focus(password, control_type(&role, &subrole))
    }

    fn element_at(&mut self, x: i32, y: i32) -> Option<(String, String)> {
        let system = self.system.as_ref()?;
        let (px, py) = ((x as f64 / self.scale) as f32, (y as f64 / self.scale) as f32);
        let mut found: *const AXUIElement = std::ptr::null();
        let error = unsafe { system.copy_element_at_position(px, py, NonNull::from(&mut found)) };
        if error != AXError::Success {
            return None;
        }
        let mut element = NonNull::new(found as *mut AXUIElement).map(|e| unsafe { CFRetained::from_raw(e) })?;
        let mut chain = vec![Self::describe(&element)?];
        // Only words or a picture send the look upwards (to the button that holds them).
        if is_content_only(chain[0].1) {
            for _ in 0..CLICK_PARENT_STEPS {
                let Some(parent) = element_attribute(&element, "AXParent") else { break };
                let Some(described) = Self::describe(&parent) else { break };
                chain.push(described);
                element = parent;
            }
        }
        clicked_item(&chain)
    }
}

/// The window in front and where it is, or `None` when there is none.
fn foreground() -> Option<(u32, WindowState)> {
    let me = std::process::id() as i32;
    let front = crate::mac::on_screen_windows().into_iter().find(|w| w.pid != me)?;
    let r = front.rect;
    Some((
        front.id,
        WindowState {
            title: front.title,
            process: front.owner,
            bounds: Some((r.left, r.top, r.right - r.left, r.bottom - r.top)),
        },
    ))
}

/// What the collecting thread sends back.
enum Out {
    Line(u64, LogEvent),
    Notice(String, String),
}

/// Everything the collecting thread does until the tap is gone.
fn collect(
    inbox: Receiver<Stamped>,
    outbox: Sender<Out>,
    setup: InteractionSetup,
    timeline: SharedTimeline,
    stop: Arc<AtomicBool>,
) {
    let trusted = unsafe { AXIsProcessTrusted() };
    if !trusted {
        let _ = outbox.send(Out::Notice(
            "interactions-no-accessibility".into(),
            if setup.keys {
                "The Mac has not allowed OpenStage Recorder to use its accessibility information, so the names of the things you click are not noted, and no letters, digits or symbols you type are noted. To allow it, open System Settings, choose Privacy and Security, then Accessibility, and turn on OpenStage Recorder."
            } else {
                "The Mac has not allowed OpenStage Recorder to use its accessibility information, so the names of the things you click are not noted. Clicks, the cursor and the windows are still noted. To allow it, open System Settings, choose Privacy and Security, then Accessibility, and turn on OpenStage Recorder."
            }
            .into(),
        ));
    }
    let scale = crate::mac::main_scale();
    let mut lookups = MacLookups { system: trusted.then(|| unsafe { AXUIElement::new_system_wide() }), scale };
    let mut filter = InteractionFilter::new(setup.keys, setup.origin);
    let send = |lines: Vec<(u64, LogEvent)>| {
        for (t, event) in lines {
            let _ = outbox.send(Out::Line(t, event));
        }
    };
    let media_ms = |at: Instant| timeline.lock().unwrap_or_else(|e| e.into_inner()).media_ms_at(at);
    let mut last_cursor = Instant::now().checked_sub(CURSOR_EVERY).unwrap_or_else(Instant::now);
    let mut last_window = Instant::now().checked_sub(WINDOW_EVERY).unwrap_or_else(Instant::now);
    let mut last_front = 0u32;
    loop {
        match inbox.recv_timeout(CURSOR_EVERY) {
            Ok(Stamped { ms, raw }) => send(filter.handle(ms, raw, &mut lookups)),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        if stop.load(Ordering::Acquire) {
            continue; // the tap is being taken out; just let the queue run dry
        }
        let now = Instant::now();
        if now.duration_since(last_cursor) >= CURSOR_EVERY {
            last_cursor = now;
            if let Some(ms) = media_ms(now) {
                if let Some(event) = CGEvent::new(None) {
                    let at = CGEvent::location(Some(&event));
                    let raw = Raw::Move { x: (at.x * scale).round() as i32, y: (at.y * scale).round() as i32 };
                    send(filter.handle(ms, raw, &mut lookups));
                }
                send(filter.tick(ms));
            }
        }
        if now.duration_since(last_window) >= WINDOW_EVERY {
            last_window = now;
            if let (Some(ms), Some((id, state))) = (media_ms(now), foreground()) {
                if id != last_front {
                    last_front = id;
                    // Ask as soon as the window comes to the front, so the answer is ready when a key is pressed.
                    if setup.keys {
                        let _ = lookups.focus();
                    }
                }
                send(filter.handle(ms, Raw::Window(state), &mut lookups));
            }
        }
    }
    send(filter.finish());
}

struct MacSource {
    outbox: Receiver<Out>,
    dropped: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    run_loop: LoopHandle,
    tap: Option<JoinHandle<()>>,
    collector: Option<JoinHandle<()>>,
}

impl InteractionSource for MacSource {
    fn drain(&mut self) -> Drained {
        let mut drained = Drained { dropped: self.dropped.load(Ordering::Relaxed), ..Drained::default() };
        while let Ok(item) = self.outbox.try_recv() {
            match item {
                Out::Line(t, event) => drained.lines.push((t, event)),
                Out::Notice(code, message) => drained.notices.push((code, message)),
            }
        }
        drained
    }
}

impl Drop for MacSource {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.run_loop.0.stop();
        if let Some(tap) = self.tap.take() {
            let _ = tap.join();
        }
        // The collecting thread may be waiting for a program that does not answer: give it half a second.
        if let Some(collector) = self.collector.take() {
            for _ in 0..50 {
                if collector.is_finished() {
                    let _ = collector.join();
                    return;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

impl InteractionPlatform for MacInteractions {
    fn start(&self, setup: &InteractionSetup, timeline: SharedTimeline) -> Result<Box<dyn InteractionSource>, String> {
        // Asking shows the Mac's own request the first time; without the permission the tap cannot be made.
        if setup.keys && !CGPreflightListenEventAccess() && !CGRequestListenEventAccess() {
            return Err(KEYS_PERMISSION.to_string());
        }
        let (tx, inbox) = mpsc::sync_channel::<Stamped>(QUEUE);
        let dropped = Arc::new(AtomicU64::new(0));
        let state = TapParts {
            tx,
            timeline: Arc::clone(&timeline),
            dropped: Arc::clone(&dropped),
            scale: crate::mac::main_scale(),
        };
        let (ready_tx, ready_rx) = mpsc::channel();
        let keys = setup.keys;
        let tap = std::thread::spawn(move || run_tap(keys, state, ready_tx));
        let run_loop = match ready_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(Ok(run_loop)) => run_loop,
            Ok(Err(why)) => {
                let _ = tap.join();
                return Err(why);
            }
            Err(_) => return Err("The Mac did not set up the noting of clicks in time.".to_string()),
        };
        let (out_tx, outbox) = mpsc::channel();
        let stop = Arc::new(AtomicBool::new(false));
        let collector = {
            let (setup, stop) = (*setup, Arc::clone(&stop));
            std::thread::spawn(move || collect(inbox, out_tx, setup, timeline, stop))
        };
        Ok(Box::new(MacSource { outbox, dropped, stop, run_loop, tap: Some(tap), collector: Some(collector) }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interactions::key_name;

    #[test]
    fn every_mac_key_that_is_translated_has_a_name_in_the_shared_rules() {
        for code in 0u16..=0x7F {
            if let Some(vk) = windows_key(code) {
                assert!(key_name(vk).is_some(), "Mac key 0x{code:02X} became 0x{vk:02X}, which has no name");
            }
        }
        assert_eq!(key_name(windows_key(0x00).unwrap()).as_deref(), Some("a"));
        assert_eq!(key_name(windows_key(0x29).unwrap()).as_deref(), Some("semicolon"));
        assert_eq!(key_name(windows_key(0x7A).unwrap()).as_deref(), Some("f1"));
    }

    #[test]
    fn option_with_a_letter_types_a_character_and_is_left_out() {
        let option = Mods { alt: true, ..Mods::default() };
        assert!(option_types_a_character(0x45, option));
        assert!(!option_types_a_character(0x45, Mods { alt: true, win: true, ..Mods::default() }));
        assert!(!option_types_a_character(0x25, option)); // an arrow key is not a character
    }

    #[test]
    fn a_tab_and_a_password_field_are_told_apart() {
        assert_eq!(control_type("AXRadioButton", "AXTabButton"), 50019);
        assert_eq!(control_type("AXRadioButton", ""), 50013);
        assert_eq!(classify_focus(true, control_type("AXSecureTextField", "")), FocusKind::Password);
        assert_eq!(classify_focus(false, control_type("AXTextField", "")), FocusKind::Text);
    }
}
