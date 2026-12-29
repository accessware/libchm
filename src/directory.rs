//! The CHM directory: a B-tree of PMGI index blocks over a linked list of PMGL leaf
//! blocks, each holding length-prefixed entries sorted by path.

use std::{
	cmp::Ordering,
	collections::HashSet,
	io::{Read, Seek, SeekFrom},
};

use bitflags::bitflags;

use crate::{
	error::{ChmError, Result},
	format::{
		ItspHeader, PMGI_HEADER_LEN, PMGL_HEADER_LEN, PmglEntry, SPACE_COMPRESSED, parse_pmgi, parse_pmgi_entry,
		parse_pmgl, parse_pmgl_entry,
	},
};

/// Deepest PMGI index chain that will be followed before declaring the tree malformed.
///
/// Real directories are two or three levels deep; the limit only exists so a block that
/// points back at itself cannot spin forever.
const MAX_INDEX_DEPTH: u32 = 64;

bitflags! {
	/// Filter flags for CHM entry enumeration.
	///
	/// `NORMAL`, `SPECIAL` and `META` select by category, `FILES` and `DIRS` by kind. Flags of
	/// one sort widen the selection and the two sorts narrow each other, so `NORMAL | FILES`
	/// is ordinary files. Naming no flag of a sort leaves it open: `NORMAL` alone is ordinary
	/// files and directories, and an empty selector is everything.
	#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
	pub struct EntrySel: u8 {
		/// Paths starting with `/` but not `/#` or `/$`.
		const NORMAL  = 0x01;
		/// Paths starting with `/#` or `/$`.
		const SPECIAL = 0x02;
		/// Paths not starting with `/` (internal metadata).
		const META    = 0x04;
		/// Non-directory entries (path does not end with `/`).
		const FILES   = 0x08;
		/// Directory entries (path ends with `/`).
		const DIRS    = 0x10;
		/// All entries.
		const ALL     = 0x1F;
	}
}

/// Whether an [`Entry`] is a file or a directory, based on whether its path ends with `/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EntryKind {
	/// A regular file entry.
	File,
	/// A directory entry (its path ends with `/`).
	Dir,
}

/// Which part of the CHM namespace an [`Entry`] belongs to, based on its path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EntryCategory {
	/// A user-visible entry: path starts with `/` but not `/#` or `/$`.
	Normal,
	/// A special entry: path starts with `/#` or `/$`.
	Special,
	/// An internal metadata entry: path does not start with `/`.
	Meta,
}

/// A single entry in a CHM archive's directory.
///
/// It borrows nothing, so it can be kept, sent to another thread, or read through another
/// [`ChmFile`](crate::ChmFile) opened on the same archive.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Entry {
	pub(crate) path: String,
	pub(crate) length: u64,
	pub(crate) start: u64,
	pub(crate) space: u8,
	kind: EntryKind,
	category: EntryCategory,
}

impl EntrySel {
	const CATEGORIES: Self = Self::NORMAL.union(Self::SPECIAL).union(Self::META);
	const KINDS: Self = Self::FILES.union(Self::DIRS);

	/// Whether `entry` is one this selects.
	#[must_use]
	pub const fn matches(self, entry: &Entry) -> bool {
		let bits = entry.sel_bits();
		(self.intersects(bits.intersection(Self::CATEGORIES)) || !self.intersects(Self::CATEGORIES))
			&& (self.intersects(bits.intersection(Self::KINDS)) || !self.intersects(Self::KINDS))
	}
}

impl Entry {
	fn from_pmgl(e: PmglEntry) -> Self {
		let kind = classify_kind(&e.path);
		let category = classify_category(&e.path);
		Self { path: e.path, length: e.length, start: e.start, space: e.space, kind, category }
	}

	/// The entry's path within the archive, as stored in the directory. Anything in it that is not
	/// UTF-8 is replaced with U+FFFD.
	#[must_use]
	pub fn path(&self) -> &str {
		&self.path
	}

	/// Take the entry's path, avoiding a copy when the rest of the entry is no longer needed.
	#[must_use]
	pub fn into_path(self) -> String {
		self.path
	}

	/// The entry's uncompressed length in bytes, as the archive states it.
	///
	/// This is not checked against the data until the entry is read, so do not allocate by it
	/// when the archive is untrusted.
	#[must_use]
	pub const fn length(&self) -> u64 {
		self.length
	}

	/// Whether this entry is a file or a directory.
	#[must_use]
	pub const fn kind(&self) -> EntryKind {
		self.kind
	}

	/// Which part of the namespace this entry belongs to.
	#[must_use]
	pub const fn category(&self) -> EntryCategory {
		self.category
	}

	/// Whether this entry is a directory.
	#[must_use]
	pub const fn is_dir(&self) -> bool {
		matches!(self.kind, EntryKind::Dir)
	}

	/// Whether this entry is a regular file.
	#[must_use]
	pub const fn is_file(&self) -> bool {
		matches!(self.kind, EntryKind::File)
	}

	/// Whether this entry is stored compressed inside the `MSCompressed` section.
	#[must_use]
	pub const fn is_compressed(&self) -> bool {
		self.space == SPACE_COMPRESSED
	}

	/// The selector bits this entry matches.
	const fn sel_bits(&self) -> EntrySel {
		let kind_bit = match self.kind {
			EntryKind::File => EntrySel::FILES,
			EntryKind::Dir => EntrySel::DIRS,
		};
		let cat_bit = match self.category {
			EntryCategory::Normal => EntrySel::NORMAL,
			EntryCategory::Special => EntrySel::SPECIAL,
			EntryCategory::Meta => EntrySel::META,
		};
		kind_bit.union(cat_bit)
	}
}

fn classify_kind(path: &str) -> EntryKind {
	if path.ends_with('/') { EntryKind::Dir } else { EntryKind::File }
}

fn classify_category(path: &str) -> EntryCategory {
	let bytes = path.as_bytes();
	if bytes.first() != Some(&b'/') {
		return EntryCategory::Meta;
	}
	match bytes.get(1) {
		Some(&b'#' | &b'$') => EntryCategory::Special,
		_ => EntryCategory::Normal,
	}
}

/// Order two paths the way CHM sorts its directory: byte-wise, ignoring ASCII case.
///
/// Comparing lowercased bytes lazily matches what the reference implementation gets from
/// `strcasecmp`, without allocating a lowercased copy of either side.
fn cmp_ignore_ascii_case(a: &[u8], b: &[u8]) -> Ordering {
	a.iter().map(u8::to_ascii_lowercase).cmp(b.iter().map(u8::to_ascii_lowercase))
}

/// Whether `path` begins with `prefix`, ignoring ASCII case.
fn starts_with_ignore_ascii_case(path: &str, prefix: &str) -> bool {
	path.len() >= prefix.len() && path.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix.as_bytes())
}

#[derive(Debug)]
pub struct Directory {
	/// Byte offset of the first PMGL block (after ITSP header).
	dir_offset: u64,
	block_len: usize,
	index_root: i32,
	index_head: i32,
}

impl Directory {
	pub fn new(dir_offset: u64, itsp: &ItspHeader) -> Self {
		Self {
			dir_offset: dir_offset + u64::from(itsp.header_len),
			// Validated by `parse_itsp` to be within `MAX_BLOCK_LEN`, so this is lossless.
			block_len: itsp.block_len as usize,
			// If index_root == -1 there are no PMGI blocks; use index_head as root.
			index_root: if itsp.index_root < 0 { itsp.index_head } else { itsp.index_root },
			index_head: itsp.index_head,
		}
	}

	fn fetch_block<R: Read + Seek>(&self, reader: &mut R, idx: i32, buf: &mut [u8]) -> Result<()> {
		if idx < 0 {
			return Err(ChmError::BadPmgl);
		}
		let offset = self.dir_offset + u64::from(idx.cast_unsigned()) * self.block_len as u64;
		reader.seek(SeekFrom::Start(offset))?;
		reader.read_exact(buf)?;
		Ok(())
	}

	/// The end of the used region of a block, given the free space its header reports.
	fn used_end(&self, free_space: u32, malformed: ChmError) -> Result<usize> {
		let free = usize::try_from(free_space).map_err(|_| ChmError::Overflow)?;
		self.block_len.checked_sub(free).ok_or(malformed)
	}

	/// Find an entry by exact path (case-insensitive).
	pub fn find<R: Read + Seek>(&self, reader: &mut R, path: &str) -> Result<Entry> {
		if let Some(entry) = self.find_indexed(reader, path)? {
			return Ok(entry);
		}
		// The index is sorted by stored bytes, which a replacement character no longer has, so a
		// name that was not UTF-8 may only turn up in a full scan.
		if path.contains(char::REPLACEMENT_CHARACTER) {
			let entries = self.enumerate(reader, None, EntrySel::ALL)?;
			if let Some(entry) = entries.into_iter().find(|entry| entry.path.eq_ignore_ascii_case(path)) {
				return Ok(entry);
			}
		}
		Err(ChmError::NotFound(path.to_owned()))
	}

	/// Find an entry by descending the index. Returns `Ok(None)` if the leaf it leads to lacks `path`.
	fn find_indexed<R: Read + Seek>(&self, reader: &mut R, path: &str) -> Result<Option<Entry>> {
		let mut buf = vec![0u8; self.block_len];
		let mut cur = self.index_root;
		for _ in 0..MAX_INDEX_DEPTH {
			self.fetch_block(reader, cur, &mut buf)?;
			if buf.starts_with(b"PMGL") {
				return self.scan_pmgl(&buf, path);
			}
			if !buf.starts_with(b"PMGI") {
				return Err(ChmError::BadPmgl);
			}
			cur = self.descend_pmgi(&buf, path)?;
			if cur < 0 {
				return Ok(None);
			}
		}
		// Deeper than any real directory, so the index blocks must reference each other.
		Err(ChmError::BadPmgi)
	}

	/// Scan a PMGL leaf block for `path`. Returns `Ok(None)` if not found.
	fn scan_pmgl(&self, buf: &[u8], target: &str) -> Result<Option<Entry>> {
		let header = parse_pmgl(buf)?;
		let end = self.used_end(header.free_space, ChmError::BadPmgl)?;
		let mut pos = PMGL_HEADER_LEN;
		while pos < end {
			let (entry, next_pos) = parse_pmgl_entry(buf, pos)?;
			if entry.path.eq_ignore_ascii_case(target) {
				return Ok(Some(Entry::from_pmgl(entry)));
			}
			pos = next_pos;
		}
		Ok(None)
	}

	/// Walk a PMGI index block to find which child block to descend into. Returns the child block index, or -1 if none.
	fn descend_pmgi(&self, buf: &[u8], target: &str) -> Result<i32> {
		let header = parse_pmgi(buf)?;
		let end = self.used_end(header.free_space, ChmError::BadPmgi)?;
		let mut pos = PMGI_HEADER_LEN;
		let mut last_child: i32 = -1;
		while pos < end {
			let (key, child, next_pos) = parse_pmgi_entry(buf, pos)?;
			// Keys are sorted, so the last key not past the target owns the subtree.
			if cmp_ignore_ascii_case(key, target.as_bytes()) == Ordering::Greater {
				return Ok(last_child);
			}
			last_child = child;
			pos = next_pos;
		}
		Ok(last_child)
	}

	/// Walk all PMGL leaf blocks and return matching entries.
	pub fn enumerate<R: Read + Seek>(&self, reader: &mut R, prefix: Option<&str>, sel: EntrySel) -> Result<Vec<Entry>> {
		// Directory paths are stored with a trailing slash, so `/a` and `/a/` select the
		// same subtree.
		let prefix = prefix.map(|p| if p.is_empty() || p.ends_with('/') { p.to_owned() } else { format!("{p}/") });
		let mut entries = Vec::new();
		let mut buf = vec![0u8; self.block_len];
		let mut cur = self.index_head;
		let mut seen = HashSet::new();
		while cur >= 0 {
			// Leaf blocks are chained in key order, which needn't be file order, so only a
			// block coming round again shows that a corrupt `block_next` would loop forever.
			if !seen.insert(cur) {
				return Err(ChmError::BadPmgl);
			}
			self.fetch_block(reader, cur, &mut buf)?;
			let header = parse_pmgl(&buf)?;
			let end = self.used_end(header.free_space, ChmError::BadPmgl)?;
			let mut pos = PMGL_HEADER_LEN;
			while pos < end {
				let (pmgl_entry, next_pos) = parse_pmgl_entry(&buf, pos)?;
				pos = next_pos;
				if prefix.as_deref().is_some_and(|p| !starts_with_ignore_ascii_case(&pmgl_entry.path, p)) {
					continue;
				}
				let entry = Entry::from_pmgl(pmgl_entry);
				if sel.matches(&entry) {
					entries.push(entry);
				}
			}
			cur = header.block_next;
		}
		Ok(entries)
	}
}

#[cfg(test)]
mod tests {
	use std::io::Cursor;

	use super::*;

	const BLOCK_LEN: usize = 64;

	/// One leaf block holding a single file entry, chained to `next`.
	fn leaf(name: impl AsRef<[u8]>, next: i32) -> Vec<u8> {
		let name = name.as_ref();
		let mut block = vec![0u8; BLOCK_LEN];
		block[..4].copy_from_slice(b"PMGL");
		let mut entry = vec![u8::try_from(name.len()).unwrap()];
		entry.extend_from_slice(name);
		// Space, start, and length, each a one byte encoded integer.
		entry.extend_from_slice(&[0, 0, 0]);
		let free = BLOCK_LEN - PMGL_HEADER_LEN - entry.len();
		block[4..8].copy_from_slice(&u32::try_from(free).unwrap().to_le_bytes());
		block[0x10..0x14].copy_from_slice(&next.to_le_bytes());
		block[PMGL_HEADER_LEN..PMGL_HEADER_LEN + entry.len()].copy_from_slice(&entry);
		block
	}

	/// One index block mapping each key to a child block.
	fn index(children: &[(&[u8], u8)]) -> Vec<u8> {
		let mut block = b"PMGI\0\0\0\0".to_vec();
		for (key, child) in children {
			block.push(u8::try_from(key.len()).unwrap());
			block.extend_from_slice(key);
			block.push(*child);
		}
		let free = u32::try_from(BLOCK_LEN - block.len()).unwrap();
		block[4..8].copy_from_slice(&free.to_le_bytes());
		block.resize(BLOCK_LEN, 0);
		block
	}

	/// A directory over `blocks`, the last of which is the root, and the reader to use with it.
	fn directory(blocks: &[Vec<u8>]) -> (Directory, Cursor<Vec<u8>>) {
		let index_root = i32::try_from(blocks.len()).unwrap() - 1;
		let dir = Directory { dir_offset: 0, block_len: BLOCK_LEN, index_root, index_head: 0 };
		(dir, Cursor::new(blocks.concat()))
	}

	fn enumerate_blocks(blocks: &[Vec<u8>]) -> Result<Vec<String>> {
		let (dir, mut reader) = directory(blocks);
		let entries = dir.enumerate(&mut reader, None, EntrySel::ALL)?;
		Ok(entries.into_iter().map(|entry| entry.path).collect())
	}

	#[test]
	fn a_name_that_is_not_utf8_hides_nothing() {
		// 0xFF sorts after the replacement character it is decoded to, so the index alone would
		// send a lookup of the decoded name to the first leaf.
		let blocks = [leaf("/a", 1), leaf(b"/\xffb", -1), index(&[(b"/a", 0), (b"/\xffb", 1)])];
		assert_eq!(enumerate_blocks(&blocks).unwrap(), ["/a", "/\u{FFFD}b"]);
		let (dir, mut reader) = directory(&blocks);
		for name in ["/a", "/\u{FFFD}b"] {
			assert_eq!(dir.find(&mut reader, name).unwrap().path, name);
		}
		assert!(matches!(dir.find(&mut reader, "/\u{FFFD}c"), Err(ChmError::NotFound(_))));
	}

	// HTML Help Workshop splits a full leaf by moving its upper half to a new block at the end
	// of the directory, so key order can run backwards through the file.
	#[test]
	fn a_leaf_chain_may_run_out_of_file_order() {
		let blocks = [leaf("/a", 2), leaf("/c", -1), leaf("/b", 1)];
		assert_eq!(enumerate_blocks(&blocks).unwrap(), ["/a", "/b", "/c"]);
	}

	#[test]
	fn a_leaf_chain_that_loops_is_refused() {
		let blocks = [leaf("/a", 1), leaf("/b", 0)];
		assert!(matches!(enumerate_blocks(&blocks), Err(ChmError::BadPmgl)));
	}

	#[test]
	fn categories_follow_the_path_prefix() {
		assert_eq!(classify_category("/index.html"), EntryCategory::Normal);
		assert_eq!(classify_category("/"), EntryCategory::Normal);
		assert_eq!(classify_category("/#IDXHDR"), EntryCategory::Special);
		assert_eq!(classify_category("/$OBJINST"), EntryCategory::Special);
		assert_eq!(classify_category("::DataSpace/NameList"), EntryCategory::Meta);
		assert_eq!(classify_category(""), EntryCategory::Meta);
	}

	#[test]
	fn kind_follows_the_trailing_slash() {
		assert_eq!(classify_kind("/a/b.html"), EntryKind::File);
		assert_eq!(classify_kind("/a/"), EntryKind::Dir);
		assert_eq!(classify_kind(""), EntryKind::File);
	}

	fn entry(path: &str) -> Entry {
		Entry::from_pmgl(PmglEntry { path: path.to_owned(), space: 0, start: 0, length: 0 })
	}

	#[test]
	fn a_selector_narrows_only_by_what_it_names() {
		let file = entry("/index.html");
		let dir = entry("/images/");
		let special = entry("/#SYSTEM");
		let selected = |sel: EntrySel| [&file, &dir, &special].map(|entry| sel.matches(entry));
		assert_eq!(selected(EntrySel::ALL), [true, true, true]);
		assert_eq!(selected(EntrySel::empty()), [true, true, true]);
		assert_eq!(selected(EntrySel::NORMAL), [true, true, false]);
		assert_eq!(selected(EntrySel::FILES), [true, false, true]);
		assert_eq!(selected(EntrySel::NORMAL | EntrySel::FILES), [true, false, false]);
		assert_eq!(selected(EntrySel::NORMAL | EntrySel::SPECIAL | EntrySel::DIRS), [false, true, false]);
	}

	#[test]
	fn selector_bits_cover_every_category_and_kind() {
		assert_eq!(entry("/a.html").sel_bits(), EntrySel::NORMAL | EntrySel::FILES);
		assert_eq!(entry("/a/").sel_bits(), EntrySel::NORMAL | EntrySel::DIRS);
		assert_eq!(entry("/#SYSTEM").sel_bits(), EntrySel::SPECIAL | EntrySel::FILES);
		assert_eq!(entry("::DataSpace/NameList").sel_bits(), EntrySel::META | EntrySel::FILES);
		assert_eq!(entry("::DataSpace/").sel_bits(), EntrySel::META | EntrySel::DIRS);
	}

	#[test]
	fn entry_predicates_match_kind_and_space() {
		let dir = entry("/a/");
		assert!(dir.is_dir() && !dir.is_file());
		let file = entry("/a.html");
		assert!(file.is_file() && !file.is_dir());
		assert!(!file.is_compressed());
		let compressed = Entry::from_pmgl(PmglEntry { path: "/a".into(), space: 1, start: 0, length: 0 });
		assert!(compressed.is_compressed());
	}

	#[test]
	fn case_insensitive_ordering_matches_a_lowercased_comparison() {
		assert_eq!(cmp_ignore_ascii_case(b"ABC", b"abc"), Ordering::Equal);
		assert_eq!(cmp_ignore_ascii_case(b"/Index.HTML", b"/index.html"), Ordering::Equal);
		assert_eq!(cmp_ignore_ascii_case(b"/a", b"/b"), Ordering::Less);
		assert_eq!(cmp_ignore_ascii_case(b"/B", b"/a"), Ordering::Greater);
		// A prefix sorts before the longer string that extends it.
		assert_eq!(cmp_ignore_ascii_case(b"/a", b"/ab"), Ordering::Less);
		// Lowercasing both sides moves the boundary: underscore (0x5F) sorts after a raw
		// uppercase 'A' (0x41) but before the lowercase 'a' (0x61) it is compared against.
		assert_eq!(cmp_ignore_ascii_case(b"_", b"A"), Ordering::Less);
		assert_eq!(cmp_ignore_ascii_case(b"_", b"a"), Ordering::Less);
	}

	#[test]
	fn case_insensitive_prefix_matching() {
		assert!(starts_with_ignore_ascii_case("/Docs/a.html", "/docs/"));
		assert!(starts_with_ignore_ascii_case("/docs/", "/docs/"));
		assert!(starts_with_ignore_ascii_case("/anything", ""));
		assert!(!starts_with_ignore_ascii_case("/docs", "/docs/"));
		assert!(!starts_with_ignore_ascii_case("/other/a.html", "/docs/"));
	}
}
