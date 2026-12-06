// SPDX-License-Identifier: Apache-2.0
//! The Mac side of exporting: reading the frames of recorded videos, and the images an edit imports.
//!
//! This file only builds on a Mac. It has been type-checked for the Mac from a Windows computer but has never been
//! run. Treat every line of it as unproven.
//!
//! A recorded video is opened with Apple's AVFoundation asset reader, which decodes it and turns every picture into
//! plain blue-green-red pixels (the Mac does the colour conversion, with the colour formula written in the file).
//! Exporting asks for pictures mostly in order, so the reader is kept where it was and read forward. The Mac's
//! reader cannot jump, so a jump backwards, or a long way forwards (a cut to another part of the recording), makes
//! a new reader that starts a little before the moment wanted; it then reads forward to the right picture, so the
//! picture shown is always the one that was current at the moment asked for, as on Windows. Past the end of a
//! video its last picture is held.
//!
//! The `--picture-reader` choice only matters on Windows, where it picks who converts the colours. On a Mac the
//! colours are always converted by the Mac, so the choice is noted in the log and otherwise has no effect.
//!
//! Images (PNG, JPEG and the others the Mac knows) are read with Apple's ImageIO.

use crate::export::{source_path, trace};
use crate::yuv::PictureReader;
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::AnyObject;
use objc2_av_foundation::{
    AVAssetReader, AVAssetReaderStatus, AVAssetReaderTrackOutput, AVAssetTrack, AVMediaTypeVideo, AVURLAsset,
};
use objc2_core_foundation::{CFRetained, CGPoint, CGRect, CGSize, CFURL};
use objc2_core_graphics::{
    kCGColorSpaceSRGB, CGBitmapContextCreate, CGBlendMode, CGColorSpace, CGContext, CGImage, CGImageAlphaInfo,
    CGImageByteOrderInfo,
};
use objc2_core_media::{kCMTimePositiveInfinity, CMTime, CMTimeRange};
use objc2_core_video::{
    kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_32BGRA, CVPixelBufferGetBaseAddress,
    CVPixelBufferGetBytesPerRow, CVPixelBufferGetHeight, CVPixelBufferGetWidth, CVPixelBufferLockBaseAddress,
    CVPixelBufferLockFlags, CVPixelBufferUnlockBaseAddress,
};
use objc2_foundation::{NSDictionary, NSNumber, NSString, NSURL};
use objc2_image_io::CGImageSource;
use openstage_capture_project::{EditSourceKind, EditSourceRef};
use openstage_capture_render::{Layer, Picture, PictureSource};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// How far past the picture being held the wanted moment may be before a new reader is made instead of reading
/// on, in units of 100 nanoseconds. Reading forward costs a decode of every picture on the way.
const SEEK_IF_FURTHER_THAN: i64 = 30_000_000;

/// How long before the moment wanted a new reader starts, in milliseconds, so the picture that was current at that
/// moment is read too (a still screen may have kept one picture for a while).
const START_BEFORE_MS: u64 = 2_000;

/// A picture and when, in the video's own time, it is shown from (units of 100 nanoseconds).
struct Held {
    at: i64,
    picture: Rc<Picture>,
}

/// The Mac's reader of one video track, started at some moment.
struct Reader {
    reader: Retained<AVAssetReader>,
    output: Retained<AVAssetReaderTrackOutput>,
}

/// One recorded video, open for reading its pictures in any order (mostly in order).
struct VideoFile {
    path: PathBuf,
    asset: Retained<AVURLAsset>,
    track: Retained<AVAssetTrack>,
    reader: Reader,
    /// The size the video is meant to be shown at (the size it was recorded at).
    display: (u32, u32),
    /// The newest picture shown at or before the moment last asked for.
    current: Option<Held>,
    /// The first picture after it, already read.
    ahead: Option<Held>,
    ended: bool,
    /// How many pictures have been read, for the log.
    reads: u64,
}

fn file_name(path: &Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| path.display().to_string())
}

/// The words of an error the Mac gave.
fn error_words(error: &objc2_foundation::NSError) -> String {
    error.localizedDescription().to_string()
}

/// A CMTime as units of 100 nanoseconds. `None` if it is not a real moment.
fn to_100ns(time: CMTime) -> Option<i64> {
    if time.timescale <= 0 {
        return None;
    }
    Some((time.value as i128 * 10_000_000 / time.timescale as i128) as i64)
}

/// Start a reader of `track` that gives plain blue-green-red pictures from `from_ms` on.
fn start_reader(asset: &AVURLAsset, track: &AVAssetTrack, from_ms: u64, path: &Path) -> Result<Reader, String> {
    unsafe {
        let reader = AVAssetReader::assetReaderWithAsset_error(asset).map_err(|e| {
            format!("The recording {} could not be opened for reading: {}", path.display(), error_words(&e))
        })?;
        let key: &NSString = &*(kCVPixelBufferPixelFormatTypeKey as *const _ as *const NSString);
        let format = NSNumber::new_u32(kCVPixelFormatType_32BGRA);
        let settings = NSDictionary::<NSString, AnyObject>::from_slices(&[key], &[format.as_ref()]);
        let output = AVAssetReaderTrackOutput::assetReaderTrackOutputWithTrack_outputSettings(track, Some(&settings));
        // The pictures are copied out at once, so the Mac need not copy them first.
        output.setAlwaysCopiesSampleData(false);
        if !reader.canAddOutput(&output) {
            return Err(format!("The Mac cannot read the pictures of the recording {}.", path.display()));
        }
        reader.addOutput(&output);
        if from_ms > 0 {
            reader.setTimeRange(CMTimeRange {
                start: CMTime::new(from_ms as i64, 1000),
                duration: kCMTimePositiveInfinity,
            });
        }
        if !reader.startReading() {
            let why = reader.error().map(|e| error_words(&e)).unwrap_or_else(|| "the Mac gave no reason".to_string());
            return Err(format!("The recording {} could not be read: {why}", path.display()));
        }
        Ok(Reader { reader, output })
    }
}

impl VideoFile {
    fn open(path: &Path) -> Result<VideoFile, String> {
        if !path.is_file() {
            return Err(format!("The recording {} could not be opened. Is it still there?", path.display()));
        }
        unsafe {
            let url = NSURL::fileURLWithPath(&NSString::from_str(&path.to_string_lossy()));
            let asset = AVURLAsset::URLAssetWithURL_options(&url, None);
            let video = AVMediaTypeVideo.ok_or("The Mac's video tools are missing a part they need.")?;
            // The plain way of asking: this program has no window to keep responsive, so waiting here is fine.
            #[allow(deprecated)]
            let tracks = asset.tracksWithMediaType(video);
            let track = tracks
                .firstObject()
                .ok_or_else(|| format!("The recording {} has no picture in it.", path.display()))?;
            let size = track.naturalSize();
            let display = (size.width.round().max(0.0) as u32, size.height.round().max(0.0) as u32);
            let reader = start_reader(&asset, &track, 0, path)?;
            trace(format!("opened the recording {}: shown at {} by {}", path.display(), display.0, display.1));
            Ok(VideoFile {
                path: path.to_path_buf(),
                asset,
                track,
                reader,
                display,
                current: None,
                ahead: None,
                ended: false,
                reads: 0,
            })
        }
    }

    /// Make a new reader that starts a little before `to` (units of 100 nanoseconds).
    fn seek(&mut self, to: i64) -> Result<(), String> {
        unsafe { self.reader.reader.cancelReading() };
        let to_ms = (to.max(0) / 10_000) as u64;
        let from_ms = to_ms.saturating_sub(START_BEFORE_MS);
        self.reader = start_reader(&self.asset, &self.track, from_ms, &self.path)?;
        self.current = None;
        self.ahead = None;
        self.ended = false;
        Ok(())
    }

    /// The next picture of the video, or `None` at its end.
    fn read_next(&mut self) -> Result<Option<Held>, String> {
        loop {
            let first = self.reads < 2;
            if first {
                trace(format!("reading picture {} of {}", self.reads + 1, file_name(&self.path)));
            }
            let read = autoreleasepool(|_| -> Result<Option<Option<Held>>, String> {
                let Some(sample) = (unsafe { self.reader.output.copyNextSampleBuffer() }) else {
                    let status = unsafe { self.reader.reader.status() };
                    if status == AVAssetReaderStatus::Failed {
                        let why = unsafe { self.reader.reader.error() }
                            .map(|e| error_words(&e))
                            .unwrap_or_else(|| "the Mac gave no reason".to_string());
                        return Err(format!(
                            "The recording {} could not be read any further: {why}",
                            self.path.display()
                        ));
                    }
                    return Ok(None);
                };
                let at = to_100ns(unsafe { sample.presentation_time_stamp() }).unwrap_or(0);
                let Some(pixels) = (unsafe { sample.image_buffer() }) else { return Ok(Some(None)) };
                let picture = copy_pixels(&pixels, self.display);
                Ok(Some(picture.map(|picture| Held { at, picture: Rc::new(picture) })))
            })?;
            self.reads += 1;
            match read {
                None => {
                    self.ended = true;
                    return Ok(None);
                }
                Some(None) => continue,
                Some(Some(held)) => {
                    if first {
                        trace(format!(
                            "read: {} by {} at {} ms",
                            held.picture.width,
                            held.picture.height,
                            held.at / 10_000
                        ));
                    }
                    return Ok(Some(held));
                }
            }
        }
    }

    /// The picture that is shown at `time_ms` of the video.
    fn at(&mut self, time_ms: u64) -> Result<Rc<Picture>, String> {
        let wanted = time_ms as i64 * 10_000;
        let behind = self.current.as_ref().is_some_and(|c| c.at > wanted);
        let far = match (&self.ahead, &self.current) {
            (Some(a), _) => wanted - a.at > SEEK_IF_FURTHER_THAN,
            (None, Some(c)) => wanted - c.at > SEEK_IF_FURTHER_THAN,
            (None, None) => false,
        };
        if behind || far {
            self.seek(wanted)?;
        }
        loop {
            match self.ahead.take() {
                Some(next) if next.at <= wanted => {
                    self.current = Some(next);
                }
                Some(next) => {
                    self.ahead = Some(next);
                    break;
                }
                None => {
                    if self.ended {
                        break;
                    }
                    match self.read_next()? {
                        Some(next) => self.ahead = Some(next),
                        None => break,
                    }
                }
            }
        }
        // Before the first picture, the first picture; past the last, the last.
        if self.current.is_none() {
            self.current = self.ahead.take();
        }
        self.current
            .as_ref()
            .map(|c| Rc::clone(&c.picture))
            .ok_or_else(|| format!("The recording {} has no pictures in it.", self.path.display()))
    }
}

/// Copy a decoded picture into a picture of the size the video is shown at (a decoded picture can be a little
/// bigger, padded to blocks of 16). `None` if it was unusable.
fn copy_pixels(pixels: &objc2_core_video::CVPixelBuffer, display: (u32, u32)) -> Option<Picture> {
    let width = CVPixelBufferGetWidth(pixels) as u32;
    let height = CVPixelBufferGetHeight(pixels) as u32;
    let (w, h) =
        if display.0 > 0 && display.1 > 0 { (display.0.min(width), display.1.min(height)) } else { (width, height) };
    if w == 0 || h == 0 {
        return None;
    }
    unsafe {
        if CVPixelBufferLockBaseAddress(pixels, CVPixelBufferLockFlags::ReadOnly) != 0 {
            return None;
        }
        let base = CVPixelBufferGetBaseAddress(pixels) as *const u8;
        let pitch = CVPixelBufferGetBytesPerRow(pixels);
        let picture = if base.is_null() || pitch < w as usize * 4 {
            None
        } else {
            let row = w as usize * 4;
            let mut bgra = vec![0u8; row * h as usize];
            for y in 0..h as usize {
                let from = std::slice::from_raw_parts(base.add(y * pitch), row);
                bgra[y * row..(y + 1) * row].copy_from_slice(from);
            }
            // A video's pixels are all solid, whatever the fourth byte says.
            for pixel in bgra.chunks_exact_mut(4) {
                pixel[3] = 255;
            }
            Some(Picture::solid_pixels(w, h, bgra))
        };
        CVPixelBufferUnlockBaseAddress(pixels, CVPixelBufferLockFlags::ReadOnly);
        picture
    }
}

/// Decode an image file (PNG, JPEG and the others the Mac knows) into blue-green-red pixels with how solid each is.
fn load_image(path: &Path) -> Result<Picture, String> {
    autoreleasepool(|_| unsafe {
        let unreadable =
            || format!("The picture {} could not be opened. Is it a picture the Mac can read?", path.display());
        let url = CFURL::from_file_path(path).ok_or_else(unreadable)?;
        let source = CGImageSource::with_url(&url, None).ok_or_else(unreadable)?;
        let image: CFRetained<CGImage> = source.image_at_index(0, None).ok_or_else(unreadable)?;
        let width = CGImage::width(Some(&image));
        let height = CGImage::height(Some(&image));
        if width == 0 || height == 0 {
            return Err(format!("The picture {} has nothing in it.", path.display()));
        }
        if width > 16_384 || height > 16_384 {
            return Err(format!("The picture {} is too large to use.", path.display()));
        }
        let space = CGColorSpace::with_name(Some(kCGColorSpaceSRGB))
            .or_else(CGColorSpace::new_device_rgb)
            .ok_or("The Mac would not describe the colours of a picture.")?;
        let mut bgra = vec![0u8; width * height * 4];
        let info = CGImageAlphaInfo::PremultipliedFirst.0 | CGImageByteOrderInfo::Order32Little.0;
        let context = CGBitmapContextCreate(bgra.as_mut_ptr().cast(), width, height, 8, width * 4, Some(&space), info)
            .ok_or("The Mac would not make a surface to read the picture onto.")?;
        CGContext::set_blend_mode(Some(&context), CGBlendMode::Copy);
        let whole =
            CGRect { origin: CGPoint { x: 0.0, y: 0.0 }, size: CGSize { width: width as f64, height: height as f64 } };
        CGContext::draw_image(Some(&context), whole, Some(&image));
        CGContext::flush(Some(&context));
        drop(context);
        // The Mac keeps the colours multiplied by how solid each pixel is; a picture here keeps them plain.
        for pixel in bgra.chunks_exact_mut(4) {
            let alpha = pixel[3] as u32;
            if alpha != 0 && alpha != 255 {
                for c in &mut pixel[..3] {
                    *c = ((*c as u32 * 255 + alpha / 2) / alpha).min(255) as u8;
                }
            }
        }
        Ok(Picture::new(width as u32, height as u32, bgra))
    })
}

/// The pictures of recordings and course images, for the exporter.
pub struct MacPictures {
    project: PathBuf,
    assets: Option<PathBuf>,
    videos: HashMap<EditSourceRef, VideoFile>,
    images: HashMap<EditSourceRef, Rc<Picture>>,
    /// The picture held still under an arriving one (a transition), kept for the frames that need it so the reader
    /// does not jump back for it every frame: the source, the moment, and the picture.
    held: Option<(EditSourceRef, u64, Rc<Picture>)>,
    /// The pointer's track for each take that was asked about (`None`: the take did not note the mouse). Filled
    /// only when the pointer is to be shown.
    cursors: HashMap<u32, Option<crate::cursor_track::CursorTrack>>,
}

impl MacPictures {
    /// `mode` only matters on Windows (see this file's header); it is accepted so both systems are called alike.
    pub fn new(project: &Path, assets: Option<&Path>, mode: PictureReader) -> Result<Self, String> {
        if mode != PictureReader::default() {
            trace("the picture reader choice only applies on Windows; the Mac converts the colours itself");
        }
        Ok(Self {
            project: project.to_path_buf(),
            assets: assets.map(Path::to_path_buf),
            videos: HashMap::new(),
            images: HashMap::new(),
            held: None,
            cursors: HashMap::new(),
        })
    }

    /// A sentence for the author when the pointer was asked for and none of the takes used had noted the mouse,
    /// else `None`.
    pub fn cursor_note(&self) -> Option<String> {
        if self.cursors.is_empty() || self.cursors.values().any(Option::is_some) {
            return None;
        }
        Some("The mouse was not noted when this was recorded, so no pointer could be highlighted. Choose to note the mouse before recording to have it.".into())
    }
}

impl PictureSource for MacPictures {
    fn cursor(&mut self, layer: &Layer, picture: &Picture) -> Option<openstage_capture_render::CursorMark> {
        let EditSourceRef::Take { take, media } = &layer.source else { return None };
        if !self.cursors.contains_key(take) {
            let track = crate::cursor_track::load_cursor_track(&self.project, *take, media);
            self.cursors.insert(*take, track);
        }
        self.cursors.get(take)?.as_ref()?.mark_at(layer.source_time_ms, picture.width, picture.height)
    }

    fn picture(&mut self, layer: &Layer) -> Result<Rc<Picture>, String> {
        if layer.kind == EditSourceKind::Image {
            if let Some(found) = self.images.get(&layer.source) {
                return Ok(Rc::clone(found));
            }
            let path = source_path(&self.project, self.assets.as_deref(), &layer.source)?;
            let picture = Rc::new(load_image(&path)?);
            self.images.insert(layer.source.clone(), Rc::clone(&picture));
            return Ok(picture);
        }
        if layer.held {
            if let Some((source, time, picture)) = &self.held {
                if *source == layer.source && *time == layer.source_time_ms {
                    return Ok(Rc::clone(picture));
                }
            }
        }
        if !self.videos.contains_key(&layer.source) {
            let path = source_path(&self.project, self.assets.as_deref(), &layer.source)?;
            self.videos.insert(layer.source.clone(), VideoFile::open(&path)?);
        }
        let picture = self.videos.get_mut(&layer.source).expect("just opened").at(layer.source_time_ms)?;
        if layer.held {
            self.held = Some((layer.source.clone(), layer.source_time_ms, Rc::clone(&picture)));
        }
        Ok(picture)
    }
}
