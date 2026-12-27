//! CBZ (comic book zip) parsing: page list with natural filename ordering.

use std::io::Read;
use std::path::Path;

use zip::ZipArchive;

use crate::{ComicIndex, Cover, Page, ParseError};

const COVER_MAX_BYTES: u64 = 16 * 1024 * 1024;

/// Image extensions accepted as comic pages.
const IMAGE_EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "gif", "webp", "bmp"];

/// Skip macOS junk: `__MACOSX/` resource-fork directories and AppleDouble
/// `._name` files carry metadata, not pages, and would otherwise sort first
/// and become both page 0 and the cover.
fn is_junk_entry(name: &str) -> bool {
    let name = name.replace('\\', "/");
    if name.starts_with("__MACOSX/") {
        return true;
    }
    name.rsplit('/')
        .next()
        .is_some_and(|base| base.starts_with("._"))
}

fn mime_for(extension: &str) -> &'static str {
    match extension {
        "png" => "image/png",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        _ => "image/jpeg",
    }
}

/// Compare entry names naturally: `page_2` sorts before `page_10`.
fn natural_compare(a: &str, b: &str) -> std::cmp::Ordering {
    let a_chars: Vec<char> = a
        .chars()
        .map(|ch| if ch == '\\' { '/' } else { ch })
        .collect();
    let b_chars: Vec<char> = b
        .chars()
        .map(|ch| if ch == '\\' { '/' } else { ch })
        .collect();
    let (mut i, mut j) = (0, 0);
    while i < a_chars.len() && j < b_chars.len() {
        let ca = a_chars[i];
        let cb = b_chars[j];
        if ca.is_ascii_digit() && cb.is_ascii_digit() {
            let (mut end_a, mut end_b) = (i, j);
            while end_a < a_chars.len() && a_chars[end_a].is_ascii_digit() {
                end_a += 1;
            }
            while end_b < b_chars.len() && b_chars[end_b].is_ascii_digit() {
                end_b += 1;
            }
            let num_a: u64 = a_chars[i..end_a]
                .iter()
                .collect::<String>()
                .parse()
                .unwrap_or(0);
            let num_b: u64 = b_chars[j..end_b]
                .iter()
                .collect::<String>()
                .parse()
                .unwrap_or(0);
            match num_a.cmp(&num_b) {
                std::cmp::Ordering::Equal => {
                    i = end_a;
                    j = end_b;
                }
                other => return other,
            }
        } else {
            match ca.to_ascii_lowercase().cmp(&cb.to_ascii_lowercase()) {
                std::cmp::Ordering::Equal => {
                    i += 1;
                    j += 1;
                }
                other => return other,
            }
        }
    }
    (a_chars.len() - i).cmp(&(b_chars.len() - j))
}

/// Parse a CBZ archive into its ordered page list. Page bytes are served
/// lazily from the original (read-only) archive by the library layer.
pub fn parse(path: &Path) -> Result<ComicIndex, ParseError> {
    let file = std::fs::File::open(path)?;
    let mut archive =
        ZipArchive::new(file).map_err(|error| ParseError::Archive(error.to_string()))?;

    let mut pages: Vec<Page> = Vec::new();
    for index in 0..archive.len() {
        let entry = archive
            .by_index(index)
            .map_err(|error| ParseError::Archive(error.to_string()))?;
        if entry.is_dir() {
            continue;
        }
        let raw_name = entry.name().to_owned();
        if is_junk_entry(&raw_name) {
            continue;
        }
        let normalized = raw_name.replace('\\', "/");
        let filename = normalized.rsplit('/').next().unwrap_or(&normalized);
        let Some((_, extension)) = filename.rsplit_once('.') else {
            continue;
        };
        let extension = extension.to_ascii_lowercase();
        if IMAGE_EXTENSIONS.contains(&extension.as_str()) {
            pages.push(Page {
                path: raw_name,
                mime: mime_for(&extension).to_owned(),
            });
        }
    }

    if pages.is_empty() {
        return Err(ParseError::NoContent);
    }
    pages.sort_by(|a, b| natural_compare(&a.path, &b.path).then_with(|| a.path.cmp(&b.path)));

    // The first page doubles as the cover.
    let mut cover_error = None;
    let cover = {
        let first = &pages[0];
        match archive.by_name(&first.path) {
            Err(error) => {
                cover_error = Some(format!("could not read CBZ cover: {error}"));
                None
            }
            Ok(entry) if entry.size() > COVER_MAX_BYTES => {
                cover_error = Some("CBZ cover exceeds the 16 MiB scan limit".to_owned());
                None
            }
            Ok(entry) => {
                let mut buffer = Vec::with_capacity(entry.size() as usize);
                match entry.take(COVER_MAX_BYTES + 1).read_to_end(&mut buffer) {
                    Err(error) => {
                        cover_error = Some(format!("could not read CBZ cover: {error}"));
                        None
                    }
                    Ok(_) if buffer.len() as u64 > COVER_MAX_BYTES => {
                        cover_error = Some("CBZ cover exceeds the 16 MiB scan limit".to_owned());
                        None
                    }
                    Ok(_) => Some(Cover {
                        data: buffer,
                        mime: first.mime.clone(),
                    }),
                }
            }
        }
    };

    Ok(ComicIndex {
        pages,
        cover,
        cover_error,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn natural_ordering_sorts_page_numbers() {
        let mut names = vec!["page_10.jpg", "page_2.jpg", "page_1.jpg"];
        names.sort_by(|a, b| natural_compare(a, b));
        assert_eq!(names, vec!["page_1.jpg", "page_2.jpg", "page_10.jpg"]);
    }

    #[test]
    fn natural_ordering_handles_unicode_prefixes() {
        let mut names = vec!["卷10/页2.jpg", "卷2/页10.jpg", "卷2/页1.jpg"];
        names.sort_by(|a, b| natural_compare(a, b));
        assert_eq!(names, vec!["卷2/页1.jpg", "卷2/页10.jpg", "卷10/页2.jpg"]);
    }

    #[test]
    fn skips_macosx_and_appledouble_entries() {
        assert!(is_junk_entry("__MACOSX/page_1.png"));
        assert!(is_junk_entry("._page_1.jpg"));
        assert!(is_junk_entry("comic/._page_2.png"));
        assert!(!is_junk_entry("page_1.jpg"));
        assert!(!is_junk_entry("comic/page_2.png"));
        assert!(!is_junk_entry("comic/.hidden.jpg"));
    }

    #[test]
    fn parses_windows_backslash_entries_and_reads_cover() {
        let temp = tempfile::tempdir().expect("tempdir");
        let path = temp.path().join("windows.cbz");
        let file = std::fs::File::create(&path).expect("cbz file");
        let mut zip = zip::ZipWriter::new(file);
        let opts = zip::write::SimpleFileOptions::default();
        zip.start_file(r"vol1\002.png", opts).expect("entry 2");
        zip.write_all(b"second-page").expect("write 2");
        zip.start_file(r"vol1\001.png", opts).expect("entry 1");
        zip.write_all(b"first-page").expect("write 1");
        zip.start_file(r"__MACOSX\._001.png", opts).expect("junk");
        zip.write_all(b"junk").expect("write junk");
        zip.finish().expect("finish");

        let index = parse(&path).expect("parse windows cbz");
        assert_eq!(index.pages.len(), 2);
        assert_eq!(index.pages[0].path, r"vol1\001.png");
        assert_eq!(index.pages[1].path, r"vol1\002.png");
        assert_eq!(index.cover_error, None);
        assert_eq!(index.cover.expect("cover").data.as_slice(), b"first-page");
    }
}
