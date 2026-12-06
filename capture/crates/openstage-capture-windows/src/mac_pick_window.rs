// SPDX-License-Identifier: Apache-2.0
//! Waiting for a click on a window, and finding which window it was, on a Mac.
//!
//! A thread of its own runs an event tap that may hold events back (unlike the one in `mac_interactions.rs`, which
//! only listens). The first left click is taken for itself: the button going down and coming up are both kept from the
//! window under the mouse, so choosing a window never presses anything in it. Escape cancels, and is kept from the
//! program in front too. Nothing else is touched, and the tap is removed as soon as there is an answer, or when the
//! time is up.
//!
//! A tap that holds events back needs the author's permission (System Settings, Privacy and Security, Accessibility);
//! seeing Escape needs Input Monitoring as well. Without Input Monitoring the pick still works and only Escape does not
//! cancel it (the time running out does). Unproven until the owner runs it.

use crate::pick_window::WindowPick;
use crate::ScreenError;
use objc2_core_foundation::{kCFRunLoopCommonModes, CFMachPort, CFRetained, CFRunLoop};
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventMask, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventTapProxy,
    CGEventType,
};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::Duration;

/// What to tell the author when the Mac does not let this program take a click.
const PICK_PERMISSION: &str = "The Mac has not allowed OpenStage Recorder to take a click to choose a window. Open System Settings, choose Privacy and Security, then Accessibility, turn on OpenStage Recorder, then quit and open OpenStage Recorder again. Or choose the window from the list.";

/// The Mac's key code for Escape.
const ESCAPE: i64 = 0x35;

enum Saw {
    /// Where, in points on the whole desktop.
    Click(f64, f64),
    Escape,
}

struct Tapped {
    tx: Sender<Saw>,
    run_loop: Option<CFRetained<CFRunLoop>>,
    port: Option<CFRetained<CFMachPort>>,
    /// The button went down and was kept back, so its coming up must be kept back too.
    down_kept: bool,
    answered: bool,
}

unsafe extern "C-unwind" fn tap_callback(
    _proxy: CGEventTapProxy,
    kind: CGEventType,
    event: NonNull<CGEvent>,
    user_info: *mut c_void,
) -> *mut CGEvent {
    let state = unsafe { &mut *(user_info as *mut Tapped) };
    let event_ref = unsafe { event.as_ref() };
    if kind == CGEventType::TapDisabledByTimeout || kind == CGEventType::TapDisabledByUserInput {
        if let Some(port) = &state.port {
            CGEvent::tap_enable(port, true);
        }
        return event.as_ptr();
    }
    if kind == CGEventType::LeftMouseDown && !state.answered {
        let at = CGEvent::location(Some(event_ref));
        state.down_kept = true;
        state.answered = true;
        let _ = state.tx.send(Saw::Click(at.x, at.y));
        return std::ptr::null_mut(); // kept from the window under the mouse
    }
    if kind == CGEventType::LeftMouseUp && state.down_kept {
        state.down_kept = false;
        if let Some(run_loop) = &state.run_loop {
            run_loop.stop();
        }
        return std::ptr::null_mut();
    }
    if kind == CGEventType::KeyDown
        && !state.answered
        && CGEvent::integer_value_field(Some(event_ref), CGEventField::KeyboardEventKeycode) == ESCAPE
    {
        state.answered = true;
        let _ = state.tx.send(Saw::Escape);
        if let Some(run_loop) = &state.run_loop {
            run_loop.stop();
        }
        return std::ptr::null_mut();
    }
    event.as_ptr()
}

fn mask(kind: CGEventType) -> CGEventMask {
    1u64 << kind.0
}

/// The run loop of the tap thread, to stop it from the waiting thread.
struct LoopHandle(CFRetained<CFRunLoop>);
unsafe impl Send for LoopHandle {}

fn run_tap(tx: Sender<Saw>, ready: Sender<Result<LoopHandle, String>>) {
    let Some(run_loop) = CFRunLoop::current() else {
        let _ = ready.send(Err(PICK_PERMISSION.to_string()));
        return;
    };
    let mut state =
        Box::new(Tapped { tx, run_loop: Some(run_loop.clone()), port: None, down_kept: false, answered: false });
    let user_info = &mut *state as *mut Tapped as *mut c_void;
    let mouse = mask(CGEventType::LeftMouseDown) | mask(CGEventType::LeftMouseUp);
    let make = |events: CGEventMask| unsafe {
        CGEvent::tap_create(
            CGEventTapLocation::SessionEventTap,
            CGEventTapPlacement::HeadInsertEventTap,
            CGEventTapOptions::Default,
            events,
            Some(tap_callback),
            user_info,
        )
    };
    // With the keyboard if the Mac allows it (for Escape), otherwise the mouse alone.
    let Some(port) = make(mouse | mask(CGEventType::KeyDown)).or_else(|| make(mouse)) else {
        let _ = ready.send(Err(PICK_PERMISSION.to_string()));
        return;
    };
    let Some(source) = CFMachPort::new_run_loop_source(None, Some(&port), 0) else {
        let _ = ready.send(Err(PICK_PERMISSION.to_string()));
        return;
    };
    run_loop.add_source(Some(&source), unsafe { kCFRunLoopCommonModes });
    CGEvent::tap_enable(&port, true);
    state.port = Some(port.clone());
    let _ = ready.send(Ok(LoopHandle(run_loop)));
    CFRunLoop::run();
    CGEvent::tap_enable(&port, false);
    drop(state);
}

/// Wait for the author to click a window (or press Escape), up to `wait`.
pub(crate) fn pick_window(wait: Duration) -> Result<WindowPick, ScreenError> {
    let (tx, rx) = mpsc::channel::<Saw>();
    let (ready_tx, ready_rx) = mpsc::channel();
    let tap = std::thread::spawn(move || run_tap(tx, ready_tx));
    let run_loop = match ready_rx.recv_timeout(Duration::from_secs(5)) {
        Ok(Ok(run_loop)) => run_loop,
        Ok(Err(why)) => {
            let _ = tap.join();
            return Err(ScreenError::Failed(why));
        }
        Err(_) => return Err(ScreenError::Failed("The Mac did not get ready to take a click in time.".to_string())),
    };
    let answer = rx.recv_timeout(wait);
    // The button's coming up stops the tap by itself; if it never comes (or nothing was clicked), stop it now.
    std::thread::sleep(Duration::from_millis(if matches!(answer, Ok(Saw::Click(..))) { 400 } else { 0 }));
    run_loop.0.stop();
    let _ = tap.join();
    match answer {
        Ok(Saw::Escape) => Ok(WindowPick::Cancelled),
        Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => Ok(WindowPick::TimedOut),
        Ok(Saw::Click(x, y)) => {
            let scale = crate::mac::main_scale();
            let (px, py) = ((x * scale).round() as i32, (y * scale).round() as i32);
            let me = std::process::id() as i32;
            // The window list is in front-to-back order: the first window that holds the point is the one clicked.
            let clicked = crate::mac::on_screen_windows()
                .into_iter()
                .find(|w| px >= w.rect.left && px < w.rect.right && py >= w.rect.top && py < w.rect.bottom);
            let Some(clicked) = clicked else { return Ok(WindowPick::NotAWindow) };
            if clicked.pid == me {
                return Ok(WindowPick::NotAWindow);
            }
            // Only a window the list of recordable windows has: one with a title.
            let windows = crate::mac::list_windows()?;
            Ok(windows
                .into_iter()
                .find(|w| w.handle == clicked.id as isize)
                .map(WindowPick::Window)
                .unwrap_or(WindowPick::NotAWindow))
        }
    }
}
