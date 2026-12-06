// SPDX-License-Identifier: Apache-2.0
//! The Mac side of the webcam: finding cameras and getting pictures from one with AVFoundation's capture session.
//!
//! This file only builds on a Mac. It has been type-checked for a Mac but never run. Treat every line of it as
//! unproven until the owner has recorded with it on a Mac.
//!
//! A camera offers several formats (a size, a range of rates and a form such as 420v or MJPEG). [`pick_mode`]
//! chooses the one closest to 1280 by 720 at 30 a second, the camera is set to it, and the Mac turns whatever the
//! camera sends into blue-green-red pixels, the same as the screen's. Each picture is copied, with the time the
//! camera took it (on the Mac's host clock) and the time it arrived, into a waiting line; the recording thread
//! takes them from there.

use crate::mac::host_100ns;
use crate::mac_audio::{ask_permission, discover};
use crate::queue::FrameQueue;
use crate::timing::now_100ns;
use crate::webcam::{
    number_cameras, pick_mode, CameraInfo, CameraMode, CameraPlatform, ModeOption, PictureForm, StartedCamera,
};
use crate::{Frame, FrameSource, ScreenError};
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, ProtocolObject};
use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass};
use objc2_av_foundation::{
    AVCaptureConnection, AVCaptureDevice, AVCaptureDeviceFormat, AVCaptureDeviceInput, AVCaptureOutput,
    AVCaptureSession, AVCaptureVideoDataOutput, AVCaptureVideoDataOutputSampleBufferDelegate, AVFrameRateRange,
    AVMediaType, AVMediaTypeVideo,
};
use objc2_core_media::{CMSampleBuffer, CMVideoFormatDescriptionGetDimensions};
use objc2_core_video::{
    kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_32BGRA, CVPixelBufferGetBaseAddress,
    CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight, CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress,
    CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
};
use objc2_foundation::{NSDictionary, NSNumber, NSObject, NSObjectProtocol, NSString};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// How many pictures may wait to be taken; beyond that the oldest is dropped for the newest. A webcam sends 30 a
/// second, so this is about a third of a second.
const QUEUE_DEPTH: usize = 10;

/// What to tell the author when the Mac does not let this program use the camera.
const CAMERA_PERMISSION: &str = "The Mac has not allowed OpenStage Recorder to use the camera. Open System Settings, choose Privacy and Security, then Camera, turn on OpenStage Recorder, then quit and open OpenStage Recorder again.";

fn video_type() -> Result<&'static AVMediaType, ScreenError> {
    unsafe { AVMediaTypeVideo }
        .ok_or_else(|| ScreenError::Failed("This Mac's camera service could not be reached.".into()))
}

/// The kinds of camera to look for: the Mac's own, plugged-in ones, and an iPhone used as a camera. macOS 14
/// renamed the plugged-in kind and added the iPhone one; on macOS 13 an iPhone counts as plugged in.
fn camera_kinds() -> &'static [&'static str] {
    if crate::mac::mac_major() >= 14 {
        &[
            "AVCaptureDeviceTypeBuiltInWideAngleCamera",
            "AVCaptureDeviceTypeExternal",
            "AVCaptureDeviceTypeContinuityCamera",
        ]
    } else {
        &["AVCaptureDeviceTypeBuiltInWideAngleCamera", "AVCaptureDeviceTypeExternalUnknown"]
    }
}

fn cameras() -> Result<Vec<(CameraInfo, Retained<AVCaptureDevice>)>, ScreenError> {
    let found: Vec<(CameraInfo, Retained<AVCaptureDevice>)> = discover(camera_kinds(), video_type()?)
        .into_iter()
        .map(|device| {
            let info = CameraInfo {
                number: 0,
                name: crate::plain_name(&unsafe { device.localizedName() }.to_string()),
                id: unsafe { device.uniqueID() }.to_string(),
            };
            (info, device)
        })
        .collect();
    let infos = number_cameras(found.iter().map(|(info, _)| info.clone()).collect());
    Ok(infos.into_iter().zip(found.into_iter().map(|(_, device)| device)).collect())
}

pub struct MacCameras;

impl CameraPlatform for MacCameras {
    fn list_cameras(&self) -> Result<Vec<CameraInfo>, ScreenError> {
        Ok(cameras()?.into_iter().map(|(info, _)| info).collect())
    }

    fn start_camera(&self, camera: &CameraInfo) -> Result<StartedCamera, ScreenError> {
        let (_, device) = cameras()?
            .into_iter()
            .find(|(info, _)| (!camera.id.is_empty() && info.id == camera.id) || info.name == camera.name)
            .ok_or_else(|| {
                ScreenError::Failed(format!(
                    "The camera {} is no longer there. Is it still plugged in?",
                    camera.describe()
                ))
            })?;
        ask_permission(video_type()?, "camera", CAMERA_PERMISSION)?;
        start(&camera.name, device)
    }
}

/// The four letters a picture form is known by, such as "420v" or "dmb1", or "other".
fn form_name(code: u32) -> String {
    let letters = code.to_be_bytes();
    if letters.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
        String::from_utf8_lossy(&letters).trim().to_string()
    } else {
        "other".to_string()
    }
}

/// Whether a form is uncompressed, compressed picture by picture, or something else.
fn form_of(code: u32) -> PictureForm {
    match &code.to_be_bytes() {
        b"420v" | b"420f" | b"yuvs" | b"2vuy" | b"BGRA" | b"NV12" => PictureForm::Raw,
        b"dmb1" | b"jpeg" | b"mjpa" | b"mjpb" => PictureForm::Mjpeg,
        _ => PictureForm::Other,
    }
}

/// Every mode the camera offers: one for each of its formats and each range of rates that format has, at the
/// fastest rate of the range.
fn modes(
    device: &AVCaptureDevice,
) -> Vec<(ModeOption, String, Retained<AVCaptureDeviceFormat>, Retained<AVFrameRateRange>)> {
    let mut found = Vec::new();
    for format in unsafe { device.formats() }.iter() {
        let description = unsafe { format.formatDescription() };
        let size = unsafe { CMVideoFormatDescriptionGetDimensions(&description) };
        let code = unsafe { description.media_sub_type() };
        if size.width <= 0 || size.height <= 0 {
            continue;
        }
        for range in unsafe { format.videoSupportedFrameRateRanges() }.iter() {
            let option = ModeOption {
                width: size.width as u32,
                height: size.height as u32,
                fps: unsafe { range.maxFrameRate() },
                form: form_of(code),
            };
            found.push((option, form_name(code), format.clone(), range));
        }
    }
    found
}

/// What the picture callback shares with the recording thread.
struct Shared {
    queue: FrameQueue,
    /// When the camera was started, for the pictures' times in milliseconds.
    started_100ns: i64,
    ended: Mutex<Option<String>>,
}

define_class!(
    /// Receives the camera's pictures, on a queue of its own.
    #[unsafe(super(NSObject))]
    #[name = "OpenStageCaptureCameraOutput"]
    #[ivars = Arc<Shared>]
    struct CameraOutput;

    unsafe impl NSObjectProtocol for CameraOutput {}

    unsafe impl AVCaptureVideoDataOutputSampleBufferDelegate for CameraOutput {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn did_output(&self, _output: &AVCaptureOutput, sample: &CMSampleBuffer, _connection: &AVCaptureConnection) {
            take_picture(self.ivars(), sample);
        }
    }
);

impl CameraOutput {
    fn new(shared: Arc<Shared>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(shared);
        unsafe { msg_send![super(this), init] }
    }
}

/// Copy one picture out of the Mac's memory into the waiting line, rows from the top.
fn take_picture(shared: &Shared, sample: &CMSampleBuffer) {
    let arrived = now_100ns();
    let Some(pixels) = (unsafe { sample.image_buffer() }) else { return };
    let captured = host_100ns(unsafe { sample.presentation_time_stamp() });
    let width = CVPixelBufferGetWidth(&pixels) as u32;
    let height = CVPixelBufferGetHeight(&pixels) as u32;
    if width == 0 || height == 0 {
        return;
    }
    let row_bytes = width as usize * 4;
    let mut bgra = shared.queue.take_buffer(row_bytes * height as usize);
    let copied = unsafe {
        if CVPixelBufferLockBaseAddress(&pixels, CVPixelBufferLockFlags::ReadOnly) != 0 {
            false
        } else {
            let base = CVPixelBufferGetBaseAddress(&pixels) as *const u8;
            let pitch = CVPixelBufferGetBytesPerRow(&pixels);
            let fits = !base.is_null() && pitch >= row_bytes && bgra.len() >= row_bytes * height as usize;
            if fits {
                for y in 0..height as usize {
                    std::ptr::copy_nonoverlapping(base.add(y * pitch), bgra.as_mut_ptr().add(y * row_bytes), row_bytes);
                }
            }
            CVPixelBufferUnlockBaseAddress(&pixels, CVPixelBufferLockFlags::ReadOnly);
            fits
        }
    };
    if !copied {
        shared.queue.recycle_memory(bgra);
        return;
    }
    shared.queue.push(Frame {
        width,
        height,
        t_ms: (arrived.saturating_sub(shared.started_100ns) / 10_000).max(0) as u64,
        captured_100ns: captured,
        arrived_100ns: Some(arrived),
        bgra,
    });
}

/// Choose the camera's mode, set it, and start its pictures coming.
fn start(name: &str, device: Retained<AVCaptureDevice>) -> Result<StartedCamera, ScreenError> {
    let offered = modes(&device);
    let options: Vec<ModeOption> = offered.iter().map(|(option, ..)| option.clone()).collect();
    let Some(choice) = pick_mode(&options) else {
        return Err(ScreenError::Failed(
            "The camera offers no picture size this program can record (it needs at least 320 by 180, an even width and height, and 5 pictures a second).".into(),
        ));
    };
    let (chosen, form, format, range) = &offered[choice];

    let input = unsafe { AVCaptureDeviceInput::deviceInputWithDevice_error(&device) }.map_err(|e| {
        ScreenError::Failed(format!(
            "The Mac would not open the camera {name}: {} Another program may be using it.",
            e.localizedDescription()
        ))
    })?;
    let session = unsafe { AVCaptureSession::new() };
    let output = unsafe { AVCaptureVideoDataOutput::new() };
    // Ask for blue-green-red pixels, the same as the screen's.
    let key: &NSString = unsafe { &*(kCVPixelBufferPixelFormatTypeKey as *const _ as *const NSString) };
    let bgra = NSNumber::new_u32(kCVPixelFormatType_32BGRA);
    let settings: Retained<NSDictionary<NSString, AnyObject>> =
        unsafe { Retained::cast_unchecked(NSDictionary::<NSString, NSNumber>::from_retained_objects(&[key], &[bgra])) };
    unsafe {
        output.setVideoSettings(Some(&settings));
        output.setAlwaysDiscardsLateVideoFrames(true);
    }
    let shared =
        Arc::new(Shared { queue: FrameQueue::new(QUEUE_DEPTH), started_100ns: now_100ns(), ended: Mutex::new(None) });
    let delegate = CameraOutput::new(Arc::clone(&shared));
    let queue = crate::mac::callback_queue("org.openstage.capture.camera");
    unsafe { output.setSampleBufferDelegate_queue(Some(ProtocolObject::from_ref(&*delegate)), Some(&queue)) };

    // The camera stays locked from setting its format until the session runs, or the session would choose a format
    // of its own when it starts.
    let locked = unsafe { device.lockForConfiguration() }.is_ok();
    unsafe { session.beginConfiguration() };
    let added = unsafe { session.canAddInput(&input) && session.canAddOutput(&output) };
    if added {
        unsafe {
            session.addInput(&input);
            session.addOutput(&output);
        }
        if locked {
            unsafe {
                device.setActiveFormat(format);
                device.setActiveVideoMinFrameDuration(range.minFrameDuration());
            }
        }
    }
    unsafe { session.commitConfiguration() };
    if !added {
        if locked {
            unsafe { device.unlockForConfiguration() };
        }
        return Err(ScreenError::Failed(format!(
            "The Mac would not let this program use the camera {name}. Another program may be using it."
        )));
    }
    unsafe { session.startRunning() };
    if locked {
        unsafe { device.unlockForConfiguration() };
    }
    if !unsafe { session.isRunning() } {
        return Err(ScreenError::Failed(format!(
            "The Mac would not start the camera {name}. If it is allowed in System Settings, Privacy and Security, Camera, another program may be using it."
        )));
    }

    // The size actually set, in case the camera would not take the format chosen.
    let (width, height) = if locked {
        (chosen.width, chosen.height)
    } else {
        let description = unsafe { device.activeFormat().formatDescription() };
        let size = unsafe { CMVideoFormatDescriptionGetDimensions(&description) };
        (size.width.max(0) as u32, size.height.max(0) as u32)
    };
    let mode = CameraMode { width, height, fps: chosen.fps, format: form.clone() };
    let source = CameraSource {
        shared,
        session,
        device,
        name: name.to_string(),
        _output: output,
        _delegate: delegate,
        _queue: queue,
    };
    Ok(StartedCamera { source: Box::new(source), mode })
}

/// A camera sending pictures.
struct CameraSource {
    shared: Arc<Shared>,
    session: Retained<AVCaptureSession>,
    device: Retained<AVCaptureDevice>,
    name: String,
    _output: Retained<AVCaptureVideoDataOutput>,
    _delegate: Retained<CameraOutput>,
    _queue: DispatchRetained<DispatchQueue>,
}

impl FrameSource for CameraSource {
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
    fn ended(&self) -> Option<String> {
        let mut ended = self.shared.ended.lock().unwrap_or_else(|e| e.into_inner());
        if ended.is_none() {
            if !unsafe { self.device.isConnected() } {
                *ended = Some(format!("The camera {} was unplugged or turned off.", self.name));
            } else if !unsafe { self.session.isRunning() } {
                *ended = Some(format!(
                    "The camera {} stopped sending pictures (another program may have taken it).",
                    self.name
                ));
            }
        }
        ended.clone()
    }
}

impl Drop for CameraSource {
    fn drop(&mut self) {
        unsafe { self.session.stopRunning() };
    }
}
