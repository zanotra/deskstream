//! Small Core Foundation helpers shared by capture and encoding.

use objc2_core_foundation::{CFArray, CFDictionary, CFRetained, CFString, CFType};
use objc2_core_media::CMSampleBuffer;

/// A value that crosses to a framework callback thread. Only used for objects the frameworks
/// document as safe to hand between threads (completed capture content, NSError results, captured
/// pictures).
pub struct SendBox<T>(pub T);

// SAFETY: see the type's documentation; each use hands the value over once and never shares it.
unsafe impl<T> Send for SendBox<T> {}

pub fn dictionary(pairs: &[(&CFString, &CFType)]) -> CFRetained<CFDictionary<CFString, CFType>> {
    let keys: Vec<&CFString> = pairs.iter().map(|(key, _)| *key).collect();
    let values: Vec<&CFType> = pairs.iter().map(|(_, value)| *value).collect();
    CFDictionary::from_slices(&keys, &values)
}

/// The value for `key` in the first sample attachment dictionary of `sample`.
pub fn sample_attachment(sample: &CMSampleBuffer, key: &CFString) -> Option<CFRetained<CFType>> {
    // SAFETY: the attachments array holds one CFDictionary per sample.
    unsafe {
        let attachments: CFRetained<CFArray> = sample.sample_attachments_array(false)?;
        let attachments = attachments.cast_unchecked::<CFDictionary<CFString, CFType>>();
        let first = attachments.get(0)?;
        first.get(key)
    }
}
