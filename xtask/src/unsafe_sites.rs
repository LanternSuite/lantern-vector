//! `cargo xtask unsafe-sites`: `unsafe` code may be allowed only in the files listed here.
//!
//! The workspace denies `unsafe_code` and most crates forbid it. The few files that talk to the operating system
//! (the host app's windowing, fonts, tablet and color-space code, the thumbnail handler's COM server) and two test
//! programs allow it by name. A new `allow(unsafe_code)` or `expect(unsafe_code)` anywhere else fails this check, so
//! adding one means adding the file to [`ALLOWED`] in a change a reviewer sees.

use std::path::Path;

/// The files that may allow `unsafe_code`.
const ALLOWED: &[&str] = &[
    "apps/lantern-vector/src/clipboard.rs",
    "apps/lantern-vector/src/cursor_theme.rs",
    "apps/lantern-vector/src/display_profile.rs",
    "apps/lantern-vector/src/host_services.rs",
    "apps/lantern-vector/src/mac_color_space.rs",
    "apps/lantern-vector/src/mac_fonts.rs",
    "apps/lantern-vector/src/mac_tablet.rs",
    "apps/lantern-vector/src/mac_window.rs",
    "apps/lantern-vector/src/open_documents.rs",
    "apps/lantern-vector/src/system_fonts.rs",
    "apps/lantern-vector/src/windows_alt_codes.rs",
    "apps/lantern-vector/src/windows_cores.rs",
    "apps/lantern-vector/src/windows_display_size.rs",
    "apps/lantern-vector/src/windows_stylus.rs",
    "apps/lantern-vector/src/windows_wintab.rs",
    "apps/lantern-vector-thumbnail-handler/src/com.rs",
    "crates/pdf/tests/editing_memory.rs",
    "crates/pdf/tests/gradient_forms.rs",
    "crates/trace/tests/quality/main.rs",
    // These two name the attribute in their own text.
    "xtask/src/doc_tests.rs",
    "xtask/src/unsafe_sites.rs",
];

/// A file outside [`ALLOWED`] that allows unsafe code, at a line (1-based).
#[derive(Debug, PartialEq)]
pub struct Site {
    pub path: String,
    pub line: usize,
}

pub fn run(root: &Path) -> Result<(), String> {
    let files = crate::repo_files(root)?;
    let sites = scan(files.iter().filter_map(|p| Some((p.as_str(), std::fs::read_to_string(root.join(p)).ok()?))));
    if sites.is_empty() {
        println!("unsafe-sites: unsafe code is allowed only in the listed files");
        return Ok(());
    }
    let list: Vec<String> = sites.iter().map(|s| format!("{}:{}", s.path, s.line)).collect();
    Err(format!(
        "{} place(s) allow unsafe code outside the list in xtask/src/unsafe_sites.rs (remove the attribute, or add the file there in a reviewed change):\n  {}",
        sites.len(),
        list.join("\n  ")
    ))
}

/// The places in `files` (path, text) that allow unsafe code and are not in [`ALLOWED`].
pub fn scan<'a>(files: impl IntoIterator<Item = (&'a str, String)>) -> Vec<Site> {
    let mut out = vec![];
    for (path, text) in files {
        if !path.ends_with(".rs") || ALLOWED.contains(&path) {
            continue;
        }
        for (i, line) in text.lines().enumerate() {
            if !line.trim_start().starts_with("//") && allows_unsafe(line) {
                out.push(Site { path: path.to_string(), line: i + 1 });
            }
        }
    }
    out
}

/// Whether `line` has `allow(unsafe_code)` or `expect(unsafe_code)`, alone or among other lints.
fn allows_unsafe(line: &str) -> bool {
    ["allow(", "expect("].iter().any(|attr| {
        line.match_indices(attr).any(|(at, _)| {
            let rest = &line[at + attr.len()..];
            let list = rest.split(')').next().unwrap_or_default();
            list.split(',').any(|lint| lint.trim() == "unsafe_code")
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sites(path: &str, text: &str) -> Vec<usize> {
        scan([(path, text.to_string())]).into_iter().map(|s| s.line).collect()
    }

    #[test]
    fn a_new_allow_outside_the_list_is_found() {
        assert_eq!(sites("crates/doc/src/new.rs", "fn a() {}\n#![allow(unsafe_code)]\n"), [2]);
        assert_eq!(sites("crates/doc/src/new.rs", "#[expect(dead_code, unsafe_code)]\nfn f() {}\n"), [1]);
        assert_eq!(sites("crates/doc/src/new.rs", "#![cfg_attr(test, allow(unsafe_code))]\n"), [1]);
    }

    #[test]
    fn listed_files_comments_and_other_lints_pass() {
        assert!(sites("apps/lantern-vector/src/mac_window.rs", "#![allow(unsafe_code)]\n").is_empty());
        assert!(sites("crates/doc/src/new.rs", "// allow(unsafe_code) is not used here\n#![deny(unsafe_code)]\n#![allow(dead_code)]\n").is_empty());
        assert!(sites("crates/doc/src/data.txt", "allow(unsafe_code)").is_empty());
    }

    #[test]
    fn every_listed_file_exists() {
        let root = crate::root();
        for path in ALLOWED {
            assert!(root.join(path).exists(), "{path} is listed but missing: remove it from ALLOWED");
        }
    }
}
