//! Compresses pictures of a screen to H.264 and back.
//!
//! The system's video hardware compresses where there is one Watch can use
//! (VideoToolbox on macOS, a Media Foundation encoder on Windows), and
//! OpenH264 in software everywhere else, or when the hardware fails. Both give the same plain H.264 byte stream, so the
//! other side decodes it with OpenH264 whichever made it.

#[cfg_attr(not(any(target_os = "macos", windows)), allow(dead_code))]
mod annexb;
#[cfg(target_os = "macos")]
mod mac;
#[cfg(target_os = "macos")]
use mac as hw;
#[cfg(windows)]
mod win;
#[cfg(windows)]
use win as hw;

use openh264::OpenH264API;
use openh264::decoder::Decoder;
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod,
    RateControlMode, UsageType,
};
use openh264::formats::{YUVBuffer, YUVSource};

use crate::{Result, WatchError};

/// A picture of the screen in the encoder's own format: full-size brightness,
/// then the two colour planes at half size each way (I420).
pub struct Picture {
    pixels: Pixels,
}

enum Pixels {
    I420(YUVBuffer),
    /// As macOS captured it, for the video hardware to read directly.
    #[cfg(target_os = "macos")]
    Surface(mac::Surface),
}

impl Picture {
    /// From planes laid out one after another, with no gaps. Both sides must
    /// be even.
    pub fn from_i420(data: Vec<u8>, width: usize, height: usize) -> Result<Self> {
        if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(WatchError(format!(
                "a {width}×{height} picture can't be compressed"
            )));
        }
        if data.len() != width * height * 3 / 2 {
            return Err(WatchError(
                "the picture's size doesn't match its data".into(),
            ));
        }
        Ok(Self {
            pixels: Pixels::I420(YUVBuffer::from_vec(data, width, height)),
        })
    }

    /// From blue, green, red, alpha bytes, `stride` bytes a row. An odd last
    /// column or row is left out.
    pub fn from_bgra(data: &[u8], width: usize, height: usize, stride: usize) -> Result<Self> {
        let (w, h) = (width & !1, height & !1);
        if w == 0 || h == 0 || stride < width * 4 || data.len() < stride * (height - 1) + width * 4
        {
            return Err(WatchError(format!(
                "a {width}×{height} picture can't be compressed"
            )));
        }
        let mut out = vec![0u8; w * h * 3 / 2];
        let (y_plane, colour) = out.split_at_mut(w * h);
        let (u_plane, v_plane) = colour.split_at_mut(w * h / 4);
        for row in (0..h).step_by(2) {
            for col in (0..w).step_by(2) {
                let (mut u_sum, mut v_sum) = (0i32, 0i32);
                for (dy, dx) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
                    let at = (row + dy) * stride + (col + dx) * 4;
                    let (b, g, r) = (
                        i32::from(data[at]),
                        i32::from(data[at + 1]),
                        i32::from(data[at + 2]),
                    );
                    // BT.601, limited range: what decoders assume without
                    // being told otherwise.
                    y_plane[(row + dy) * w + col + dx] =
                        (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16) as u8;
                    u_sum += ((-38 * r - 74 * g + 112 * b + 128) >> 8) + 128;
                    v_sum += ((112 * r - 94 * g - 18 * b + 128) >> 8) + 128;
                }
                let at = (row / 2) * (w / 2) + col / 2;
                u_plane[at] = (u_sum / 4).clamp(0, 255) as u8;
                v_plane[at] = (v_sum / 4).clamp(0, 255) as u8;
            }
        }
        Self::from_i420(out, w, h)
    }

    /// From a brightness plane and a plane of colour pairs (NV12), as macOS
    /// gives them. An odd last column or row is left out.
    pub fn from_nv12(
        luma: &[u8],
        luma_stride: usize,
        chroma: &[u8],
        chroma_stride: usize,
        width: usize,
        height: usize,
    ) -> Result<Self> {
        let (w, h) = (width & !1, height & !1);
        if w == 0
            || h == 0
            || luma.len() < luma_stride * (h - 1) + w
            || chroma.len() < chroma_stride * (h / 2 - 1) + w
        {
            return Err(WatchError(format!(
                "a {width}×{height} picture can't be compressed"
            )));
        }
        let mut out = vec![0u8; w * h * 3 / 2];
        let (y_plane, colour) = out.split_at_mut(w * h);
        let (u_plane, v_plane) = colour.split_at_mut(w * h / 4);
        for row in 0..h {
            y_plane[row * w..(row + 1) * w]
                .copy_from_slice(&luma[row * luma_stride..row * luma_stride + w]);
        }
        for row in 0..h / 2 {
            let pairs = &chroma[row * chroma_stride..row * chroma_stride + w];
            for (col, pair) in pairs.as_chunks::<2>().0.iter().enumerate() {
                u_plane[row * (w / 2) + col] = pair[0];
                v_plane[row * (w / 2) + col] = pair[1];
            }
        }
        Self::from_i420(out, w, h)
    }

    /// From a buffer macOS's capture made. Kept as it is when the encoder
    /// can read it directly (brightness and colour pairs, even sides), so the
    /// picture isn't copied at all on its way to the video hardware.
    #[cfg(target_os = "macos")]
    pub fn from_pixel_buffer(
        buffer: objc2_core_foundation::CFRetained<objc2_core_video::CVPixelBuffer>,
    ) -> Result<Self> {
        match mac::Surface::new(buffer) {
            Ok(surface) => Ok(Self {
                pixels: Pixels::Surface(surface),
            }),
            Err(other) => other.to_i420(),
        }
    }

    pub fn size(&self) -> (usize, usize) {
        match &self.pixels {
            Pixels::I420(yuv) => yuv.dimensions(),
            #[cfg(target_os = "macos")]
            Pixels::Surface(surface) => surface.size(),
        }
    }

    /// Runs `f` on the picture as separate planes, copying it into them first
    /// if it came as something else.
    fn with_i420<R>(&self, f: impl FnOnce(&YUVBuffer) -> R) -> Result<R> {
        match &self.pixels {
            Pixels::I420(yuv) => Ok(f(yuv)),
            #[cfg(target_os = "macos")]
            Pixels::Surface(surface) => surface.to_i420()?.with_i420(f),
        }
    }

    #[cfg(target_os = "macos")]
    fn surface(&self) -> Option<&mac::Surface> {
        match &self.pixels {
            Pixels::Surface(surface) => Some(surface),
            Pixels::I420(_) => None,
        }
    }
}

/// How hard to compress.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Settings {
    /// Bits a second to aim for.
    pub bitrate: u32,
    /// Pictures a second, at most.
    pub fps: f32,
}

/// One compressed picture.
pub struct Encoded {
    pub data: Vec<u8>,
    /// Can be shown without any picture before it.
    pub keyframe: bool,
}

/// Compresses pictures, in hardware when it can.
pub struct VideoEncoder {
    #[cfg(any(target_os = "macos", windows))]
    hardware: Option<hw::HardwareEncoder>,
    software: Option<Encoder>,
    settings: Settings,
}

fn codec_error(e: impl std::fmt::Display) -> WatchError {
    WatchError(format!("video: {e}"))
}

fn encoder_for(settings: Settings) -> Result<Encoder> {
    let config = EncoderConfig::new()
        .usage_type(UsageType::ScreenContentRealTime)
        .rate_control_mode(RateControlMode::Bitrate)
        .bitrate(BitRate::from_bps(settings.bitrate))
        .max_frame_rate(FrameRate::from_hz(settings.fps))
        .complexity(Complexity::Low)
        // Whole pictures only when asked for: one after a lost picture, or
        // when someone starts watching.
        .intra_frame_period(IntraFramePeriod::from_num_frames(0))
        .skip_frames(true);
    Encoder::with_api_config(OpenH264API::from_source(), config).map_err(codec_error)
}

impl VideoEncoder {
    /// The video hardware's encoder where there is one, OpenH264 otherwise.
    pub fn new(settings: Settings) -> Result<Self> {
        #[cfg(any(target_os = "macos", windows))]
        if let Ok(hardware) = hw::HardwareEncoder::new(settings) {
            return Ok(Self {
                hardware: Some(hardware),
                software: None,
                settings,
            });
        }
        Self::software(settings)
    }

    /// OpenH264 only, even where there is video hardware.
    pub fn software(settings: Settings) -> Result<Self> {
        Ok(Self {
            #[cfg(any(target_os = "macos", windows))]
            hardware: None,
            software: Some(encoder_for(settings)?),
            settings,
        })
    }

    /// "hardware" or "software", for the log.
    pub fn kind(&self) -> &'static str {
        if self.software.is_some() {
            "software"
        } else {
            "hardware"
        }
    }

    pub fn settings(&self) -> Settings {
        self.settings
    }

    /// Takes new settings. The next picture may be a whole one.
    pub fn set(&mut self, settings: Settings) -> Result<()> {
        if settings == self.settings {
            return Ok(());
        }
        self.settings = settings;
        #[cfg(any(target_os = "macos", windows))]
        if let Some(hardware) = &mut self.hardware {
            if hardware.set(settings).is_ok() {
                return Ok(());
            }
            self.hardware = None;
        }
        self.software = Some(encoder_for(settings)?);
        Ok(())
    }

    /// Compresses one picture. `None` when the encoder chose to skip it, to
    /// keep to the bitrate.
    pub fn encode(&mut self, picture: &Picture, keyframe: bool) -> Result<Option<Encoded>> {
        #[cfg(any(target_os = "macos", windows))]
        if let Some(hardware) = &mut self.hardware {
            match hardware.encode(picture, keyframe) {
                Ok(stream) => {
                    return Ok(stream.map(|(data, keyframe)| Encoded { data, keyframe }));
                }
                Err(_) => {
                    // The watcher's decoder can't carry on from the
                    // hardware's pictures with OpenH264's: start again from a
                    // whole one.
                    self.hardware = None;
                    self.software = Some(encoder_for(self.settings)?);
                    return self.encode(picture, true);
                }
            }
        }
        let Some(encoder) = &mut self.software else {
            return Err(WatchError("video: no encoder".into()));
        };
        if keyframe {
            encoder.force_intra_frame();
        }
        let (kind, data) = picture
            .with_i420(|yuv| {
                encoder
                    .encode(yuv)
                    .map(|stream| (stream.frame_type(), stream.to_vec()))
            })?
            .map_err(codec_error)?;
        if matches!(kind, FrameType::Skip | FrameType::Invalid) {
            return Ok(None);
        }
        Ok(Some(Encoded {
            data,
            keyframe: matches!(kind, FrameType::IDR | FrameType::I),
        }))
    }
}

/// A shown picture: red, green, blue bytes, row after row.
pub struct Rgb {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u8>,
}

pub struct VideoDecoder {
    decoder: Decoder,
}

impl VideoDecoder {
    pub fn new() -> Result<Self> {
        Ok(Self {
            decoder: Decoder::new().map_err(codec_error)?,
        })
    }

    /// Turns one compressed picture back into one to show. `None` while the
    /// decoder still needs more.
    pub fn decode(&mut self, data: &[u8]) -> Result<Option<Rgb>> {
        let Some(yuv) = self.decoder.decode(data).map_err(codec_error)? else {
            return Ok(None);
        };
        let (width, height) = yuv.dimensions();
        let mut pixels = vec![0u8; width * height * 3];
        yuv.write_rgb8(&mut pixels);
        Ok(Some(Rgb {
            width,
            height,
            pixels,
        }))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(super) fn test_card(width: usize, height: usize, shift: usize) -> Vec<u8> {
        let mut bgra = vec![0u8; width * height * 4];
        for (i, px) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let (x, y) = (i % width, i / width);
            let band = ((x + shift) / 40) % 4;
            let [b, g, r] = [[230, 60, 40], [40, 200, 60], [30, 40, 220], [235, 235, 235]][band];
            px.copy_from_slice(&[b, g, r, if y % 2 == 0 { 255 } else { 0 }]);
        }
        bgra
    }

    pub(super) const SETTINGS: Settings = Settings {
        bitrate: 4_000_000,
        fps: 30.0,
    };

    /// Sends six moving test cards through `encoder` and OpenH264's decoder,
    /// asking for whole pictures first and fifth, and checks they came out as
    /// asked and the last one shown looks as sent.
    pub(super) fn round_trip(
        encoder: &mut VideoEncoder,
        (w, h): (usize, usize),
        picture_of: impl Fn(&[u8]) -> Picture,
    ) {
        let mut decoder = VideoDecoder::new().unwrap();
        let mut shown = None;
        let mut whole = Vec::new();
        let mut first = None;
        for frame in 0..8 {
            let ask = frame == 0 || frame == 4;
            let picture = picture_of(&test_card(w, h, frame));
            let Some(encoded) = encoder.encode(&picture, ask).unwrap() else {
                continue;
            };
            first.get_or_insert(encoded.keyframe);
            if encoded.keyframe {
                whole.push(frame);
            }
            if let Some(rgb) = decoder.decode(&encoded.data).unwrap() {
                shown = Some((frame, rgb));
            }
        }
        // A whole picture first and one for the one asked for later, maybe a
        // picture late, as some hardware holds one back; others in between
        // are allowed (some hardware adds one), but not all of them.
        assert_eq!(first, Some(true), "the first picture is whole");
        assert!(
            whole.contains(&4) || whole.contains(&5),
            "whole pictures at {whole:?}"
        );
        assert!(whole.len() < 7, "every picture whole: {whole:?}");
        let (frame, rgb) = shown.expect("pictures came back");
        assert_eq!((rgb.width, rgb.height), (w, h));
        // Well inside each band, the colour is as sent.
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

    #[test]
    fn a_screen_comes_back_looking_the_same() {
        let (w, h) = (320, 180);
        let mut encoder = VideoEncoder::software(SETTINGS).unwrap();
        assert_eq!(encoder.kind(), "software");
        round_trip(&mut encoder, (w, h), |bgra| {
            Picture::from_bgra(bgra, w, h, w * 4).unwrap()
        });
    }

    #[test]
    fn the_chosen_encoder_gives_what_openh264_decodes() {
        let (w, h) = (640, 360);
        let mut encoder = VideoEncoder::new(SETTINGS).unwrap();
        eprintln!("encoder: {}", encoder.kind());
        round_trip(&mut encoder, (w, h), |bgra| {
            Picture::from_bgra(bgra, w, h, w * 4).unwrap()
        });
        // New settings take, and pictures keep coming.
        encoder
            .set(Settings {
                bitrate: 1_000_000,
                fps: 15.0,
            })
            .unwrap();
        round_trip(&mut encoder, (w, h), |bgra| {
            Picture::from_bgra(bgra, w, h, w * 4).unwrap()
        });
        // So does a new size.
        let (w, h) = (480, 270);
        round_trip(&mut encoder, (w, h), |bgra| {
            Picture::from_bgra(bgra, w, h, w * 4).unwrap()
        });
        // The hardware didn't give up on the way, where there is some.
        #[cfg(any(target_os = "macos", windows))]
        assert_eq!(encoder.kind() == "hardware", hw::available());
    }

    #[test]
    fn nv12_planes_become_i420() {
        let luma = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let chroma = [10u8, 20, 30, 40];
        let picture = Picture::from_nv12(&luma, 4, &chroma, 4, 4, 2).unwrap();
        assert_eq!(picture.size(), (4, 2));
        picture
            .with_i420(|yuv| {
                let (y, u, v) = (yuv.y(), yuv.u(), yuv.v());
                assert_eq!((y, u, v), (&luma[..], &[10, 30][..], &[20, 40][..]));
            })
            .unwrap();
    }

    #[test]
    fn odd_sizes_lose_the_last_row_and_column() {
        let bgra = vec![128u8; 5 * 3 * 4];
        let picture = Picture::from_bgra(&bgra, 5, 3, 20).unwrap();
        assert_eq!(picture.size(), (4, 2));
    }
}
