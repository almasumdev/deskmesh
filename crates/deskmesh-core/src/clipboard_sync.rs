//! Turning copied items into what travels between computers and back.

use deskmesh_platform::ClipboardContent;
use deskmesh_proto::ClipboardData;

/// Default largest copied item to send: 10 MB.
pub const DEFAULT_MAX_BYTES: usize = 10 * 1024 * 1024;
/// Largest decoded image accepted, a guard against a broken or hostile peer.
const MAX_DECODED_BYTES: u64 = 512 * 1024 * 1024;

/// Puts a copy's number in front of its encoded form, for sending.
pub fn frame(seq: u64, data: &[u8]) -> Vec<u8> {
    let mut framed = Vec::with_capacity(8 + data.len());
    framed.extend_from_slice(&seq.to_be_bytes());
    framed.extend_from_slice(data);
    framed
}

/// Splits what [`frame`] made.
pub fn unframe(framed: &[u8]) -> Option<(u64, &[u8])> {
    let (seq, data) = framed.split_first_chunk::<8>()?;
    Some((u64::from_be_bytes(*seq), data))
}

/// Encodes a copied item for sending. Compressing a large image takes a
/// while, so call this away from anything time-critical.
pub fn encode(content: &ClipboardContent) -> Option<Vec<u8>> {
    let data = match content {
        ClipboardContent::Text(text) => ClipboardData::Text(text.clone()),
        ClipboardContent::Html { html, text } => ClipboardData::Html {
            html: html.clone(),
            text: text.clone(),
        },
        ClipboardContent::Image {
            width,
            height,
            rgba,
        } => {
            let mut png_bytes = Vec::new();
            let mut encoder = png::Encoder::new(&mut png_bytes, *width, *height);
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            let mut writer = encoder.write_header().ok()?;
            writer.write_image_data(rgba).ok()?;
            writer.finish().ok()?;
            ClipboardData::Png(png_bytes)
        }
    };
    Some(data.encode())
}

/// Decodes a received item.
pub fn decode(bytes: &[u8]) -> Option<ClipboardContent> {
    match ClipboardData::decode(bytes)? {
        ClipboardData::Text(text) => Some(ClipboardContent::Text(text)),
        ClipboardData::Html { html, text } => Some(ClipboardContent::Html { html, text }),
        ClipboardData::Png(png_bytes) => decode_png(&png_bytes),
    }
}

fn decode_png(bytes: &[u8]) -> Option<ClipboardContent> {
    let limits = png::Limits {
        bytes: MAX_DECODED_BYTES as usize,
    };
    let decoder = png::Decoder::new_with_limits(std::io::Cursor::new(bytes), limits);
    let mut reader = decoder.read_info().ok()?;
    let mut rgba = vec![0; reader.output_buffer_size()?];
    let frame = reader.next_frame(&mut rgba).ok()?;
    if frame.color_type != png::ColorType::Rgba || frame.bit_depth != png::BitDepth::Eight {
        return None;
    }
    rgba.truncate(frame.buffer_size());
    Some(ClipboardContent::Image {
        width: frame.width,
        height: frame.height,
        rgba,
    })
}

#[cfg(test)]
mod tests {
    #[test]
    fn formatted_text_survives_the_trip() {
        let content = ClipboardContent::Html {
            html: "<b>bold</b>".to_string(),
            text: "bold".to_string(),
        };
        let bytes = super::encode(&content).unwrap();
        assert_eq!(super::decode(&bytes), Some(content));
    }

    #[test]
    fn a_copy_keeps_its_number() {
        let framed = super::frame(7, b"data");
        assert_eq!(super::unframe(&framed), Some((7, &b"data"[..])));
        assert_eq!(super::unframe(b"short"), None);
    }

    use super::*;

    #[test]
    fn text_survives_the_trip() {
        let content = ClipboardContent::Text("héllo\nworld".into());
        assert_eq!(decode(&encode(&content).unwrap()), Some(content));
    }

    #[test]
    fn images_survive_the_trip() {
        let rgba: Vec<u8> = (0..16 * 4).map(|i| i as u8).collect();
        let content = ClipboardContent::Image {
            width: 4,
            height: 4,
            rgba,
        };
        assert_eq!(decode(&encode(&content).unwrap()), Some(content));
    }

    #[test]
    fn garbage_is_refused() {
        assert_eq!(decode(&[1, 2, 3, 4]), None);
    }

    #[test]
    fn summaries_never_contain_the_text() {
        let summary = ClipboardContent::Text("hunter2".into()).summary();
        assert!(!summary.contains("hunter2"), "{summary}");
    }
}
