# libchm

Pure-Rust reader for CHM (Compiled HTML Help) archives, including LZX decompression.

## Installation

```sh
cargo add libchm
```

Requires Rust 1.87 or newer.

## Usage

```rust
use libchm::{ChmFile, EntrySel};

fn main() -> libchm::Result<()> {
    let mut chm = ChmFile::open("docs.chm")?;
    for entry in chm.entries(EntrySel::ALL)? {
        println!("{}", entry.path());
    }
    let bytes = chm.read_path("/index.html")?;
    println!("index size: {}", bytes.len());
    Ok(())
}
```

Paths are absolute within the archive and matched case-insensitively; directory entries end with `/`.

Use `find` and `read` separately when you want the entry's metadata before reading it:

```rust
let entry = chm.find("/index.html")?;
println!("{} is {} bytes", entry.path(), entry.length());
let bytes = chm.read(&entry)?;
```

### Selecting entries

`EntrySel` is a bitflag that filters by category (`NORMAL`, `SPECIAL`, `META`) and kind (`FILES`, `DIRS`). Naming only one of the two leaves the other open, so `EntrySel::NORMAL` alone gives ordinary files and directories. Use `EntrySel::ALL` to get everything, or combine flags:

```rust
// Ordinary content files, skipping directories and CHM-internal metadata.
let pages = chm.entries(EntrySel::NORMAL | EntrySel::FILES)?;
// Everything under one directory.
let images = chm.entries_in("/images", EntrySel::NORMAL | EntrySel::FILES)?;
```

### Title and language

`system` returns the archive's title, language, first page and contents file. The text is in a legacy code page, so it comes as bytes unless you enable the `encoding_rs` feature:

```rust
// cargo add libchm --features encoding_rs
let info = chm.system()?;
if let Some(title) = info.title() {
    println!("{title}");
}
```

### Other sources and large entries

`ChmFile::from_reader` takes anything that implements `Read` and `Seek`, and `read_to` writes an entry out without holding it all in memory:

```rust
let mut chm = ChmFile::from_reader(std::io::Cursor::new(bytes))?;
let entry = chm.find("/video.avi")?;
chm.read_to(&entry, std::fs::File::create("video.avi")?)?;
```

## Robustness

CHM archives are untrusted input. Every header field that feeds an allocation, an index, or a divisor is validated before use, so a malformed or hostile file is reported as a `ChmError` rather than panicking or attempting a huge allocation.

## Bindings

- [pychmrs](https://github.com/joshuashaffer/pychmrs): Python wrapper

## License

MIT
