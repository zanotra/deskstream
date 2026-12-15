//! VideoToolbox emits length-prefixed NAL units (AVCC / HVCC) and keeps the parameter sets in the
//! format description. The wire carries Annex B: start codes, with the parameter sets in band
//! ahead of every keyframe so a decoder can start at any keyframe.

const START_CODE: [u8; 4] = [0, 0, 0, 1];

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum BitstreamError {
    #[error("NAL length prefix of {0} bytes is not 1, 2 or 4")]
    LengthSize(usize),
    #[error("NAL unit at byte {at} claims {claimed} bytes but only {left} remain")]
    Truncated {
        at: usize,
        claimed: usize,
        left: usize,
    },
}

/// Appends `parameter_sets` and then every NAL unit of `data` to `out`, each behind a start code.
pub fn to_annex_b(
    data: &[u8],
    length_size: usize,
    parameter_sets: &[&[u8]],
    out: &mut Vec<u8>,
) -> Result<(), BitstreamError> {
    if !matches!(length_size, 1 | 2 | 4) {
        return Err(BitstreamError::LengthSize(length_size));
    }
    out.reserve(
        data.len()
            + parameter_sets
                .iter()
                .map(|set| set.len() + 4)
                .sum::<usize>(),
    );
    for set in parameter_sets {
        out.extend_from_slice(&START_CODE);
        out.extend_from_slice(set);
    }
    let mut at = 0;
    while at < data.len() {
        let left = data.len() - at;
        if left < length_size {
            return Err(BitstreamError::Truncated {
                at,
                claimed: length_size,
                left,
            });
        }
        let len = data[at..at + length_size]
            .iter()
            .fold(0usize, |len, byte| (len << 8) | usize::from(*byte));
        at += length_size;
        let left = data.len() - at;
        if len > left {
            return Err(BitstreamError::Truncated {
                at,
                claimed: len,
                left,
            });
        }
        out.extend_from_slice(&START_CODE);
        out.extend_from_slice(&data[at..at + len]);
        at += len;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_length_prefixes_and_prepends_parameter_sets() {
        let data = [0, 0, 0, 2, 0x26, 0x01, 0, 0, 0, 1, 0x02];
        let vps: &[u8] = &[0x40, 0x01];
        let sps: &[u8] = &[0x42, 0x01];
        let mut out = Vec::new();
        to_annex_b(&data, 4, &[vps, sps], &mut out).unwrap();
        assert_eq!(
            out,
            [
                0, 0, 0, 1, 0x40, 0x01, 0, 0, 0, 1, 0x42, 0x01, 0, 0, 0, 1, 0x26, 0x01, 0, 0, 0, 1,
                0x02
            ]
        );
    }

    #[test]
    fn short_prefixes_work() {
        let mut out = Vec::new();
        to_annex_b(&[0, 1, 0xaa, 0, 2, 0xbb, 0xcc], 2, &[], &mut out).unwrap();
        assert_eq!(out, [0, 0, 0, 1, 0xaa, 0, 0, 0, 1, 0xbb, 0xcc]);
    }

    #[test]
    fn truncated_units_are_errors() {
        let mut out = Vec::new();
        assert_eq!(
            to_annex_b(&[0, 0, 0, 9, 1, 2], 4, &[], &mut out),
            Err(BitstreamError::Truncated {
                at: 4,
                claimed: 9,
                left: 2
            })
        );
        assert_eq!(
            to_annex_b(&[0, 0], 4, &[], &mut out),
            Err(BitstreamError::Truncated {
                at: 0,
                claimed: 4,
                left: 2
            })
        );
        assert_eq!(
            to_annex_b(&[], 3, &[], &mut out),
            Err(BitstreamError::LengthSize(3))
        );
    }
}
