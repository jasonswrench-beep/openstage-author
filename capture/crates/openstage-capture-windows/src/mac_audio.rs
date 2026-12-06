// SPDX-License-Identifier: Apache-2.0
//! The Mac side of sound: the microphone through AVFoundation's capture session, and the sound the Mac itself
//! plays through ScreenCaptureKit (macOS 13 or later), the same service the screen capture uses.
//!
//! This file only builds on a Mac. It has been type-checked for a Mac but never run. Treat every line of it as
//! unproven until the owner has recorded with it on a Mac.
//!
//! Both kinds of sound are turned into the same thing the Windows side gives: 48,000 samples a second, stereo,
//! 16 bits, interleaved, in packets stamped on the Mac's host clock (the clock [`crate::timing::now_100ns`] reads,
//! and the one the screen's pictures are stamped on).
//!
//! On a Mac the sound the computer plays is not taken from one output device: ScreenCaptureKit hands over all of
//! it, whichever speakers or headphones it goes to. So there is exactly one "sound output" to choose.

use crate::audio::{
    AudioDevice, AudioInfo, AudioPacket, AudioPlatform, AudioSource, DeviceKind, CHANNELS, SAMPLE_RATE,
};
use crate::mac::{callback_queue, host_100ns, mac_major, shareable_content, start_stream, stop_stream};
use crate::ScreenError;
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::{Bool, ProtocolObject};
use objc2::{define_class, msg_send, AllocAnyThread, DefinedClass};
use objc2_av_foundation::{
    AVAuthorizationStatus, AVCaptureAudioDataOutput, AVCaptureAudioDataOutputSampleBufferDelegate, AVCaptureConnection,
    AVCaptureDevice, AVCaptureDeviceDiscoverySession, AVCaptureDeviceInput, AVCaptureDevicePosition, AVCaptureOutput,
    AVCaptureSession, AVMediaType, AVMediaTypeAudio,
};
use objc2_avf_audio::{
    AVFormatIDKey, AVLinearPCMBitDepthKey, AVLinearPCMIsBigEndianKey, AVLinearPCMIsFloatKey,
    AVLinearPCMIsNonInterleaved, AVNumberOfChannelsKey, AVSampleRateKey,
};
use objc2_core_audio_types::{
    kAudioFormatFlagIsFloat, kAudioFormatFlagIsSignedInteger, kAudioFormatLinearPCM, AudioBuffer, AudioBufferList,
};
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::CGMainDisplayID;
use objc2_core_media::{
    kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment, CMAudioFormatDescriptionGetStreamBasicDescription,
    CMBlockBuffer, CMSampleBuffer, CMTime,
};
use objc2_foundation::{NSArray, NSDictionary, NSError, NSNumber, NSObject, NSObjectProtocol, NSString};
use objc2_screen_capture_kit::{
    SCContentFilter, SCStream, SCStreamConfiguration, SCStreamDelegate, SCStreamOutput, SCStreamOutputType, SCWindow,
};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// The id of the one sound output a Mac has to choose from.
const SYSTEM_ID: &str = "system";
/// What that sound output is called.
const SYSTEM_NAME: &str = "All sound this Mac plays";
/// How long to wait for the author to answer the Mac's question about the microphone or the camera.
const PERMISSION_WAIT: Duration = Duration::from_secs(60);
/// A jump in the sound's times bigger than this counts as a moment of lost sound (100 nanosecond units: 20 ms).
const GAP_100NS: i64 = 200_000;

/// What to tell the author when the Mac does not let this program use the microphone.
pub(crate) const MICROPHONE_PERMISSION: &str = "The Mac has not allowed OpenStage Recorder to use the microphone. Open System Settings, choose Privacy and Security, then Microphone, turn on OpenStage Recorder, then quit and open OpenStage Recorder again.";

/// The media type AVFoundation calls sound.
fn audio_type() -> Result<&'static AVMediaType, ScreenError> {
    unsafe { AVMediaTypeAudio }
        .ok_or_else(|| ScreenError::Failed("This Mac's sound service could not be reached.".into()))
}

/// Make sure the Mac lets this program use a microphone or a camera, asking the author if it has not been asked
/// yet. `what` is "microphone" or "camera"; `refused` is what to say when it is not allowed.
pub(crate) fn ask_permission(media: &AVMediaType, what: &str, refused: &str) -> Result<(), ScreenError> {
    let status = unsafe { AVCaptureDevice::authorizationStatusForMediaType(media) };
    if status == AVAuthorizationStatus::Authorized {
        return Ok(());
    }
    if status == AVAuthorizationStatus::Restricted {
        return Err(ScreenError::Failed(format!(
            "This Mac is set up so that no program may use the {what} (a school or work setting, or Screen Time, may be blocking it). Ask whoever manages this Mac to allow it."
        )));
    }
    if status != AVAuthorizationStatus::NotDetermined {
        return Err(ScreenError::Failed(refused.to_string()));
    }
    // Not asked yet: the Mac shows its question now, and says the answer here.
    let (tx, rx) = mpsc::channel::<bool>();
    let handler = RcBlock::new(move |granted: Bool| {
        let _ = tx.send(granted.as_bool());
    });
    unsafe { AVCaptureDevice::requestAccessForMediaType_completionHandler(media, &handler) };
    match rx.recv_timeout(PERMISSION_WAIT) {
        Ok(true) => Ok(()),
        Ok(false) => Err(ScreenError::Failed(refused.to_string())),
        Err(_) => Err(ScreenError::Failed(format!(
            "The Mac asked whether OpenStage Recorder may use the {what}, and there was no answer within a minute. Answer the question (or allow it in System Settings, Privacy and Security, {}), then try again.",
            capitalised(what)
        ))),
    }
}

fn capitalised(word: &str) -> String {
    let mut letters = word.chars();
    match letters.next() {
        Some(first) => first.to_uppercase().chain(letters).collect(),
        None => String::new(),
    }
}

/// Devices of the given kinds, as the Mac lists them. The kinds are given by name rather than through Apple's
/// constants, because some of the constants only exist on newer versions of macOS and a missing one would stop
/// the program from opening at all on an older Mac.
pub(crate) fn discover(kinds: &[&str], media: &AVMediaType) -> Vec<Retained<AVCaptureDevice>> {
    let names: Vec<Retained<NSString>> = kinds.iter().map(|k| NSString::from_str(k)).collect();
    let kinds = NSArray::from_retained_slice(&names);
    let session = unsafe {
        AVCaptureDeviceDiscoverySession::discoverySessionWithDeviceTypes_mediaType_position(
            &kinds,
            Some(media),
            AVCaptureDevicePosition::Unspecified,
        )
    };
    unsafe { session.devices() }.iter().collect()
}

/// The kinds of microphone to look for: macOS 14 renamed them.
fn microphone_kinds() -> &'static [&'static str] {
    if mac_major() >= 14 {
        &["AVCaptureDeviceTypeMicrophone", "AVCaptureDeviceTypeExternal"]
    } else {
        &["AVCaptureDeviceTypeBuiltInMicrophone", "AVCaptureDeviceTypeExternalUnknown"]
    }
}

fn microphones() -> Result<Vec<Retained<AVCaptureDevice>>, ScreenError> {
    Ok(discover(microphone_kinds(), audio_type()?))
}

pub struct MacAudio;

impl AudioPlatform for MacAudio {
    fn list_devices(&self) -> Result<Vec<AudioDevice>, ScreenError> {
        let default_id = unsafe { AVCaptureDevice::defaultDeviceWithMediaType(audio_type()?) }
            .map(|d| unsafe { d.uniqueID() }.to_string());
        let mut all: Vec<AudioDevice> = microphones()?
            .iter()
            .enumerate()
            .map(|(i, device)| {
                let id = unsafe { device.uniqueID() }.to_string();
                AudioDevice {
                    kind: DeviceKind::Microphone,
                    number: i as u32 + 1,
                    name: crate::plain_name(&unsafe { device.localizedName() }.to_string()),
                    is_default: default_id.as_deref() == Some(id.as_str()),
                    id,
                }
            })
            .collect();
        all.push(system_output());
        Ok(all)
    }

    fn start_microphone(&self, device: Option<&AudioDevice>) -> Result<Box<dyn AudioSource>, ScreenError> {
        start_microphone(device)
    }

    fn start_system_audio(&self, _device: Option<&AudioDevice>) -> Result<Box<dyn AudioSource>, ScreenError> {
        // There is only one sound output on a Mac (all of the Mac's sound), so the choice does not matter.
        start_system_sound()
    }

    fn default_output_id(&self) -> Result<Option<String>, ScreenError> {
        Ok(Some(SYSTEM_ID.to_string()))
    }
}

fn system_output() -> AudioDevice {
    AudioDevice {
        kind: DeviceKind::SoundOutput,
        number: 1,
        name: SYSTEM_NAME.to_string(),
        is_default: true,
        id: SYSTEM_ID.to_string(),
    }
}

/// What the sound callbacks share with the reader.
struct Shared {
    packets: Mutex<Vec<AudioPacket>>,
    lost: AtomicU64,
    failure: Mutex<Option<String>>,
    /// While set, what is heard is thrown away (recording is paused).
    paused: AtomicBool,
    /// When the next packet should start if nothing was lost, on the host clock.
    next_100ns: Mutex<Option<i64>>,
    /// Whether a gap in the times counts as lost sound. The microphone sends sound all the time, so a gap means
    /// something was lost; ScreenCaptureKit may send nothing while the Mac is silent, so for it only time going
    /// backwards counts.
    count_gaps: bool,
}

impl Shared {
    fn new(count_gaps: bool) -> Arc<Self> {
        Arc::new(Self {
            packets: Mutex::new(Vec::new()),
            lost: AtomicU64::new(0),
            failure: Mutex::new(None),
            paused: AtomicBool::new(false),
            next_100ns: Mutex::new(None),
            count_gaps,
        })
    }

    fn fail(&self, words: String) {
        self.failure.lock().unwrap_or_else(|e| e.into_inner()).get_or_insert(words);
    }

    /// Take one buffer of sound from the Mac.
    fn take(&self, sample: &CMSampleBuffer) {
        let arrived = crate::timing::now_100ns();
        if self.paused.load(Ordering::Relaxed) {
            // Sound heard while paused is not part of the recording; the gap it leaves is not lost sound either.
            *self.next_100ns.lock().unwrap_or_else(|e| e.into_inner()) = None;
            return;
        }
        let Some((samples, rate)) = (unsafe { interleaved(sample) }) else { return };
        if samples.is_empty() {
            return;
        }
        let captured = host_100ns(unsafe { sample.presentation_time_stamp() });
        if let Some(captured) = captured {
            let frames = (samples.len() / CHANNELS as usize) as i64;
            let mut next = self.next_100ns.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(expected) = *next {
                let jump = captured - expected;
                if jump < -GAP_100NS || (self.count_gaps && jump > GAP_100NS) {
                    self.lost.fetch_add(1, Ordering::Relaxed);
                }
            }
            *next = Some(captured + frames * 10_000_000 / rate.max(1.0) as i64);
        }
        let packet = AudioPacket { samples, captured_100ns: captured, arrived_100ns: Some(arrived) };
        self.packets.lock().unwrap_or_else(|e| e.into_inner()).push(packet);
    }
}

/// The sound in a buffer as interleaved 16-bit stereo, and the rate it was taken at. The Mac may give 32-bit
/// floating point or 16-bit whole numbers, interleaved or one channel after another; one channel is spread over
/// both. `None` if the buffer holds something else.
unsafe fn interleaved(sample: &CMSampleBuffer) -> Option<(Vec<i16>, f64)> {
    let format = sample.format_description()?;
    let description = CMAudioFormatDescriptionGetStreamBasicDescription(&format).as_ref()?;
    if description.mFormatID != kAudioFormatLinearPCM {
        return None;
    }
    let float = description.mFormatFlags & kAudioFormatFlagIsFloat != 0;
    let bits = description.mBitsPerChannel;
    let width = match (float, bits) {
        (true, 32) => 4usize,
        (false, 16) if description.mFormatFlags & kAudioFormatFlagIsSignedInteger != 0 => 2usize,
        _ => return None,
    };
    let frames = sample.num_samples().max(0) as usize;
    if frames == 0 {
        return Some((Vec::new(), description.mSampleRate));
    }

    // First ask how big the list of buffers is, then get it, in memory aligned for it.
    let mut needed = 0usize;
    let _ = sample.audio_buffer_list_with_retained_block_buffer(
        &mut needed,
        std::ptr::null_mut(),
        0,
        None,
        None,
        0,
        std::ptr::null_mut(),
    );
    if needed < std::mem::size_of::<AudioBufferList>() {
        needed = std::mem::size_of::<AudioBufferList>();
    }
    let mut memory = vec![0u64; needed.div_ceil(8)];
    let list = memory.as_mut_ptr() as *mut AudioBufferList;
    let mut block: *mut CMBlockBuffer = std::ptr::null_mut();
    let status = sample.audio_buffer_list_with_retained_block_buffer(
        std::ptr::null_mut(),
        list,
        needed,
        None,
        None,
        kCMSampleBufferFlag_AudioBufferList_Assure16ByteAlignment,
        &mut block,
    );
    // The block holds the sound while it is read, and is let go of when this ends.
    let _block = NonNull::new(block).map(|b| CFRetained::from_raw(b));
    if status != 0 {
        return None;
    }
    let count = (*list).mNumberBuffers as usize;
    let buffers: &[AudioBuffer] = std::slice::from_raw_parts((*list).mBuffers.as_ptr(), count);

    // Where each channel is: its buffer's memory, how many channels share that buffer, and which one it is.
    let mut channels: Vec<(*const u8, usize, usize, usize)> = Vec::new();
    for buffer in buffers {
        let shared_by = buffer.mNumberChannels.max(1) as usize;
        if buffer.mData.is_null() {
            continue;
        }
        let frames_here = buffer.mDataByteSize as usize / (width * shared_by);
        for k in 0..shared_by {
            channels.push((buffer.mData as *const u8, shared_by, k, frames_here));
        }
    }
    if channels.is_empty() {
        return None;
    }
    let frames = channels.iter().map(|c| c.3).min().unwrap_or(0).min(frames);
    let out_channels = CHANNELS as usize;
    let mut out = Vec::with_capacity(frames * out_channels);
    for f in 0..frames {
        for c in 0..out_channels {
            let (data, shared_by, k, _) = channels[c.min(channels.len() - 1)];
            let at = data.add((f * shared_by + k) * width);
            let value = if float {
                let v = (at as *const f32).read_unaligned();
                let v = if v.is_finite() { v.clamp(-1.0, 1.0) } else { 0.0 };
                (v * i16::MAX as f32).round() as i16
            } else {
                (at as *const i16).read_unaligned()
            };
            out.push(value);
        }
    }
    Some((out, description.mSampleRate))
}

/// Sound from the Mac, however it is being listened to.
struct MacSound {
    info: AudioInfo,
    shared: Arc<Shared>,
    listening: Listening,
}

enum Listening {
    /// All the sound the Mac plays, through ScreenCaptureKit.
    Stream {
        stream: Retained<SCStream>,
        _output: Retained<SoundOutput>,
        _queue: DispatchRetained<DispatchQueue>,
        stopped: bool,
    },
    /// A microphone, through a capture session.
    Session {
        session: Retained<AVCaptureSession>,
        device: Retained<AVCaptureDevice>,
        _output: Retained<AVCaptureAudioDataOutput>,
        _delegate: Retained<MicrophoneOutput>,
        _queue: DispatchRetained<DispatchQueue>,
    },
}

impl AudioSource for MacSound {
    fn info(&self) -> &AudioInfo {
        &self.info
    }

    fn read(&mut self) -> Vec<i16> {
        self.read_packets().into_iter().flat_map(|p| p.samples).collect()
    }

    fn read_packets(&mut self) -> Vec<AudioPacket> {
        std::mem::take(&mut *self.shared.packets.lock().unwrap_or_else(|e| e.into_inner()))
    }

    fn discontinuities(&self) -> u64 {
        self.shared.lost.load(Ordering::Relaxed)
    }

    fn failure(&self) -> Option<String> {
        if let Some(words) = self.shared.failure.lock().unwrap_or_else(|e| e.into_inner()).clone() {
            return Some(words);
        }
        if let Listening::Session { session, device, .. } = &self.listening {
            if !unsafe { device.isConnected() } {
                return Some(format!("The microphone {} was unplugged or turned off.", self.info.device));
            }
            if !unsafe { session.isRunning() } {
                return Some(format!(
                    "The Mac stopped listening to the microphone {} (another program may have taken it).",
                    self.info.device
                ));
            }
        }
        None
    }

    fn set_paused(&mut self, paused: bool) {
        self.shared.paused.store(paused, Ordering::Relaxed);
    }
}

impl Drop for MacSound {
    fn drop(&mut self) {
        match &mut self.listening {
            Listening::Stream { stream, stopped, .. } => {
                if !*stopped {
                    *stopped = true;
                    stop_stream(stream);
                }
            }
            Listening::Session { session, .. } => unsafe { session.stopRunning() },
        }
    }
}

define_class!(
    /// Receives the sound ScreenCaptureKit hands over, on a queue of its own.
    #[unsafe(super(NSObject))]
    #[name = "OpenStageCaptureSoundOutput"]
    #[ivars = Arc<Shared>]
    struct SoundOutput;

    unsafe impl NSObjectProtocol for SoundOutput {}

    unsafe impl SCStreamOutput for SoundOutput {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn did_output(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            // The tiny pictures the stream also takes are only there to keep it happy, and are ignored.
            if kind == SCStreamOutputType::Audio {
                self.ivars().take(sample);
            }
        }
    }

    unsafe impl SCStreamDelegate for SoundOutput {
        #[unsafe(method(stream:didStopWithError:))]
        fn did_stop(&self, _stream: &SCStream, error: &NSError) {
            let words = error.localizedDescription().to_string();
            self.ivars().fail(format!("The Mac stopped capturing the sound it plays ({words})."));
        }
    }
);

impl SoundOutput {
    fn new(shared: Arc<Shared>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(shared);
        unsafe { msg_send![super(this), init] }
    }
}

define_class!(
    /// Receives the microphone's sound, on a queue of its own.
    #[unsafe(super(NSObject))]
    #[name = "OpenStageCaptureMicrophoneOutput"]
    #[ivars = Arc<Shared>]
    struct MicrophoneOutput;

    unsafe impl NSObjectProtocol for MicrophoneOutput {}

    unsafe impl AVCaptureAudioDataOutputSampleBufferDelegate for MicrophoneOutput {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn did_output(&self, _output: &AVCaptureOutput, sample: &CMSampleBuffer, _connection: &AVCaptureConnection) {
            self.ivars().take(sample);
        }
    }
);

impl MicrophoneOutput {
    fn new(shared: Arc<Shared>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(shared);
        unsafe { msg_send![super(this), init] }
    }
}

/// Listen to everything the Mac plays: a ScreenCaptureKit stream of the main display that captures its sound,
/// with pictures as small and as rare as it allows.
fn start_system_sound() -> Result<Box<dyn AudioSource>, ScreenError> {
    let content = shareable_content()?;
    let displays = unsafe { content.displays() };
    let main = CGMainDisplayID();
    let display = displays
        .iter()
        .find(|d| unsafe { d.displayID() } == main)
        .or_else(|| displays.firstObject())
        .ok_or_else(|| ScreenError::Failed("The Mac has no display to capture its sound with.".into()))?;
    let none: Retained<NSArray<SCWindow>> = NSArray::new();
    let filter =
        unsafe { SCContentFilter::initWithDisplay_excludingWindows(SCContentFilter::alloc(), &display, &none) };
    let config = unsafe { SCStreamConfiguration::new() };
    unsafe {
        config.setCapturesAudio(true);
        // This program's own sounds (its cues) are not part of the recording.
        config.setExcludesCurrentProcessAudio(true);
        config.setSampleRate(SAMPLE_RATE as isize);
        config.setChannelCount(CHANNELS as isize);
        config.setWidth(2);
        config.setHeight(2);
        config.setShowsCursor(false);
        config.setMinimumFrameInterval(CMTime::new(10, 1));
    }
    let shared = Shared::new(false);
    let output = SoundOutput::new(Arc::clone(&shared));
    let stream = unsafe {
        SCStream::initWithFilter_configuration_delegate(
            SCStream::alloc(),
            &filter,
            &config,
            Some(ProtocolObject::from_ref(&*output)),
        )
    };
    let queue = callback_queue("org.openstage.capture.sound");
    // Pictures are listened for too, though thrown away: a stream with no one taking its pictures complains.
    for kind in [SCStreamOutputType::Audio, SCStreamOutputType::Screen] {
        unsafe {
            stream.addStreamOutput_type_sampleHandlerQueue_error(ProtocolObject::from_ref(&*output), kind, Some(&queue))
        }
        .map_err(|e| {
            ScreenError::Failed(format!("Could not listen to the sound the Mac plays: {}", e.localizedDescription()))
        })?;
    }
    start_stream(&stream)?;
    Ok(Box::new(MacSound {
        info: AudioInfo { device: SYSTEM_NAME.to_string(), sample_rate: SAMPLE_RATE, channels: CHANNELS },
        shared,
        listening: Listening::Stream { stream, _output: output, _queue: queue, stopped: false },
    }))
}

/// The settings that ask the Mac for plain 16-bit interleaved sound at the recording's rate and channels.
fn sixteen_bit_settings() -> Option<Retained<NSDictionary<NSString, NSNumber>>> {
    let keys: [&NSString; 7] = unsafe {
        [
            AVFormatIDKey?,
            AVSampleRateKey?,
            AVNumberOfChannelsKey?,
            AVLinearPCMBitDepthKey?,
            AVLinearPCMIsFloatKey?,
            AVLinearPCMIsNonInterleaved?,
            AVLinearPCMIsBigEndianKey?,
        ]
    };
    let values = [
        NSNumber::new_u32(kAudioFormatLinearPCM),
        NSNumber::new_f64(SAMPLE_RATE as f64),
        NSNumber::new_u32(CHANNELS as u32),
        NSNumber::new_u32(16),
        NSNumber::new_bool(false),
        NSNumber::new_bool(false),
        NSNumber::new_bool(false),
    ];
    Some(NSDictionary::from_retained_objects(&keys, &values))
}

fn start_microphone(chosen: Option<&AudioDevice>) -> Result<Box<dyn AudioSource>, ScreenError> {
    let media = audio_type()?;
    let device = match chosen {
        Some(c) => unsafe { AVCaptureDevice::deviceWithUniqueID(&NSString::from_str(&c.id)) }.ok_or_else(|| {
            ScreenError::Failed(format!("The microphone {} is no longer there. Is it still plugged in?", c.name))
        })?,
        None => unsafe { AVCaptureDevice::defaultDeviceWithMediaType(media) }
            .ok_or_else(|| ScreenError::Failed("No microphone was found on this Mac.".into()))?,
    };
    let name = crate::plain_name(&unsafe { device.localizedName() }.to_string());
    ask_permission(media, "microphone", MICROPHONE_PERMISSION)?;

    let input = unsafe { AVCaptureDeviceInput::deviceInputWithDevice_error(&device) }.map_err(|e| {
        ScreenError::Failed(format!(
            "The Mac would not open the microphone {name}: {} Another program may be using it.",
            e.localizedDescription()
        ))
    })?;
    let session = unsafe { AVCaptureSession::new() };
    let output = unsafe { AVCaptureAudioDataOutput::new() };
    if let Some(settings) = sixteen_bit_settings() {
        // An NSDictionary of numbers is also an NSDictionary of objects.
        let settings =
            unsafe { Retained::cast_unchecked::<NSDictionary<NSString, objc2::runtime::AnyObject>>(settings) };
        unsafe { output.setAudioSettings(Some(&settings)) };
    }
    let shared = Shared::new(true);
    let delegate = MicrophoneOutput::new(Arc::clone(&shared));
    let queue = callback_queue("org.openstage.capture.microphone");
    unsafe { output.setSampleBufferDelegate_queue(Some(ProtocolObject::from_ref(&*delegate)), Some(&queue)) };

    unsafe { session.beginConfiguration() };
    let added = unsafe { session.canAddInput(&input) && session.canAddOutput(&output) };
    if added {
        unsafe {
            session.addInput(&input);
            session.addOutput(&output);
        }
    }
    unsafe { session.commitConfiguration() };
    if !added {
        return Err(ScreenError::Failed(format!(
            "The Mac would not let this program listen to the microphone {name}. Another program may be using it."
        )));
    }
    unsafe { session.startRunning() };
    if !unsafe { session.isRunning() } {
        return Err(ScreenError::Failed(format!(
            "The Mac would not start the microphone {name}. If it is allowed in System Settings, Privacy and Security, Microphone, another program may be using it."
        )));
    }
    Ok(Box::new(MacSound {
        info: AudioInfo { device: name, sample_rate: SAMPLE_RATE, channels: CHANNELS },
        shared,
        listening: Listening::Session { session, device, _output: output, _delegate: delegate, _queue: queue },
    }))
}
