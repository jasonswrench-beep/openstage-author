// SPDX-License-Identifier: Apache-2.0
//! The Mac side of the video tools: Apple's AVAssetWriter makes an H.264 MP4 (with AAC sound when asked), and
//! AVAssetReader reads a file back the way a player would.
//!
//! This file only builds on a Mac. It has been type-checked for Apple silicon but has never been run. Treat every
//! line of it as unproven until the owner records and plays back a file on a Mac.

use crate::mac::{host_100ns, Handed};
use crate::video::{AudioInspection, AudioSpec, EncoderInfo, SinkSpec, VideoInspection, VideoPlatform, VideoSink};
use crate::{Frame, ScreenError, SinkWork};
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::AnyObject;
use objc2::AllocAnyThread;
use objc2_av_foundation::{
    AVAssetReader, AVAssetReaderStatus, AVAssetReaderTrackOutput, AVAssetTrack, AVAssetWriter, AVAssetWriterInput,
    AVAssetWriterInputPixelBufferAdaptor, AVAssetWriterStatus, AVFileTypeMPEG4, AVMediaType, AVMediaTypeAudio,
    AVMediaTypeVideo, AVURLAsset, AVVideoAverageBitRateKey, AVVideoCodecKey, AVVideoCodecTypeH264,
    AVVideoCompressionPropertiesKey, AVVideoExpectedSourceFrameRateKey, AVVideoHeightKey,
    AVVideoMaxKeyFrameIntervalKey, AVVideoProfileLevelH264HighAutoLevel, AVVideoProfileLevelKey, AVVideoWidthKey,
};
use objc2_avf_audio::{AVEncoderBitRateKey, AVFormatIDKey, AVNumberOfChannelsKey, AVSampleRateKey};
use objc2_core_audio_types::{
    kAudioFormatFlagIsPacked, kAudioFormatFlagIsSignedInteger, kAudioFormatLinearPCM, kAudioFormatMPEG4AAC,
    AudioStreamBasicDescription,
};
use objc2_core_foundation::{CFRetained, CFString};
use objc2_core_media::{
    kCMBlockBufferAssureMemoryNowFlag, CMAudioFormatDescriptionCreate,
    CMAudioSampleBufferCreateReadyWithPacketDescriptions, CMBlockBuffer, CMFormatDescription, CMSampleBuffer, CMTime,
    CMVideoFormatDescriptionGetDimensions,
};
use objc2_core_video::{
    kCVPixelBufferHeightKey, kCVPixelBufferPixelFormatTypeKey, kCVPixelBufferWidthKey, kCVPixelFormatType_32BGRA,
    kCVReturnSuccess, CVPixelBuffer, CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferPool, CVPixelBufferUnlockBaseAddress,
};
use objc2_foundation::{NSArray, NSDictionary, NSError, NSNumber, NSString, NSURL};
use std::path::Path;
use std::ptr::NonNull;
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Times in this program are in units of 100 nanoseconds: ten million to the second.
const TIMESCALE: i32 = 10_000_000;
/// How long to wait for the writer to be ready for the next picture or piece of sound.
const READY_WAIT: Duration = Duration::from_secs(10);
/// How long to wait for the writer to complete the file.
const FINISH_WAIT: Duration = Duration::from_secs(60);
/// How long to wait for the Mac to look inside a video file.
const LOAD_WAIT: Duration = Duration::from_secs(10);

fn failed(words: String) -> ScreenError {
    ScreenError::Failed(words)
}

/// A key or value Apple's frameworks give as an optional constant; missing only on a far older macOS.
fn constant<T: ?Sized>(value: Option<&'static T>, name: &str) -> Result<&'static T, ScreenError> {
    value.ok_or_else(|| failed(format!("This version of macOS does not offer {name}, which the video file needs.")))
}

/// A Core Foundation string used as a dictionary key, as the Foundation string it is the same object as.
fn cf_key(key: &CFString) -> &NSString {
    unsafe { &*(key as *const CFString as *const NSString) }
}

fn number_i64(value: i64) -> Retained<NSNumber> {
    NSNumber::numberWithLongLong(value)
}

fn number_f64(value: f64) -> Retained<NSNumber> {
    NSNumber::numberWithDouble(value)
}

/// A settings dictionary from keys and values.
fn settings(pairs: &[(&NSString, &AnyObject)]) -> Retained<NSDictionary<NSString, AnyObject>> {
    let keys: Vec<&NSString> = pairs.iter().map(|(k, _)| *k).collect();
    let values: Vec<&AnyObject> = pairs.iter().map(|(_, v)| *v).collect();
    NSDictionary::from_slices(&keys, &values)
}

/// The writer's own words about what went wrong, or a plain fallback.
fn writer_words(writer: &AVAssetWriter) -> String {
    unsafe { writer.error() }
        .map(|e| e.localizedDescription().to_string())
        .unwrap_or_else(|| "the Mac gave no reason".to_string())
}

pub struct MacVideo;

impl VideoPlatform for MacVideo {
    fn start_media(&self) -> Result<(), ScreenError> {
        // The Mac's video tools need nothing started first.
        Ok(())
    }

    fn h264_encoders(&self) -> Result<Vec<EncoderInfo>, ScreenError> {
        // Every Mac with Apple silicon encodes H.264 in its media engine; AVAssetWriter picks it by itself.
        Ok(vec![EncoderInfo { name: "Apple H.264 encoder (media engine)".to_string(), hardware: true }])
    }

    fn aac_encoder_available(&self) -> Result<bool, ScreenError> {
        // macOS always has Apple's AAC encoder.
        Ok(true)
    }

    fn create_sink(&self, spec: &SinkSpec) -> Result<Box<dyn VideoSink>, ScreenError> {
        Ok(Box::new(unsafe { MacSink::create(spec) }?))
    }

    fn inspect_video(&self, path: &Path) -> Result<VideoInspection, ScreenError> {
        unsafe { inspect(path) }
    }

    fn process_cpu_time(&self) -> Option<Duration> {
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) } != 0 {
            return None;
        }
        let time = |t: libc::timeval| Duration::new(t.tv_sec.max(0) as u64, (t.tv_usec.max(0) as u32) * 1000);
        Some(time(usage.ru_utime) + time(usage.ru_stime))
    }

    fn thread_cpu_time(&self) -> Option<Duration> {
        let mut now = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        if unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut now) } != 0 {
            return None;
        }
        Some(Duration::new(now.tv_sec.max(0) as u64, now.tv_nsec.max(0) as u32))
    }

    fn logical_cores(&self) -> u32 {
        std::thread::available_parallelism().map(|n| n.get() as u32).unwrap_or(1)
    }

    fn process_memory_mb(&self) -> Option<f64> {
        // The memory in use right now (resident size, like Windows' working set), from proc_pidinfo's task
        // information. getrusage's maxrss would only give the highest it has ever been.
        let mut info: libc::proc_taskinfo = unsafe { std::mem::zeroed() };
        let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
        let got = unsafe {
            libc::proc_pidinfo(
                libc::getpid(),
                libc::PROC_PIDTASKINFO,
                0,
                &mut info as *mut libc::proc_taskinfo as *mut libc::c_void,
                size,
            )
        };
        (got == size).then(|| info.pti_resident_size as f64 / (1024.0 * 1024.0))
    }
}

/// An MP4 file being written by AVAssetWriter.
struct MacSink {
    writer: Retained<AVAssetWriter>,
    video: Retained<AVAssetWriterInput>,
    adaptor: Retained<AVAssetWriterInputPixelBufferAdaptor>,
    /// The sound track: its format, its input, and the description of the plain sound handed in.
    audio: Option<(AudioSpec, Retained<AVAssetWriterInput>, CFRetained<CMFormatDescription>)>,
    width: u32,
    height: u32,
    /// Whether the writer's session has started (at the first picture or sound).
    started: bool,
    /// Where the last picture or piece of sound ends, so the last picture is shown for its whole time.
    end_100ns: i64,
    work: SinkWork,
}

impl MacSink {
    unsafe fn create(spec: &SinkSpec) -> Result<Self, ScreenError> {
        let (width, height) = (spec.width, spec.height);
        // AVAssetWriter will not write over a file that is already there; Windows' writer replaces it, so do that.
        if spec.path.exists() {
            std::fs::remove_file(&spec.path)
                .map_err(|e| failed(format!("Could not replace the old file {}: {e}", spec.path.display())))?;
        }
        let url = NSURL::from_file_path(&spec.path)
            .ok_or_else(|| failed(format!("The Mac cannot use {} as a file name.", spec.path.display())))?;
        let file_type = constant(AVFileTypeMPEG4, "the MP4 file type")?;
        let writer =
            AVAssetWriter::initWithURL_fileType_error(AVAssetWriter::alloc(), &url, file_type).map_err(|e| {
                failed(format!("Could not create the video file {}: {}", spec.path.display(), e.localizedDescription()))
            })?;
        if spec.fragmented {
            // Write the file in short self-contained pieces about every two seconds, so a file cut off by a
            // crash still plays up to the last whole piece.
            writer.setMovieFragmentInterval(CMTime::new(2 * TIMESCALE as i64, TIMESCALE));
            writer.setShouldOptimizeForNetworkUse(false);
        }

        // What goes into the file: H.264.
        let mut compression: Vec<(&NSString, Retained<NSNumber>)> = vec![
            (
                constant(AVVideoAverageBitRateKey, "the video quality setting")?,
                number_i64(spec.bitrate_kbps as i64 * 1000),
            ),
            (constant(AVVideoExpectedSourceFrameRateKey, "the frame rate setting")?, number_i64(spec.fps as i64)),
        ];
        if spec.fragmented {
            // A fresh starting point every second, so every piece of the file can be played on its own.
            compression.push((
                constant(AVVideoMaxKeyFrameIntervalKey, "the keyframe setting")?,
                number_i64(spec.fps.max(1) as i64),
            ));
        }
        let compression_pairs: Vec<(&NSString, &AnyObject)> =
            compression.iter().map(|(k, v)| (*k, &***v as &AnyObject)).collect();
        let mut compression_dict = settings(&compression_pairs);
        if let (Some(key), Some(level)) = (AVVideoProfileLevelKey, AVVideoProfileLevelH264HighAutoLevel) {
            // The High profile, as on Windows.
            let mut pairs = compression_pairs.clone();
            pairs.push((key, level as &AnyObject));
            compression_dict = settings(&pairs);
        }
        let (w, h) = (number_i64(width as i64), number_i64(height as i64));
        let video_settings = settings(&[
            (constant(AVVideoCodecKey, "the codec setting")?, constant(AVVideoCodecTypeH264, "H.264")? as &AnyObject),
            (constant(AVVideoWidthKey, "the width setting")?, &w as &AnyObject),
            (constant(AVVideoHeightKey, "the height setting")?, &h as &AnyObject),
            (constant(AVVideoCompressionPropertiesKey, "the compression settings")?, &compression_dict as &AnyObject),
        ]);
        let video_type: &AVMediaType = constant(AVMediaTypeVideo, "the video track type")?;
        let video = AVAssetWriterInput::initWithMediaType_outputSettings(
            AVAssetWriterInput::alloc(),
            video_type,
            Some(&video_settings),
        );
        video.setExpectsMediaDataInRealTime(true);
        if !writer.canAddInput(&video) {
            return Err(failed(format!(
                "The Mac would not accept H.264 video of {width} by {height} at {} kilobits a second.",
                spec.bitrate_kbps
            )));
        }
        writer.addInput(&video);

        // What the program hands in: plain pixels, blue-green-red-alpha, rows top to bottom.
        let format = number_i64(kCVPixelFormatType_32BGRA as i64);
        let pixel_settings = settings(&[
            (cf_key(kCVPixelBufferPixelFormatTypeKey), &format as &AnyObject),
            (cf_key(kCVPixelBufferWidthKey), &w as &AnyObject),
            (cf_key(kCVPixelBufferHeightKey), &h as &AnyObject),
        ]);
        let adaptor = AVAssetWriterInputPixelBufferAdaptor::initWithAssetWriterInput_sourcePixelBufferAttributes(
            AVAssetWriterInputPixelBufferAdaptor::alloc(),
            &video,
            Some(&pixel_settings),
        );

        // The sound track, if there is one: AAC in the file, plain 16-bit sound handed in.
        let audio = match &spec.audio {
            Some(audio) => Some(add_sound_track(&writer, audio)?),
            None => None,
        };

        if !writer.startWriting() {
            return Err(failed(format!("The Mac would not start writing the video: {}", writer_words(&writer))));
        }
        Ok(Self {
            writer,
            video,
            adaptor,
            audio,
            width,
            height,
            started: false,
            end_100ns: 0,
            work: SinkWork::default(),
        })
    }

    /// Start the writer's session at the first picture or sound.
    unsafe fn start_at(&mut self, pts_100ns: i64) {
        if !self.started {
            self.writer.startSessionAtSourceTime(CMTime::new(pts_100ns, TIMESCALE));
            self.started = true;
        }
    }

    /// Wait (a bounded time) until an input can take more, or say why it cannot.
    unsafe fn wait_ready(&self, input: &AVAssetWriterInput, what: &str) -> Result<(), ScreenError> {
        let started = Instant::now();
        loop {
            if self.writer.status() == AVAssetWriterStatus::Failed {
                return Err(failed(format!("The Mac stopped writing the video: {}", writer_words(&self.writer))));
            }
            if input.isReadyForMoreMediaData() {
                return Ok(());
            }
            if started.elapsed() >= READY_WAIT {
                return Err(failed(format!(
                    "The Mac's video writer was not ready for more {what} within {} seconds.",
                    READY_WAIT.as_secs()
                )));
            }
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    /// A pixel buffer from the writer's pool, filled with the picture.
    unsafe fn fill(&self, frame: &Frame) -> Result<CFRetained<CVPixelBuffer>, ScreenError> {
        let pool: Retained<CVPixelBufferPool> = self.adaptor.pixelBufferPool().ok_or_else(|| {
            failed(format!("The Mac's video writer has no room for pictures: {}", writer_words(&self.writer)))
        })?;
        let mut out: *mut CVPixelBuffer = std::ptr::null_mut();
        let status = CVPixelBufferPool::create_pixel_buffer(None, &pool, NonNull::from(&mut out));
        let pixels = match NonNull::new(out) {
            Some(p) if status == kCVReturnSuccess => CFRetained::from_raw(p),
            _ => return Err(failed(format!("Could not make room for a picture (Core Video code {status})."))),
        };
        if CVPixelBufferLockBaseAddress(&pixels, CVPixelBufferLockFlags(0)) != kCVReturnSuccess {
            return Err(failed("Could not fill a picture.".to_string()));
        }
        let base = CVPixelBufferGetBaseAddress(&pixels) as *mut u8;
        let pitch = CVPixelBufferGetBytesPerRow(&pixels);
        let row_bytes = frame.width as usize * 4;
        let rows = frame.height as usize;
        let fits = !base.is_null() && pitch >= row_bytes && frame.bgra.len() >= row_bytes * rows;
        if fits {
            for y in 0..rows {
                std::ptr::copy_nonoverlapping(frame.bgra.as_ptr().add(y * row_bytes), base.add(y * pitch), row_bytes);
            }
        }
        CVPixelBufferUnlockBaseAddress(&pixels, CVPixelBufferLockFlags(0));
        if !fits {
            return Err(failed("A picture did not fit the video writer's memory.".to_string()));
        }
        Ok(pixels)
    }
}

/// Add an AAC sound track that takes plain interleaved 16-bit sound.
unsafe fn add_sound_track(
    writer: &AVAssetWriter,
    audio: &AudioSpec,
) -> Result<(AudioSpec, Retained<AVAssetWriterInput>, CFRetained<CMFormatDescription>), ScreenError> {
    let channels = audio.channels.max(1) as u32;
    let (format, rate, count, bitrate) = (
        number_i64(kAudioFormatMPEG4AAC as i64),
        number_f64(audio.sample_rate as f64),
        number_i64(channels as i64),
        number_i64(audio.bitrate_kbps as i64 * 1000),
    );
    let sound_settings = settings(&[
        (constant(AVFormatIDKey, "the sound format setting")?, &format as &AnyObject),
        (constant(AVSampleRateKey, "the sample rate setting")?, &rate as &AnyObject),
        (constant(AVNumberOfChannelsKey, "the channel setting")?, &count as &AnyObject),
        (constant(AVEncoderBitRateKey, "the sound quality setting")?, &bitrate as &AnyObject),
    ]);
    let audio_type: &AVMediaType = constant(AVMediaTypeAudio, "the sound track type")?;
    let input = AVAssetWriterInput::initWithMediaType_outputSettings(
        AVAssetWriterInput::alloc(),
        audio_type,
        Some(&sound_settings),
    );
    input.setExpectsMediaDataInRealTime(true);
    if !writer.canAddInput(&input) {
        return Err(failed(format!(
            "The Mac would not accept AAC sound at {} samples a second, {channels} channels, {} kilobits a second.",
            audio.sample_rate, audio.bitrate_kbps
        )));
    }
    writer.addInput(&input);

    // What the program hands in: plain signed 16-bit sound, channels interleaved.
    let plain = AudioStreamBasicDescription {
        mSampleRate: audio.sample_rate as f64,
        mFormatID: kAudioFormatLinearPCM,
        mFormatFlags: kAudioFormatFlagIsSignedInteger | kAudioFormatFlagIsPacked,
        mBytesPerPacket: 2 * channels,
        mFramesPerPacket: 1,
        mBytesPerFrame: 2 * channels,
        mChannelsPerFrame: channels,
        mBitsPerChannel: 16,
        mReserved: 0,
    };
    let mut described: *const CMFormatDescription = std::ptr::null();
    let status = CMAudioFormatDescriptionCreate(
        None,
        NonNull::from(&plain),
        0,
        std::ptr::null(),
        0,
        std::ptr::null(),
        None,
        NonNull::from(&mut described),
    );
    let described = match NonNull::new(described as *mut CMFormatDescription) {
        Some(d) if status == 0 => CFRetained::from_raw(d),
        _ => return Err(failed(format!("Could not describe the sound (Core Media code {status})."))),
    };
    Ok((audio.clone(), input, described))
}

impl VideoSink for MacSink {
    fn note(&self) -> Option<String> {
        Some("The Mac's own H.264 encoder (in the media engine) was used.".to_string())
    }

    fn work(&self) -> SinkWork {
        self.work
    }

    fn write(&mut self, frame: &Frame, pts_100ns: i64, duration_100ns: i64) -> Result<(), ScreenError> {
        if frame.width != self.width || frame.height != self.height {
            return Err(failed(format!(
                "The screen changed size from {} by {} to {} by {} while recording, which is not handled yet.",
                self.width, self.height, frame.width, frame.height
            )));
        }
        unsafe {
            self.start_at(pts_100ns);
            let copy_started = Instant::now();
            let pixels = self.fill(frame)?;
            let copied = copy_started.elapsed();

            let call_started = Instant::now();
            self.wait_ready(&self.video, "pictures")?;
            if !self.adaptor.appendPixelBuffer_withPresentationTime(&pixels, CMTime::new(pts_100ns, TIMESCALE)) {
                return Err(failed(format!(
                    "The Mac would not take a picture for the video: {}",
                    writer_words(&self.writer)
                )));
            }
            self.work.pictures += 1;
            self.work.copy += copied;
            self.work.call += call_started.elapsed();
        }
        self.end_100ns = self.end_100ns.max(pts_100ns + duration_100ns.max(0));
        Ok(())
    }

    fn write_audio(&mut self, samples: &[i16], pts_100ns: i64) -> Result<(), ScreenError> {
        let (spec, input, described) =
            self.audio.as_ref().ok_or_else(|| failed("This video file was made without a sound track.".to_string()))?;
        let channels = spec.channels.max(1) as usize;
        let frames = samples.len() / channels;
        if frames == 0 {
            return Ok(());
        }
        let bytes = frames * channels * 2;
        let (input, described) = (input.clone(), described.clone());
        let duration = frames as i64 * TIMESCALE as i64 / spec.sample_rate.max(1) as i64;
        unsafe {
            self.start_at(pts_100ns);
            // A block of memory of Core Media's own, filled with a copy of the sound.
            let mut block: *mut CMBlockBuffer = std::ptr::null_mut();
            let status = CMBlockBuffer::create_with_memory_block(
                None,
                std::ptr::null_mut(),
                bytes,
                None,
                std::ptr::null(),
                0,
                bytes,
                kCMBlockBufferAssureMemoryNowFlag,
                NonNull::from(&mut block),
            );
            let block = match NonNull::new(block) {
                Some(b) if status == 0 => CFRetained::from_raw(b),
                _ => return Err(failed(format!("Could not make room for sound (Core Media code {status})."))),
            };
            let status = CMBlockBuffer::replace_data_bytes(
                NonNull::new_unchecked(samples.as_ptr() as *mut std::ffi::c_void),
                &block,
                0,
                bytes,
            );
            if status != 0 {
                return Err(failed(format!("Could not fill a piece of sound (Core Media code {status}).")));
            }
            let mut sample: *mut CMSampleBuffer = std::ptr::null_mut();
            let status = CMAudioSampleBufferCreateReadyWithPacketDescriptions(
                None,
                &block,
                &described,
                frames as isize,
                CMTime::new(pts_100ns, TIMESCALE),
                std::ptr::null(),
                NonNull::from(&mut sample),
            );
            let sample = match NonNull::new(sample) {
                Some(s) if status == 0 => CFRetained::from_raw(s),
                _ => return Err(failed(format!("Could not make a sound sample (Core Media code {status})."))),
            };
            self.wait_ready(&input, "sound")?;
            if !input.appendSampleBuffer(&sample) {
                return Err(failed(format!(
                    "The Mac would not take a piece of sound for the video: {}",
                    writer_words(&self.writer)
                )));
            }
        }
        self.end_100ns = self.end_100ns.max(pts_100ns + duration);
        Ok(())
    }

    fn finish(self: Box<Self>) -> Result<(), ScreenError> {
        unsafe {
            if !self.started {
                // Nothing was handed over, so there is nothing a player could show.
                self.writer.cancelWriting();
                return Err(failed("No pictures were given, so the video file could not be completed.".to_string()));
            }
            self.video.markAsFinished();
            if let Some((_, input, _)) = &self.audio {
                input.markAsFinished();
            }
            // End where the last picture or sound ends, so the last picture is shown for its whole time.
            self.writer.endSessionAtSourceTime(CMTime::new(self.end_100ns, TIMESCALE));
            let (tx, rx) = mpsc::channel::<()>();
            let done = RcBlock::new(move || {
                let _ = tx.send(());
            });
            self.writer.finishWritingWithCompletionHandler(&done);
            if rx.recv_timeout(FINISH_WAIT).is_err() {
                return Err(failed(format!(
                    "The Mac did not complete the video file within {} seconds.",
                    FINISH_WAIT.as_secs()
                )));
            }
            if self.writer.status() != AVAssetWriterStatus::Completed {
                return Err(failed(format!(
                    "The Mac could not complete the video file: {}",
                    writer_words(&self.writer)
                )));
            }
        }
        Ok(())
    }
}

/// The tracks of one kind in a file, as the Mac finds them.
unsafe fn load_tracks(asset: &AVURLAsset, kind: &AVMediaType) -> Result<Retained<NSArray<AVAssetTrack>>, ScreenError> {
    let (tx, rx) = mpsc::channel::<Result<Handed<Retained<NSArray<AVAssetTrack>>>, String>>();
    let handler = RcBlock::new(move |tracks: *mut NSArray<AVAssetTrack>, error: *mut NSError| {
        let answer = match Retained::retain(tracks) {
            Some(tracks) => Ok(Handed(tracks)),
            None => Err(crate::mac::error_words(error).unwrap_or_else(|| "the Mac gave no reason".to_string())),
        };
        let _ = tx.send(answer);
    });
    asset.loadTracksWithMediaType_completionHandler(kind, &handler);
    match rx.recv_timeout(LOAD_WAIT) {
        Ok(Ok(tracks)) => Ok(tracks.0),
        Ok(Err(words)) => Err(failed(format!("The Mac could not open the video file: {words}"))),
        Err(_) => Err(failed("The Mac did not open the video file in time.".to_string())),
    }
}

/// What reading one track all the way through found: samples, where the last one ends, and the first one's format.
struct TrackRead {
    samples: u64,
    end_100ns: i64,
    first_format: Option<CFRetained<CMFormatDescription>>,
}

/// Read every sample of one track without decoding it. A file cut off by a crash is read as far as it goes.
unsafe fn read_track(asset: &AVURLAsset, track: &AVAssetTrack, what: &str) -> Result<TrackRead, ScreenError> {
    // One reader for each track: a reader with two outputs can stall when only one of them is being read.
    let reader = AVAssetReader::initWithAsset_error(AVAssetReader::alloc(), asset)
        .map_err(|e| failed(format!("The Mac could not read the {what}: {}", e.localizedDescription())))?;
    let output = AVAssetReaderTrackOutput::initWithTrack_outputSettings(AVAssetReaderTrackOutput::alloc(), track, None);
    output.setAlwaysCopiesSampleData(false);
    if !reader.canAddOutput(&output) {
        return Err(failed(format!("The Mac could not read the {what}.")));
    }
    reader.addOutput(&output);
    if !reader.startReading() {
        let words = reader.error().map(|e| e.localizedDescription().to_string()).unwrap_or_default();
        return Err(failed(format!("The Mac could not start reading the {what}: {words}")));
    }
    let mut read = TrackRead { samples: 0, end_100ns: 0, first_format: None };
    while let Some(sample) = output.copyNextSampleBuffer() {
        let count = sample.num_samples().max(0) as u64;
        if count == 0 {
            continue;
        }
        read.samples += count;
        if read.first_format.is_none() {
            read.first_format = sample.format_description();
        }
        if let Some(start) = host_100ns(sample.presentation_time_stamp()) {
            let length = host_100ns(sample.duration()).unwrap_or(0).max(0);
            read.end_100ns = read.end_100ns.max(start + length);
        }
    }
    if reader.status() == AVAssetReaderStatus::Failed && read.samples == 0 {
        let words = reader.error().map(|e| e.localizedDescription().to_string()).unwrap_or_default();
        return Err(failed(format!("The Mac could not read the {what}: {words}")));
    }
    // A reading that stopped partway (a file cut off by a crash) keeps what was read.
    Ok(read)
}

unsafe fn inspect(path: &Path) -> Result<VideoInspection, ScreenError> {
    if !path.is_file() {
        return Err(failed(format!("There is no video file at {}.", path.display())));
    }
    let url = NSURL::from_file_path(path)
        .ok_or_else(|| failed(format!("The Mac cannot use {} as a file name.", path.display())))?;
    let asset = AVURLAsset::initWithURL_options(AVURLAsset::alloc(), &url, None);

    let videos = load_tracks(&asset, constant(AVMediaTypeVideo, "the video track type")?)?;
    let Some(video_track) = videos.firstObject() else {
        return Err(failed("The video file has no pictures in it.".to_string()));
    };
    let video = read_track(&asset, &video_track, "video file")?;
    let size = video.first_format.as_ref().map(|f| {
        let d = CMVideoFormatDescriptionGetDimensions(f);
        (d.width.max(0) as u32, d.height.max(0) as u32)
    });

    let sounds = load_tracks(&asset, constant(AVMediaTypeAudio, "the sound track type")?)?;
    let audio = match sounds.firstObject() {
        Some(track) => {
            let sound = read_track(&asset, &track, "sound track")?;
            Some(AudioInspection { samples: sound.samples, duration_ms: (sound.end_100ns.max(0) / 10_000) as u64 })
        }
        None => None,
    };
    Ok(VideoInspection { frames: video.samples, duration_ms: (video.end_100ns.max(0) / 10_000) as u64, audio, size })
}
