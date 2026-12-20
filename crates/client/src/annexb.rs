//! Splitting an Annex B byte stream into access units, for decoding a recorded stream the way a
//! session delivers it: one picture at a time, and into NAL units for decoders that take them
//! length-prefixed, as in MP4.

use std::ops::Range;

use deskstream_proto::control::Codec;

/// One picture's NAL units, start codes included.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccessUnit<'a> {
    pub data: &'a [u8],
    pub keyframe: bool,
}

fn start_code_at(data: &[u8], start: usize, one: usize) -> Option<(usize, usize)> {
    if data[one] == 1 && data[one - 1] == 0 && data[one - 2] == 0 {
        let begin = if one > start && data[one - 3] == 0 {
            one - 3
        } else {
            one - 2
        };
        Some((begin, one + 1))
    } else {
        None
    }
}

/// Returns `(start_code_begin, body_start)` for the first Annex B start code (`00 00 01` or
/// `00 00 00 01`) whose `00 00 01` sequence begins at or after `from`. Scans 8 bytes at a time
/// for `0x01` bytes so multi-megabyte compressed payloads skip scalar per-byte checks.
fn find_start_code(data: &[u8], from: usize) -> Option<(usize, usize)> {
    let start = from.checked_add(2)?;
    if start >= data.len() {
        return None;
    }
    const ONES: u64 = 0x0101_0101_0101_0101;
    const HIGHS: u64 = 0x8080_8080_8080_8080;
    let mut pos = start;
    let (chunks, remainder) = data[start..].as_chunks::<8>();
    for chunk in chunks {
        let word = u64::from_le_bytes(*chunk);
        let diff = word ^ ONES;
        let mut mask = diff.wrapping_sub(ONES) & !diff & HIGHS;
        while mask != 0 {
            let one = pos + (mask.trailing_zeros() / 8) as usize;
            // SWAR subtraction can propagate a borrow into an adjacent `0x00` byte, so
            // `start_code_at` confirms `data[one] == 1`.
            if let Some(found) = start_code_at(data, start, one) {
                return Some(found);
            }
            mask &= mask - 1;
        }
        pos += 8;
    }
    for (offset, &byte) in remainder.iter().enumerate() {
        if byte == 1
            && let Some(found) = start_code_at(data, start, pos + offset)
        {
            return Some(found);
        }
    }
    None
}

struct StartCodes<'a> {
    data: &'a [u8],
    cursor: usize,
}

impl<'a> StartCodes<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, cursor: 0 }
    }
}

impl Iterator for StartCodes<'_> {
    type Item = (usize, usize);

    fn next(&mut self) -> Option<Self::Item> {
        let found = find_start_code(self.data, self.cursor)?;
        self.cursor = found.1;
        Some(found)
    }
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

/// Whether `nal` is a parameter set: H.264's SPS and PPS, or HEVC's VPS, SPS and PPS.
pub fn is_parameter_set(codec: Codec, nal: &[u8]) -> bool {
    let Some(&header) = nal.first() else {
        return false;
    };
    match codec {
        Codec::H264 => matches!(header & 0x1f, 7 | 8),
        Codec::Hevc => matches!((header >> 1) & 0x3f, 32..=34),
    }
}

/// Splits an Annex B access unit into parameter-set ranges and non-parameter-set NAL ranges
/// (without start codes or trailing zero bytes), reusing the caller's scratch buffers.
/// Returns the total byte length of the length-prefixed payload (4 bytes plus each slice length).
pub fn split_nal_ranges(
    unit: &[u8],
    codec: Codec,
    parameter_sets: &mut Vec<Range<usize>>,
    nals: &mut Vec<Range<usize>>,
) -> usize {
    parameter_sets.clear();
    nals.clear();
    let mut total = 0usize;
    let mut codes = StartCodes::new(unit).peekable();
    while let Some((_, body)) = codes.next() {
        let end = codes
            .peek()
            .map_or(unit.len(), |&(next_begin, _)| next_begin);
        let nal = &unit[body..end];
        let kept = nal
            .iter()
            .rposition(|&byte| byte != 0)
            .map_or(0, |last| last + 1);
        if kept == 0 {
            continue;
        }
        let range = body..body + kept;
        if is_parameter_set(codec, &unit[range.clone()]) {
            parameter_sets.push(range);
        } else {
            total += 4 + kept;
            nals.push(range);
        }
    }
    total
}

pub fn access_units(data: &[u8], codec: Codec) -> Vec<AccessUnit<'_>> {
    let mut units = Vec::new();
    let mut unit_start = None::<usize>;
    let mut has_picture = false;
    let mut keyframe = false;
    let mut codes = StartCodes::new(data).peekable();
    while let Some((begin, body)) = codes.next() {
        let end = codes
            .peek()
            .map_or(data.len(), |&(next_begin, _)| next_begin);
        let nal_kind = kind(codec, &data[body..end]);
        let opens = match nal_kind {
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
        if let Kind::Picture { keyframe: key, .. } = nal_kind {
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
    fn split_nal_ranges_sets_parameter_sets_apart() {
        let sps = [0x67, 0x42, 0x1e];
        let pps = [0x68, 0xce];
        let idr = [0x65, 0x88, 0x84];
        // A four-byte start code, a three-byte one, and trailing zeros after the slice.
        let unit = [
            &[0, 0, 0, 1][..],
            &sps,
            &[0, 0, 1],
            &pps,
            &[0, 0, 0, 1],
            &idr,
            &[0, 0],
        ]
        .concat();
        let mut params = Vec::new();
        let mut nals = Vec::new();
        let total = split_nal_ranges(&unit, Codec::H264, &mut params, &mut nals);
        let param_slices: Vec<&[u8]> = params.iter().map(|r| &unit[r.clone()]).collect();
        let nal_slices: Vec<&[u8]> = nals.iter().map(|r| &unit[r.clone()]).collect();
        assert_eq!(param_slices, vec![&sps[..], &pps[..]]);
        assert_eq!(nal_slices, vec![&idr[..]]);
        assert_eq!(total, 4 + idr.len());

        let hevc_vps = nal(&[32 << 1, 1]);
        let hevc_slice = nal(&[19 << 1, 1, 0x80]);
        let stream = [hevc_vps, hevc_slice].concat();
        let total = split_nal_ranges(&stream, Codec::Hevc, &mut params, &mut nals);
        assert_eq!(params.len(), 1);
        assert_eq!(nals.len(), 1);
        assert_eq!(total, 4 + 5);
    }

    #[test]
    fn swar_start_code_scan_handles_every_alignment_and_false_ones() {
        // Test start codes crossing every byte lane of an 8-byte SWAR chunk, with false 0x01
        // bytes, 00 01 pairs, back-to-back start codes, and trailing zero padding.
        for pad in 0..16 {
            let mut buf = vec![0x01; pad];
            buf.extend_from_slice(&[0x00, 0x01, 0x02, 0x00, 0x01]);
            buf.extend_from_slice(&[0, 0, 1, 0x67, 0x42, 0x01, 0x00, 0x01]);
            buf.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88, 0x00, 0x01, 0x00, 0x00]);
            buf.extend_from_slice(&[0, 0, 1, 0, 0, 1, 0x41, 0x9a, 0, 0, 0]);
            let mut params = Vec::new();
            let mut nals = Vec::new();
            let total = split_nal_ranges(&buf, Codec::H264, &mut params, &mut nals);
            let param_slices: Vec<&[u8]> = params.iter().map(|r| &buf[r.clone()]).collect();
            let nal_slices: Vec<&[u8]> = nals.iter().map(|r| &buf[r.clone()]).collect();
            assert_eq!(
                param_slices,
                vec![&[0x67, 0x42, 0x01, 0x00, 0x01][..]],
                "pad={pad}"
            );
            assert_eq!(
                nal_slices,
                vec![&[0x65, 0x88, 0x00, 0x01][..], &[0x41, 0x9a][..]],
                "pad={pad}"
            );
            assert_eq!(total, (4 + 4) + (4 + 2), "pad={pad}");
        }
    }

    #[test]
    fn three_byte_start_codes_and_garbage() {
        assert!(access_units(&[1, 2, 3], Codec::H264).is_empty());
        let stream = [&[0, 0, 1, 0x65, 0x88][..], &[0, 0, 1, 0x41, 0x9a]].concat();
        assert_eq!(access_units(&stream, Codec::H264).len(), 2);
    }
}
