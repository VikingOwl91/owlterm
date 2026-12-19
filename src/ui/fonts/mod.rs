//! Platform font discovery: finds the primary monospace face, its bold/italic
//! variants, and fallback faces with their Unicode coverage.

use std::path::PathBuf;

use anyhow::Result;

#[cfg(target_os = "macos")]
mod coretext;
#[cfg(target_os = "linux")]
mod fontconfig;

/// Where a face lives on disk: file and face index within a collection.
#[derive(Clone, PartialEq, Eq)]
pub struct FontFile {
    pub path: PathBuf,
    pub index: usize,
    pub family: String,
}

/// A fallback font candidate and its sorted, inclusive code point ranges.
pub struct FallbackInfo {
    pub file: FontFile,
    pub coverage: Vec<(u32, u32)>,
}

/// What font discovery found for a requested family (or explicit font file).
pub struct Discovered {
    pub regular: FontFile,
    /// `[bold, italic, bold_italic]`.
    pub styled: [Option<FontFile>; 3],
    pub fallbacks: Vec<FallbackInfo>,
}

pub fn discover(wanted: Option<&str>, explicit: Option<PathBuf>) -> Result<Discovered> {
    #[cfg(target_os = "linux")]
    {
        fontconfig::discover(wanted, explicit)
    }
    #[cfg(target_os = "macos")]
    {
        coretext::discover(wanted, explicit)
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        let _ = (wanted, explicit);
        anyhow::bail!("no font discovery backend for this platform yet")
    }
}

/// Converts a CoreFoundation `CFCharacterSetCreateBitmapRepresentation` byte
/// slice into sorted, inclusive Unicode code point ranges.
///
/// Format: each plane is 8192 bytes (65536 bits, little-endian bit order within
/// each byte). Plane 0 is always present; additional planes follow when
/// `bytes.len() > 8192` with an optional plane index byte preceding each 8192
/// byte block (`1 + 8192 = 8193` bytes per supplementary plane).
#[cfg(any(target_os = "macos", test))]
pub fn parse_cf_charset_bitmap(bytes: &[u8]) -> Vec<(u32, u32)> {
    const PLANE_BYTES: usize = 8192;
    let mut ranges = Vec::new();
    let mut push_plane = |plane: u32, data: &[u8]| {
        let base = plane * 0x10000;
        let mut run: Option<(u32, u32)> = None;
        for (i, &byte) in data.iter().enumerate() {
            if byte == 0 {
                if let Some(r) = run.take() {
                    ranges.push(r);
                }
                continue;
            }
            if byte == 0xff {
                let lo = base + (i as u32) * 8;
                let hi = lo + 7;
                match &mut run {
                    Some((_, end)) if *end + 1 == lo => *end = hi,
                    _ => {
                        if let Some(r) = run.replace((lo, hi)) {
                            ranges.push(r);
                        }
                    }
                }
                continue;
            }
            for bit in 0..8u32 {
                let cp = base + (i as u32) * 8 + bit;
                if (byte >> bit) & 1 != 0 {
                    match &mut run {
                        Some((_, end)) if *end + 1 == cp => *end = cp,
                        _ => {
                            if let Some(r) = run.replace((cp, cp)) {
                                ranges.push(r);
                            }
                        }
                    }
                } else if let Some(r) = run.take() {
                    ranges.push(r);
                }
            }
        }
        if let Some(r) = run {
            ranges.push(r);
        }
    };

    if bytes.len() < PLANE_BYTES {
        return ranges;
    }
    push_plane(0, &bytes[..PLANE_BYTES]);
    let mut rest = &bytes[PLANE_BYTES..];
    while rest.len() > PLANE_BYTES {
        let plane = u32::from(rest[0]);
        push_plane(plane, &rest[1..1 + PLANE_BYTES]);
        rest = &rest[1 + PLANE_BYTES..];
    }
    ranges.sort_unstable();
    ranges
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cf_charset_bmp_and_supplementary_planes() {
        let mut bitmap = vec![0u8; 8192];
        // Set 'A' (0x41) through 'Z' (0x5a) in plane 0.
        for cp in 0x41u32..=0x5a {
            bitmap[(cp / 8) as usize] |= 1 << (cp % 8);
        }
        // Add plane 1 with code point 0x1F600 (grinning face).
        bitmap.push(1);
        let mut plane1 = vec![0u8; 8192];
        let offset = 0xF600u32;
        plane1[(offset / 8) as usize] |= 1 << (offset % 8);
        bitmap.extend_from_slice(&plane1);

        let ranges = parse_cf_charset_bitmap(&bitmap);
        assert_eq!(ranges, vec![(0x41, 0x5a), (0x1f600, 0x1f600)]);
    }
}
