//! Platform font discovery: finds the primary monospace face, its bold/italic
//! variants, and fallback faces with their Unicode coverage.

use std::path::PathBuf;

use anyhow::Result;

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
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (wanted, explicit);
        anyhow::bail!("no font discovery backend for this platform yet")
    }
}
