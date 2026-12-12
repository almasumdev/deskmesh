//! H.264 from the PC's video hardware, through a Media Foundation encoder
//! (a "transform" the graphics driver installs).
//!
//! Hardware transforms work at their own pace: they say when they want a
//! picture and when one is ready by events, which arrive here through a
//! channel so that waiting has a time limit. A transform that never answers
//! makes the encoder fail, and Watch carries on with OpenH264.

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::sync::OnceLock;
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use openh264::formats::YUVSource;
use windows::Win32::Foundation::{E_NOTIMPL, VARIANT_BOOL, VARIANT_TRUE};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonRateControlMode,
    CODECAPI_AVEncMPVDefaultBPictureCount, CODECAPI_AVEncMPVGOPSize,
    CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode, ICodecAPI, IMFActivate,
    IMFAsyncCallback, IMFAsyncCallback_Impl, IMFAsyncResult, IMFMediaEventGenerator, IMFMediaType,
    IMFSample, IMFShutdown, IMFTransform, METransformHaveOutput, METransformNeedInput,
    MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_LOW_LATENCY, MF_MT_AVG_BITRATE, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG_SEQUENCE_HEADER, MF_MT_MPEG2_PROFILE,
    MF_MT_PIXEL_ASPECT_RATIO, MF_MT_SUBTYPE, MF_TRANSFORM_ASYNC, MF_TRANSFORM_ASYNC_UNLOCK,
    MF_VERSION, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video,
    MFSTARTUP_LITE, MFStartup, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_END_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES,
    MFT_REGISTER_TYPE_INFO, MFTEnumEx, MFVideoFormat_H264, MFVideoFormat_NV12,
    MFVideoInterlace_Progressive, eAVEncCommonRateControlMode_CBR, eAVEncH264VProfile_Main,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::Win32::System::Variant::{VARENUM, VARIANT, VARIANT_0, VARIANT_0_0, VT_BOOL, VT_UI4};
use windows::core::{GUID, Interface, Ref, implement};

use super::{Picture, Settings, annexb};
use crate::{Result, WatchError};

/// How long a transform gets to want or give a picture before it is given
/// up on. Far longer than any working one takes.
const ANSWER_WITHIN: Duration = Duration::from_secs(1);

/// How long to wait for a picture to come out once the transform has said it
/// can take the next one: a transform that works a picture or two behind
/// gives it with the next.
const BEHIND_WITHIN: Duration = Duration::from_millis(40);

fn mf_error(what: &str, e: windows::core::Error) -> WatchError {
    WatchError(format!("video hardware: {what} failed ({e})"))
}

fn failed(what: &'static str) -> impl Fn(windows::core::Error) -> WatchError {
    move |e| mf_error(what, e)
}

/// COM on this thread, which Media Foundation's objects need. Asking again
/// on a thread that has it already is harmless.
fn com_here() {
    // SAFETY: a plain call; a thread already set up otherwise keeps that.
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
}

/// Media Foundation, started once for the whole process.
fn started() -> bool {
    static STARTED: OnceLock<bool> = OnceLock::new();
    *STARTED.get_or_init(|| {
        com_here();
        // SAFETY: a plain call with constants.
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE).is_ok() }
    })
}

/// The encoders Media Foundation knows that take NV12 and give H.264, best
/// first.
fn encoders(flags: MFT_ENUM_FLAG) -> Vec<IMFActivate> {
    com_here();
    if !started() {
        return Vec::new();
    }
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: Media Foundation hands over an array of `count` entries, each
    // owned by the caller, and the array itself to be freed with
    // CoTaskMemFree.
    unsafe {
        if MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&raw const input),
            Some(&raw const output),
            &mut list,
            &mut count,
        )
        .is_err()
            || list.is_null()
        {
            return Vec::new();
        }
        let found = std::slice::from_raw_parts_mut(list, count as usize)
            .iter_mut()
            .filter_map(Option::take)
            .collect();
        CoTaskMemFree(Some(list.cast_const().cast()));
        found
    }
}

/// Whether this PC has a hardware H.264 encoder. Asked once.
pub(crate) fn available() -> bool {
    static AVAILABLE: OnceLock<bool> = OnceLock::new();
    *AVAILABLE.get_or_init(|| !encoders(MFT_ENUM_FLAG_HARDWARE).is_empty())
}

pub(crate) struct HardwareEncoder {
    session: Option<Session>,
    settings: Settings,
    flags: MFT_ENUM_FLAG,
    started: Instant,
    last_time: i64,
}

// SAFETY: Media Foundation's transforms may be used from any thread, one
// call at a time, which `&mut self` makes sure of.
unsafe impl Send for HardwareEncoder {}

impl HardwareEncoder {
    pub(crate) fn new(settings: Settings) -> Result<Self> {
        if !available() {
            return Err(WatchError(
                "this computer doesn't compress video in hardware".into(),
            ));
        }
        Ok(Self::with(settings, MFT_ENUM_FLAG_HARDWARE))
    }

    /// With the first encoder of the kind `flags` asks for: the tests use
    /// Windows's own software one, which every PC has, to check everything
    /// but the hardware's events.
    fn with(settings: Settings, flags: MFT_ENUM_FLAG) -> Self {
        Self {
            session: None,
            settings,
            flags,
            started: Instant::now(),
            last_time: -1,
        }
    }

    /// Takes new settings: a new bitrate at once, a new frame rate with a
    /// fresh start (the next picture is a whole one).
    pub(crate) fn set(&mut self, settings: Settings) -> Result<()> {
        if let Some(session) = &self.session {
            if settings.fps == self.settings.fps {
                set_value(
                    &session.codec,
                    &CODECAPI_AVEncCommonMeanBitRate,
                    ui4(settings.bitrate),
                )
                .map_err(|e| mf_error("setting the bitrate", e))?;
            } else {
                self.session = None;
            }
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
            self.session = None;
            self.session = Some(Session::new(size, self.settings, self.flags)?);
            keyframe = true;
        }
        // Real time, in the 100 ns units Media Foundation counts in.
        let ticks = i64::try_from(self.started.elapsed().as_nanos() / 100).unwrap_or(i64::MAX);
        let time = ticks.max(self.last_time + 1);
        self.last_time = time;
        let duration = (10_000_000.0 / f64::from(self.settings.fps.max(1.0))) as i64;
        let Some(session) = &mut self.session else {
            unreachable!("a session was just made");
        };
        let sample = nv12_sample(picture, time, duration)?;
        let out = session.encode(&sample, keyframe)?;
        Ok(out.map(|data| {
            let keyframe = annexb::has_whole_picture(&data);
            (session.described(data, keyframe), keyframe)
        }))
    }
}

/// A transform set up for pictures of one size.
struct Session {
    transform: IMFTransform,
    codec: ICodecAPI,
    /// Only hardware transforms have them.
    events: Option<Events>,
    size: (usize, usize),
    input_id: u32,
    output_id: u32,
    /// The transform gives its own output samples, rather than filling ours.
    provides_samples: bool,
    output_size: u32,
    /// Pictures the transform said it can take and hasn't been given yet.
    can_take: u32,
    /// Pictures that came out before the one just sent was asked for.
    ready: VecDeque<Vec<u8>>,
}

impl Session {
    fn new(
        (width, height): (usize, usize),
        settings: Settings,
        flags: MFT_ENUM_FLAG,
    ) -> Result<Self> {
        let activate = encoders(flags)
            .into_iter()
            .next()
            .ok_or_else(|| WatchError("video hardware: no H.264 encoder".into()))?;
        // SAFETY: calls on objects Media Foundation made, in the order its
        // documentation gives for encoders: unlock, codec settings, output
        // type, input type, then start streaming.
        unsafe {
            let transform: IMFTransform = activate
                .ActivateObject()
                .map_err(failed("starting the encoder"))?;
            let attributes = transform
                .GetAttributes()
                .map_err(failed("reading the encoder"))?;
            let events = if attributes.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0 {
                attributes
                    .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                    .map_err(failed("unlocking the encoder"))?;
                Some(Events::new(
                    transform.cast().map_err(failed("reading the encoder"))?,
                ))
            } else {
                None
            };
            let _ = attributes.SetUINT32(&MF_LOW_LATENCY, 1);

            let (mut input_id, mut output_id) = (0u32, 0u32);
            // Most transforms number their one input and one output 0 and
            // don't implement this.
            let _ = transform.GetStreamIDs(
                std::slice::from_mut(&mut input_id),
                std::slice::from_mut(&mut output_id),
            );

            let codec: ICodecAPI = transform
                .cast()
                .map_err(failed("reaching the encoder's settings"))?;
            // Without whole pictures on request a lost picture would spoil
            // the rest: no use.
            codec
                .IsSupported(&CODECAPI_AVEncVideoForceKeyFrame)
                .map_err(failed("asking for whole pictures"))?;
            set_value(&codec, &CODECAPI_AVLowLatencyMode, boolean(true))
                .map_err(failed("asking for low latency"))?;
            let _ = set_value(
                &codec,
                &CODECAPI_AVEncCommonRateControlMode,
                ui4(eAVEncCommonRateControlMode_CBR.0 as u32),
            );
            let _ = set_value(
                &codec,
                &CODECAPI_AVEncCommonMeanBitRate,
                ui4(settings.bitrate),
            );
            let _ = set_value(&codec, &CODECAPI_AVEncMPVDefaultBPictureCount, ui4(0));
            // Whole pictures only when asked for, as with OpenH264.
            let _ = set_value(&codec, &CODECAPI_AVEncMPVGOPSize, ui4(0));

            let size = ((width as u64) << 32) | height as u64;
            let fps = settings.fps.max(1.0);
            let rate = ((((fps * 1000.0).round()) as u64) << 32) | 1000;
            let output = video_type(&MFVideoFormat_H264, size, rate)
                .map_err(failed("describing the output"))?;
            output
                .SetUINT32(&MF_MT_AVG_BITRATE, settings.bitrate)
                .and_then(|()| {
                    output.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_Main.0 as u32)
                })
                .map_err(failed("describing the output"))?;
            transform
                .SetOutputType(output_id, &output, 0)
                .map_err(failed("setting the output"))?;
            let input = video_type(&MFVideoFormat_NV12, size, rate)
                .map_err(failed("describing the input"))?;
            input
                .SetUINT32(&MF_MT_DEFAULT_STRIDE, width as u32)
                .map_err(failed("describing the input"))?;
            transform
                .SetInputType(input_id, &input, 0)
                .map_err(failed("setting the input"))?;

            let info = transform
                .GetOutputStreamInfo(output_id)
                .map_err(failed("reading the encoder"))?;
            let provides_samples = info.dwFlags
                & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0)
                    as u32
                != 0;
            transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .and_then(|()| transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0))
                .map_err(failed("starting to stream"))?;
            Ok(Self {
                transform,
                codec,
                events,
                size: (width, height),
                input_id,
                output_id,
                provides_samples,
                output_size: info.cbSize.max((width * height) as u32),
                can_take: 0,
                ready: VecDeque::new(),
            })
        }
    }

    /// Gives the transform one picture and takes back what comes out.
    fn encode(&mut self, sample: &IMFSample, keyframe: bool) -> Result<Option<Vec<u8>>> {
        if keyframe {
            set_value(&self.codec, &CODECAPI_AVEncVideoForceKeyFrame, ui4(1))
                .map_err(|e| mf_error("asking for a whole picture", e))?;
        }
        if self.events.is_some() {
            self.encode_by_events(sample)
        } else {
            self.encode_in_turn(sample)
        }
    }

    /// For a transform that works as it is called (Windows's own).
    fn encode_in_turn(&mut self, sample: &IMFSample) -> Result<Option<Vec<u8>>> {
        // SAFETY: calls on a transform this owns, with a sample made here.
        let fed = unsafe { self.transform.ProcessInput(self.input_id, sample, 0) };
        if let Err(e) = &fed
            && e.code() == MF_E_NOTACCEPTING
        {
            // Output is waiting first: take it, then the picture goes in.
            let out = self.drain()?;
            // SAFETY: as above.
            unsafe { self.transform.ProcessInput(self.input_id, sample, 0) }
                .map_err(|e| mf_error("compressing a picture", e))?;
            let mut out = out.unwrap_or_default();
            out.extend(self.drain()?.unwrap_or_default());
            return Ok((!out.is_empty()).then_some(out));
        }
        fed.map_err(|e| mf_error("compressing a picture", e))?;
        self.drain()
    }

    /// Everything a working-in-turn transform has ready.
    fn drain(&mut self) -> Result<Option<Vec<u8>>> {
        let mut out = Vec::new();
        while let Some(data) = self.output()? {
            out.extend(data);
        }
        Ok((!out.is_empty()).then_some(out))
    }

    /// For a hardware transform: wait until it wants a picture, give it, and
    /// wait for what comes out.
    fn encode_by_events(&mut self, sample: &IMFSample) -> Result<Option<Vec<u8>>> {
        while self.can_take == 0 {
            match self.next_event(ANSWER_WITHIN)? {
                Some(Event::NeedInput) => self.can_take += 1,
                Some(Event::HaveOutput) => {
                    if let Some(data) = self.output()? {
                        self.ready.push_back(data);
                    }
                }
                None => {
                    return Err(WatchError(
                        "video hardware: the encoder stopped asking for pictures".into(),
                    ));
                }
            }
        }
        // SAFETY: calls on a transform this owns, with a sample made here.
        unsafe { self.transform.ProcessInput(self.input_id, sample, 0) }
            .map_err(|e| mf_error("compressing a picture", e))?;
        self.can_take -= 1;
        // A transform working behind already gave the one before: send that
        // now, and this one comes out next time.
        if let Some(data) = self.ready.pop_front() {
            return Ok(Some(data));
        }
        loop {
            let within = if self.can_take > 0 {
                BEHIND_WITHIN
            } else {
                ANSWER_WITHIN
            };
            match self.next_event(within)? {
                Some(Event::NeedInput) => self.can_take += 1,
                Some(Event::HaveOutput) => return self.output(),
                None if self.can_take > 0 => return Ok(None),
                None => {
                    return Err(WatchError("video hardware: no picture came out".into()));
                }
            }
        }
    }

    fn next_event(&mut self, within: Duration) -> Result<Option<Event>> {
        let Some(events) = &mut self.events else {
            return Ok(None);
        };
        events.next(within)
    }

    /// One compressed picture, if the transform has one ready.
    fn output(&mut self) -> Result<Option<Vec<u8>>> {
        // SAFETY: the output buffer is set up as the transform's stream info
        // asks, and whatever sample it holds afterwards is taken back into
        // ownership exactly once.
        unsafe {
            let ours = if self.provides_samples {
                None
            } else {
                let sample = MFCreateSample().map_err(|e| mf_error("making a sample", e))?;
                let buffer = MFCreateMemoryBuffer(self.output_size)
                    .map_err(|e| mf_error("making a buffer", e))?;
                sample
                    .AddBuffer(&buffer)
                    .map_err(|e| mf_error("making a sample", e))?;
                Some(sample)
            };
            let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: self.output_id,
                pSample: ManuallyDrop::new(ours),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let result = self.transform.ProcessOutput(0, &mut buffers, &mut status);
            let [buffer] = buffers;
            let sample = ManuallyDrop::into_inner(buffer.pSample);
            drop(ManuallyDrop::into_inner(buffer.pEvents));
            match result {
                Ok(()) => {}
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(None),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    // The transform settled on details of its own: take
                    // them, and ask again. A hardware one says by event
                    // when the picture is ready.
                    let changed = self
                        .transform
                        .GetOutputAvailableType(self.output_id, 0)
                        .and_then(|t| self.transform.SetOutputType(self.output_id, &t, 0));
                    changed.map_err(|e| mf_error("taking the encoder's output", e))?;
                    if let Ok(info) = self.transform.GetOutputStreamInfo(self.output_id) {
                        self.output_size = self.output_size.max(info.cbSize);
                    }
                    return if self.events.is_some() {
                        Ok(None)
                    } else {
                        self.output()
                    };
                }
                Err(e) => return Err(mf_error("taking a picture out", e)),
            }
            let Some(sample) = sample else {
                return Ok(None);
            };
            let buffer = sample
                .ConvertToContiguousBuffer()
                .map_err(|e| mf_error("reading a picture", e))?;
            let (mut at, mut length) = (std::ptr::null_mut(), 0u32);
            buffer
                .Lock(&mut at, None, Some(&mut length))
                .map_err(|e| mf_error("reading a picture", e))?;
            let data = if at.is_null() {
                Vec::new()
            } else {
                std::slice::from_raw_parts(at, length as usize).to_vec()
            };
            let _ = buffer.Unlock();
            Ok((!data.is_empty()).then_some(data))
        }
    }

    /// Puts the stream's description in front of a whole picture that came
    /// without one, from the output type, where the transform keeps it.
    fn described(&self, data: Vec<u8>, keyframe: bool) -> Vec<u8> {
        if !keyframe || annexb::describes_itself(&data) {
            return data;
        }
        // SAFETY: reading a blob into a buffer of the size the type gives.
        let header = unsafe {
            self.transform
                .GetOutputCurrentType(self.output_id)
                .and_then(|t| {
                    let mut header =
                        vec![0u8; t.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER)? as usize];
                    t.GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut header, None)?;
                    Ok(header)
                })
                .unwrap_or_default()
        };
        if header.is_empty() {
            return data;
        }
        [header, data].concat()
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        // SAFETY: winding down a transform this owns. Shutting it down also
        // ends a wait for its next event.
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Ok(shutdown) = self.transform.cast::<IMFShutdown>() {
                let _ = shutdown.Shutdown();
            }
        }
    }
}

fn video_type(subtype: &GUID, size: u64, rate: u64) -> windows::core::Result<IMFMediaType> {
    // SAFETY: a new media type, given values of the types Media Foundation
    // documents for each key.
    unsafe {
        let t = MFCreateMediaType()?;
        t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        t.SetGUID(&MF_MT_SUBTYPE, subtype)?;
        t.SetUINT64(&MF_MT_FRAME_SIZE, size)?;
        t.SetUINT64(&MF_MT_FRAME_RATE, rate)?;
        t.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        t.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, (1 << 32) | 1)?;
        Ok(t)
    }
}

fn variant(vt: VARENUM, set: impl FnOnce(&mut VARIANT_0_0)) -> VARIANT {
    let mut inner = VARIANT_0_0 {
        vt,
        ..Default::default()
    };
    set(&mut inner);
    VARIANT {
        Anonymous: VARIANT_0 {
            Anonymous: ManuallyDrop::new(inner),
        },
    }
}

fn ui4(n: u32) -> VARIANT {
    variant(VT_UI4, |v| v.Anonymous.ulVal = n)
}

fn boolean(b: bool) -> VARIANT {
    let value = if b { VARIANT_TRUE } else { VARIANT_BOOL(0) };
    variant(VT_BOOL, |v| v.Anonymous.boolVal = value)
}

fn set_value(codec: &ICodecAPI, api: &GUID, value: VARIANT) -> windows::core::Result<()> {
    // SAFETY: plain numbers in the variant; nothing in it needs freeing.
    unsafe { codec.SetValue(api, &value) }
}

/// A picture as one NV12 buffer in a sample, which every H.264 transform
/// takes.
fn nv12_sample(picture: &Picture, time: i64, duration: i64) -> Result<IMFSample> {
    let (width, height) = picture.size();
    let length = width * height * 3 / 2;
    let fail = failed("making a picture sample");
    // SAFETY: the buffer is locked while written, and holds `length` bytes,
    // all of which are written within.
    unsafe {
        let buffer = MFCreateMemoryBuffer(length as u32).map_err(&fail)?;
        let mut at = std::ptr::null_mut();
        buffer.Lock(&mut at, None, None).map_err(&fail)?;
        if at.is_null() {
            let _ = buffer.Unlock();
            return Err(WatchError("video hardware: no picture buffer".into()));
        }
        let to = std::slice::from_raw_parts_mut(at, length);
        let (luma, chroma) = to.split_at_mut(width * height);
        let copied = picture.with_i420(|yuv| {
            let (y, u, v) = (yuv.y(), yuv.u(), yuv.v());
            let (ys, us, vs) = yuv.strides();
            for row in 0..height {
                luma[row * width..][..width].copy_from_slice(&y[row * ys..][..width]);
            }
            for row in 0..height / 2 {
                let line = &mut chroma[row * width..][..width];
                let (u, v) = (&u[row * us..][..width / 2], &v[row * vs..][..width / 2]);
                for (pair, (u, v)) in line.as_chunks_mut::<2>().0.iter_mut().zip(u.iter().zip(v)) {
                    *pair = [*u, *v];
                }
            }
        });
        let _ = buffer.Unlock();
        copied?;
        buffer.SetCurrentLength(length as u32).map_err(&fail)?;
        let sample = MFCreateSample().map_err(&fail)?;
        sample.AddBuffer(&buffer).map_err(&fail)?;
        sample.SetSampleTime(time).map_err(&fail)?;
        sample.SetSampleDuration(duration).map_err(&fail)?;
        Ok(sample)
    }
}

enum Event {
    NeedInput,
    HaveOutput,
}

/// A hardware transform's events, one at a time, each waited for with a time
/// limit.
struct Events {
    generator: IMFMediaEventGenerator,
    callback: IMFAsyncCallback,
    arrived: Receiver<windows::core::Result<u32>>,
    /// An event has been asked for and hasn't come yet.
    waiting: bool,
}

impl Events {
    fn new(generator: IMFMediaEventGenerator) -> Self {
        let (tx, arrived) = mpsc::channel();
        Self {
            generator,
            callback: EventSink { tx }.into(),
            arrived,
            waiting: false,
        }
    }

    /// The next event that matters, or `None` when none came in time.
    fn next(&mut self, within: Duration) -> Result<Option<Event>> {
        let deadline = Instant::now() + within;
        loop {
            if !self.waiting {
                // SAFETY: one request at a time, as Media Foundation wants;
                // the generator rides along as the request's state, so the
                // sink can finish it.
                unsafe {
                    self.generator
                        .BeginGetEvent(&self.callback, &self.generator)
                }
                .map_err(|e| mf_error("waiting for the encoder", e))?;
                self.waiting = true;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            match self.arrived.recv_timeout(left) {
                Ok(event) => {
                    self.waiting = false;
                    let kind = event.map_err(|e| mf_error("waiting for the encoder", e))?;
                    if kind == METransformNeedInput.0 as u32 {
                        return Ok(Some(Event::NeedInput));
                    }
                    if kind == METransformHaveOutput.0 as u32 {
                        return Ok(Some(Event::HaveOutput));
                    }
                    // Anything else (a marker, a drain) doesn't matter here.
                }
                Err(_) => return Ok(None),
            }
        }
    }
}

/// Where Media Foundation calls back with each event, on a thread of its
/// own.
#[implement(IMFAsyncCallback)]
struct EventSink {
    tx: Sender<windows::core::Result<u32>>,
}

impl IMFAsyncCallback_Impl for EventSink_Impl {
    fn GetParameters(&self, _flags: *mut u32, _queue: *mut u32) -> windows::core::Result<()> {
        // The default queue suits.
        Err(E_NOTIMPL.into())
    }

    fn Invoke(&self, result: Ref<IMFAsyncResult>) -> windows::core::Result<()> {
        let event = (|| {
            let result = result.ok()?;
            // SAFETY: finishing the request this sink was given, on the
            // generator that came with it.
            unsafe {
                let generator: IMFMediaEventGenerator = result.GetState()?.cast()?;
                let event = generator.EndGetEvent(result)?;
                event.GetStatus()?.ok()?;
                event.GetType()
            }
        })();
        let _ = self.tx.send(event);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use windows::Win32::Media::MediaFoundation::MFT_ENUM_FLAG_SYNCMFT;

    use super::*;
    use crate::codec::VideoDecoder;
    use crate::codec::tests::{SETTINGS, test_card};

    /// Windows's own software encoder goes through everything here but the
    /// hardware's events, so its pictures show the samples and the stream
    /// are right.
    #[test]
    fn windows_own_encoder_gives_what_openh264_decodes() {
        let (w, h) = (640, 360);
        if encoders(MFT_ENUM_FLAG_SYNCMFT).is_empty() {
            eprintln!("no Media Foundation H.264 encoder here; nothing to check");
            return;
        }
        let mut encoder = HardwareEncoder::with(SETTINGS, MFT_ENUM_FLAG_SYNCMFT);
        let mut decoder = VideoDecoder::new().unwrap();
        let mut shown = None;
        let mut whole = Vec::new();
        for frame in 0..8 {
            let ask = frame == 0 || frame == 5;
            let picture = Picture::from_bgra(&test_card(w, h, frame), w, h, w * 4).unwrap();
            let Some((data, keyframe)) = encoder.encode(&picture, ask).unwrap() else {
                continue;
            };
            if keyframe {
                whole.push(frame);
            }
            if let Some(rgb) = decoder.decode(&data).unwrap() {
                shown = Some((frame, rgb));
            }
        }
        assert!(
            whole.contains(&0) && whole.contains(&5),
            "whole pictures at {whole:?}"
        );
        let (frame, rgb) = shown.expect("pictures came back");
        assert_eq!((rgb.width, rgb.height), (w, h));
        let expected = test_card(w, h, frame);
        for x in [20, 60, 100, 140] {
            let y = h / 2;
            let sent = &expected[(y * w + x) * 4..][..3];
            let got = &rgb.pixels[(y * w + x) * 3..][..3];
            for (s, g) in [sent[2], sent[1], sent[0]].iter().zip(got) {
                assert!(
                    (i32::from(*s) - i32::from(*g)).abs() < 40,
                    "sent {sent:?}, got {got:?}"
                );
            }
        }
    }
}
