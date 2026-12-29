//! The `/#SYSTEM` file, in which the compiler records what the archive is about: a version
//! number, then records that are each a code, a length, and that many bytes.

#[cfg(feature = "encoding_rs")]
use std::borrow::Cow;

#[cfg(feature = "encoding_rs")]
use encoding_rs::Encoding;

const CONTENTS_FILE: u16 = 0;
const INDEX_FILE: u16 = 1;
const DEFAULT_TOPIC: u16 = 2;
const TITLE: u16 = 3;
const LANGUAGE: u16 = 4;

/// The version number that comes before the first record.
const VERSION_LEN: usize = 4;

/// What an archive says about itself, from [`ChmFile::system`](crate::ChmFile::system).
///
/// Text is stored in the legacy code page of the archive's language, so the methods ending in
/// `_bytes` return it untouched. The `encoding_rs` feature adds ones that decode it.
///
/// Paths are stored without the leading `/` that [`ChmFile::find`](crate::ChmFile::find) needs.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub struct SystemInfo {
	contents_file: Option<Vec<u8>>,
	index_file: Option<Vec<u8>>,
	default_topic: Option<Vec<u8>>,
	title: Option<Vec<u8>>,
	language: Option<u32>,
}

impl SystemInfo {
	/// Collect the records of interest. One that runs past the end stops the reading, but what
	/// came before it is kept.
	pub(crate) fn parse(data: &[u8]) -> Self {
		let mut info = Self::default();
		let mut rest = data.get(VERSION_LEN..).unwrap_or_default();
		while let Some((&[code_low, code_high, len_low, len_high], after)) = rest.split_first_chunk() {
			let len = usize::from(u16::from_le_bytes([len_low, len_high]));
			let Some((value, next)) = after.split_at_checked(len) else { break };
			match u16::from_le_bytes([code_low, code_high]) {
				CONTENTS_FILE => info.contents_file = text(value),
				INDEX_FILE => info.index_file = text(value),
				DEFAULT_TOPIC => info.default_topic = text(value),
				TITLE => info.title = text(value),
				LANGUAGE => {
					info.language = value.first_chunk().map(|id| u32::from_le_bytes(*id)).filter(|&id| id != 0);
				}
				_ => {}
			}
			rest = next;
		}
		info
	}

	/// The title of the archive, in its own code page.
	#[must_use]
	pub fn title_bytes(&self) -> Option<&[u8]> {
		self.title.as_deref()
	}

	/// The path of the page to show first, in the archive's own code page.
	#[must_use]
	pub fn default_topic_bytes(&self) -> Option<&[u8]> {
		self.default_topic.as_deref()
	}

	/// The path of the table of contents (`.hhc`), in the archive's own code page.
	///
	/// Many archives that have one leave this out.
	#[must_use]
	pub fn contents_file_bytes(&self) -> Option<&[u8]> {
		self.contents_file.as_deref()
	}

	/// The path of the index (`.hhk`), in the archive's own code page.
	///
	/// Many archives that have one leave this out.
	#[must_use]
	pub fn index_file_bytes(&self) -> Option<&[u8]> {
		self.index_file.as_deref()
	}

	/// The Windows language identifier (LCID) of the archive, such as `0x0409` for US English.
	#[must_use]
	pub const fn language(&self) -> Option<u32> {
		self.language
	}
}

/// Decoded text. A value that is valid UTF-8 is taken as such; anything else is read in
/// [`encoding`](Self::encoding), or in windows-1252 when that is unknown.
#[cfg(feature = "encoding_rs")]
impl SystemInfo {
	/// The code page that goes with [`language`](Self::language).
	///
	/// Pages usually use it too unless they declare their own. Be wary of `windows-1252`, though:
	/// many archives in other languages were compiled with the language left at English.
	#[must_use]
	pub fn encoding(&self) -> Option<&'static Encoding> {
		self.language.and_then(encoding_for_language)
	}

	/// The title of the archive.
	#[must_use]
	pub fn title(&self) -> Option<Cow<'_, str>> {
		self.decode(self.title_bytes())
	}

	/// The path of the page to show first.
	#[must_use]
	pub fn default_topic(&self) -> Option<Cow<'_, str>> {
		self.decode(self.default_topic_bytes())
	}

	/// The path of the table of contents (`.hhc`).
	///
	/// Many archives that have one leave this out.
	#[must_use]
	pub fn contents_file(&self) -> Option<Cow<'_, str>> {
		self.decode(self.contents_file_bytes())
	}

	/// The path of the index (`.hhk`).
	///
	/// Many archives that have one leave this out.
	#[must_use]
	pub fn index_file(&self) -> Option<Cow<'_, str>> {
		self.decode(self.index_file_bytes())
	}

	fn decode<'a>(&self, bytes: Option<&'a [u8]>) -> Option<Cow<'a, str>> {
		let bytes = bytes?;
		Some(str::from_utf8(bytes).map_or_else(
			|_| self.encoding().unwrap_or(encoding_rs::WINDOWS_1252).decode_without_bom_handling(bytes).0,
			Cow::Borrowed,
		))
	}
}

/// A string value up to its terminator, or `None` if that leaves nothing.
fn text(value: &[u8]) -> Option<Vec<u8>> {
	let text = value.split(|&b| b == 0).next()?;
	(!text.is_empty()).then(|| text.to_vec())
}

/// The ANSI code page Windows uses for a language identifier.
///
/// The low ten bits are the language and the rest its variant, which matters only where a
/// language is written in more than one script.
#[cfg(feature = "encoding_rs")]
fn encoding_for_language(id: u32) -> Option<&'static Encoding> {
	Some(match (id & 0x3FF, id >> 10) {
		// Chinese: Taiwan, Hong Kong, Macau, and the neutral traditional identifier.
		(0x04, 0x01 | 0x03 | 0x05 | 0x1F) => encoding_rs::BIG5,
		(0x04, _) => encoding_rs::GBK,
		(0x11, _) => encoding_rs::SHIFT_JIS,
		(0x12, _) => encoding_rs::EUC_KR,
		(0x1E, _) => encoding_rs::WINDOWS_874,
		// Serbian and Bosnian, Azeri, and Uzbek in Cyrillic, which are otherwise Latin.
		(0x1A, 0x03 | 0x07 | 0x08 | 0x0A | 0x0C | 0x19 | 0x1B) | (0x2C, 0x02 | 0x1D) | (0x43, 0x02 | 0x1E) => {
			encoding_rs::WINDOWS_1251
		}
		(0x02 | 0x19 | 0x22 | 0x23 | 0x28 | 0x2F | 0x3F | 0x40 | 0x44 | 0x6D | 0x85, _)
		| (0x50, 0x00 | 0x01 | 0x1E) => encoding_rs::WINDOWS_1251,
		(0x05 | 0x0E | 0x15 | 0x18 | 0x1A | 0x1B | 0x1C | 0x24 | 0x42, _) => encoding_rs::WINDOWS_1250,
		(0x08, _) => encoding_rs::WINDOWS_1253,
		(0x1F | 0x2C | 0x43, _) => encoding_rs::WINDOWS_1254,
		(0x0D, _) => encoding_rs::WINDOWS_1255,
		(0x01 | 0x20 | 0x29, _) => encoding_rs::WINDOWS_1256,
		(0x25..=0x27, _) => encoding_rs::WINDOWS_1257,
		(0x2A, _) => encoding_rs::WINDOWS_1258,
		(
			0x03
			| 0x06
			| 0x07
			| 0x09..=0x0C
			| 0x0F
			| 0x10
			| 0x13
			| 0x14
			| 0x16
			| 0x17
			| 0x1D
			| 0x21
			| 0x2D
			| 0x2E
			| 0x34..=0x36
			| 0x38
			| 0x3B
			| 0x3E
			| 0x41
			| 0x52
			| 0x56
			| 0x62
			| 0x64
			| 0x6E
			| 0x6F
			| 0x7E,
			_,
		) => encoding_rs::WINDOWS_1252,
		_ => return None,
	})
}

#[cfg(test)]
mod tests {
	use super::*;

	fn system(records: &[(u16, &[u8])]) -> Vec<u8> {
		let mut data = 3u32.to_le_bytes().to_vec();
		for (code, value) in records {
			data.extend_from_slice(&code.to_le_bytes());
			data.extend_from_slice(&u16::try_from(value.len()).unwrap().to_le_bytes());
			data.extend_from_slice(value);
		}
		data
	}

	#[test]
	fn records_are_read_up_to_their_terminator() {
		let info = SystemInfo::parse(&system(&[
			(10, &[1, 2, 3, 4]),
			(TITLE, b"Help\0junk"),
			(CONTENTS_FILE, b"toc.hhc\0"),
			(INDEX_FILE, b"index.hhk"),
			(DEFAULT_TOPIC, b"\0"),
			(LANGUAGE, &[0x19, 0x04, 0, 0, 1, 0, 0, 0]),
		]));
		assert_eq!(info.title_bytes(), Some(&b"Help"[..]));
		assert_eq!(info.contents_file_bytes(), Some(&b"toc.hhc"[..]));
		assert_eq!(info.index_file_bytes(), Some(&b"index.hhk"[..]));
		assert_eq!(info.default_topic_bytes(), None);
		assert_eq!(info.language(), Some(0x0419));
	}

	#[test]
	fn damaged_records_do_not_lose_the_ones_before_them() {
		let whole = system(&[(TITLE, b"Help\0"), (DEFAULT_TOPIC, b"a.htm\0")]);
		assert_eq!(SystemInfo::parse(&whole[..whole.len() - 1]).title_bytes(), Some(&b"Help"[..]));
		assert_eq!(SystemInfo::parse(&system(&[(LANGUAGE, &[9, 4])])).language(), None);
		assert_eq!(SystemInfo::parse(&system(&[(LANGUAGE, &[0; 4])])).language(), None);
		for len in 0..8 {
			assert_eq!(SystemInfo::parse(&whole[..len]), SystemInfo::default());
		}
	}

	#[cfg(feature = "encoding_rs")]
	#[test]
	fn text_is_decoded_by_language_unless_it_is_utf8() {
		let title = |language: u32, title: &[u8]| {
			let info = SystemInfo::parse(&system(&[(TITLE, title), (LANGUAGE, &language.to_le_bytes())]));
			info.title().unwrap().into_owned()
		};
		assert_eq!(title(0x0419, b"\xCF\xF0\xE8\xE2\xE5\xF2"), "Привет");
		assert_eq!(title(0x0411, b"\x93\xFA\x96\x7B"), "日本");
		assert_eq!(title(0x0419, "日本".as_bytes()), "日本");
		assert_eq!(title(0, b"Syst\xE8me"), "Système");
	}

	#[cfg(feature = "encoding_rs")]
	#[test]
	fn languages_map_to_the_code_page_windows_gives_them() {
		let name = |id| encoding_for_language(id).map(Encoding::name);
		for (id, expected) in [
			(0x0009, "windows-1252"),
			(0x0409, "windows-1252"),
			(0x0405, "windows-1250"),
			(0x081A, "windows-1250"),
			(0x0C1A, "windows-1251"),
			(0x0419, "windows-1251"),
			(0x0408, "windows-1253"),
			(0x041F, "windows-1254"),
			(0x040D, "windows-1255"),
			(0x0401, "windows-1256"),
			(0x0427, "windows-1257"),
			(0x042A, "windows-1258"),
			(0x041E, "windows-874"),
			(0x0411, "Shift_JIS"),
			(0x0412, "EUC-KR"),
			(0x0804, "GBK"),
			(0x0404, "Big5"),
		] {
			assert_eq!(name(id), Some(expected), "{id:#06x}");
		}
		// Hindi never had an ANSI code page.
		assert_eq!(name(0x0439), None);
	}
}
