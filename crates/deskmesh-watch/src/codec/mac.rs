//! H.264 from the Mac's video hardware, through VideoToolbox.
//!
//! The media engine compresses a 1080p picture in a few milliseconds without
//! busying the processor, which OpenH264 needs about 13 ms of for the same
//! picture. That time is taken from everything else on the Mac, the pointer
//! included, so the hardware does it whenever it can.

use std::ffi::{c_int, c_void};
use std::ptr::{self, NonNull};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::time::Instant;

use objc2_core_foundation::{
    CFArray, CFBoolean, CFDictionary, CFNumber, CFRetained, CFString, CFType,
};
use objc2_core_media::{
    CMSampleBuffer, CMTime, CMVideoFormatDescriptionGetH264ParameterSetAtIndex, kCMTimeInvalid,
    kCMVideoCodecType_H264,
};
use objc2_core_video::{
    CVPixelBuffer, CVPixelBufferGetBaseAddressOfPlane, CVPixelBufferGetBytesPerRowOfPlane,
    CVPixelBufferGetHeight, CVPixelBufferGetPixelFormatType, CVPixelBufferGetWidth,
    CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags, CVPixelBufferPool,
    CVPixelBufferUnlockBaseAddress, kCVPixelBufferHeightKey, kCVPixelBufferIOSurfacePropertiesKey,
    kCVPixelBufferPixelFormatTypeKey, kCVPixelBufferWidthKey,
    kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_video_toolbox::{
    VTCompressionSession, VTEncodeInfoFlags, VTSessionSetProperty,
    kVTCompressionPropertyKey_AllowFrameReordering, kVTCompressionPropertyKey_AverageBitRate,
    kVTCompressionPropertyKey_DataRateLimits, kVTCompressionPropertyKey_ExpectedFrameRate,
    kVTCompressionPropertyKey_MaxFrameDelayCount, kVTCompressionPropertyKey_MaxKeyFrameInterval,
    kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
    kVTCompressionPropertyKey_ProfileLevel, kVTCompressionPropertyKey_RealTime,
    kVTEncodeFrameOptionKey_ForceKeyFrame, kVTProfileLevel_H264_Main_AutoLevel,
    kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder,
    kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder,
};
use openh264::formats::YUVSource;

use super::{Picture, Settings, annexb};
use crate::{Result, WatchError};

/// A captured picture as macOS made it, handed to the encoder as it is: no
/// copy on the way, and the hardware reads it straight from video memory.
pub(crate) struct Surface(CFRetained<CVPixelBuffer>);

// SAFETY: a pixel buffer may be used from any thread; Watch only reads it.
unsafe impl Send for Surface {}

impl Surface {
    /// Keeps the buffer when the encoder can take it as it is: brightness and
    /// colour pairs in video range (what capture asks macOS for), both sides
    /// even.
    pub(crate) fn new(buffer: CFRetained<CVPixelBuffer>) -> std::result::Result<Self, Self> {
        let (width, height) = (
            CVPixelBufferGetWidth(&buffer),
            CVPixelBufferGetHeight(&buffer),
        );
        let surface = Self(buffer);
        if CVPixelBufferGetPixelFormatType(&surface.0)
            == kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange
            && width >= 2
            && height >= 2
            && width.is_multiple_of(2)
            && height.is_multiple_of(2)
        {
            Ok(surface)
        } else {
            Err(surface)
        }
    }

    pub(crate) fn size(&self) -> (usize, usize) {
        (
            CVPixelBufferGetWidth(&self.0),
            CVPixelBufferGetHeight(&self.0),
        )
    }

    /// Copies the picture into the encoder's own format, for OpenH264.
    pub(crate) fn to_i420(&self) -> Result<Picture> {
        let buffer = &self.0;
        let refused = || WatchError("a picture from macOS couldn't be read".into());
        // SAFETY: the buffer is locked for reading while its planes are read,
        // and the plane sizes come from the buffer itself.
        unsafe {
            if CVPixelBufferLockBaseAddress(buffer, CVPixelBufferLockFlags::ReadOnly) != 0 {
                return Err(refused());
            }
            let (width, height) = self.size();
            let luma = CVPixelBufferGetBaseAddressOfPlane(buffer, 0).cast::<u8>();
            let chroma = CVPixelBufferGetBaseAddressOfPlane(buffer, 1).cast::<u8>();
            let (luma_stride, chroma_stride) = (
                CVPixelBufferGetBytesPerRowOfPlane(buffer, 0),
                CVPixelBufferGetBytesPerRowOfPlane(buffer, 1),
            );
            let picture = if luma.is_null() || chroma.is_null() || height < 2 {
                Err(refused())
            } else {
                let luma = std::slice::from_raw_parts(luma, luma_stride * height);
                let chroma = std::slice::from_raw_parts(chroma, chroma_stride * (height / 2));
                Picture::from_nv12(luma, luma_stride, chroma, chroma_stride, width, height)
            };
            CVPixelBufferUnlockBaseAddress(buffer, CVPixelBufferLockFlags::ReadOnly);
            picture
        }
    }
}

/// What the encoder handed back for the last picture: the byte stream and
/// whether it is a whole picture, nothing when it dropped the picture, or
/// what went wrong.
type Outcome = std::result::Result<Option<(Vec<u8>, bool)>, String>;

pub(crate) struct HardwareEncoder {
    session: Option<Session>,
    settings: Settings,
    /// Where the encoder's answer lands. Boxed so its address stays put while
    /// a session points at it.
    answer: Box<Mutex<Option<Outcome>>>,
    started: Instant,
    last_time: i64,
}

struct Session {
    session: CFRetained<VTCompressionSession>,
    size: (usize, usize),
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: tearing down a session this owns; it calls back no more
        // after this returns.
        unsafe { self.session.invalidate() };
    }
}

// SAFETY: a compression session may be used from any thread, one call at a
// time, which `&mut self` makes sure of.
unsafe impl Send for HardwareEncoder {}

/// Microseconds: fine enough for any frame rate.
const TIMESCALE: i32 = 1_000_000;

fn vt_error(what: &str, status: i32) -> WatchError {
    WatchError(format!("video hardware: {what} failed ({status})"))
}

/// Whether this Mac compresses H.264 in hardware. Asked once: a session is
/// made and thrown away, which takes a few milliseconds.
pub(crate) fn available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| {
        let answer = Box::new(Mutex::new(None));
        let settings = Settings {
            bitrate: 2_000_000,
            fps: 30.0,
        };
        // SAFETY: tearing down a session that was never given a picture.
        new_session((640, 360), settings, &answer)
            .map(|session| unsafe { session.invalidate() })
            .is_ok()
    })
}

impl HardwareEncoder {
    pub(crate) fn new(settings: Settings) -> Result<Self> {
        if !available() {
            return Err(WatchError(
                "this computer doesn't compress video in hardware".into(),
            ));
        }
        Ok(Self {
            session: None,
            settings,
            answer: Box::new(Mutex::new(None)),
            started: Instant::now(),
            last_time: -1,
        })
    }

    /// Takes new settings at once, without starting over.
    pub(crate) fn set(&mut self, settings: Settings) -> Result<()> {
        if let Some(session) = &self.session {
            set_rate(&session.session, settings)?;
        }
        self.settings = settings;
        Ok(())
    }

    pub(crate) fn encode(
        &mut self,
        picture: &Picture,
        keyframe: bool,
    ) -> Result<Option<(Vec<u8>, bool)>> {
        let size = picture.size();
        let mut keyframe = keyframe;
        if self.session.as_ref().map(|s| s.size) != Some(size) {
            // The old session goes first: it points at the same answer.
            self.session = None;
            self.session = Some(Session {
                session: new_session(size, self.settings, &self.answer)?,
                size,
            });
            keyframe = true;
        }
        let Some(Session { session, .. }) = &self.session else {
            unreachable!("a session was just made");
        };

        let filled;
        let buffer: &CVPixelBuffer = match picture.surface() {
            Some(surface) => &surface.0,
            None => {
                filled = filled_buffer(session, picture)?;
                &filled
            }
        };

        // Real time, so the rate control knows how long each picture stays on
        // screen: capture only sends a picture when something changed.
        let micros = i64::try_from(self.started.elapsed().as_micros()).unwrap_or(i64::MAX);
        let time = micros.max(self.last_time + 1);
        self.last_time = time;
        // SAFETY: a plain value made from numbers.
        let at = unsafe { CMTime::new(time, TIMESCALE) };

        let force = keyframe.then(|| {
            // SAFETY: a constant key VideoToolbox defines.
            let key = unsafe { kVTEncodeFrameOptionKey_ForceKeyFrame };
            CFDictionary::<CFString, CFBoolean>::from_slices(&[key], &[CFBoolean::new(true)])
        });
        *self.answer.lock().unwrap_or_else(PoisonError::into_inner) = None;
        let mut flags = VTEncodeInfoFlags::empty();
        // SAFETY: the buffer and the options live through the call, and the
        // session's answer slot outlives the session. Completing the frames
        // waits for the answer, so it has landed when this returns.
        unsafe {
            let status = session.encode_frame(
                buffer,
                at,
                kCMTimeInvalid,
                force.as_deref().map(|f| f.as_opaque()),
                ptr::null_mut(),
                &mut flags,
            );
            if status != 0 {
                return Err(vt_error("compressing a picture", status));
            }
            let status = session.complete_frames(kCMTimeInvalid);
            if status != 0 {
                return Err(vt_error("finishing a picture", status));
            }
        }
        if flags.contains(VTEncodeInfoFlags::FrameDropped) {
            return Ok(None);
        }
        match self
            .answer
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            Some(Ok(stream)) => Ok(stream),
            Some(Err(e)) => Err(WatchError(format!("video hardware: {e}"))),
            None => Err(WatchError("video hardware: no picture came out".into())),
        }
    }
}

fn number(n: i32) -> CFRetained<CFNumber> {
    CFNumber::new_i32(n)
}

fn set_property(session: &VTCompressionSession, key: &CFString, value: &CFType) -> i32 {
    // SAFETY: each key is given a value of the type VideoToolbox documents
    // for it.
    unsafe { VTSessionSetProperty(session, key, Some(value)) }
}

/// How hard to compress, which may change while compressing.
fn set_rate(session: &VTCompressionSession, settings: Settings) -> Result<()> {
    let bitrate = i32::try_from(settings.bitrate).unwrap_or(i32::MAX);
    // SAFETY: constant keys VideoToolbox defines.
    let (average, expected, limits) = unsafe {
        (
            kVTCompressionPropertyKey_AverageBitRate,
            kVTCompressionPropertyKey_ExpectedFrameRate,
            kVTCompressionPropertyKey_DataRateLimits,
        )
    };
    let status = set_property(session, average, &number(bitrate));
    if status != 0 {
        return Err(vt_error("setting the bitrate", status));
    }
    let fps = CFNumber::new_f64(f64::from(settings.fps.max(1.0)));
    set_property(session, expected, &fps);
    // A hard cap as well, so a sudden change on screen doesn't come out as one
    // huge picture that holds up the ones behind it: at most half as much
    // again as the average over any second.
    let cap = [
        CFNumber::new_i64(i64::from(settings.bitrate) * 3 / 2 / 8),
        CFNumber::new_f64(1.0),
    ];
    set_property(session, limits, &CFArray::from_retained_objects(&cap));
    Ok(())
}

fn new_session(
    (width, height): (usize, usize),
    settings: Settings,
    answer: &Mutex<Option<Outcome>>,
) -> Result<CFRetained<VTCompressionSession>> {
    let too_big = || WatchError(format!("a {width}×{height} picture can't be compressed"));
    let (w, h) = (
        i32::try_from(width).map_err(|_| too_big())?,
        i32::try_from(height).map_err(|_| too_big())?,
    );
    // SAFETY: constant keys and values VideoToolbox and Core Video define,
    // each given a value of the documented type; the answer slot outlives the
    // session, which `HardwareEncoder` makes sure of.
    unsafe {
        let hardware = CFDictionary::<CFString, CFBoolean>::from_slices(
            &[
                kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder,
                kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder,
            ],
            &[CFBoolean::new(true), CFBoolean::new(true)],
        );
        // Ask for pictures the way capture gives them, in IOSurfaces the
        // hardware can read without a copy.
        let no_options = CFDictionary::<CFString, CFType>::empty();
        let source = CFDictionary::<CFString, CFType>::from_slices(
            &[
                kCVPixelBufferPixelFormatTypeKey,
                kCVPixelBufferWidthKey,
                kCVPixelBufferHeightKey,
                kCVPixelBufferIOSurfacePropertiesKey,
            ],
            &[
                &number(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange as i32),
                &number(w),
                &number(h),
                no_options.as_ref(),
            ],
        );
        let mut raw: *mut VTCompressionSession = ptr::null_mut();
        let status = VTCompressionSession::create(
            None,
            w,
            h,
            kCMVideoCodecType_H264,
            Some(hardware.as_opaque()),
            Some(source.as_opaque()),
            None,
            Some(compressed),
            ptr::from_ref(answer).cast_mut().cast(),
            NonNull::from(&mut raw),
        );
        let Some(raw) = NonNull::new(raw).filter(|_| status == 0) else {
            return Err(vt_error("starting the encoder", status));
        };
        let session = CFRetained::from_raw(raw);

        // Each picture out as soon as it is in: no reordering (no B-frames)
        // and no holding pictures back to look ahead. Main profile: OpenH264
        // decodes it on every system, and it packs tighter than Baseline.
        let yes = CFBoolean::new(true);
        let no = CFBoolean::new(false);
        let required: [(&CFString, &CFType); 3] = [
            (kVTCompressionPropertyKey_RealTime, yes),
            (kVTCompressionPropertyKey_AllowFrameReordering, no),
            (
                kVTCompressionPropertyKey_ProfileLevel,
                kVTProfileLevel_H264_Main_AutoLevel,
            ),
        ];
        for (key, value) in required {
            let status = set_property(&session, key, value);
            if status != 0 {
                session.invalidate();
                return Err(vt_error("setting up the encoder", status));
            }
        }
        // Helpful where the encoder knows them, harmless where it doesn't.
        // Whole pictures come only when asked for, as with OpenH264.
        set_property(
            &session,
            kVTCompressionPropertyKey_MaxKeyFrameInterval,
            &number(i32::MAX),
        );
        set_property(
            &session,
            kVTCompressionPropertyKey_MaxFrameDelayCount,
            &number(0),
        );
        set_property(
            &session,
            kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality,
            yes,
        );
        if let Err(e) = set_rate(&session, settings) {
            session.invalidate();
            return Err(e);
        }
        let status = session.prepare_to_encode_frames();
        if status != 0 {
            session.invalidate();
            return Err(vt_error("preparing the encoder", status));
        }
        Ok(session)
    }
}

/// A buffer from the session's own pool, filled with a picture that came as
/// separate planes (pictures that didn't come from macOS's capture).
fn filled_buffer(
    session: &VTCompressionSession,
    picture: &Picture,
) -> Result<CFRetained<CVPixelBuffer>> {
    // SAFETY: the pool belongs to a live session; the buffer is locked while
    // written, and every row written lies within the plane sizes the buffer
    // itself gives.
    unsafe {
        let pool: CFRetained<CVPixelBufferPool> = session
            .pixel_buffer_pool()
            .ok_or_else(|| WatchError("video hardware: no picture buffers".into()))?;
        let mut raw: *mut CVPixelBuffer = ptr::null_mut();
        let status = CVPixelBufferPool::create_pixel_buffer(None, &pool, NonNull::from(&mut raw));
        let Some(raw) = NonNull::new(raw).filter(|_| status == 0) else {
            return Err(vt_error("getting a picture buffer", status));
        };
        let buffer = CFRetained::from_raw(raw);
        if CVPixelBufferLockBaseAddress(&buffer, CVPixelBufferLockFlags::empty()) != 0 {
            return Err(WatchError(
                "video hardware: a picture buffer was locked".into(),
            ));
        }
        let (width, height) = picture.size();
        let luma = CVPixelBufferGetBaseAddressOfPlane(&buffer, 0).cast::<u8>();
        let chroma = CVPixelBufferGetBaseAddressOfPlane(&buffer, 1).cast::<u8>();
        let (luma_stride, chroma_stride) = (
            CVPixelBufferGetBytesPerRowOfPlane(&buffer, 0),
            CVPixelBufferGetBytesPerRowOfPlane(&buffer, 1),
        );
        let fits = !luma.is_null()
            && !chroma.is_null()
            && CVPixelBufferGetWidth(&buffer) >= width
            && CVPixelBufferGetHeight(&buffer) >= height
            && luma_stride >= width
            && chroma_stride >= width;
        if fits {
            picture.with_i420(|yuv| {
                let (y, u, v) = (yuv.y(), yuv.u(), yuv.v());
                let (ys, us, vs) = yuv.strides();
                for row in 0..height {
                    let to = std::slice::from_raw_parts_mut(luma.add(row * luma_stride), width);
                    to.copy_from_slice(&y[row * ys..][..width]);
                }
                for row in 0..height / 2 {
                    let to = std::slice::from_raw_parts_mut(chroma.add(row * chroma_stride), width);
                    let (u, v) = (&u[row * us..][..width / 2], &v[row * vs..][..width / 2]);
                    for (pair, (u, v)) in to.as_chunks_mut::<2>().0.iter_mut().zip(u.iter().zip(v))
                    {
                        *pair = [*u, *v];
                    }
                }
            })?;
        }
        CVPixelBufferUnlockBaseAddress(&buffer, CVPixelBufferLockFlags::empty());
        if !fits {
            return Err(WatchError(
                "video hardware: a picture buffer was the wrong size".into(),
            ));
        }
        Ok(buffer)
    }
}

/// Called by VideoToolbox with each compressed picture, on a thread of its
/// choosing; before `complete_frames` returns, as Watch uses it.
unsafe extern "C-unwind" fn compressed(
    answer: *mut c_void,
    _frame: *mut c_void,
    status: i32,
    flags: VTEncodeInfoFlags,
    sample: *mut CMSampleBuffer,
) {
    // SAFETY: the pointer the session was made with, to a slot that outlives
    // the session.
    let answer = unsafe { &*answer.cast::<Mutex<Option<Outcome>>>() };
    let outcome = if status != 0 {
        Err(format!("compressing a picture failed ({status})"))
    } else if flags.contains(VTEncodeInfoFlags::FrameDropped) {
        Ok(None)
    } else {
        // SAFETY: a sample VideoToolbox lends for the length of this call.
        match unsafe { sample.as_ref() } {
            None => Ok(None),
            Some(sample) => unsafe { stream_of(sample) }
                .map(Some)
                .ok_or_else(|| "a compressed picture couldn't be read".to_string()),
        }
    };
    *answer.lock().unwrap_or_else(PoisonError::into_inner) = Some(outcome);
}

/// The byte stream for one compressed picture, and whether it is whole.
///
/// # Safety
///
/// `sample` must be a compressed H.264 sample from VideoToolbox.
unsafe fn stream_of(sample: &CMSampleBuffer) -> Option<(Vec<u8>, bool)> {
    // SAFETY: reads from a live sample; parameter sets are copied out while
    // the format description that holds them is retained.
    unsafe {
        let block = sample.data_buffer()?;
        let length = block.data_length();
        let mut data = vec![0u8; length];
        if length > 0
            && block.copy_data_bytes(0, length, NonNull::new(data.as_mut_ptr())?.cast()) != 0
        {
            return None;
        }
        let format = sample.format_description()?;
        let (mut count, mut length_size): (usize, c_int) = (0, 0);
        let status = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
            &format,
            0,
            ptr::null_mut(),
            ptr::null_mut(),
            &mut count,
            &mut length_size,
        );
        if status != 0 {
            return None;
        }
        let mut sets = Vec::with_capacity(count);
        for index in 0..count {
            let (mut at, mut size): (*const u8, usize) = (ptr::null(), 0);
            let status = CMVideoFormatDescriptionGetH264ParameterSetAtIndex(
                &format,
                index,
                &mut at,
                &mut size,
                ptr::null_mut(),
                ptr::null_mut(),
            );
            if status != 0 || at.is_null() {
                return None;
            }
            sets.push(std::slice::from_raw_parts(at, size));
        }
        annexb::from_length_prefixed(&data, usize::try_from(length_size).ok()?, &sets)
    }
}

#[cfg(test)]
mod tests {
    use objc2_core_video::CVPixelBufferCreate;

    use super::*;
    use crate::codec::tests::{SETTINGS, round_trip};
    use crate::codec::{Pixels, VideoEncoder};

    /// A pixel buffer like the ones capture gets from macOS, holding a test
    /// card.
    fn captured(bgra: &[u8], width: usize, height: usize) -> Picture {
        let planes = Picture::from_bgra(bgra, width, height, width * 4).unwrap();
        let mut raw: *mut CVPixelBuffer = ptr::null_mut();
        // SAFETY: a new buffer, locked while written within its own planes.
        let buffer = unsafe {
            let status = CVPixelBufferCreate(
                None,
                width,
                height,
                kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
                None,
                NonNull::from(&mut raw),
            );
            assert_eq!(status, 0);
            let buffer = CFRetained::from_raw(NonNull::new(raw).unwrap());
            assert_eq!(
                CVPixelBufferLockBaseAddress(&buffer, CVPixelBufferLockFlags::empty()),
                0
            );
            let luma = CVPixelBufferGetBaseAddressOfPlane(&buffer, 0).cast::<u8>();
            let chroma = CVPixelBufferGetBaseAddressOfPlane(&buffer, 1).cast::<u8>();
            let (luma_stride, chroma_stride) = (
                CVPixelBufferGetBytesPerRowOfPlane(&buffer, 0),
                CVPixelBufferGetBytesPerRowOfPlane(&buffer, 1),
            );
            planes
                .with_i420(|yuv| {
                    for row in 0..height {
                        std::slice::from_raw_parts_mut(luma.add(row * luma_stride), width)
                            .copy_from_slice(&yuv.y()[row * width..][..width]);
                    }
                    for row in 0..height / 2 {
                        let to =
                            std::slice::from_raw_parts_mut(chroma.add(row * chroma_stride), width);
                        for col in 0..width / 2 {
                            to[col * 2] = yuv.u()[row * width / 2 + col];
                            to[col * 2 + 1] = yuv.v()[row * width / 2 + col];
                        }
                    }
                })
                .unwrap();
            CVPixelBufferUnlockBaseAddress(&buffer, CVPixelBufferLockFlags::empty());
            buffer
        };
        let picture = Picture::from_pixel_buffer(buffer).unwrap();
        assert!(matches!(picture.pixels, Pixels::Surface(_)));
        picture
    }

    #[test]
    fn captured_pictures_go_to_the_hardware_as_they_are() {
        let (w, h) = (640, 360);
        if available() {
            let mut encoder = VideoEncoder::new(SETTINGS).unwrap();
            round_trip(&mut encoder, (w, h), |bgra| captured(bgra, w, h));
            assert_eq!(encoder.kind(), "hardware");
        } else {
            eprintln!("no video hardware here; only OpenH264 is checked");
        }
        // OpenH264 copies them out first.
        let mut encoder = VideoEncoder::software(SETTINGS).unwrap();
        round_trip(&mut encoder, (w, h), |bgra| captured(bgra, w, h));
    }
}
