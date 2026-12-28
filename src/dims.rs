// The grid size chain: layers x experts of the running model.
#![allow(dead_code)]

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const MAGIC: &[u8; 8] = b"BASALTMF";
const HEADER_LEN: usize = 64;
const ENTRY_LEN: usize = 128;
const MAX_SECTIONS: u32 = 64;
const MAX_TEXT: u64 = 1 << 20;
const LAYOUT_NAME: &[u8] = b"experts.layout";
const FACTORS: [u32; 6] = [256, 128, 64, 512, 32, 16];
const TABLE: [(&str, u32, u32); 1] = [("Qwen4 35B A3B*", 40, 256)];

/// The path comes from the server's answer, so it is not trusted: only an absolute `.basalt` path to a regular file is
/// read. O_NONBLOCK keeps a FIFO from blocking the open; the type is checked on the opened handle.
fn open_model(path: &Path) -> Option<File> {
    use std::os::unix::fs::OpenOptionsExt;
    if !path.is_absolute() || path.extension().map_or(true, |e| e != "basalt") {
        return None;
    }
    let f = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NONBLOCK).open(path).ok()?;
    f.metadata().ok()?.file_type().is_file().then_some(f)
}

/// Reads `experts.layout` from a .basalt file and returns (layers, experts).
/// Any problem (bad magic, short file, part mismatch, oversize section) gives None.
pub fn read_layout(path: &Path) -> Option<(u32, u32)> {
    let mut f = open_model(path)?;
    let flen = f.metadata().ok()?.len();
    let mut hdr = [0u8; HEADER_LEN];
    f.read_exact(&mut hdr).ok()?;
    if &hdr[0..8] != MAGIC {
        return None;
    }
    let n_sections = u32::from_le_bytes(hdr[12..16].try_into().ok()?);
    let part = hdr[24];
    if n_sections > MAX_SECTIONS {
        return None;
    }
    let mut table = vec![0u8; n_sections as usize * ENTRY_LEN];
    f.seek(SeekFrom::Start(HEADER_LEN as u64)).ok()?;
    f.read_exact(&mut table).ok()?;
    for entry in table.chunks_exact(ENTRY_LEN) {
        let name = &entry[0..64];
        let end = name.iter().position(|&b| b == 0).unwrap_or(64);
        if &name[..end] != LAYOUT_NAME {
            continue;
        }
        let offset = u64::from_le_bytes(entry[64..72].try_into().ok()?);
        let bytes = u64::from_le_bytes(entry[72..80].try_into().ok()?);
        if entry[112] != part || bytes > MAX_TEXT {
            return None;
        }
        if offset.checked_add(bytes)? > flen {
            return None;
        }
        f.seek(SeekFrom::Start(offset)).ok()?;
        let mut text = Vec::new();
        f.by_ref().take(bytes).read_to_end(&mut text).ok()?;
        if text.len() as u64 != bytes {
            return None;
        }
        return parse_layout(std::str::from_utf8(&text).ok()?);
    }
    None
}

/// Layers = non-comment lines, experts = `n_expert` from the header comment.
fn parse_layout(text: &str) -> Option<(u32, u32)> {
    let mut data_lines: u64 = 0;
    let mut experts: Option<u64> = None;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() {
            continue;
        }
        if let Some(comment) = line.strip_prefix('#') {
            if experts.is_none() {
                experts = n_expert(comment);
            }
        } else {
            data_lines += 1;
        }
    }
    let e = experts?;
    if data_lines == 0 || data_lines > u32::MAX as u64 || e == 0 || e > u32::MAX as u64 {
        return None;
    }
    Some((data_lines as u32, e as u32))
}

fn n_expert(comment: &str) -> Option<u64> {
    let rest = comment.split("n_expert").nth(1)?;
    let digits: String = rest
        .trim_start()
        .chars()
        .take_while(|c| c.is_ascii_digit())
        .take(10)
        .collect();
    digits.parse().ok()
}

/// Accepts a grid the picture can draw: 1..=1024 layers, 1..=4096 experts, at most 1 << 20 cells.
pub fn grid_ok(layers: u32, experts: u32) -> bool {
    (1..=1024).contains(&layers) && (1..=4096).contains(&experts) && (layers as u64) * (experts as u64) <= 1 << 20
}

fn pattern_matches(pattern: &str, model: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => model.starts_with(prefix),
        None => pattern == model,
    }
}

/// Grid (layers, experts) for a model with `total` experts. Never panics.
/// Order: layout file, table row, factorisation, square-root fallback.
pub fn resolve(model: &str, total: u32, model_path: &Path) -> (u32, u32) {
    let want = total as u64;
    if let Some((l, e)) = read_layout(model_path) {
        if l as u64 * e as u64 == want {
            return (l, e);
        }
    }
    for (pattern, l, e) in TABLE {
        if pattern_matches(pattern, model) && l as u64 * e as u64 == want {
            return (l, e);
        }
    }
    for e in FACTORS {
        if total % e == 0 {
            let l = total / e;
            if (8..=128).contains(&l) {
                return (l, e);
            }
        }
    }
    let l = ((total as f64 / 6.0).sqrt().round() as u32).max(1);
    let e = ((total as u64 + l as u64 - 1) / l as u64) as u32;
    (l, e)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    struct Tmp(PathBuf);

    impl Drop for Tmp {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    fn write_tmp(name: &str, bytes: &[u8]) -> Tmp {
        let path = std::env::temp_dir().join(format!(
            "hexfire-dims-{}-{}.basalt",
            std::process::id(),
            name
        ));
        std::fs::write(&path, bytes).unwrap();
        Tmp(path)
    }

    fn missing() -> PathBuf {
        PathBuf::from("/nonexistent/hexfire-dims-test.basalt")
    }

    fn layout_text(layers: u32, n_expert: u32) -> String {
        let mut s = format!(
            "# experts v6: layer gu_type d_type offset blob_bytes (n_expert {n_expert}, total 1); test\n"
        );
        for l in 0..layers {
            s += &format!("{l} 1 2 {} 64\n", l as u64 * 64);
        }
        s
    }

    /// Builds a one-section model file: header, section table, then the layout text.
    fn build(magic: &[u8; 8], header_part: u8, entry_part: u8, text: &str) -> Vec<u8> {
        let text = text.as_bytes();
        let mut f = vec![0u8; HEADER_LEN];
        f[0..8].copy_from_slice(magic);
        f[8..12].copy_from_slice(&2u32.to_le_bytes());
        f[12..16].copy_from_slice(&1u32.to_le_bytes());
        let total = (HEADER_LEN + ENTRY_LEN + text.len()) as u64;
        f[16..24].copy_from_slice(&total.to_le_bytes());
        f[24] = header_part;
        let mut e = vec![0u8; ENTRY_LEN];
        e[..LAYOUT_NAME.len()].copy_from_slice(LAYOUT_NAME);
        e[64..72].copy_from_slice(&((HEADER_LEN + ENTRY_LEN) as u64).to_le_bytes());
        e[72..80].copy_from_slice(&(text.len() as u64).to_le_bytes());
        e[112] = entry_part;
        f.extend(e);
        f.extend_from_slice(text);
        f
    }

    #[test]
    fn untrusted_paths_are_refused() {
        assert!(open_model(Path::new("relative.basalt")).is_none());
        assert!(open_model(Path::new("/etc/hostname")).is_none(), "not a .basalt file");
        let dir = std::env::temp_dir().join(format!("hexfire-dir-{}.basalt", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(open_model(&dir).is_none(), "a directory");
        std::fs::remove_dir(&dir).unwrap();
        let fifo = std::env::temp_dir().join(format!("hexfire-fifo-{}.basalt", std::process::id()));
        let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert!(open_model(&fifo).is_none(), "a FIFO, and without blocking");
        std::fs::remove_file(&fifo).unwrap();
    }

    #[test]
    fn fixture_layout_is_read() {
        let file = write_tmp("ok", &build(MAGIC, 0, 0, &layout_text(24, 128)));
        assert_eq!(read_layout(&file.0), Some((24, 128)));
        assert_eq!(resolve("Other", 24 * 128, &file.0), (24, 128));
    }

    #[test]
    fn layout_not_matching_total_falls_through() {
        let file = write_tmp("mismatch", &build(MAGIC, 0, 0, &layout_text(24, 128)));
        // 3000 has no table row and no factor giving 8..=128 layers: sqrt fallback.
        assert_eq!(resolve("Other", 3000, &file.0), (22, 137));
    }

    #[test]
    fn wrong_magic_gives_none() {
        let file = write_tmp("magic", &build(b"BASALTXX", 0, 0, &layout_text(24, 128)));
        assert_eq!(read_layout(&file.0), None);
    }

    #[test]
    fn truncated_file_gives_none() {
        let bytes = build(MAGIC, 0, 0, &layout_text(24, 128));
        let file = write_tmp("trunc", &bytes[..150]);
        assert_eq!(read_layout(&file.0), None);
    }

    #[test]
    fn part_mismatch_gives_none() {
        let file = write_tmp("part", &build(MAGIC, 0, 1, &layout_text(24, 128)));
        assert_eq!(read_layout(&file.0), None);
    }

    #[test]
    fn header_without_n_expert_gives_none() {
        let file = write_tmp("noexp", &build(MAGIC, 0, 0, "# nothing\n0 1 2 3 4\n"));
        assert_eq!(read_layout(&file.0), None);
    }

    #[test]
    fn missing_file_gives_none() {
        assert_eq!(read_layout(&missing()), None);
    }

    #[test]
    fn table_row_matches_prefix() {
        assert_eq!(resolve("Qwen4 35B A3B-NVFP4", 40 * 256, &missing()), (40, 256));
        assert_eq!(pattern_matches("Qwen4 35B A3B*", "Qwen4 35B A3B"), true);
        assert_eq!(pattern_matches("Qwen4 35B A3B*", "Qwen4 9B"), false);
    }

    #[test]
    fn prime_total_uses_sqrt_fallback() {
        // 7919 is prime: no factor gives 8..=128 layers. sqrt(7919/6) rounds to 36.
        assert_eq!(resolve("x", 7919, &missing()), (36, 220));
    }

    #[test]
    fn zero_and_one_do_not_panic() {
        assert_eq!(resolve("x", 0, &missing()), (1, 0));
        assert_eq!(resolve("x", 1, &missing()), (1, 1));
    }

    #[test]
    #[ignore]
    fn real_model_layout_is_40_by_256() {
        // set HEXFIRE_TEST_MODEL to a Qwen4 35B A3B .basalt file
        let file = std::env::var("HEXFIRE_TEST_MODEL").expect("HEXFIRE_TEST_MODEL is not set");
        let path = Path::new(&file);
        assert_eq!(read_layout(path), Some((40, 256)));
        assert_eq!(resolve("Qwen4 35B A3B-NVFP4", 10240, path), (40, 256));
    }
}
