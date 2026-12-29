//! The public entry point: opening an archive and reading entries out of it.

use std::{
	fmt,
	fs::File,
	io::{self, Read, Seek, SeekFrom, Write},
	path::Path,
};

use crate::{
	decompress::Decompressor,
	directory::{Directory, Entry, EntrySel},
	error::{ChmError, Result},
	format::{
		ITSF_V2_LEN, ITSF_V3_LEN, ITSP_V1_LEN, ItsfHeader, LZXC_MIN_LEN, LZXC_RESET_TABLE_LEN, SPACE_COMPRESSED,
		SPACE_UNCOMPRESSED, parse_itsf, parse_itsp, parse_lzxc_control_data, parse_lzxc_reset_table,
	},
	system::SystemInfo,
};

// Metadata paths for the MSCompressed section
const PATH_RESET_TABLE: &str =
	"::DataSpace/Storage/MSCompressed/Transform/{7FC28940-9D31-11D0-9B27-00A0C91E9C7C}/InstanceData/ResetTable";
const PATH_CONTROL_DATA: &str = "::DataSpace/Storage/MSCompressed/ControlData";
const PATH_CONTENT: &str = "::DataSpace/Storage/MSCompressed/Content";

/// How much of an uncompressed entry to read at a time.
const COPY_LEN: usize = 0x1_0000;

/// A parsed CHM archive that supports entry lookup, enumeration, and reading.
///
/// The archive is read from `R`, which is a [`File`] when it comes from [`ChmFile::open`]. Use
/// [`ChmFile::from_reader`] for anything else that can seek, such as a [`Cursor`](std::io::Cursor)
/// over bytes in memory.
pub struct ChmFile<R = File> {
	reader: R,
	len: u64,
	data_offset: u64,
	directory: Directory,
	decompressor: Option<Decompressor>,
}

impl<R> fmt::Debug for ChmFile<R> {
	fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
		f.debug_struct("ChmFile")
			.field("len", &self.len)
			.field("data_offset", &self.data_offset)
			.field("compressed", &self.decompressor.is_some())
			.finish_non_exhaustive()
	}
}

impl ChmFile {
	/// Open a CHM archive at `path`.
	///
	/// # Errors
	///
	/// Returns an error if the file cannot be opened, or any error [`ChmFile::from_reader`] would return.
	pub fn open(path: impl AsRef<Path>) -> Result<Self> {
		Self::from_reader(File::open(path)?)
	}
}

impl<R: Read + Seek> ChmFile<R> {
	/// Read a CHM archive from `reader`, which must hold it from its very start to its end.
	///
	/// Reads are few and large, so `reader` does not need buffering.
	///
	/// ```no_run
	/// # fn main() -> libchm::Result<()> {
	/// # let bytes: Vec<u8> = Vec::new();
	/// use std::io::Cursor;
	///
	/// let mut chm = libchm::ChmFile::from_reader(Cursor::new(bytes))?;
	/// let page = chm.read_path("/index.html")?;
	/// # Ok(())
	/// # }
	/// ```
	///
	/// # Errors
	///
	/// Returns an error if reading fails, the CHM header is invalid, or the directory structure or the compressed section is malformed.
	// `itsf` and `itsp` are the format's own names for the two headers.
	#[allow(clippy::similar_names)]
	pub fn from_reader(mut reader: R) -> Result<Self> {
		let len = reader.seek(SeekFrom::End(0))?;
		if len < ITSF_V2_LEN as u64 {
			return Err(ChmError::BadItsf);
		}
		// V2 headers are shorter than V3, so read whichever the file can supply and let
		// the parser decide which layout it is looking at.
		let header_len = ITSF_V3_LEN.min(usize::try_from(len).unwrap_or(usize::MAX));
		let header_bytes = read_at(&mut reader, 0, header_len)?;
		let itsf = parse_itsf(&header_bytes)?;
		let dir_bytes = read_at(&mut reader, itsf.dir_offset, ITSP_V1_LEN)?;
		let itsp = parse_itsp(&dir_bytes)?;
		let directory = Directory::new(itsf.dir_offset, &itsp);
		let decompressor = Self::load_decompressor(&mut reader, len, &itsf, &directory)?;
		Ok(Self { reader, len, data_offset: itsf.data_offset, directory, decompressor })
	}

	/// Load the `MSCompressed` decompression machinery. Returns `Ok(None)` if the file has no compressed section,
	/// and an error if it has one that is malformed.
	fn load_decompressor(reader: &mut R, len: u64, itsf: &ItsfHeader, dir: &Directory) -> Result<Option<Decompressor>> {
		// The three control entries are themselves stored uncompressed; anything else
		// means the file does not describe a section we can decode.
		let (Some(rt_entry), Some(cn_entry), Some(lzxc_entry)) = (
			find_uncompressed(reader, dir, PATH_RESET_TABLE)?,
			find_uncompressed(reader, dir, PATH_CONTENT)?,
			find_uncompressed(reader, dir, PATH_CONTROL_DATA)?,
		) else {
			return Ok(None);
		};
		// Both control structures have a fixed layout, so read exactly what the parsers
		// need rather than trusting the stored entry length as an allocation size.
		if rt_entry.length < LZXC_RESET_TABLE_LEN as u64 {
			return Err(ChmError::BadResetTable);
		}
		if lzxc_entry.length < LZXC_MIN_LEN as u64 {
			return Err(ChmError::BadLzxc);
		}
		// The reset table's stored length is what bounds the block offsets read into memory
		// below, so it must describe bytes the file actually holds, as `read` requires of
		// any uncompressed entry. Otherwise a corrupt length lets the block count request a
		// buffer of tens of gigabytes.
		let rt_start = itsf.data_offset.checked_add(rt_entry.start).ok_or(ChmError::Overflow)?;
		if rt_start.checked_add(rt_entry.length).ok_or(ChmError::Overflow)? > len {
			return Err(ChmError::BadResetTable);
		}
		let rt_buf = read_at(reader, rt_start, LZXC_RESET_TABLE_LEN)?;
		let reset_table = parse_lzxc_reset_table(&rt_buf)?;
		let lzxc_start = itsf.data_offset.checked_add(lzxc_entry.start).ok_or(ChmError::Overflow)?;
		let lzxc_buf = read_at(reader, lzxc_start, LZXC_MIN_LEN)?;
		let ctl = parse_lzxc_control_data(&lzxc_buf)?;
		let cn_start = itsf.data_offset.checked_add(cn_entry.start).ok_or(ChmError::Overflow)?;
		let decomp = Decompressor::new(reader, len, cn_start, rt_start, rt_entry.length, &reset_table, &ctl)?;
		Ok(Some(decomp))
	}

	/// Find an entry by path (case-insensitive).
	///
	/// # Errors
	///
	/// Returns [`ChmError::NotFound`] if no entry with that path exists.
	pub fn find(&mut self, path: &str) -> Result<Entry> {
		self.directory.find(&mut self.reader, path)
	}

	/// Read an entire entry into memory.
	///
	/// # Errors
	///
	/// Returns an error if the entry is compressed and compression is unavailable, or if an I/O or decompression error occurs.
	pub fn read(&mut self, entry: &Entry) -> Result<Vec<u8>> {
		// The length is only what the archive claims, so grow as data arrives instead of reserving
		// it, and report a refused allocation, which would otherwise abort the process.
		let mut contents = Vec::new();
		self.read_chunks(entry, |chunk| {
			contents.try_reserve(chunk.len()).map_err(io::Error::from)?;
			contents.extend_from_slice(chunk);
			Ok(())
		})?;
		Ok(contents)
	}

	/// Pass an entry's contents to `sink`, a piece at a time and in order.
	fn read_chunks(&mut self, entry: &Entry, mut sink: impl FnMut(&[u8]) -> Result<()>) -> Result<()> {
		if entry.length == 0 {
			return Ok(());
		}
		match entry.space {
			SPACE_UNCOMPRESSED => {
				let offset = self.data_offset.checked_add(entry.start).ok_or(ChmError::Overflow)?;
				let end = offset.checked_add(entry.length).ok_or(ChmError::Overflow)?;
				if end > self.len {
					return Err(ChmError::EntryOutOfBounds);
				}
				self.reader.seek(SeekFrom::Start(offset))?;
				let mut remaining = entry.length;
				let mut buf = vec![0u8; usize::try_from(remaining).map_or(COPY_LEN, |len| len.min(COPY_LEN))];
				while remaining > 0 {
					let len = usize::try_from(remaining).map_or(buf.len(), |len| len.min(buf.len()));
					self.reader.read_exact(&mut buf[..len])?;
					sink(&buf[..len])?;
					remaining -= len as u64;
				}
				Ok(())
			}
			SPACE_COMPRESSED => {
				let decomp = self.decompressor.as_mut().ok_or(ChmError::NoCompression)?;
				decomp.read(&mut self.reader, entry.start, entry.length, sink)
			}
			space => Err(ChmError::UnknownSection(space)),
		}
	}

	/// Write an entry's contents to `writer` as they are read, without holding them all in
	/// memory. Returns how many bytes that was, which is the entry's length.
	///
	/// # Errors
	///
	/// Returns any error [`ChmFile::read`] would return, or an error from `writer`. By then,
	/// part of the entry may have been written.
	pub fn read_to(&mut self, entry: &Entry, mut writer: impl Write) -> Result<u64> {
		self.read_chunks(entry, |chunk| Ok(writer.write_all(chunk)?))?;
		Ok(entry.length)
	}

	/// Look up `path` and read its contents in one step.
	///
	/// # Errors
	///
	/// Returns [`ChmError::NotFound`] if no entry with that path exists, or any error
	/// [`ChmFile::read`] would return.
	pub fn read_path(&mut self, path: &str) -> Result<Vec<u8>> {
		let entry = self.find(path)?;
		self.read(&entry)
	}

	/// Enumerate all entries matching `sel`.
	///
	/// # Errors
	///
	/// Returns an error if the directory structure cannot be read.
	pub fn entries(&mut self, sel: EntrySel) -> Result<Vec<Entry>> {
		self.directory.enumerate(&mut self.reader, None, sel)
	}

	/// Enumerate the entries of the directory `dir` and everything below it, matching `sel`.
	///
	/// `/images` and `/images/` mean the same, and include the entry of the directory itself if
	/// the archive has one. A partial name such as `/ima` matches nothing, and an empty `dir`
	/// matches everything.
	///
	/// # Errors
	///
	/// Returns an error if the directory structure cannot be read.
	pub fn entries_in(&mut self, dir: &str, sel: EntrySel) -> Result<Vec<Entry>> {
		self.directory.enumerate(&mut self.reader, Some(dir), sel)
	}

	/// Read what the archive says about itself, such as its title and language.
	///
	/// # Errors
	///
	/// Returns [`ChmError::NotFound`] if the archive has no `/#SYSTEM` file, or any error
	/// [`ChmFile::read`] would return.
	pub fn system(&mut self) -> Result<SystemInfo> {
		Ok(SystemInfo::parse(&self.read_path("/#SYSTEM")?))
	}

	/// Whether the archive has an `MSCompressed` section.
	///
	/// When this is `false`, reading an entry stored in that section fails with
	/// [`ChmError::NoCompression`].
	#[must_use]
	pub const fn has_compression(&self) -> bool {
		self.decompressor.is_some()
	}
}

/// Look up `path`, treating both a missing entry and a compressed one as "absent".
///
/// The `MSCompressed` control entries must be stored uncompressed, since they are what
/// tells us how to decompress everything else.
fn find_uncompressed<R: Read + Seek>(reader: &mut R, dir: &Directory, path: &str) -> Result<Option<Entry>> {
	match dir.find(reader, path) {
		Ok(entry) => Ok((entry.space == SPACE_UNCOMPRESSED).then_some(entry)),
		Err(ChmError::NotFound(_)) => Ok(None),
		Err(e) => Err(e),
	}
}

fn read_at<R: Read + Seek>(reader: &mut R, offset: u64, len: usize) -> Result<Vec<u8>> {
	let mut buf = vec![0u8; len];
	reader.seek(SeekFrom::Start(offset))?;
	reader.read_exact(&mut buf)?;
	Ok(buf)
}

#[cfg(test)]
mod tests {
	#![allow(clippy::cast_possible_truncation)]

	use std::io::Cursor;

	use super::*;
	use crate::format::{ITSP_V1_LEN, PMGL_HEADER_LEN};

	const BLOCK_LEN: usize = 0x200;
	const CONTROL_DATA_AT: u64 = 0;
	const RESET_TABLE_AT: u64 = LZXC_MIN_LEN as u64;
	/// Past the reset table and the one block offset that follows it.
	const CONTENT_AT: u64 = RESET_TABLE_AT + LZXC_RESET_TABLE_LEN as u64 + 8;

	/// Append `value` as a cword: big-endian base 128, high bit set on all but the last byte.
	fn push_cword(out: &mut Vec<u8>, mut value: u64) {
		let mut groups = vec![(value & 0x7f) as u8];
		value >>= 7;
		while value != 0 {
			groups.push((value & 0x7f) as u8 | 0x80);
			value >>= 7;
		}
		out.extend(groups.iter().rev());
	}

	fn push_entry(out: &mut Vec<u8>, path: &str, start: u64, length: u64) {
		push_cword(out, path.len() as u64);
		out.extend_from_slice(path.as_bytes());
		push_cword(out, u64::from(SPACE_UNCOMPRESSED));
		push_cword(out, start);
		push_cword(out, length);
	}

	/// A CHM whose only contents are the `MSCompressed` control entries: control data, then
	/// a reset table claiming `block_count` blocks with `reset_table_len` as its stored
	/// length, then an empty compressed stream. `control_data_at` and `content_at` are the
	/// stored starts of those two entries, which need not be where the data really is.
	// `itsf` and `itsp` are the format's own names for the two headers.
	#[allow(clippy::similar_names)]
	fn control_entries_only(block_count: u32, reset_table_len: u64, control_data_at: u64, content_at: u64) -> Vec<u8> {
		let dir_offset = ITSF_V3_LEN;
		let data_offset = dir_offset + ITSP_V1_LEN + BLOCK_LEN;

		let mut itsf = vec![0u8; ITSF_V3_LEN];
		itsf[0..4].copy_from_slice(b"ITSF");
		itsf[4..8].copy_from_slice(&3u32.to_le_bytes());
		itsf[8..12].copy_from_slice(&(ITSF_V3_LEN as u32).to_le_bytes());
		itsf[0x48..0x50].copy_from_slice(&(dir_offset as u64).to_le_bytes());
		itsf[0x50..0x58].copy_from_slice(&((ITSP_V1_LEN + BLOCK_LEN) as u64).to_le_bytes());
		itsf[0x58..0x60].copy_from_slice(&(data_offset as u64).to_le_bytes());

		let mut itsp = vec![0u8; ITSP_V1_LEN];
		itsp[0..4].copy_from_slice(b"ITSP");
		itsp[4..8].copy_from_slice(&1u32.to_le_bytes());
		itsp[8..12].copy_from_slice(&(ITSP_V1_LEN as u32).to_le_bytes());
		itsp[0x10..0x14].copy_from_slice(&(BLOCK_LEN as u32).to_le_bytes());
		itsp[0x1c..0x20].copy_from_slice(&(-1i32).to_le_bytes());
		itsp[0x20..0x24].copy_from_slice(&0i32.to_le_bytes());

		let mut data = vec![0u8; LZXC_MIN_LEN];
		data[4..8].copy_from_slice(b"LZXC");
		data[8..12].copy_from_slice(&2u32.to_le_bytes());
		data[0x0c..0x10].copy_from_slice(&2u32.to_le_bytes());
		data[0x10..0x14].copy_from_slice(&2u32.to_le_bytes());
		data[0x14..0x18].copy_from_slice(&1u32.to_le_bytes());
		let mut reset_table = vec![0u8; LZXC_RESET_TABLE_LEN];
		reset_table[0..4].copy_from_slice(&2u32.to_le_bytes());
		reset_table[4..8].copy_from_slice(&block_count.to_le_bytes());
		reset_table[0x0c..0x10].copy_from_slice(&(LZXC_RESET_TABLE_LEN as u32).to_le_bytes());
		reset_table[0x20..0x28].copy_from_slice(&0x8000u64.to_le_bytes());
		data.extend_from_slice(&reset_table);
		// The offset of the first block, which starts the stream.
		data.extend_from_slice(&0u64.to_le_bytes());

		let mut entries = Vec::new();
		push_entry(&mut entries, PATH_CONTENT, content_at, 0);
		push_entry(&mut entries, PATH_CONTROL_DATA, control_data_at, LZXC_MIN_LEN as u64);
		push_entry(&mut entries, PATH_RESET_TABLE, RESET_TABLE_AT, reset_table_len);
		let mut pmgl = vec![0u8; BLOCK_LEN];
		pmgl[0..4].copy_from_slice(b"PMGL");
		pmgl[4..8].copy_from_slice(&((BLOCK_LEN - PMGL_HEADER_LEN - entries.len()) as u32).to_le_bytes());
		pmgl[0x10..0x14].copy_from_slice(&(-1i32).to_le_bytes());
		pmgl[PMGL_HEADER_LEN..PMGL_HEADER_LEN + entries.len()].copy_from_slice(&entries);

		[itsf, itsp, pmgl, data].concat()
	}

	#[test]
	fn control_entries_inside_the_file_load_the_decompressor() {
		let len = (LZXC_RESET_TABLE_LEN + 8) as u64;
		let chm = ChmFile::from_reader(Cursor::new(control_entries_only(1, len, CONTROL_DATA_AT, CONTENT_AT))).unwrap();
		assert!(chm.has_compression());
	}

	#[test]
	fn reset_table_running_past_the_file_end_is_refused() {
		// u32::MAX blocks need 32 GiB of offsets, which a stored length of 1 TiB would
		// allow; the file holds a few hundred bytes.
		let bytes = control_entries_only(u32::MAX, 1 << 40, CONTROL_DATA_AT, CONTENT_AT);
		assert!(matches!(ChmFile::from_reader(Cursor::new(bytes)), Err(ChmError::BadResetTable)));
	}

	#[test]
	fn control_data_start_that_overflows_is_refused() {
		let len = (LZXC_RESET_TABLE_LEN + 8) as u64;
		let bytes = control_entries_only(1, len, u64::MAX, CONTENT_AT);
		assert!(matches!(ChmFile::from_reader(Cursor::new(bytes)), Err(ChmError::Overflow)));
	}

	#[test]
	fn content_start_that_overflows_is_refused() {
		let len = (LZXC_RESET_TABLE_LEN + 8) as u64;
		let bytes = control_entries_only(1, len, CONTROL_DATA_AT, u64::MAX);
		assert!(matches!(ChmFile::from_reader(Cursor::new(bytes)), Err(ChmError::Overflow)));
	}

	#[test]
	fn malformed_control_data_is_reported_when_opening() {
		let len = (LZXC_RESET_TABLE_LEN + 8) as u64;
		let mut bytes = control_entries_only(1, len, CONTROL_DATA_AT, CONTENT_AT);
		let signature = bytes.windows(4).position(|w| w == b"LZXC").unwrap();
		bytes[signature] = b'X';
		assert!(matches!(ChmFile::from_reader(Cursor::new(bytes)), Err(ChmError::BadLzxc)));
	}

	#[test]
	fn an_entry_that_cannot_be_located_says_why() {
		let len = (LZXC_RESET_TABLE_LEN + 8) as u64;
		let bytes = control_entries_only(1, len, CONTROL_DATA_AT, CONTENT_AT);
		let mut chm = ChmFile::from_reader(Cursor::new(bytes)).unwrap();
		let mut entry = chm.find(PATH_CONTROL_DATA).unwrap();
		entry.length = 1 << 20;
		assert!(matches!(chm.read(&entry), Err(ChmError::EntryOutOfBounds)));
		entry.space = SPACE_COMPRESSED;
		assert!(matches!(chm.read(&entry), Err(ChmError::EntryOutOfBounds)));
		entry.space = 2;
		assert!(matches!(chm.read(&entry), Err(ChmError::UnknownSection(2))));
	}

	#[test]
	fn read_and_read_to_give_the_same_bytes() {
		let len = (LZXC_RESET_TABLE_LEN + 8) as u64;
		let mut bytes = control_entries_only(1, len, CONTROL_DATA_AT, CONTENT_AT);
		// Enough data after the archive proper for an entry that takes several pieces to copy.
		bytes.extend((0..COPY_LEN * 2 + 5).map(|i| i as u8));
		let mut chm = ChmFile::from_reader(Cursor::new(&bytes)).unwrap();
		let mut entry = chm.find(PATH_CONTROL_DATA).unwrap();
		entry.start = CONTENT_AT;
		entry.length = (COPY_LEN * 2 + 5) as u64;
		let contents = chm.read(&entry).unwrap();
		assert_eq!(contents, bytes[bytes.len() - contents.len()..]);
		let mut written = Vec::new();
		assert_eq!(chm.read_to(&entry, &mut written).unwrap(), entry.length);
		assert_eq!(written, contents);
	}

	#[test]
	fn a_claimed_length_is_not_reserved_up_front() {
		// Half a million empty 2 MiB blocks claim 1 TiB. Reserving that would abort the process
		// rather than return, so the first block must be what fails.
		let len = (LZXC_RESET_TABLE_LEN + 8) as u64;
		let mut chm =
			ChmFile::from_reader(Cursor::new(control_entries_only(1, len, CONTROL_DATA_AT, CONTENT_AT))).unwrap();
		chm.decompressor = Some(Decompressor::with_empty_blocks(1 << 19, 1 << 21));
		let mut entry = chm.find(PATH_CONTROL_DATA).unwrap();
		(entry.space, entry.start, entry.length) = (SPACE_COMPRESSED, 0, 1 << 40);
		assert!(matches!(chm.read(&entry), Err(ChmError::Lzx(_))));
	}

	#[test]
	fn blocks_that_are_not_one_frame_long_are_refused() {
		let len = (LZXC_RESET_TABLE_LEN + 8) as u64;
		let mut bytes = control_entries_only(1, len, CONTROL_DATA_AT, CONTENT_AT);
		let block_len = bytes.len() - 8 - LZXC_RESET_TABLE_LEN + 0x20;
		bytes[block_len..block_len + 8].copy_from_slice(&0x1_0000u64.to_le_bytes());
		assert!(matches!(ChmFile::from_reader(Cursor::new(bytes)), Err(ChmError::BadResetTable)));
	}
}
