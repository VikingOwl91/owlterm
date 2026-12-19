//! Font discovery via fontconfig (`fc-match`).

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};

use anyhow::{Result, bail};

use super::{Discovered, FallbackInfo, FontFile};

pub fn discover(wanted: Option<&str>, explicit: Option<PathBuf>) -> Result<Discovered> {
    // A name, never a pattern; monospace if fontconfig has no such family.
    let family = match wanted {
        Some(name) => format!("{},monospace", fc_escape(name)),
        None => "monospace".to_owned(),
    };
    let family = family.as_str();
    // Ask fontconfig everything at once; each call takes ~20 ms.
    let sorted = fc_match(
        &["-s", "-f", "%{file}\t%{index}\t%{family[0]}\t%{charset}\n"],
        family,
    );
    let styled = if explicit.is_none() {
        ["weight=bold", "slant=italic", "weight=bold:slant=italic"].map(|style| {
            fc_match(
                &["-f", "%{file}\t%{index}\t%{family[0]}"],
                &format!("{family}:{style}"),
            )
        })
    } else {
        [None, None, None]
    };

    let mut fallbacks: Vec<FallbackInfo> = wait(sorted)
        .lines()
        .filter_map(|line| {
            let (file, charset) = line.rsplit_once('\t')?;
            Some(FallbackInfo {
                file: parse_font_file(file)?,
                coverage: parse_charset(charset),
            })
        })
        .collect();
    let regular = match explicit {
        Some(path) => FontFile {
            path,
            index: 0,
            family: String::new(),
        },
        None => primary_font(&fallbacks)?,
    };
    fallbacks.retain(|f| f.file != regular);
    let styled = styled.map(|child| parse_font_file(wait(child).trim_end()));
    Ok(Discovered {
        regular,
        styled,
        fallbacks,
    })
}

/// fontconfig's monospace font, else a couple of well-known paths.
fn primary_font(fontconfig: &[FallbackInfo]) -> Result<FontFile> {
    if let Some(best) = fontconfig.first() {
        return Ok(best.file.clone());
    }
    for p in [
        "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
        "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
    ] {
        if std::path::Path::new(p).is_file() {
            return Ok(FontFile {
                path: p.into(),
                index: 0,
                family: String::new(),
            });
        }
    }
    bail!("no monospace font found; set OWLTERM_FONT to a .ttf/.otf file")
}

/// A family name for a fontconfig pattern, its delimiters escaped.
fn fc_escape(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if matches!(c, '\\' | '-' | ':' | ',') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Starts `fc-match ARGS PATTERN`; None if fontconfig is not installed.
fn fc_match(args: &[&str], pattern: &str) -> Option<Child> {
    Command::new("fc-match")
        .args(args)
        .arg(pattern)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()
}

/// What a started fc-match printed, empty if it failed.
fn wait(child: Option<Child>) -> String {
    child
        .and_then(|c| c.wait_with_output().ok())
        .filter(|out| out.status.success())
        .map(|out| String::from_utf8_lossy(&out.stdout).into_owned())
        .unwrap_or_default()
}

/// Parses `file<TAB>index<TAB>family`.
fn parse_font_file(fields: &str) -> Option<FontFile> {
    let mut fields = fields.split('\t');
    let path = PathBuf::from(fields.next().filter(|p| !p.is_empty())?);
    let index = fields.next()?.parse().ok()?;
    let family = fields.next()?.to_owned();
    Some(FontFile {
        path,
        index,
        family,
    })
}

/// Parses fontconfig's charset format: hex code points and ranges, like
/// `20-7e a0 a2-ac`.
fn parse_charset(charset: &str) -> Vec<(u32, u32)> {
    let hex = |s: &str| u32::from_str_radix(s, 16).ok();
    let mut ranges: Vec<(u32, u32)> = charset
        .split_whitespace()
        .filter_map(|r| match r.split_once('-') {
            Some((lo, hi)) => Some((hex(lo)?, hex(hi)?)),
            None => hex(r).map(|c| (c, c)),
        })
        .collect();
    ranges.sort_unstable();
    ranges
}
