//! Attachment identification and text extraction.
//!
//! Attachments are untrusted bytes. They are identified by content first
//! (magic numbers via `infer`, UTF-8 validity) and by file extension second,
//! parsed in memory by Rust libraries, and never executed or written to disk
//! under an attacker-chosen name.
//!
//! # Resource limits
//!
//! A download limit bounds the *compressed* input only. Parsing is bounded
//! separately:
//!
//! | Resource | Bound |
//! | --- | --- |
//! | Zip containers (zip, docx, pptx, xlsx) | preflight of the central directory: member count, declared sizes, compression ratio |
//! | Each member we decompress ourselves | read through `take`, so a lying header cannot exceed the cap |
//! | xlsx cells | streamed; rows and columns beyond the caps are skipped, never allocated |
//! | Extracted text | truncated to [`MAX_EXTRACTED_CHARS`] |
//! | Parser time | [`PARSE_TIMEOUT`] per document |
//! | Parser concurrency | [`MAX_CONCURRENT_PARSERS`] blocking threads |
//!
//! What is not bounded: a parser thread cannot be killed, so one that hangs
//! past the timeout keeps its slot (and its memory) until it finishes; the
//! semaphore keeps such threads from piling up. Memory is not capped per
//! parser (that would need a separate process).
//!
//! The legacy `xls`, `xlsb` and `ods` formats are **refused** (second-review
//! security check): calamine reads them as whole ranges, so a crafted file
//! could make it allocate in proportion to the cell coordinates it declares,
//! and the benchmark only uses `xlsx`. Only `xlsx`/`xlsm`, whose cells are
//! streamed, are read.

use std::collections::BTreeMap;
use std::io::{Cursor, Read};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use calamine::{Data, Reader, Sheets};
use serde::{Deserialize, Serialize};
use thiserror::Error;

const MAX_ARCHIVE_MEMBERS: usize = 200;
const MAX_OFFICE_MEMBERS: usize = 2_000;
const MAX_ARCHIVE_UNCOMPRESSED: u64 = 64 * 1024 * 1024;
const MAX_TOTAL_DECLARED: u64 = 256 * 1024 * 1024;
/// Compression ratio above which a large member is treated as a bomb.
const MAX_COMPRESSION_RATIO: u64 = 200;
const MAX_SHEETS: usize = 64;
const MAX_SHEET_ROWS: usize = 5_000;
const MAX_SHEET_COLUMNS: usize = 256;
const MAX_SHEET_CELLS: usize = 500_000;
pub const MAX_EXTRACTED_CHARS: usize = 2_000_000;
pub const PARSE_TIMEOUT: Duration = Duration::from_secs(60);
pub const MAX_CONCURRENT_PARSERS: usize = 2;

static PARSERS: LazyLock<Arc<tokio::sync::Semaphore>> =
    LazyLock::new(|| Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_PARSERS)));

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
/// blocking pool under a concurrency limit and a timeout, and a parser
/// panic becomes an error instead of a crash.
pub async fn extract_text(kind: FileKind, bytes: bytes::Bytes) -> Result<String, ExtractError> {
    let parse_error = |reason: String| ExtractError::Parse { kind, reason };
    let permit = PARSERS
        .clone()
        .acquire_owned()
        .await
        .map_err(|error| parse_error(error.to_string()))?;
    let parsing = tokio::task::spawn_blocking(move || {
        // Held by the thread: a parser that outlives the timeout keeps its slot.
        let _permit = permit;
        std::panic::catch_unwind(|| extract_text_sync(kind, &bytes)).unwrap_or_else(|_| {
            Err(ExtractError::Parse {
                kind,
                reason: "the parser panicked on this input".to_owned(),
            })
        })
    });
    match tokio::time::timeout(PARSE_TIMEOUT, parsing).await {
        Ok(Ok(result)) => result,
        Ok(Err(error)) => Err(parse_error(error.to_string())),
        Err(_) => Err(parse_error(format!(
            "parsing took longer than {} s",
            PARSE_TIMEOUT.as_secs()
        ))),
    }
}

/// Truncate extracted text to [`MAX_EXTRACTED_CHARS`], marking the cut.
fn cap_text(text: String) -> String {
    if text.len() <= MAX_EXTRACTED_CHARS {
        return text;
    }
    let mut capped: String = text.chars().take(MAX_EXTRACTED_CHARS).collect();
    if capped.len() < text.len() {
        capped.push_str("\n…[document truncated]");
    }
    capped
}

/// Check a zip container's central directory before decompressing it.
fn zip_preflight(bytes: &[u8], max_members: usize) -> Result<(), ExtractError> {
    let mut archive =
        zip::ZipArchive::new(Cursor::new(bytes)).map_err(|error| ExtractError::Parse {
            kind: FileKind::Zip,
            reason: error.to_string(),
        })?;
    if archive.len() > max_members {
        return Err(ExtractError::ArchiveLimit(format!(
            "{} members (limit {max_members})",
            archive.len()
        )));
    }
    let mut total: u64 = 0;
    for index in 0..archive.len() {
        let member = archive
            .by_index_raw(index)
            .map_err(|error| ExtractError::Parse {
                kind: FileKind::Zip,
                reason: error.to_string(),
            })?;
        let (size, compressed) = (member.size(), member.compressed_size().max(1));
        let name = member
            .name()
            .map(|name| name.into_owned())
            .unwrap_or_else(|_| format!("#{index}"));
        if size > MAX_ARCHIVE_UNCOMPRESSED {
            return Err(ExtractError::ArchiveLimit(format!(
                "member `{name}` declares {size} bytes"
            )));
        }
        if size > 1024 * 1024 && size / compressed > MAX_COMPRESSION_RATIO {
            return Err(ExtractError::ArchiveLimit(format!(
                "member `{name}` has a compression ratio above {MAX_COMPRESSION_RATIO}:1"
            )));
        }
        total = total.saturating_add(size);
    }
    if total > MAX_TOTAL_DECLARED {
        return Err(ExtractError::ArchiveLimit(format!(
            "the archive declares {total} bytes in total"
        )));
    }
    Ok(())
}

pub fn extract_text_sync(kind: FileKind, bytes: &[u8]) -> Result<String, ExtractError> {
    extract_uncapped(kind, bytes).map(cap_text)
}

fn extract_uncapped(kind: FileKind, bytes: &[u8]) -> Result<String, ExtractError> {
    if matches!(kind, FileKind::Docx | FileKind::Pptx | FileKind::Zip)
        || (kind == FileKind::Spreadsheet && bytes.starts_with(b"PK"))
    {
        let members = if kind == FileKind::Zip {
            MAX_ARCHIVE_MEMBERS
        } else {
            MAX_OFFICE_MEMBERS
        };
        zip_preflight(bytes, members)?;
    }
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
    let sheets = spreadsheet_sheets(bytes)?;
    let mut text = String::new();
    for sheet in sheets {
        text.push_str(&format!("## Sheet: {}\n", sheet.name));
        if sheet.truncated {
            text.push_str(&format!(
                "(cells beyond {MAX_SHEET_ROWS} rows or {MAX_SHEET_COLUMNS} columns are omitted)\n"
            ));
        }
        text.push_str(&sheet.csv);
        text.push('\n');
    }
    Ok(text)
}

/// One worksheet rendered as CSV.
#[derive(Clone, Debug, PartialEq)]
pub struct Sheet {
    pub name: String,
    pub csv: String,
    /// Cells beyond the row or column cap were omitted.
    pub truncated: bool,
}

/// Each sheet's name and CSV rendering.
pub fn spreadsheet_csv(bytes: &[u8]) -> Result<Vec<(String, String)>, ExtractError> {
    Ok(spreadsheet_sheets(bytes)?
        .into_iter()
        .map(|sheet| (sheet.name, sheet.csv))
        .collect())
}

/// Every worksheet, bounded. The grid starts at the first used row and
/// column, as calamine's ranges do.
const LEGACY_SPREADSHEET: &str = "legacy spreadsheet formats (xls, xlsb, ods) are not read: \
     their reader loads whole sheets into memory without a bound. Only xlsx is supported";

pub fn spreadsheet_sheets(bytes: &[u8]) -> Result<Vec<Sheet>, ExtractError> {
    let parse = |reason: String| ExtractError::Parse {
        kind: FileKind::Spreadsheet,
        reason,
    };
    if bytes.starts_with(b"PK") {
        zip_preflight(bytes, MAX_OFFICE_MEMBERS)?;
    }
    let mut workbook = calamine::open_workbook_auto_from_rs(Cursor::new(bytes.to_vec()))
        .map_err(|error| parse(error.to_string()))?;
    if !matches!(workbook, Sheets::Xlsx(_)) {
        return Err(parse(LEGACY_SPREADSHEET.to_owned()));
    }
    let names = workbook.sheet_names();
    if names.len() > MAX_SHEETS {
        return Err(parse(format!(
            "{} sheets (limit {MAX_SHEETS})",
            names.len()
        )));
    }
    let mut sheets = Vec::new();
    for name in names {
        let mut cells: BTreeMap<(u32, u32), String> = BTreeMap::new();
        let mut truncated = false;
        let mut keep = |row: u32, column: u32, text: String, truncated: &mut bool| {
            if row as usize >= MAX_SHEET_ROWS || column as usize >= MAX_SHEET_COLUMNS {
                *truncated = true;
                return Ok(());
            }
            if cells.len() >= MAX_SHEET_CELLS {
                return Err(parse(format!("more than {MAX_SHEET_CELLS} cells")));
            }
            if !text.is_empty() {
                cells.insert((row, column), text);
            }
            Ok(())
        };
        match &mut workbook {
            // xlsx is streamed: a cell declared at XFD1048576 is skipped,
            // never allocated.
            Sheets::Xlsx(xlsx) => {
                let mut reader = xlsx
                    .worksheet_cells_reader(&name)
                    .map_err(|error| parse(error.to_string()))?;
                while let Some(cell) = reader
                    .next_cell()
                    .map_err(|error| parse(error.to_string()))?
                {
                    let (row, column) = cell.get_position();
                    let value: Data = cell.get_value().clone().into();
                    keep(row, column, cell_text(&value), &mut truncated)?;
                }
            }
            _ => return Err(parse(LEGACY_SPREADSHEET.to_owned())),
        }
        let csv = grid_csv(&cells).map_err(parse)?;
        sheets.push(Sheet {
            name,
            csv,
            truncated,
        });
    }
    Ok(sheets)
}

/// Render sparse cells as a dense CSV grid from the first used row and
/// column to the last.
fn grid_csv(cells: &BTreeMap<(u32, u32), String>) -> Result<String, String> {
    let Some(top) = cells.keys().map(|(row, _)| *row).min() else {
        return Ok(String::new());
    };
    let bottom = cells.keys().map(|(row, _)| *row).max().unwrap_or(top);
    let left = cells.keys().map(|(_, column)| *column).min().unwrap_or(0);
    let right = cells
        .keys()
        .map(|(_, column)| *column)
        .max()
        .unwrap_or(left);
    let mut writer = csv::Writer::from_writer(Vec::new());
    for row in top..=bottom {
        let record: Vec<&str> = (left..=right)
            .map(|column| cells.get(&(row, column)).map_or("", String::as_str))
            .collect();
        writer
            .write_record(&record)
            .map_err(|error| error.to_string())?;
    }
    String::from_utf8(writer.into_inner().map_err(|error| error.to_string())?)
        .map_err(|error| error.to_string())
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

    fn xlsx(sheet_xml: &str) -> Vec<u8> {
        let content_types = br#"<?xml version="1.0" encoding="UTF-8"?><Types xmlns="http://schemas.openxmlformats.org/package/2006/content-types"><Default Extension="rels" ContentType="application/vnd.openxmlformats-package.relationships+xml"/><Default Extension="xml" ContentType="application/xml"/><Override PartName="/xl/workbook.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.sheet.main+xml"/><Override PartName="/xl/worksheets/sheet1.xml" ContentType="application/vnd.openxmlformats-officedocument.spreadsheetml.worksheet+xml"/></Types>"#;
        let rels = br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/officeDocument" Target="xl/workbook.xml"/></Relationships>"#;
        let workbook = br#"<?xml version="1.0" encoding="UTF-8"?><workbook xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main" xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships"><sheets><sheet name="Data" sheetId="1" r:id="rId1"/></sheets></workbook>"#;
        let workbook_rels = br#"<?xml version="1.0" encoding="UTF-8"?><Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://schemas.openxmlformats.org/officeDocument/2006/relationships/worksheet" Target="worksheets/sheet1.xml"/></Relationships>"#;
        zip_with(&[
            ("[Content_Types].xml", content_types),
            ("_rels/.rels", rels),
            ("xl/workbook.xml", workbook),
            ("xl/_rels/workbook.xml.rels", workbook_rels),
            ("xl/worksheets/sheet1.xml", sheet_xml.as_bytes()),
        ])
    }

    const SHEET_HEAD: &str = r#"<?xml version="1.0" encoding="UTF-8"?><worksheet xmlns="http://schemas.openxmlformats.org/spreadsheetml/2006/main">"#;

    #[test]
    fn spreadsheets_render_as_csv() {
        let sheet = format!(
            r#"{SHEET_HEAD}<sheetData><row r="1"><c r="A1" t="inlineStr"><is><t>item</t></is></c><c r="B1" t="inlineStr"><is><t>price</t></is></c></row><row r="2"><c r="A2" t="inlineStr"><is><t>tea, green</t></is></c><c r="B2"><v>3.5</v></c></row></sheetData></worksheet>"#
        );
        let sheets = spreadsheet_sheets(&xlsx(&sheet)).expect("parses");
        assert_eq!(sheets.len(), 1);
        assert_eq!(sheets[0].name, "Data");
        assert_eq!(sheets[0].csv, "item,price\n\"tea, green\",3.5\n");
        assert!(!sheets[0].truncated);
    }

    /// S-02: a tiny file declaring a cell at the last row and column used
    /// to be read as a dense range (about 17 billion cells). The streamed
    /// reader skips cells beyond the caps instead of allocating them.
    #[test]
    fn far_away_cells_are_skipped_not_allocated() {
        let sheet = format!(
            r#"{SHEET_HEAD}<dimension ref="A1:XFD1048576"/><sheetData><row r="1"><c r="A1"><v>1</v></c></row><row r="1048576"><c r="XFD1048576"><v>2</v></c></row></sheetData></worksheet>"#
        );
        let started = std::time::Instant::now();
        let sheets = spreadsheet_sheets(&xlsx(&sheet)).expect("parses");
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
        assert_eq!(sheets[0].csv, "1\n");
        assert!(sheets[0].truncated);
        let text = spreadsheet_text(&xlsx(&sheet)).expect("text");
        assert!(text.contains("are omitted"), "{text}");
    }

    /// A minimal OpenDocument spreadsheet: refused, not parsed.
    #[test]
    fn legacy_spreadsheet_formats_are_refused() {
        use std::io::Write as _;
        let mut buffer = Cursor::new(Vec::new());
        {
            let mut zip = zip::ZipWriter::new(&mut buffer);
            let stored = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Stored);
            zip.start_file("mimetype", stored).expect("file");
            zip.write_all(b"application/vnd.oasis.opendocument.spreadsheet")
                .expect("write");
            zip.start_file("META-INF/manifest.xml", stored)
                .expect("file");
            zip.write_all(br#"<?xml version="1.0"?><manifest:manifest xmlns:manifest="urn:oasis:names:tc:opendocument:xmlns:manifest:1.0"><manifest:file-entry manifest:full-path="/" manifest:media-type="application/vnd.oasis.opendocument.spreadsheet"/><manifest:file-entry manifest:full-path="content.xml" manifest:media-type="text/xml"/></manifest:manifest>"#).expect("write");
            zip.start_file("content.xml", stored).expect("file");
            zip.write_all(br#"<?xml version="1.0"?><office:document-content xmlns:office="urn:oasis:names:tc:opendocument:xmlns:office:1.0" xmlns:table="urn:oasis:names:tc:opendocument:xmlns:table:1.0" xmlns:text="urn:oasis:names:tc:opendocument:xmlns:text:1.0"><office:body><office:spreadsheet><table:table table:name="S"><table:table-row><table:table-cell><text:p>1</text:p></table:table-cell></table:table-row></table:table></office:spreadsheet></office:body></office:document-content>"#).expect("write");
            zip.finish().expect("finish");
        }
        let error = spreadsheet_sheets(buffer.get_ref()).expect_err("refused");
        assert!(error.to_string().contains("not read"), "{error}");
        // An OLE (xls) header is refused too, whatever calamine makes of it.
        let mut ole = vec![0xD0, 0xCF, 0x11, 0xE0, 0xA1, 0xB1, 0x1A, 0xE1];
        ole.resize(4096, 0);
        assert!(spreadsheet_sheets(&ole).is_err());
    }

    #[test]
    fn office_bombs_and_member_floods_are_refused_before_parsing() {
        // A docx whose document part inflates to 70 MiB of zeros.
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        writer
            .start_file(
                "word/document.xml",
                zip::write::SimpleFileOptions::default()
                    .compression_method(zip::CompressionMethod::Deflated),
            )
            .expect("start");
        writer
            .write_all(&vec![b' '; 70 * 1024 * 1024])
            .expect("write");
        let bomb = writer.finish().expect("finish").into_inner();
        assert!(bomb.len() < 1_000_000);
        assert!(matches!(
            extract_text_sync(FileKind::Docx, &bomb),
            Err(ExtractError::ArchiveLimit(_))
        ));
        let names: Vec<String> = (0..2_500).map(|index| format!("f{index}.txt")).collect();
        let members: Vec<(&str, &[u8])> = names
            .iter()
            .map(|name| (name.as_str(), b"x".as_slice()))
            .collect();
        let flood = zip_with(&members);
        assert!(matches!(
            extract_text_sync(FileKind::Pptx, &flood),
            Err(ExtractError::ArchiveLimit(_))
        ));
        assert!(matches!(
            spreadsheet_sheets(&flood),
            Err(ExtractError::ArchiveLimit(_))
        ));
    }

    #[test]
    fn extracted_text_is_capped() {
        let big = "a".repeat(MAX_EXTRACTED_CHARS + 10);
        let text = extract_text_sync(FileKind::Text, big.as_bytes()).expect("text");
        assert!(text.ends_with("[document truncated]"));
        assert!(text.chars().count() < MAX_EXTRACTED_CHARS + 50);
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
