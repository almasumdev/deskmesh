//! Compresses pictures of a screen to H.264 and back.
//!
//! OpenH264, in software, on every system for now: the same code everywhere
//! while Watch takes shape. The systems' own hardware encoders can take over
//! later behind the same two types.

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
    yuv: YUVBuffer,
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
            yuv: YUVBuffer::from_vec(data, width, height),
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

    pub fn size(&self) -> (usize, usize) {
        self.yuv.dimensions()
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

pub struct VideoEncoder {
    encoder: Encoder,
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
    pub fn new(settings: Settings) -> Result<Self> {
        Ok(Self {
            encoder: encoder_for(settings)?,
            settings,
        })
    }

    pub fn settings(&self) -> Settings {
        self.settings
    }

    /// Takes new settings; the next picture is a whole one.
    pub fn set(&mut self, settings: Settings) -> Result<()> {
        if settings != self.settings {
            self.encoder = encoder_for(settings)?;
            self.settings = settings;
        }
        Ok(())
    }

    /// Compresses one picture. `None` when the encoder chose to skip it, to
    /// keep to the bitrate.
    pub fn encode(&mut self, picture: &Picture, keyframe: bool) -> Result<Option<Encoded>> {
        if keyframe {
            self.encoder.force_intra_frame();
        }
        let stream = self.encoder.encode(&picture.yuv).map_err(codec_error)?;
        let kind = stream.frame_type();
        if matches!(kind, FrameType::Skip | FrameType::Invalid) {
            return Ok(None);
        }
        Ok(Some(Encoded {
            data: stream.to_vec(),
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
mod tests {
    use super::*;

    fn test_card(width: usize, height: usize, shift: usize) -> Vec<u8> {
        let mut bgra = vec![0u8; width * height * 4];
        for (i, px) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let (x, y) = (i % width, i / width);
            let band = ((x + shift) / 40) % 4;
            let [b, g, r] = [[230, 60, 40], [40, 200, 60], [30, 40, 220], [235, 235, 235]][band];
            px.copy_from_slice(&[b, g, r, if y % 2 == 0 { 255 } else { 0 }]);
        }
        bgra
    }

    #[test]
    fn a_screen_comes_back_looking_the_same() {
        let (w, h) = (320, 180);
        let settings = Settings {
            bitrate: 4_000_000,
            fps: 30.0,
        };
        let mut encoder = VideoEncoder::new(settings).unwrap();
        let mut decoder = VideoDecoder::new().unwrap();
        let mut shown = None;
        for frame in 0..5 {
            let picture = Picture::from_bgra(&test_card(w, h, frame), w, h, w * 4).unwrap();
            let Some(encoded) = encoder.encode(&picture, frame == 0).unwrap() else {
                continue;
            };
            assert_eq!(encoded.keyframe, frame == 0);
            if let Some(rgb) = decoder.decode(&encoded.data).unwrap() {
                shown = Some((frame, rgb));
            }
        }
        let (frame, rgb) = shown.expect("pictures came back");
        assert_eq!((rgb.width, rgb.height), (w, h));
        // Well inside each band, the colour is as sent.
        let expected = test_card(w, h, frame);
        for x in [20, 60, 100, 140] {
            let y = 90;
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
    fn nv12_planes_become_i420() {
        let luma = [1u8, 2, 3, 4, 5, 6, 7, 8];
        let chroma = [10u8, 20, 30, 40];
        let picture = Picture::from_nv12(&luma, 4, &chroma, 4, 4, 2).unwrap();
        assert_eq!(picture.size(), (4, 2));
        let (y, u, v) = (picture.yuv.y(), picture.yuv.u(), picture.yuv.v());
        assert_eq!((y, u, v), (&luma[..], &[10, 30][..], &[20, 40][..]));
    }

    #[test]
    fn odd_sizes_lose_the_last_row_and_column() {
        let bgra = vec![128u8; 5 * 3 * 4];
        let picture = Picture::from_bgra(&bgra, 5, 3, 20).unwrap();
        assert_eq!(picture.size(), (4, 2));
    }
}
