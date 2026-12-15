//! Splitting an Annex B byte stream into access units, for decoding a recorded stream the way a
//! session delivers it: one picture at a time.

use macstream_proto::control::Codec;

/// One picture's NAL units, start codes included.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccessUnit<'a> {
    pub data: &'a [u8],
    pub keyframe: bool,
}

/// Each NAL unit as (offset of its start code, offset of its first byte).
fn nal_starts(data: &[u8]) -> Vec<(usize, usize)> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 3 <= data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            let begin = if i > 0 && data[i - 1] == 0 { i - 1 } else { i };
            starts.push((begin, i + 3));
            i += 3;
        } else {
            i += 1;
        }
    }
    starts
}

enum Kind {
    /// A slice of a picture; `first` when it starts the picture.
    Picture {
        first: bool,
        keyframe: bool,
    },
    /// Parameter sets, delimiters and prefix SEI, which open a new access unit.
    Opener,
    Other,
}

fn kind(codec: Codec, nal: &[u8]) -> Kind {
    match codec {
        Codec::Hevc => {
            let Some(&header) = nal.first() else {
                return Kind::Other;
            };
            let kind = (header >> 1) & 0x3f;
            match kind {
                // first_slice_segment_in_pic_flag is the first bit after the two-byte header.
                0..=31 => Kind::Picture {
                    first: nal.get(2).is_some_and(|byte| byte & 0x80 != 0),
                    keyframe: (16..=21).contains(&kind),
                },
                32..=35 | 39 | 41..=44 | 48..=55 => Kind::Opener,
                _ => Kind::Other,
            }
        }
        Codec::H264 => {
            let Some(&header) = nal.first() else {
                return Kind::Other;
            };
            let kind = header & 0x1f;
            match kind {
                // first_mb_in_slice is ue(v); zero is encoded as a single 1 bit.
                1..=5 => Kind::Picture {
                    first: nal.get(1).is_some_and(|byte| byte & 0x80 != 0),
                    keyframe: kind == 5,
                },
                6..=9 | 14..=18 => Kind::Opener,
                _ => Kind::Other,
            }
        }
    }
}

pub fn access_units(data: &[u8], codec: Codec) -> Vec<AccessUnit<'_>> {
    let starts = nal_starts(data);
    let mut units = Vec::new();
    let mut unit_start = None::<usize>;
    let mut has_picture = false;
    let mut keyframe = false;
    for (index, &(begin, body)) in starts.iter().enumerate() {
        let end = starts.get(index + 1).map_or(data.len(), |next| next.0);
        let opens = match kind(codec, &data[body..end]) {
            Kind::Picture { first, .. } => first && has_picture,
            Kind::Opener => has_picture,
            Kind::Other => false,
        };
        if opens && let Some(start) = unit_start {
            units.push(AccessUnit {
                data: &data[start..begin],
                keyframe,
            });
            unit_start = None;
            has_picture = false;
            keyframe = false;
        }
        unit_start.get_or_insert(begin);
        if let Kind::Picture { keyframe: key, .. } = kind(codec, &data[body..end]) {
            has_picture = true;
            keyframe |= key;
        }
    }
    if let Some(start) = unit_start
        && has_picture
    {
        units.push(AccessUnit {
            data: &data[start..],
            keyframe,
        });
    }
    units
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nal(header: &[u8]) -> Vec<u8> {
        let mut out = vec![0, 0, 0, 1];
        out.extend_from_slice(header);
        out.extend_from_slice(&[0xaa, 0xbb]);
        out
    }

    #[test]
    fn hevc_splits_at_parameter_sets_and_first_slices() {
        let vps = nal(&[32 << 1, 1]);
        let sps = nal(&[33 << 1, 1]);
        let pps = nal(&[34 << 1, 1]);
        let idr_first = nal(&[19 << 1, 1, 0x80]);
        let idr_second = nal(&[19 << 1, 1, 0x00]);
        let trail = nal(&[1 << 1, 1, 0x80]);
        let stream = [vps, sps, pps, idr_first, idr_second, trail.clone(), trail].concat();
        let units = access_units(&stream, Codec::Hevc);
        assert_eq!(units.len(), 3);
        assert!(units[0].keyframe);
        assert!(!units[1].keyframe && !units[2].keyframe);
        assert_eq!(
            units.iter().map(|unit| unit.data.len()).sum::<usize>(),
            stream.len()
        );
    }

    #[test]
    fn h264_splits_at_first_slices() {
        let sps = nal(&[0x67, 0x42]);
        let pps = nal(&[0x68, 0xce]);
        let idr = nal(&[0x65, 0x88]);
        let p = nal(&[0x41, 0x9a]);
        let stream = [sps, pps, idr, p.clone(), p].concat();
        let units = access_units(&stream, Codec::H264);
        assert_eq!(units.len(), 3);
        assert!(units[0].keyframe);
        assert!(units[0].data.starts_with(&[0, 0, 0, 1, 0x67]));
        assert!(!units[2].keyframe);
    }

    #[test]
    fn three_byte_start_codes_and_garbage() {
        assert!(access_units(&[1, 2, 3], Codec::H264).is_empty());
        let stream = [&[0, 0, 1, 0x65, 0x88][..], &[0, 0, 1, 0x41, 0x9a]].concat();
        assert_eq!(access_units(&stream, Codec::H264).len(), 2);
    }
}
