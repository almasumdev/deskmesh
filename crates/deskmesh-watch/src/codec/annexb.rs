//! The two ways H.264 pieces (NAL units) are strung together.
//!
//! Watch sends a plain byte stream where each piece starts with the bytes
//! 0 0 0 1 (Annex B), the form the OpenH264 decoder reads. macOS's encoder
//! gives each piece a length in front instead (AVCC), and keeps the two
//! pieces that describe the stream (the sequence and picture parameter sets)
//! apart from the pictures. A decoder that starts on a whole picture needs
//! those two right in front of it, so they go back in there.

/// What every piece starts with in the byte stream.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
const START: [u8; 4] = [0, 0, 0, 1];

/// The kinds of piece that matter here.
const IDR: u8 = 5;
const SPS: u8 = 7;

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn kind(nal: &[u8]) -> Option<u8> {
    nal.first().map(|header| header & 0x1f)
}

/// Rewrites pieces that each have a `length_size`-byte length in front as a
/// byte stream. When one of them is a whole picture (IDR) and the stream
/// doesn't already describe itself, `parameter_sets` go first. Returns the
/// stream and whether it holds a whole picture, or `None` when a length runs
/// past the end.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn from_length_prefixed(
    data: &[u8],
    length_size: usize,
    parameter_sets: &[&[u8]],
) -> Option<(Vec<u8>, bool)> {
    if !(1..=4).contains(&length_size) {
        return None;
    }
    let mut nals = Vec::new();
    let mut rest = data;
    while !rest.is_empty() {
        let (head, tail) = rest.split_at_checked(length_size)?;
        let length = head
            .iter()
            .fold(0usize, |n, byte| (n << 8) | usize::from(*byte));
        let (nal, tail) = tail.split_at_checked(length)?;
        if !nal.is_empty() {
            nals.push(nal);
        }
        rest = tail;
    }
    let keyframe = nals.iter().any(|nal| kind(nal) == Some(IDR));
    let described = nals.iter().any(|nal| kind(nal) == Some(SPS));
    let front: &[&[u8]] = if keyframe && !described {
        parameter_sets
    } else {
        &[]
    };
    let size = front.iter().chain(&nals).map(|n| n.len() + 4).sum();
    let mut out = Vec::with_capacity(size);
    for nal in front.iter().chain(&nals) {
        out.extend_from_slice(&START);
        out.extend_from_slice(nal);
    }
    Some((out, keyframe))
}

/// The kinds of the pieces in a byte stream.
#[cfg_attr(not(windows), allow(dead_code))]
fn kinds(stream: &[u8]) -> impl Iterator<Item = u8> + '_ {
    // A piece starts after 0 0 1, which can't appear inside one: encoders
    // break it up with an extra byte there.
    stream
        .windows(4)
        .filter(|w| w[0] == 0 && w[1] == 0 && w[2] == 1)
        .map(|w| w[3] & 0x1f)
}

/// Whether a byte stream holds a whole picture (an IDR piece).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn has_whole_picture(stream: &[u8]) -> bool {
    kinds(stream).any(|kind| kind == IDR)
}

/// Whether a byte stream carries its own description (a sequence parameter
/// set).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn describes_itself(stream: &[u8]) -> bool {
    kinds(stream).any(|kind| kind == SPS)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPS_NAL: &[u8] = &[0x67, 0x4d, 0x00, 0x28];
    const PPS_NAL: &[u8] = &[0x68, 0xee, 0x3c, 0x80];

    #[test]
    fn a_whole_picture_gets_the_stream_description_in_front() {
        // An SEI piece and an IDR slice, each with a four-byte length.
        let data = [
            0, 0, 0, 3, 0x06, 0x05, 0x01, //
            0, 0, 0, 5, 0x65, 0x88, 0x84, 0x00, 0x10,
        ];
        let (stream, keyframe) = from_length_prefixed(&data, 4, &[SPS_NAL, PPS_NAL]).unwrap();
        assert!(keyframe);
        assert_eq!(
            stream,
            [
                0, 0, 0, 1, 0x67, 0x4d, 0x00, 0x28, //
                0, 0, 0, 1, 0x68, 0xee, 0x3c, 0x80, //
                0, 0, 0, 1, 0x06, 0x05, 0x01, //
                0, 0, 0, 1, 0x65, 0x88, 0x84, 0x00, 0x10,
            ]
        );
        assert!(has_whole_picture(&stream));
    }

    #[test]
    fn a_change_picture_goes_as_it_is() {
        let data = [0, 0, 0, 4, 0x41, 0x9a, 0x02, 0x03];
        let (stream, keyframe) = from_length_prefixed(&data, 4, &[SPS_NAL, PPS_NAL]).unwrap();
        assert!(!keyframe);
        assert_eq!(stream, [0, 0, 0, 1, 0x41, 0x9a, 0x02, 0x03]);
        assert!(!has_whole_picture(&stream));
        assert!(!describes_itself(&stream));
    }

    #[test]
    fn a_stream_that_describes_itself_isnt_described_twice() {
        let data = [
            0, 4, 0x67, 0x4d, 0x00, 0x28, //
            0, 2, 0x65, 0x88,
        ];
        let (stream, keyframe) = from_length_prefixed(&data, 2, &[SPS_NAL, PPS_NAL]).unwrap();
        assert!(keyframe);
        assert_eq!(
            stream,
            [0, 0, 0, 1, 0x67, 0x4d, 0x00, 0x28, 0, 0, 0, 1, 0x65, 0x88]
        );
        assert!(describes_itself(&stream));
    }

    #[test]
    fn a_length_past_the_end_is_refused() {
        assert_eq!(from_length_prefixed(&[0, 0, 0, 9, 0x65, 1], 4, &[]), None);
        assert_eq!(from_length_prefixed(&[0, 0], 4, &[]), None);
        assert_eq!(from_length_prefixed(&[1, 0x65], 5, &[]), None);
    }
}
