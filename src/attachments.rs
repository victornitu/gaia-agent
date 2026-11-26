//! Attachment identification and text extraction.
//!
//! Attachments are untrusted bytes. They are identified by content first
//! (magic numbers via `infer`, UTF-8 validity) and by file extension second,
//! parsed in memory by Rust libraries, and never executed or written to disk
//! under an attacker-chosen name. Archive members are read in memory with
//! limits on member count and decompressed size.

use std::io::{Cursor, Read};

use calamine::{Data, Reader};
use serde::{Deserialize, Serialize};
use thiserror::Error;

const MAX_ARCHIVE_MEMBERS: usize = 200;
const MAX_ARCHIVE_UNCOMPRESSED: u64 = 64 * 1024 * 1024;
const MAX_SHEET_ROWS: usize = 5_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileKind {
    Text,
    Code,
    Csv,
    Json,
    Spreadsheet,
    Pdf,
    Docx,
    Pptx,
    Image,
    Audio,
    Video,
    Zip,
    Unknown,
}

impl FileKind {
    pub fn is_textual(self) -> bool {
        matches!(self, Self::Text | Self::Code | Self::Csv | Self::Json)
    }
}

#[derive(Debug, Error)]
pub enum ExtractError {
    #[error("{kind:?} files cannot be converted to text")]
    Unsupported { kind: FileKind },
    #[error("could not parse the {kind:?} file: {reason}")]
    Parse { kind: FileKind, reason: String },
    #[error("archive exceeds safety limits: {0}")]
    ArchiveLimit(String),
}

/// Identify a file from its bytes, falling back to the name and declared
/// content type when the bytes are not conclusive.
pub fn detect(file_name: &str, content_type: Option<&str>, bytes: &[u8]) -> FileKind {
    let extension = extension(file_name);
    if let Some(found) = infer::get(bytes) {
        let mime = found.mime_type();
        return match mime {
            "application/pdf" => FileKind::Pdf,
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
            | "application/vnd.ms-excel"
            | "application/vnd.oasis.opendocument.spreadsheet" => FileKind::Spreadsheet,
            "application/vnd.openxmlformats-officedocument.wordprocessingml.document" => {
                FileKind::Docx
            }
            "application/vnd.openxmlformats-officedocument.presentationml.presentation" => {
                FileKind::Pptx
            }
            // Office files are zip containers; `infer` may only see the zip.
            "application/zip" => match extension.as_str() {
                "xlsx" | "xlsm" | "ods" => FileKind::Spreadsheet,
                "docx" => FileKind::Docx,
                "pptx" => FileKind::Pptx,
                _ => FileKind::Zip,
            },
            "application/x-ole-storage" if matches!(extension.as_str(), "xls") => {
                FileKind::Spreadsheet
            }
            _ if mime.starts_with("image/") => FileKind::Image,
            _ if mime.starts_with("audio/") => FileKind::Audio,
            _ if mime.starts_with("video/") => FileKind::Video,
            _ => FileKind::Unknown,
        };
    }
    // No magic number: decide between the textual kinds.
    if std::str::from_utf8(bytes).is_ok() {
        return match extension.as_str() {
            "csv" | "tsv" => FileKind::Csv,
            "json" | "jsonl" | "jsonld" => FileKind::Json,
            "py" | "rs" | "js" | "ts" | "java" | "c" | "cpp" | "h" | "go" | "rb" | "sh" | "sql"
            | "r" | "m" => FileKind::Code,
            _ => FileKind::Text,
        };
    }
    match (extension.as_str(), content_type.unwrap_or_default()) {
        ("mp3" | "wav" | "m4a" | "flac" | "ogg", _) => FileKind::Audio,
        (_, ct) if ct.starts_with("audio/") => FileKind::Audio,
        _ => FileKind::Unknown,
    }
}

fn extension(file_name: &str) -> String {
    std::path::Path::new(file_name)
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase()
}

/// The image media type for multimodal model input, from magic numbers.
pub fn image_media_type(bytes: &[u8]) -> Option<&'static str> {
    match infer::get(bytes)?.mime_type() {
        mime @ ("image/png" | "image/jpeg" | "image/gif" | "image/webp") => Some(mime),
        _ => None,
    }
}

/// Convert a document to text for the model. CPU-bound parsing runs on the
/// blocking pool, and a parser panic becomes an error instead of a crash.
pub async fn extract_text(kind: FileKind, bytes: bytes::Bytes) -> Result<String, ExtractError> {
    tokio::task::spawn_blocking(move || {
        std::panic::catch_unwind(|| extract_text_sync(kind, &bytes)).unwrap_or_else(|_| {
            Err(ExtractError::Parse {
                kind,
                reason: "the parser panicked on this input".to_owned(),
            })
        })
    })
    .await
    .unwrap_or_else(|error| {
        Err(ExtractError::Parse {
            kind,
            reason: error.to_string(),
        })
    })
}

pub fn extract_text_sync(kind: FileKind, bytes: &[u8]) -> Result<String, ExtractError> {
    match kind {
        FileKind::Text | FileKind::Code | FileKind::Csv | FileKind::Json => {
            Ok(String::from_utf8_lossy(bytes).into_owned())
        }
        FileKind::Spreadsheet => spreadsheet_text(bytes),
        FileKind::Pdf => {
            pdf_extract::extract_text_from_mem(bytes).map_err(|error| ExtractError::Parse {
                kind,
                reason: error.to_string(),
            })
        }
        FileKind::Docx => office_text(bytes, kind, |name| name == "word/document.xml", "t", "p"),
        FileKind::Pptx => office_text(
            bytes,
            kind,
            |name| name.starts_with("ppt/slides/slide") && name.ends_with(".xml"),
            "t",
            "p",
        ),
        FileKind::Zip => archive_text(bytes),
        FileKind::Image | FileKind::Audio | FileKind::Video | FileKind::Unknown => {
            Err(ExtractError::Unsupported { kind })
        }
    }
}

/// Every sheet as CSV, preceded by its name. Values are rendered exactly
/// (no rounding), so arithmetic downstream sees the stored numbers.
pub fn spreadsheet_text(bytes: &[u8]) -> Result<String, ExtractError> {
    let sheets = spreadsheet_csv(bytes)?;
    let mut text = String::new();
    for (name, csv) in sheets {
        text.push_str(&format!("## Sheet: {name}\n{csv}\n"));
    }
    Ok(text)
}

/// Each sheet's name and CSV rendering.
pub fn spreadsheet_csv(bytes: &[u8]) -> Result<Vec<(String, String)>, ExtractError> {
    let parse = |reason: String| ExtractError::Parse {
        kind: FileKind::Spreadsheet,
        reason,
    };
    let mut workbook = calamine::open_workbook_auto_from_rs(Cursor::new(bytes.to_vec()))
        .map_err(|error| parse(error.to_string()))?;
    let mut sheets = Vec::new();
    for name in workbook.sheet_names() {
        let range = workbook
            .worksheet_range(&name)
            .map_err(|error| parse(error.to_string()))?;
        let mut writer = csv::Writer::from_writer(Vec::new());
        for row in range.rows().take(MAX_SHEET_ROWS) {
            let cells: Vec<String> = row.iter().map(cell_text).collect();
            writer
                .write_record(&cells)
                .map_err(|error| parse(error.to_string()))?;
        }
        let csv = String::from_utf8(
            writer
                .into_inner()
                .map_err(|error| parse(error.to_string()))?,
        )
        .map_err(|error| parse(error.to_string()))?;
        sheets.push((name, csv));
    }
    Ok(sheets)
}

fn cell_text(cell: &Data) -> String {
    match cell {
        Data::Empty => String::new(),
        Data::String(text) => text.clone(),
        Data::Float(value) => value.to_string(),
        Data::Int(value) => value.to_string(),
        Data::Bool(value) => value.to_string(),
        Data::DateTime(value) => value
            .as_datetime()
            .map(|datetime| datetime.to_string())
            .unwrap_or_else(|| value.to_string()),
        Data::DateTimeIso(text) | Data::DurationIso(text) => text.clone(),
        Data::Error(error) => format!("#ERROR:{error:?}"),
    }
}

/// Text of OOXML documents: concatenate `text_tag` contents, breaking lines
/// at the end of each `paragraph_tag`.
fn office_text(
    bytes: &[u8],
    kind: FileKind,
    member: impl Fn(&str) -> bool,
    text_tag: &str,
    paragraph_tag: &str,
) -> Result<String, ExtractError> {
    let parse = |reason: String| ExtractError::Parse { kind, reason };
    let mut archive =
        zip::ZipArchive::new(Cursor::new(bytes)).map_err(|error| parse(error.to_string()))?;
    let mut names: Vec<String> = archive
        .file_names()
        .filter_map(Result::ok)
        .filter(|name| member(name))
        .map(|name| name.into_owned())
        .collect();
    // Slides are named slide1.xml, slide2.xml, ...: sort numerically.
    names.sort_by_key(|name| {
        let digits: String = name.chars().filter(char::is_ascii_digit).collect();
        digits.parse::<u64>().unwrap_or(0)
    });
    let mut text = String::new();
    for name in names {
        let xml = read_member(&mut archive, &name)?;
        if kind == FileKind::Pptx {
            text.push_str(&format!("--- {name} ---\n"));
        }
        text.push_str(&xml_text(&xml, text_tag, paragraph_tag).map_err(parse)?);
    }
    Ok(text)
}

fn xml_text(xml: &[u8], text_tag: &str, paragraph_tag: &str) -> Result<String, String> {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_reader(xml);
    let mut buffer = Vec::new();
    let mut inside_text = false;
    let mut text = String::new();
    loop {
        match reader
            .read_event_into(&mut buffer)
            .map_err(|error| error.to_string())?
        {
            Event::Start(element) if element.local_name().as_ref() == text_tag => {
                inside_text = true
            }
            Event::End(element) if element.local_name().as_ref() == text_tag => inside_text = false,
            Event::End(element) if element.local_name().as_ref() == paragraph_tag => {
                text.push('\n')
            }
            Event::Text(content) if inside_text => text.push_str(&content.into_inner()),
            // Entity references (`&amp;`, `&#8364;`) arrive as separate events.
            Event::GeneralRef(reference) if inside_text => match reference.resolve_char_ref() {
                Ok(Some(character)) => text.push(character),
                _ => {
                    let name = reference.into_inner();
                    let entity = format!("&{name};");
                    text.push_str(
                        &quick_xml::escape::unescape(&entity).unwrap_or(entity.as_str().into()),
                    );
                }
            },
            Event::Eof => break,
            _ => {}
        }
        buffer.clear();
    }
    Ok(text)
}

fn read_member(
    archive: &mut zip::ZipArchive<Cursor<&[u8]>>,
    name: &str,
) -> Result<Vec<u8>, ExtractError> {
    let file = archive.by_name(name).map_err(|error| ExtractError::Parse {
        kind: FileKind::Zip,
        reason: error.to_string(),
    })?;
    let mut content = Vec::new();
    // `take` bounds the decompressed size even if the header lies.
    file.take(MAX_ARCHIVE_UNCOMPRESSED + 1)
        .read_to_end(&mut content)
        .map_err(|error| ExtractError::Parse {
            kind: FileKind::Zip,
            reason: error.to_string(),
        })?;
    if content.len() as u64 > MAX_ARCHIVE_UNCOMPRESSED {
        return Err(ExtractError::ArchiveLimit(format!(
            "member `{name}` is too large"
        )));
    }
    Ok(content)
}

/// List a zip archive and include the text of its textual members. Members
/// are never written to disk, so names like `../../etc/passwd` are inert.
fn archive_text(bytes: &[u8]) -> Result<String, ExtractError> {
    let mut archive =
        zip::ZipArchive::new(Cursor::new(bytes)).map_err(|error| ExtractError::Parse {
            kind: FileKind::Zip,
            reason: error.to_string(),
        })?;
    if archive.len() > MAX_ARCHIVE_MEMBERS {
        return Err(ExtractError::ArchiveLimit(format!(
            "{} members (limit {MAX_ARCHIVE_MEMBERS})",
            archive.len()
        )));
    }
    let names: Vec<String> = archive
        .file_names()
        .filter_map(Result::ok)
        .map(|name| name.into_owned())
        .collect();
    let mut text = format!("Archive with {} members:\n", names.len());
    let mut total: u64 = 0;
    for name in &names {
        if name.ends_with('/') {
            continue;
        }
        let content = read_member(&mut archive, name)?;
        total += content.len() as u64;
        if total > MAX_ARCHIVE_UNCOMPRESSED {
            return Err(ExtractError::ArchiveLimit(
                "total decompressed size is too large".to_owned(),
            ));
        }
        let kind = detect(name, None, &content);
        text.push_str(&format!(
            "\n=== {name} ({kind:?}, {} bytes) ===\n",
            content.len()
        ));
        match kind {
            // No nested archives: one level is enough and avoids recursion bombs.
            FileKind::Zip => text.push_str("(nested archive not expanded)\n"),
            _ => match extract_text_sync(kind, &content) {
                Ok(inner) => text.push_str(&inner),
                Err(error) => text.push_str(&format!("({error})\n")),
            },
        }
    }
    Ok(text)
}

/// A file name that is safe to create inside a directory we own.
pub fn safe_file_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let cleaned: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let cleaned = cleaned.trim_start_matches('.');
    if cleaned.is_empty() {
        "attachment".to_owned()
    } else {
        cleaned.chars().take(100).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn zip_with(members: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, content) in members {
            writer
                .start_file(*name, zip::write::SimpleFileOptions::default())
                .expect("start");
            writer.write_all(content).expect("write");
        }
        writer.finish().expect("finish").into_inner()
    }

    #[test]
    fn detects_by_content_not_just_extension() {
        let png = [0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0, 0, 0, 0];
        assert_eq!(detect("photo.txt", None, &png), FileKind::Image);
        assert_eq!(detect("script.py", None, b"print(1)"), FileKind::Code);
        assert_eq!(detect("data.csv", None, b"a,b\n1,2"), FileKind::Csv);
        assert_eq!(detect("notes", None, b"hello"), FileKind::Text);
        assert_eq!(
            detect("blob.bin", None, &[0xff, 0xfe, 0x00, 0x81]),
            FileKind::Unknown
        );
        assert_eq!(detect("pdf.txt", None, b"%PDF-1.7\n..."), FileKind::Pdf);
    }

    #[test]
    fn office_zip_containers_are_recognised() {
        let docx = zip_with(&[("word/document.xml", b"<w:document/>")]);
        assert_eq!(detect("report.docx", None, &docx), FileKind::Docx);
        // Content wins over the name: a Word document renamed to .zip is still Word.
        assert_eq!(detect("bundle.zip", None, &docx), FileKind::Docx);
        let plain = zip_with(&[("a.txt", b"hello")]);
        assert_eq!(detect("bundle.zip", None, &plain), FileKind::Zip);
    }

    #[test]
    fn docx_text_is_extracted_by_paragraph() {
        let xml = br#"<w:document xmlns:w="w"><w:body><w:p><w:r><w:t>Hello</w:t></w:r><w:r><w:t xml:space="preserve"> world &amp; co</w:t></w:r></w:p><w:p><w:r><w:t>Second</w:t></w:r></w:p></w:body></w:document>"#;
        let docx = zip_with(&[("word/document.xml", xml)]);
        let text = extract_text_sync(FileKind::Docx, &docx).expect("extracts");
        assert_eq!(text, "Hello world & co\nSecond\n");
    }

    #[test]
    fn archive_members_are_listed_without_touching_disk() {
        let archive = zip_with(&[
            ("../../evil.txt", b"payload"),
            ("dir/data.csv", b"a,b\n1,2"),
        ]);
        let text = extract_text_sync(FileKind::Zip, &archive).expect("extracts");
        assert!(text.contains("=== ../../evil.txt (Text, 7 bytes) ==="));
        assert!(text.contains("a,b\n1,2"));
    }

    #[test]
    fn decompression_bombs_are_refused() {
        let bomb = vec![0u8; (MAX_ARCHIVE_UNCOMPRESSED + 10) as usize];
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .start_file(
                "zeros.bin",
                zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Deflated),
            )
            .expect("start");
        writer.write_all(&bomb).expect("write");
        let archive = writer.finish().expect("finish").into_inner();
        assert!(archive.len() < 1_000_000, "the archive itself is small");
        let error = extract_text_sync(FileKind::Zip, &archive).expect_err("refused");
        assert!(matches!(error, ExtractError::ArchiveLimit(_)));
    }

    #[test]
    fn safe_file_names_cannot_escape() {
        assert_eq!(safe_file_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_file_name("..\\..\\boot.ini"), "boot.ini");
        assert_eq!(safe_file_name(".hidden"), "hidden");
        assert_eq!(safe_file_name("my file (1).xlsx"), "my_file__1_.xlsx");
        assert_eq!(safe_file_name(""), "attachment");
        assert_eq!(safe_file_name(".."), "attachment");
    }

    #[test]
    fn invalid_spreadsheets_fail_cleanly() {
        assert!(spreadsheet_text(b"not a spreadsheet").is_err());
    }

    #[tokio::test]
    async fn corrupt_pdfs_fail_without_panicking() {
        let result = extract_text(
            FileKind::Pdf,
            bytes::Bytes::from_static(b"%PDF-1.7 garbage"),
        )
        .await;
        assert!(result.is_err());
    }
}
