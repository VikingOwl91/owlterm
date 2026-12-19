//! Font discovery on macOS via CoreText.

use std::path::PathBuf;

use anyhow::{Context, Result};
use objc2_core_foundation::{CFArray, CFCharacterSet, CFRetained, CFString, CFURL, CFURLPathStyle};
use objc2_core_text::{
    CTFont, CTFontDescriptor, CTFontSymbolicTraits, CTFontUIFontType, kCTFontURLAttribute,
};
use swash::{FontRef, StringId};

use super::{Discovered, FallbackInfo, FontFile, parse_cf_charset_bitmap};

const DEFAULT_QUERY_SIZE: f64 = 16.0;

pub fn discover(wanted: Option<&str>, explicit: Option<PathBuf>) -> Result<Discovered> {
    let base = match wanted.filter(|n| !n.is_empty() && *n != "monospace") {
        Some(name) => {
            let cf_name = CFString::from_str(name);
            let candidate =
                unsafe { CTFont::with_name(&cf_name, DEFAULT_QUERY_SIZE, std::ptr::null()) };
            let family = unsafe { candidate.family_name() }.to_string();
            if family.eq_ignore_ascii_case(name) {
                candidate
            } else {
                system_monospace()?
            }
        }
        None => system_monospace()?,
    };

    let regular = match explicit {
        Some(path) => FontFile {
            path,
            index: 0,
            family: String::new(),
        },
        None => font_file(&base).context("resolving primary CoreText font file")?,
    };

    let styled = if regular.family.is_empty() {
        [None, None, None]
    } else {
        [
            CTFontSymbolicTraits::TraitBold,
            CTFontSymbolicTraits::TraitItalic,
            CTFontSymbolicTraits::TraitBold | CTFontSymbolicTraits::TraitItalic,
        ]
        .map(|traits| {
            let variant = unsafe {
                base.copy_with_symbolic_traits(DEFAULT_QUERY_SIZE, std::ptr::null(), traits, traits)
            }?;
            font_file(&variant)
        })
    };

    let mut fallbacks = Vec::new();
    let cascade: Option<CFRetained<CFArray<CTFontDescriptor>>> =
        unsafe { base.default_cascade_list_for_languages(None) }
            .map(|arr| unsafe { CFRetained::cast_unchecked(arr) });
    if let Some(list) = cascade {
        for i in 0..list.len() {
            let Some(desc) = list.get(i) else { continue };
            let fb_font = unsafe {
                CTFont::with_font_descriptor(&desc, DEFAULT_QUERY_SIZE, std::ptr::null())
            };
            let Some(file) = font_file(&fb_font) else {
                continue;
            };
            if file == regular {
                continue;
            }
            let charset = unsafe { fb_font.character_set() };
            let coverage =
                unsafe { CFCharacterSet::new_bitmap_representation(None, Some(&charset)) }
                    .map(|data| parse_cf_charset_bitmap(unsafe { data.as_bytes_unchecked() }))
                    .unwrap_or_default();
            if !coverage.is_empty() {
                fallbacks.push(FallbackInfo { file, coverage });
            }
        }
    }

    Ok(Discovered {
        regular,
        styled,
        fallbacks,
    })
}

fn system_monospace() -> Result<CFRetained<CTFont>> {
    unsafe {
        CTFont::new_ui_font_for_language(CTFontUIFontType::UserFixedPitch, DEFAULT_QUERY_SIZE, None)
    }
    .context("CoreText returned no system monospace font")
}

fn font_file(font: &CTFont) -> Option<FontFile> {
    let url_attr = unsafe { font.attribute(kCTFontURLAttribute) }?;
    let url: CFRetained<CFURL> = unsafe { CFRetained::cast_unchecked(url_attr) };
    let path_cf = url.file_system_path(CFURLPathStyle::CFURLPOSIXPathStyle)?;
    let path = PathBuf::from(path_cf.to_string());
    if !path.is_file() {
        return None;
    }
    let family = unsafe { font.family_name() }.to_string();
    let postscript = unsafe { font.post_script_name() }.to_string();
    let index = find_face_index(&path, &postscript);
    Some(FontFile {
        path,
        index,
        family,
    })
}

fn find_face_index(path: &std::path::Path, postscript: &str) -> usize {
    let Ok(bytes) = std::fs::read(path) else {
        return 0;
    };
    let mut index = 0usize;
    while let Some(font) = FontRef::from_index(&bytes, index) {
        if font
            .localized_strings()
            .find_by_id(StringId::PostScript, None)
            .is_some_and(|s| s.to_string() == postscript)
        {
            return index;
        }
        index += 1;
    }
    0
}
