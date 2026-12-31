// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! Decode strictly. Show undecodable bytes raw and read-only so escapes cannot reach disk.
//! CR-only files use LF in the buffer for rope indexing. Preserve mixed line endings
//! unless the user explicitly converts them.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::sync::Arc;

pub use encoding_rs::Encoding;
use encoding_rs::{
    BIG5, DecoderResult, EUC_JP, EUC_KR, EncoderResult, GB18030, GBK, IBM866, ISO_2022_JP, ISO_8859_2,
    ISO_8859_3, ISO_8859_4, ISO_8859_5, ISO_8859_6, ISO_8859_7, ISO_8859_8, ISO_8859_8_I, ISO_8859_10,
    ISO_8859_13, ISO_8859_14, ISO_8859_15, ISO_8859_16, KOI8_R, KOI8_U, MACINTOSH, SHIFT_JIS, UTF_8,
    UTF_16BE, UTF_16LE, WINDOWS_874, WINDOWS_1250, WINDOWS_1251, WINDOWS_1252, WINDOWS_1253, WINDOWS_1254,
    WINDOWS_1255, WINDOWS_1256, WINDOWS_1257, WINDOWS_1258, X_MAC_CYRILLIC,
};
use ned_base::{BufferId, CancelToken, ErrorKind, Kinded, Prio};
use ned_platform::fs::Bytes;
use ned_text::{ChangeSet, Eol, Text, TextMeta};

use super::diff::FileChange;
use super::sync::{self, FileSync};
use super::{marks, revert, visit};
use crate::buffer::BufferFlags;
use crate::command::Choice;
use crate::command::def::CmdError;
use crate::cx::AsyncCx;
use crate::edit::open_tx::Origin;
use crate::edit::readonly;
use crate::editor::Editor;
use crate::prompt::annotation::Field;
use crate::registry::{RegisterError, Registrar};

const BOM: &[u8] = b"\xef\xbb\xbf";

struct Label {
    encoding: &'static Encoding,
    /// Only Unicode encodings leave this empty. `takes_bom` relies on it.
    language: &'static str,
    name: &'static str,
}

const fn label_of(encoding: &'static Encoding, language: &'static str, name: &'static str) -> Label {
    Label {
        encoding,
        language,
        name,
    }
}

/// `encoding_rs` maps ISO 8859-1 to Windows 1252. Exclude the replacement encoding because
/// it writes UTF-8 and cannot round-trip, and `x-user-defined` because it represents bytes.
const LABELS: [Label; 39] = [
    label_of(UTF_8, "", "UTF-8"),
    label_of(UTF_16LE, "", "UTF-16 LE"),
    label_of(UTF_16BE, "", "UTF-16 BE"),
    label_of(ISO_8859_6, "Arabic", "ISO 8859-6"),
    label_of(WINDOWS_1256, "Arabic", "Windows 1256"),
    label_of(ISO_8859_4, "Baltic", "ISO 8859-4"),
    label_of(WINDOWS_1257, "Baltic", "Windows 1257"),
    label_of(ISO_8859_14, "Celtic", "ISO 8859-14"),
    label_of(ISO_8859_2, "Central European", "ISO 8859-2"),
    label_of(WINDOWS_1250, "Central European", "Windows 1250"),
    label_of(GBK, "Chinese Simplified", "GBK"),
    label_of(GB18030, "Chinese Simplified", "GB 18030"),
    label_of(BIG5, "Chinese Traditional", "Big5"),
    label_of(IBM866, "Cyrillic", "CP 866"),
    label_of(ISO_8859_5, "Cyrillic", "ISO 8859-5"),
    label_of(KOI8_R, "Cyrillic", "KOI8-R"),
    label_of(KOI8_U, "Cyrillic", "KOI8-U"),
    label_of(X_MAC_CYRILLIC, "Cyrillic", "Mac Cyrillic"),
    label_of(WINDOWS_1251, "Cyrillic", "Windows 1251"),
    label_of(ISO_8859_13, "Estonian", "ISO 8859-13"),
    label_of(ISO_8859_7, "Greek", "ISO 8859-7"),
    label_of(WINDOWS_1253, "Greek", "Windows 1253"),
    label_of(ISO_8859_8, "Hebrew", "ISO 8859-8"),
    label_of(ISO_8859_8_I, "Hebrew", "ISO 8859-8-I"),
    label_of(WINDOWS_1255, "Hebrew", "Windows 1255"),
    label_of(EUC_JP, "Japanese", "EUC-JP"),
    label_of(ISO_2022_JP, "Japanese", "ISO-2022-JP"),
    label_of(SHIFT_JIS, "Japanese", "Shift JIS"),
    label_of(EUC_KR, "Korean", "EUC-KR"),
    label_of(ISO_8859_10, "Nordic", "ISO 8859-10"),
    label_of(ISO_8859_16, "Romanian", "ISO 8859-16"),
    label_of(WINDOWS_874, "Thai", "Windows 874"),
    label_of(WINDOWS_1254, "Turkish", "Windows 1254"),
    label_of(WINDOWS_1258, "Vietnamese", "Windows 1258"),
    label_of(ISO_8859_3, "Western", "ISO 8859-3"),
    label_of(ISO_8859_15, "Western", "ISO 8859-15"),
    label_of(MACINTOSH, "Western", "Mac Roman"),
    label_of(WINDOWS_1252, "Western", "Windows 1252"),
    // Read as its superset; never offered, never shown.
    label_of(WINDOWS_1252, "Western", "ISO 8859-1"),
];

fn offered() -> impl Iterator<Item = &'static Label> {
    LABELS.iter().take(LABELS.len() - 1)
}

const WITH_BOM: &str = " with BOM";

pub const BINARY: &str = "Binary";

pub const BINARY_LABEL: &str = "Binary (read-only)";

impl Label {
    fn is_named(&self, name: &str) -> bool {
        name.eq_ignore_ascii_case(self.name)
            || name
                .strip_suffix(')')
                .and_then(|name| name.split_once(" ("))
                .is_some_and(|(language, name)| {
                    language.eq_ignore_ascii_case(self.language) && name.eq_ignore_ascii_case(self.name)
                })
    }

    fn takes_bom(&self) -> bool {
        self.language.is_empty()
    }

    fn long(&self, bom: bool) -> String {
        match (self.takes_bom(), bom) {
            (true, true) => format!("{}{WITH_BOM}", self.name),
            (true, false) => self.name.to_owned(),
            (false, _) => format!("{} ({})", self.language, self.name),
        }
    }
}

fn label_for(encoding: &'static Encoding) -> Option<&'static Label> {
    LABELS.iter().find(|label| label.encoding == encoding)
}

pub fn label(encoding: &'static Encoding, bom: bool) -> String {
    label_for(encoding).map_or_else(|| encoding.name().to_owned(), |label| label.long(bom))
}

pub fn short_label(encoding: &'static Encoding, bom: bool) -> String {
    match label_for(encoding) {
        Some(label) if label.takes_bom() => label.long(bom),
        Some(label) => label.name.to_owned(),
        None => encoding.name().to_owned(),
    }
}

pub fn eol_label(eol: Eol) -> &'static str {
    match eol {
        Eol::Lf => "LF",
        Eol::CrLf => "CRLF",
        Eol::Cr => "CR",
    }
}

pub fn eol_description(eol: Eol) -> &'static str {
    match eol {
        Eol::Lf => "line feed (Linux, macOS)",
        Eol::CrLf => "carriage return and line feed (Windows)",
        Eol::Cr => "carriage return (classic Mac OS)",
    }
}

pub const LINE_ENDINGS: [Eol; 3] = [Eol::Lf, Eol::CrLf, Eol::Cr];

pub fn line_ending_choices() -> impl Iterator<Item = Choice> {
    LINE_ENDINGS.into_iter().map(|eol| {
        let what = format!("line endings: {}", eol_description(eol));
        Choice::new(eol_label(eol), [Field::value(what, 0)])
    })
}

pub fn eol_named(name: &str) -> Option<Eol> {
    let name = name.trim();
    LINE_ENDINGS
        .into_iter()
        .find(|&eol| name.eq_ignore_ascii_case(eol_label(eol)))
}

/// Only offer UTF-16 saves with a BOM so the next visit recognizes the encoding.
/// Reopening takes the BOM from the file.
pub fn encodings(bom: bool) -> Vec<String> {
    let mut labels = Vec::with_capacity(LABELS.len() + 1);
    for label in offered() {
        if !bom || !label.takes_bom() {
            labels.push(label.long(false));
        } else if label.encoding == UTF_8 {
            labels.extend([label.long(false), label.long(true)]);
        } else {
            labels.push(label.long(true));
        }
    }
    labels
}

/// Allow free input so typed WHATWG labels reach [`named`].
pub const REOPEN_PICKER: &str = "encodings";

pub const SAVE_PICKER: &str = "encodings-to-save";

crate::declare_options! {
    /// The encoding of a new file; an existing file keeps the one it was read in.
    /// A label as the prompts offer it (`UTF-8`, `UTF-8 with BOM`, `Western (Windows 1252)`) or a WHATWG
    /// label (`windows-1252`, `shift_jis`); EditorConfig's `charset` sets it.
    pub ENCODING: Arc<str> = "files.encoding", default Arc::from("UTF-8"),
        scopes GLOBAL | MODE | PROJECT | BUFFER, flags SAFE | PERSIST, example Arc::from("UTF-8 with BOM"),
        validate check_encoding,
        apply super::context::format_changed;
    /// The line ending of a new file; an existing file keeps the one it was read with.
    /// EditorConfig's `end_of_line` sets it.
    pub EOL: Arc<str> = "files.eol", default Arc::from("LF"), scopes GLOBAL | MODE | PROJECT | BUFFER,
        flags SAFE | PERSIST,
        type crate::option::OptType::Enum(Arc::from([Arc::from("LF"), Arc::from("CRLF"), Arc::from("CR")])),
        apply super::context::format_changed;
}

fn check_encoding(value: &crate::value::Value) -> Result<(), crate::option::OptionError> {
    if let Some(name) = value.as_str()
        && named(name).is_none()
    {
        return Err(crate::option::OptionError::Invalid {
            name: Arc::from(ENCODING.name),
            message: Arc::from(format!("Unknown encoding: {name}")),
        });
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DecodeError {
    #[error("UTF-32 and cannot be edited")]
    Utf32,
    /// `at` counts bytes from the start of the file, including the BOM.
    #[error("not valid {} at byte {at}", label(encoding, false))]
    Malformed { encoding: &'static Encoding, at: usize },
    /// Buffer positions must fit in 32 bits after conversion to UTF-8.
    #[error("4 GiB or more when decoded")]
    TooLarge,
}

impl Kinded for DecodeError {
    fn kind(&self) -> ErrorKind {
        match self {
            Self::Utf32 | Self::Malformed { .. } => ErrorKind::InvalidArgument,
            Self::TooLarge => ErrorKind::TooLarge,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "{ch:?} (U+{code:04X}, at byte {at}) cannot be written in {name}",
    code = u32::from(*ch),
    name = label(encoding, false)
)]
pub struct EncodeError {
    pub encoding: &'static Encoding,
    pub ch: char,
    /// Its UTF-8 byte offset in the text after [`as_written`].
    pub at: usize,
}

impl Kinded for EncodeError {
    fn kind(&self) -> ErrorKind {
        ErrorKind::InvalidArgument
    }
}

/// On first visit, only a BOM can select UTF-16. Unmarked files must decode as UTF-8.
pub fn decode(bytes: &[u8]) -> Result<(Text, TextMeta), DecodeError> {
    decode_again(bytes, FileForm::default())
}

/// UTF-32 LE starts with the UTF-16 LE mark. A deliberate reopen can
/// still read a UTF-16 file that happens to start with a NUL.
fn mark(bytes: &[u8]) -> Result<Option<(&'static Encoding, usize)>, DecodeError> {
    if bytes.len().is_multiple_of(4)
        && (bytes.starts_with(b"\xff\xfe\0\0") || bytes.starts_with(b"\0\0\xfe\xff"))
    {
        return Err(DecodeError::Utf32);
    }
    Ok(Encoding::for_bom(bytes))
}

/// Skip an incomplete trailing character only if more bytes follow.
pub fn decode_head(bytes: &[u8], more: bool) -> Option<Cow<'_, str>> {
    let (encoding, mark) = mark(bytes).ok()?.unwrap_or((UTF_8, 0));
    let body = &bytes[mark..];
    if encoding == UTF_8 {
        return utf8_prefix(body, !more).map(Cow::Borrowed);
    }
    decode_strictly(body, encoding, mark, super::visit::MAX_TEXT_BYTES, !more)
        .ok()
        .map(Cow::Owned)
}

/// Carry an incomplete trailing character into the next part. Reject it in the last part.
pub(crate) fn utf8_prefix(bytes: &[u8], last: bool) -> Option<&str> {
    match std::str::from_utf8(bytes) {
        Ok(text) => Some(text),
        Err(err) if err.error_len().is_none() && !last => {
            std::str::from_utf8(&bytes[..err.valid_up_to()]).ok()
        }
        Err(_) => None,
    }
}

pub(crate) fn is_utf8_or_unmarked(bytes: &[u8]) -> bool {
    mark(bytes).is_ok_and(|bom| bom.is_none_or(|(encoding, _)| encoding == UTF_8))
}

pub fn decode_in(bytes: &[u8], encoding: &'static Encoding) -> Result<(Text, TextMeta), DecodeError> {
    decode_bounded(bytes, encoding, super::visit::MAX_TEXT_BYTES)
}

fn decode_bounded(
    bytes: &[u8],
    encoding: &'static Encoding,
    limit: u64,
) -> Result<(Text, TextMeta), DecodeError> {
    let bom_len = match mark(bytes) {
        Ok(Some((declared, len))) if declared == encoding => len,
        Err(DecodeError::Utf32) if encoding == UTF_16LE && bytes.starts_with(b"\xff\xfe") => 2,
        _ => 0,
    };
    let body = &bytes[bom_len..];
    let decoded = if encoding == UTF_8 {
        if body.len() as u64 >= limit {
            return Err(DecodeError::TooLarge);
        }
        Cow::Borrowed(std::str::from_utf8(body).map_err(|err| DecodeError::Malformed {
            encoding,
            at: bom_len + err.valid_up_to(),
        })?)
    } else {
        Cow::Owned(decode_strictly(body, encoding, bom_len, limit, true)?)
    };
    let meta = TextMeta {
        encoding,
        bom: bom_len > 0,
        eol: line_ending_of(&decoded),
    };
    // An LF anywhere means the file mixes endings. Keep those bytes distinct.
    let text = if meta.eol == Eol::Cr && !decoded.contains('\n') {
        Text::from(decoded.replace('\r', "\n").as_str())
    } else {
        Text::from(decoded.as_ref())
    };
    Ok((text, meta))
}

pub fn decode_again(bytes: &[u8], form: FileForm) -> Result<(Text, TextMeta), DecodeError> {
    if !form.reopened {
        mark(bytes)?;
    }
    decode_in(bytes, form.decoder(bytes))
}

fn decode_strictly(
    body: &[u8],
    encoding: &'static Encoding,
    bom_len: usize,
    limit: u64,
    last: bool,
) -> Result<String, DecodeError> {
    let mut decoder = encoding.new_decoder_without_bom_handling();
    // A decoder can require room for a whole scalar before reading its last input byte.
    let ceiling = usize::try_from(limit).unwrap_or(usize::MAX).saturating_add(4);
    let capacity = decoder
        .max_utf8_buffer_length_without_replacement(body.len())
        .unwrap_or(ceiling)
        .min(ceiling);
    let mut out = String::with_capacity(capacity);
    let (result, read) = decoder.decode_to_string_without_replacement(body, &mut out, last);
    match result {
        DecoderResult::InputEmpty if (out.len() as u64) < limit => Ok(out),
        DecoderResult::InputEmpty | DecoderResult::OutputFull => Err(DecodeError::TooLarge),
        DecoderResult::Malformed(bad, after) => Err(DecodeError::Malformed {
            encoding,
            at: bom_len + read - usize::from(bad) - usize::from(after),
        }),
    }
}

/// Keep valid UTF-8 runs and escape each remaining byte as three octal digits.
pub fn raw_view(bytes: &[u8]) -> Text {
    let mut out = String::with_capacity(bytes.len() + bytes.len() / 8);
    let mut rest = bytes;
    while !rest.is_empty() {
        match std::str::from_utf8(rest) {
            Ok(valid) => {
                out.push_str(valid);
                break;
            }
            Err(err) => {
                let (valid, after) = rest.split_at(err.valid_up_to());
                out.push_str(std::str::from_utf8(valid).unwrap_or_default());
                let bad = err.error_len().unwrap_or(after.len());
                for byte in &after[..bad] {
                    let _ = write!(out, "\\{byte:03o}");
                }
                rest = &after[bad..];
            }
        }
    }
    Text::from(out.as_str())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FileForm {
    pub meta: TextMeta,
    /// Reopening chooses a decoder. Adding a mark on save does not undo that choice.
    reopened: bool,
    encoding_chosen: bool,
    lines: LineEndings,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum LineEndings {
    #[default]
    Detected,
    /// A CRLF file had lone LFs, or a file that started with CRs also had LFs.
    Mixed,
    /// A new file switched to LF after newlines had already inserted CRLF.
    NormalizeLf,
    /// An explicit conversion takes precedence even when it kept the detected ending.
    Chosen,
}

impl From<TextMeta> for FileForm {
    fn from(meta: TextMeta) -> Self {
        Self {
            meta,
            ..Self::default()
        }
    }
}

impl FileForm {
    pub(super) fn draft(self, meta: TextMeta) -> Self {
        let mut form = Self::from(meta);
        if meta.eol == Eol::Lf && (self.meta.eol == Eol::CrLf || self.lines == LineEndings::NormalizeLf) {
            form.lines = LineEndings::NormalizeLf;
        }
        form
    }

    /// Normalize the write snapshot, leaving the editor's text, undo and selections alone.
    pub(super) fn encode(self, text: &Text) -> Result<(Bytes, Option<Text>), EncodeError> {
        if self.lines == LineEndings::NormalizeLf {
            let edits = convert_line_breaks(text, Eol::CrLf, Eol::Lf);
            if !edits.is_empty() {
                let mut written = text.clone();
                edits.apply(&mut written);
                return Ok((encode_as_is(&written, &self.meta)?, Some(written)));
            }
        }
        encode_written(text, &self.written_meta())
    }

    /// A mark on this version wins. Only an explicit choice can identify unmarked UTF-16.
    pub fn decoder(self, bytes: &[u8]) -> &'static Encoding {
        match mark(bytes).ok().flatten() {
            Some((encoding, _)) => encoding,
            None if self.reopened || !self.meta.bom => self.meta.encoding,
            None => UTF_8,
        }
    }

    /// Check the whole decoded text for mixed endings beyond the initial sample.
    pub fn read(text: &Text, meta: TextMeta) -> Self {
        let mut form = Self::from(meta);
        let mixed = match meta.eol {
            Eol::Lf => false,
            Eol::CrLf => has_lone_lf(text),
            // Only a mixed file still holds CRs after decoding.
            Eol::Cr => has_cr(text),
        };
        if mixed {
            form.lines = LineEndings::Mixed;
        }
        form
    }

    /// A further part of a stream can contain the file's first lone LF.
    pub(super) fn append(&mut self, part: &str, after_cr: bool) {
        if self.meta.eol == Eol::CrLf
            && self.lines == LineEndings::Detected
            && lone_lfs(part, after_cr).next().is_some()
        {
            self.lines = LineEndings::Mixed;
        }
    }

    pub(crate) fn cr_only(self) -> bool {
        self.meta.eol == Eol::Cr && self.lines != LineEndings::Mixed
    }

    pub fn text_eol(self) -> Eol {
        if self.cr_only() { Eol::Lf } else { self.meta.eol }
    }

    /// In a recovery copy CR means to translate logical LFs. Mixed CR files keep the
    /// original breaks in the copy, so their writer must leave LFs alone.
    pub(crate) fn recovery_meta(self) -> TextMeta {
        if self.meta.eol == Eol::Cr {
            self.written_meta()
        } else {
            self.meta
        }
    }

    pub(super) fn reread(self, text: &Text, meta: TextMeta) -> Self {
        Self {
            reopened: self.reopened && self.meta.encoding == meta.encoding,
            ..Self::read(text, meta)
        }
    }

    pub(super) fn reopened(text: &Text, meta: TextMeta) -> Self {
        Self {
            reopened: true,
            ..Self::read(text, meta)
        }
    }

    pub(super) fn chosen(self) -> bool {
        self.encoding_chosen || self.lines == LineEndings::Chosen
    }

    /// A merge can bring in other line endings after the buffer was converted.
    pub(super) fn apply_line_choice(self, text: &mut Text) {
        if self.lines == LineEndings::Chosen {
            line_break_edits(text, true, self.text_eol(), true, &CancelToken::never())
                .0
                .apply(text);
        }
    }

    /// Take each setting the disk alone changed. The line ending and its treatment travel together.
    pub(super) fn merged(mut self, base: Self, disk: Self) -> Self {
        if !self.encoding_chosen && (self.meta.encoding, self.meta.bom) == (base.meta.encoding, base.meta.bom)
        {
            self.meta.encoding = disk.meta.encoding;
            self.meta.bom = disk.meta.bom;
            self.reopened = disk.reopened;
        }
        if self.lines != LineEndings::Chosen && self.meta.eol == base.meta.eol {
            self.meta.eol = disk.meta.eol;
            self.lines = disk.lines;
        }
        self
    }

    /// Once a CRLF file loses its last lone LF, new ones follow the file's line ending.
    pub(super) fn after_save(mut self, text: &Text) -> Self {
        if (self.lines == LineEndings::Mixed && self.meta.eol == Eol::CrLf && !has_lone_lf(text))
            || (self.lines == LineEndings::NormalizeLf && !has_cr(text))
        {
            self.lines = LineEndings::Detected;
        }
        self
    }

    /// Metadata for [`encode`]. LF tells [`as_written`] to leave every line break in place.
    pub fn written_meta(self) -> TextMeta {
        let eol = if self.lines == LineEndings::Mixed {
            Eol::Lf
        } else {
            self.meta.eol
        };
        TextMeta { eol, ..self.meta }
    }
}

/// Clone the text on the editor thread in O(1) and encode large files on the CPU pool.
pub fn encode(text: &Text, meta: &TextMeta) -> Result<Bytes, EncodeError> {
    encode_written(text, meta).map(|(bytes, _)| bytes)
}

/// A byte-for-byte UTF-8 replacement can change the file's line endings.
pub(super) fn verbatim_utf8(text: &Text) -> Result<(Bytes, FileForm), EncodeError> {
    let meta = TextMeta {
        eol: line_ending(text),
        ..TextMeta::default()
    };
    Ok((encode_as_is(text, &meta)?, FileForm::read(text, meta)))
}

/// For CR-only files, undo the decoder's CR-to-LF conversion. Leave all other breaks intact.
pub fn verbatim_meta(original: &Text, meta: TextMeta) -> TextMeta {
    if meta.eol == Eol::Cr {
        FileForm::read(original, meta).written_meta()
    } else {
        TextMeta { eol: Eol::Lf, ..meta }
    }
}

/// Return a new sync base only if the text read back would differ from `text`.
pub fn encode_written(text: &Text, meta: &TextMeta) -> Result<(Bytes, Option<Text>), EncodeError> {
    let written = as_written(text, meta.eol);
    let physical = written.as_ref().unwrap_or(text);
    let bytes = encode_as_is(physical, meta)?;
    if meta.eol == Eol::Cr {
        // An edit can supply a CRLF or a bare CR. Both read back as one logical LF.
        let base = has_cr(text).then(|| Text::from(physical.rope().to_string().replace('\r', "\n").as_str()));
        return Ok((bytes, base));
    }
    Ok((bytes, written))
}

/// `None` means the breaks are already correct. CRLF conversion preserves stray CRs.
pub fn as_written(text: &Text, eol: Eol) -> Option<Text> {
    if eol == Eol::Lf {
        return None;
    }
    if eol == Eol::Cr {
        return (text.rope().len_lines() > 1).then(|| {
            let all = text.slice(0..text.len()).to_cow();
            Text::from(all.replace("\r\n", "\r").replace('\n', "\r").as_str())
        });
    }
    if !has_lone_lf(text) {
        return None;
    }
    let ending = eol.line_break();
    let mut out = String::with_capacity(text.len() + text.len() / 32);
    let mut after_cr = false;
    for chunk in text.chunks(0..text.len()) {
        let mut copied = 0;
        for at in lone_lfs(chunk, after_cr) {
            out.push_str(&chunk[copied..at]);
            out.push_str(ending);
            copied = at + 1;
        }
        out.push_str(&chunk[copied..]);
        after_cr = chunk.ends_with('\r');
    }
    Some(Text::from(out.as_str()))
}

pub fn has_cr(text: &Text) -> bool {
    text.chunks(0..text.len()).any(|part| part.contains('\r'))
}

pub fn has_lone_lf(text: &Text) -> bool {
    let mut after_cr = false;
    text.chunks(0..text.len()).any(|chunk| {
        let lone = lone_lfs(chunk, after_cr).next().is_some();
        after_cr = chunk.ends_with('\r');
        lone
    })
}

fn lone_lfs(chunk: &str, after_cr: bool) -> impl Iterator<Item = usize> + '_ {
    let bytes = chunk.as_bytes();
    chunk.match_indices('\n').map(|(at, _)| at).filter(move |&at| {
        let cr_before = if at == 0 { after_cr } else { bytes[at - 1] == b'\r' };
        !cr_before
    })
}

/// Read back and compare because encoders may silently substitute characters, such as
/// Shift JIS encoding a yen sign as a backslash.
fn encode_as_is(text: &Text, meta: &TextMeta) -> Result<Bytes, EncodeError> {
    let encoding = meta.encoding;
    if encoding == UTF_8 {
        let mut out = Vec::with_capacity(text.len() + BOM.len());
        if meta.bom {
            out.extend_from_slice(BOM);
        }
        for chunk in text.chunks(0..text.len()) {
            out.extend_from_slice(chunk.as_bytes());
        }
        return Ok(Bytes::from(out));
    }
    if encoding == UTF_16LE || encoding == UTF_16BE {
        return Ok(Bytes::from(utf16(text, meta.bom, encoding == UTF_16BE)));
    }
    let mut encoder = encoding.new_encoder();
    let mut out = Vec::with_capacity(text.len());
    let mut at = 0;
    let mut unmappable = None;
    'text: for chunk in text.chunks(0..text.len()) {
        let mut rest = chunk;
        loop {
            if let Some(more) = encoder.max_buffer_length_from_utf8_without_replacement(rest.len()) {
                out.reserve(more);
            }
            let (result, read) = encoder.encode_from_utf8_to_vec_without_replacement(rest, &mut out, false);
            match result {
                EncoderResult::InputEmpty => {
                    at += rest.len();
                    break;
                }
                EncoderResult::OutputFull => {
                    at += read;
                    rest = &rest[read..];
                }
                EncoderResult::Unmappable(_) => {
                    unmappable = Some(text.floor_char_boundary(at + read - 1));
                    break 'text;
                }
            }
        }
    }
    // Stateful encodings (ISO-2022-JP) end in their initial state.
    let _ = encoder.encode_from_utf8_to_vec_without_replacement("", &mut out, true);
    let (read_back, _) = encoding.decode_without_bom_handling(&out);
    if let Some(at) = first_difference(text, &read_back).or(unmappable) {
        let rope = text.rope();
        let ch = rope.char(rope.byte_to_char(at));
        return Err(EncodeError { encoding, ch, at });
    }
    Ok(Bytes::from(out))
}

/// Compare only the encoded prefix. The encoder reports the first unmappable character separately.
fn first_difference(text: &Text, other: &str) -> Option<usize> {
    let mut rest = other.as_bytes();
    let mut at = 0;
    for chunk in text.chunks(0..text.len()) {
        let (here, after) = rest.split_at(chunk.len().min(rest.len()));
        if let Some(i) = chunk.bytes().zip(here).position(|(a, b)| a != *b) {
            return Some(text.floor_char_boundary(at + i));
        }
        (rest, at) = (after, at + chunk.len());
    }
    None
}

/// `encoding_rs` writes UTF-8 when asked to encode UTF-16.
fn utf16(text: &Text, bom: bool, big_endian: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() * 2 + 2);
    let mut push = |unit: u16| {
        out.extend_from_slice(&if big_endian {
            unit.to_be_bytes()
        } else {
            unit.to_le_bytes()
        });
    };
    if bom {
        push(0xfeff);
    }
    for chunk in text.chunks(0..text.len()) {
        chunk.encode_utf16().for_each(&mut push);
    }
    out
}

pub fn named(name: &str) -> Option<(&'static Encoding, bool)> {
    let name = name.trim();
    let split = name
        .len()
        .checked_sub(WITH_BOM.len())
        .and_then(|at| name.split_at_checked(at));
    let (name, bom) = match split {
        Some((base, suffix)) if suffix.eq_ignore_ascii_case(WITH_BOM) => (base.trim_end(), true),
        _ => (name, false),
    };
    let label = LABELS.iter().find(|label| label.is_named(name)).or_else(|| {
        let whatwg = Encoding::for_label(name.as_bytes())?;
        label_for(whatwg)
    })?;
    if bom && !label.takes_bom() {
        return None;
    }
    // A UTF-16 file is known by its mark alone when it is read again ([`decode`]), so it always has one.
    let utf16 = label.takes_bom() && label.encoding != UTF_8;
    Some((label.encoding, bom || utf16))
}

/// Keep individual edits for cursor placement up to this many changed breaks.
/// Joining edits can remove protected spans between breaks. Keep edits separate in that case.
const MAX_EOL_EDITS: usize = 8192;

/// Only CR files treat a lone CR as a break. Change the fewest bytes at each break
/// so a cursor at the end of the line stays there.
pub fn convert_line_breaks(text: &Text, from: Eol, to: Eol) -> ChangeSet {
    line_break_edits(text, from == Eol::Cr, to, true, &CancelToken::never()).0
}

fn line_break_edits(
    text: &Text,
    lone_cr: bool,
    to: Eol,
    join: bool,
    cancel: &CancelToken,
) -> (ChangeSet, Option<ChangeSet>) {
    let all = text.slice(0..text.len()).to_cow();
    let bytes = all.as_bytes();
    // Build the position map directly. A separate range list would live
    // alongside the entire map, and every inserted CR can share one string.
    let mut fine = ChangeSet::builder(text.len());
    let cr: Arc<str> = Arc::from("\r");
    let lf: Arc<str> = Arc::from("\n");
    let mut next = 0;
    for (i, (at, _)) in all.match_indices(['\r', '\n']).enumerate() {
        if i % MAX_EOL_EDITS == 0 && cancel.is_cancelled() {
            return (ChangeSet::empty(text.len()), None);
        }
        if at < next {
            continue;
        }
        let kind = match (bytes[at], bytes.get(at + 1)) {
            (b'\r', Some(b'\n')) => Eol::CrLf,
            (b'\r', _) if lone_cr => Eol::Cr,
            (b'\r', _) => continue,
            _ => Eol::Lf,
        };
        let len = kind.line_break().len();
        next = at + len;
        let edit = match (kind, to) {
            (kind, to) if kind == to => continue,
            (Eol::Lf, Eol::CrLf) => (at..at, "\r"),
            (Eol::CrLf, Eol::Lf) => (at..at + 1, ""),
            (Eol::CrLf, Eol::Cr) => (at + 1..at + 2, ""),
            (Eol::Cr, Eol::CrLf) => (at + 1..at + 1, "\n"),
            (_, to) => (at..at + len, to.line_break()),
        };
        match edit {
            (range, "\r") => fine.replace_shared(range, &cr),
            (range, "\n") => fine.replace_shared(range, &lf),
            (range, with) => fine.replace(range, with),
        };
    }
    let fine = fine.build();
    let edits = fine.edits();
    if !join || edits.len() <= MAX_EOL_EDITS {
        return (fine, None);
    }
    let start = edits[0].at.start;
    let end = edits[edits.len() - 1].at.end;
    let mut converted = String::with_capacity(end - start + edits.len());
    let mut copied = start;
    for (i, edit) in edits.iter().enumerate() {
        if i % MAX_EOL_EDITS == 0 && cancel.is_cancelled() {
            return (ChangeSet::empty(text.len()), None);
        }
        converted.push_str(&all[copied..edit.at.start]);
        converted.push_str(&edit.text);
        copied = edit.at.end;
    }
    let mut out = ChangeSet::builder(text.len());
    out.replace(start..end, &converted);
    (out.build(), Some(fine))
}

const EOL_CHECKS: usize = 3;

fn line_ending(text: &Text) -> Eol {
    sample_endings(text.chunks(0..text.len()))
}

pub(super) fn line_ending_of(text: &str) -> Eol {
    sample_endings(std::iter::once(text))
}

/// Sample breaks, regardless of line length. Stray CRs among CRLFs count
/// as CRLF. Other mixtures fall back to LF.
fn sample_endings<'a>(chunks: impl Iterator<Item = &'a str>) -> Eol {
    let mut offset = 0;
    let mut breaks = chunks
        .flat_map(|chunk| {
            let start = offset;
            offset += chunk.len();
            let bytes = chunk.as_bytes();
            memchr::memchr2_iter(b'\n', b'\r', bytes).map(move |i| (start + i, bytes[i]))
        })
        .peekable();
    let mut seen = None;
    for _ in 0..EOL_CHECKS {
        let Some((at, byte)) = breaks.next() else {
            break;
        };
        let this = if byte == b'\n' {
            Eol::Lf
        } else if breaks.next_if_eq(&(at + 1, b'\n')).is_some() {
            Eol::CrLf
        } else {
            Eol::Cr
        };
        seen = match (seen, this) {
            (None, this) => Some(this),
            (Some(before), this) if before == this => Some(this),
            (Some(Eol::Cr), Eol::CrLf) | (Some(Eol::CrLf), Eol::Cr) => Some(Eol::CrLf),
            _ => return Eol::Lf,
        };
    }
    seen.unwrap_or(Eol::Lf)
}

pub fn new_file_meta(encoding: &str, eol: &str) -> TextMeta {
    let (encoding, bom) = named(encoding).unwrap_or((UTF_8, false));
    let eol = eol_named(eol).unwrap_or(Eol::Lf);
    TextMeta { encoding, bom, eol }
}

pub fn buffer_label(ed: &Editor, buffer: BufferId) -> Option<String> {
    let meta = ed.buffers.get(buffer)?.meta();
    Some(if is_raw(ed, buffer) {
        String::from(BINARY_LABEL)
    } else {
        label(meta.encoding, meta.bom)
    })
}

pub fn describe(ed: &Editor, buffer: BufferId) -> Option<String> {
    let meta = ed.buffers.get(buffer)?.meta();
    Some(if is_raw(ed, buffer) {
        String::from(BINARY_LABEL)
    } else {
        let encoding = label(meta.encoding, meta.bom);
        format!("{encoding}, {} line endings", eol_label(meta.eol))
    })
}

fn is_raw(ed: &Editor, buffer: BufferId) -> bool {
    sync::state(ed, buffer).is_some_and(FileSync::is_raw)
}

#[derive(Clone, Copy, Debug)]
enum Coding {
    Encoding(&'static Encoding, bool),
    LineEnding(Eol),
}

fn coding_named(name: &str) -> Option<Coding> {
    named(name)
        .map(|(encoding, bom)| Coding::Encoding(encoding, bom))
        .or_else(|| eol_named(name).map(Coding::LineEnding))
}

/// Reopening uses revert's confirmation before discarding unsaved edits.
pub async fn reopen_in(
    core: &AsyncCx,
    buffer: BufferId,
    name: &str,
    cancel: &CancelToken,
) -> Result<(), CmdError> {
    let (encoding, _) = named(name).ok_or_else(|| CmdError::user(format!("Unknown encoding: {name}")))?;
    if revert::reopen(core, buffer, encoding, cancel).await? == revert::Reverted::Reverted {
        // Report the BOM found on disk, which can differ from the typed label.
        core.update(|cx| {
            let ed = cx.editor();
            let said = buffer_label(ed, buffer).unwrap_or_else(|| label(encoding, false));
            ed.message(format!("Reopened in {said}"));
        })?;
    }
    Ok(())
}

/// A metadata change alone can require a save. Even choosing the detected ending converts
/// mixed breaks. Undo restores text but keeps the chosen ending.
pub async fn set_encoding(
    core: &AsyncCx,
    buffer: BufferId,
    name: &str,
    cancel: &CancelToken,
) -> Result<(), CmdError> {
    let coding = coding_named(name)
        .ok_or_else(|| CmdError::user(format!("Unknown encoding or line ending: {name}")))?;
    visit::wait_loaded(core, buffer, cancel).await?;
    let (raw, mut form, text, version, guarded) = core.update(|cx| {
        let ed = cx.editor();
        ed.flush(buffer);
        let b = ed
            .buffers
            .get(buffer)
            .ok_or_else(|| CmdError::user("No such buffer"))?;
        if b.is_hex() {
            return Err(revert::no_file());
        }
        Ok((
            is_raw(ed, buffer),
            b.form(),
            b.text().clone(),
            b.version(),
            b.has_span_guards(),
        ))
    })??;
    if raw {
        let Coding::Encoding(encoding, _) = coding else {
            return Err(CmdError::user(
                "The buffer shows its file's bytes raw: name the encoding to reopen it in",
            ));
        };
        revert::reopen(core, buffer, encoding, cancel).await?;
        return Ok(());
    }
    let before = form;
    let (plan, said) = match coding {
        Coding::Encoding(encoding, bom) => {
            form.reopened &= form.meta.encoding == encoding;
            form.encoding_chosen = true;
            form.meta.encoding = encoding;
            form.meta.bom = bom;
            (
                None,
                format!("The buffer is saved in {} from now on", label(encoding, bom)),
            )
        }
        Coding::LineEnding(to) => {
            form.meta.eol = to;
            form.lines = LineEndings::Chosen;
            let plan = core
                .services()
                .cpu
                .run(Prio::Interactive, cancel.clone(), move |cancel| {
                    // An explicit choice converts every break, even in a mixed file.
                    let (edits, fine) = line_break_edits(&text, true, form.text_eol(), !guarded, cancel);
                    (!edits.is_empty()).then(|| FileChange::new(&text, version, edits, fine))
                })
                .await?;
            (
                plan,
                format!(
                    "The buffer is saved with {} line endings from now on",
                    eol_label(to)
                ),
            )
        }
    };
    cancel.check()?;
    core.update(|cx| {
        let ed = cx.editor();
        ed.may_change(buffer)
            .map_err(|err| CmdError::user(err.to_string()))?;
        ed.flush(buffer);
        let changed = || CmdError::user("The buffer changed meanwhile; try again");
        let b = ed.buffers.get(buffer).ok_or_else(changed)?;
        if b.version() != version
            || b.form() != before
            || b.open_tx().is_some_and(|tx| !tx.is_empty())
            || (plan.is_some() && !guarded && b.has_span_guards())
        {
            return Err(changed());
        }
        let cr_changed = before.cr_only() != form.cr_only();
        if (before.meta != form.meta || cr_changed) && b.flags.contains(BufferFlags::READ_ONLY) {
            return Err(CmdError::user(marks::refusal(ed, buffer)));
        }
        if cr_changed {
            readonly::user_line_feeds(b).map_err(|err| CmdError::user(err.to_string()))?;
        }
        if let Some(plan) = plan {
            readonly::user_changes(ed, buffer, &plan.prepared.changes)
                .map_err(|err| CmdError::user(err.to_string()))?;
            sync::apply(cx, buffer, plan, Origin::User).map_err(|err| err.on_stale(changed))?;
        }
        let ed = cx.editor();
        if let Some(b) = ed.buffers.get_mut(buffer) {
            set_form(b, form);
        }
        ed.message(said);
        Ok(())
    })?
}

/// A recovery copy supplies both settings, including for a file that does not exist yet.
pub(crate) fn choose(b: &mut crate::Buffer, mut meta: TextMeta) {
    let mut form = b.form();
    form.reopened &= form.meta.encoding == meta.encoding;
    form.encoding_chosen = true;
    // Keep the detected label when the copy still has the file's mixed breaks.
    if form.lines == LineEndings::Mixed
        && form.recovery_meta().eol == meta.eol
        && (form.meta.eol != Eol::Cr || line_ending(b.text()) == Eol::Cr)
    {
        meta.eol = form.meta.eol;
    } else {
        form.lines = LineEndings::Chosen;
    }
    form.meta = meta;
    set_form(b, form);
}

fn set_form(b: &mut crate::Buffer, form: FileForm) {
    b.form = form;
    if let Some(sync) = b.ext.get_mut::<FileSync>() {
        sync.meta_changed = form.meta != sync.disk.meta;
    }
}

pub(crate) fn install(reg: &mut Registrar<'_>) -> Result<(), RegisterError> {
    install_options(reg)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(t: &Text) -> String {
        t.slice(0..t.len()).to_string()
    }

    #[test]
    fn a_metadata_change_supersedes_an_empty_conversion() {
        crate::files::visit::tests::with_file("convert-empty", async |t, b, _, cancel| {
            t.update(|cx| {
                cx.edit(b).unwrap().replace(5..6, "").unwrap();
                crate::edit::commit::commit_buffer(cx, b);
            });
            let held = t.hold(Prio::Interactive);
            let mut conversion = std::pin::pin!(set_encoding(&t.core, b, "CRLF", cancel));
            assert!(futures_util::poll!(&mut conversion).is_pending());
            drop(held);
            t.update(|cx| {
                cx.editor().buffers.get_mut(b).unwrap().set_meta(TextMeta {
                    bom: true,
                    ..TextMeta::default()
                })
            });
            assert!(conversion.await.is_err());
            assert!(t.read(|ed| ed.buffers.get(b).unwrap().meta().bom));
        });
    }

    #[test]
    fn distinguish_wide_marks_before_decoding() {
        for (bytes, expected) in [
            (&b"\xef\xbb\xbfA"[..], Some(UTF_8)),
            (b"\xff\xfeA\0", Some(UTF_16LE)),
            (b"\xfe\xff\0A", Some(UTF_16BE)),
            (b"\xff\xfe\0\0A\0", Some(UTF_16LE)),
            (b"\xff\xfe\0\0A\0\0\0", None),
            (b"\0\0\xfe\xff\0\0\0A", None),
        ] {
            assert_eq!(
                decode(bytes).map(|(_, m)| m.encoding),
                expected.ok_or(DecodeError::Utf32)
            );
            assert_eq!(decode_head(bytes, false).is_some(), expected.is_some());
        }
        let bytes = b"\xff\xfe\0\0A\0\0\0";
        let (text, meta) = decode_in(bytes, UTF_16LE).unwrap();
        assert_eq!(
            decode_again(bytes, FileForm::reopened(&text, meta)).unwrap().0,
            text
        );
    }

    #[test]
    fn files_round_trip_with_their_bom_and_line_endings() {
        for (bytes, encoding, bom, eol, expected) in [
            (&b"a\nb\n"[..], UTF_8, false, Eol::Lf, "a\nb\n"),
            (&b"\xef\xbb\xbfa\r\nb"[..], UTF_8, true, Eol::CrLf, "a\r\nb"),
            (&b"x\ry"[..], UTF_8, false, Eol::Cr, "x\ny"),
            (&b""[..], UTF_8, false, Eol::Lf, ""),
            (&b"\xff\xfeh\0\xe9\0\n\0"[..], UTF_16LE, true, Eol::Lf, "hé\n"),
            (&b"\xfe\xff\0h\0\xe9\0\n"[..], UTF_16BE, true, Eol::Lf, "hé\n"),
        ] {
            let (decoded, meta) = decode(bytes).unwrap();
            assert_eq!(text(&decoded), expected);
            assert_eq!(meta, TextMeta { encoding, bom, eol });
            assert_eq!(&encode(&decoded, &meta).unwrap()[..], bytes);
        }
    }

    #[test]
    fn a_mark_and_a_user_choice_read_unmarked_versions_differently() {
        let (text, meta) = decode(b"\xff\xfea\0").unwrap();
        let detected = FileForm::read(&text, meta);
        let chosen = FileForm::reopened(&text, meta);
        assert_eq!(detected.meta, chosen.meta);
        assert_ne!(detected, chosen);
        assert_eq!(detected.decoder(b"ab"), UTF_8);
        assert_eq!(chosen.decoder(b"ab"), UTF_16LE);
    }

    #[test]
    fn a_utf16_file_can_expand_past_the_buffer_limit() {
        let bytes = [0xff, 0xfe, 0, 0x4e, 0, 0x4e, 0, 0x4e];
        for limit in [3, 9] {
            assert_eq!(
                decode_bounded(&bytes, encoding_rs::UTF_16LE, limit).unwrap_err(),
                DecodeError::TooLarge
            );
        }
        assert_eq!(
            decode_bounded(&bytes, encoding_rs::UTF_16LE, 10).unwrap().0.len(),
            9
        );
    }

    #[test]
    fn other_encodings_decode_only_when_chosen() {
        let latin = b"caf\xe9\n";
        assert_eq!(
            decode(latin).unwrap_err(),
            DecodeError::Malformed {
                encoding: UTF_8,
                at: 3
            }
        );
        let (decoded, meta) = decode_in(latin, WINDOWS_1252).unwrap();
        assert_eq!(text(&decoded), "café\n");
        assert_eq!(&encode(&decoded, &meta).unwrap()[..], latin);
        let err = decode_in(b"ok\x82 \xa0", SHIFT_JIS).map(drop).unwrap_err();
        assert!(
            matches!(err, DecodeError::Malformed { at: 2, .. }),
            "a lead byte without a trail byte"
        );
        let err = decode_in(b"ok\xa0", SHIFT_JIS).map(drop).unwrap_err();
        assert!(
            matches!(err, DecodeError::Malformed { at: 2, .. }),
            "a byte that is no character"
        );
    }

    #[test]
    fn a_character_the_encoder_would_change_refuses_the_save() {
        let meta = |encoding| TextMeta {
            encoding,
            bom: false,
            eol: Eol::Lf,
        };
        for encoding in [SHIFT_JIS, EUC_JP] {
            for ch in ['\u{a5}', '\u{203e}', '\u{2212}'] {
                let err = encode(&Text::from(format!("日本{ch}100").as_str()), &meta(encoding)).unwrap_err();
                assert_eq!((err.ch, err.at), (ch, 6), "{}", encoding.name());
            }
            let err = encode(&Text::from("→é¥"), &meta(encoding)).unwrap_err();
            assert_eq!((err.ch, err.at), ('é', 3), "the first it cannot write");
        }
        for ch in ['\u{2212}', '\u{ff61}', '\u{ff9f}', '\u{e}', '\u{f}', '\u{1b}'] {
            let err = encode(&Text::from(format!("{ch}").as_str()), &meta(ISO_2022_JP)).unwrap_err();
            assert_eq!((err.ch, err.at), (ch, 0));
        }
        let err = encode(&Text::from("中\u{e78d}"), &meta(GBK)).unwrap_err();
        assert_eq!((err.ch, err.at), ('\u{e78d}', 3), "read back as U+FE10");
        let kept = Text::from("¥100 ‾ ~\\ 日本");
        let bytes = encode(&kept, &meta(ISO_2022_JP)).unwrap();
        assert_eq!(decode_in(&bytes, ISO_2022_JP).unwrap().0, kept);
    }

    #[test]
    fn typed_names_are_the_labels_and_the_whatwg_labels() {
        assert_eq!(named("windows-1252"), Some((WINDOWS_1252, false)));
        assert_eq!(named("shift_jis"), Some((SHIFT_JIS, false)));
        assert_eq!(
            named("utf-16le"),
            Some((UTF_16LE, true)),
            "UTF-16 with the mark it is read back by"
        );
        assert_eq!(named("UTF-16 BE"), Some((UTF_16BE, true)));
        assert_eq!(named("latin1"), Some((WINDOWS_1252, false)));
        assert_eq!(named(" utf-8 with bom "), Some((UTF_8, true)));
        assert_eq!(named("shift jis"), Some((SHIFT_JIS, false)), "a short label");
        for emacs in [
            "utf-8-unix",
            "utf-8-dos",
            "utf-8-mac",
            "utf-8-with-signature",
            "utf-8-bom",
            "latin-1",
            "prefer-utf-8",
        ] {
            assert_eq!(named(emacs), None, "{emacs} is Emacs' name");
        }
        assert_eq!(named("Western (Windows 1252) with BOM"), None);
        assert_eq!(named("klingon"), None);
        assert_eq!(
            ["LF", "crlf", " Cr "].map(eol_named),
            [Some(Eol::Lf), Some(Eol::CrLf), Some(Eol::Cr)]
        );
        for emacs in ["unix", "dos", "mac"] {
            assert_eq!(eol_named(emacs), None, "{emacs} is Emacs' name");
        }
        let meta = TextMeta {
            encoding: UTF_8,
            bom: true,
            eol: Eol::CrLf,
        };
        assert_eq!(new_file_meta("UTF-8 with BOM", "CRLF"), meta);
        assert_eq!(new_file_meta("nonsense", "LF"), TextMeta::default());
    }

    #[test]
    fn encodings_that_would_not_read_back_are_refused() {
        assert_eq!(
            named("iso-2022-kr"),
            None,
            "the replacement encoding writes UTF-8"
        );
        assert_eq!(named("hz-gb-2312"), None);
        assert_eq!(named("x-user-defined"), None);
        assert_eq!(
            named("utf-16be"),
            Some((UTF_16BE, true)),
            "UTF-16 is written by hand"
        );
    }

    #[test]
    fn lone_lfs_are_written_in_the_file_s_line_ending() {
        let typed = Text::from("a\r\nnew\nb\r\n");
        assert_eq!(
            as_written(&typed, Eol::Lf),
            None,
            "an LF file is written as it is"
        );
        assert_eq!(
            as_written(&typed, Eol::CrLf).map(|t| text(&t)),
            Some(String::from("a\r\nnew\r\nb\r\n"))
        );
        assert_eq!(as_written(&Text::from("a\r\n"), Eol::CrLf), None);
        assert_eq!(
            as_written(&Text::from("x\ry\n"), Eol::Cr).map(|t| text(&t)),
            Some(String::from("x\ry\r"))
        );
        let meta = TextMeta {
            encoding: UTF_8,
            bom: false,
            eol: Eol::CrLf,
        };
        assert_eq!(&encode(&typed, &meta).unwrap()[..], b"a\r\nnew\r\nb\r\n");
    }

    #[test]
    fn line_breaks_convert_to_another_line_ending() {
        let convert = |from: &str, eol: (Eol, Eol)| {
            let mut t = Text::from(from);
            convert_line_breaks(&t.clone(), eol.0, eol.1).apply(&mut t);
            text(&t)
        };
        assert_eq!(convert("a\nb\n", (Eol::Lf, Eol::CrLf)), "a\r\nb\r\n");
        assert_eq!(convert("a\r\nb\nc", (Eol::CrLf, Eol::Lf)), "a\nb\nc");
        assert_eq!(convert("a\r\nb\r\n", (Eol::CrLf, Eol::Cr)), "a\rb\r");
        assert_eq!(convert("a\rb\r", (Eol::Cr, Eol::Lf)), "a\nb\n");
        assert_eq!(convert("a\rb\r", (Eol::Cr, Eol::CrLf)), "a\r\nb\r\n");
        assert_eq!(
            convert("stray\r cr\n", (Eol::Lf, Eol::CrLf)),
            "stray\r cr\r\n",
            "a lone CR of an LF file is a character"
        );
        let lf = Text::from("a\nb\n");
        let edits = convert_line_breaks(&lf, Eol::Lf, Eol::CrLf);
        assert_eq!(
            edits.edits()[0].at,
            1..1,
            "an LF gets a CR before it: the line's end stays"
        );
        let many: String = (0..MAX_EOL_EDITS + 10).map(|i| format!("{i}\n")).collect();
        let edits = convert_line_breaks(&Text::from(many.as_str()), Eol::Lf, Eol::CrLf);
        assert_eq!(edits.edits().len(), 1, "past the cap, one edit");
        assert_eq!(convert(&many, (Eol::Lf, Eol::CrLf)), many.replace('\n', "\r\n"));
    }

    #[test]
    fn parts_decode_up_to_a_character_their_end_cuts() {
        let text = "aé日".as_bytes();
        assert_eq!(utf8_prefix(text, true), Some("aé日"));
        assert_eq!(
            utf8_prefix(&text[..2], false),
            Some("a"),
            "é cut after its first byte"
        );
        assert_eq!(
            utf8_prefix(&text[..5], false),
            Some("aé"),
            "日 cut after two of its three"
        );
        assert_eq!(
            utf8_prefix(&text[..2], true),
            None,
            "the end of the file cuts nothing"
        );
        assert_eq!(
            utf8_prefix(b"a\xffb", false),
            None,
            "a byte that never starts a character"
        );
        assert!(is_utf8_or_unmarked(b"plain") && is_utf8_or_unmarked(b"\xef\xbb\xbfutf-8"));
        assert!(!is_utf8_or_unmarked(b"\xff\xfeu\0t\0f\0"), "UTF-16 by its mark");
    }

    #[test]
    fn file_heads_strip_the_mark_and_stop_at_whole_characters() {
        for bytes in [
            &b"\xef\xbb\xbfA\xc3"[..],
            b"\xff\xfeA\0\x3d\xd8",
            b"\xfe\xff\0A\0",
        ] {
            assert_eq!(decode_head(bytes, true).as_deref(), Some("A"));
            assert_eq!(decode_head(bytes, false), None);
        }
        assert_eq!(decode_head(b"A\xff", true), None);
    }

    #[test]
    fn a_long_first_line_still_counts_its_break() {
        let text = format!("{}\r\nnext", "x".repeat(2 << 20));
        assert_eq!(decode(text.as_bytes()).unwrap().1.eol, Eol::CrLf);
    }

    #[test]
    fn line_endings_are_decided_as_emacs_decides_them() {
        let cases = [
            ("a\nb\n", Eol::Lf),
            ("a\r\nb\r\n", Eol::CrLf),
            ("x\ry", Eol::Cr),
            ("", Eol::Lf),
            ("stray\r cr\nthen lf\n", Eol::Lf),
            ("stray\r cr\r\nthen crlf\r\n", Eol::CrLf),
            ("crlf\r\nthen lf\n", Eol::Lf),
            ("a\rb\rc\rd\n", Eol::Cr),
        ];
        for (text, eol) in cases {
            assert_eq!(line_ending_of(text), eol, "{text:?}");
        }
    }
}
