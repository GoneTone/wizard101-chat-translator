//! 動態 wad（FileType 5）的更新：換上新檔頭，沿用舊檔裡沒變的元素，其餘補零留給遊戲邊玩邊抓。
//!
//! 本機的動態 wad 只有檔頭（元素目錄）與遊戲抓過的元素；`<wad>.utd` 列出內容有效的元素，
//! 每筆 16 位元組 `{0, 位置, 存放大小, CRC}`，沒列到的由遊戲需要時再下載。

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;

use flate2::read::GzDecoder;

use super::PatchFailure;
use super::cache::file_stamp;
use super::crc::ki_crc;
use super::fetch::{io_failure, with_suffix};
use super::list::FileEntry;
use crate::logs::log;

const MAGIC: &[u8; 5] = b"KIWAD";
/// 元素名稱長度上限；真實 wad 的路徑遠短於此，超過就當成壞資料。
const MAX_NAME: u32 = 4096;

/// 目錄裡的一個元素。
#[derive(Clone, Debug, PartialEq, Eq)]
struct Element {
    name: String,
    offset: u32,
    size: u32,
    /// 檔案裡實際占的位元組數：壓縮時是壓縮後大小。
    stored: u32,
    crc: u32,
}

fn read_u32(r: &mut impl Read) -> io::Result<u32> {
    let mut b = [0u8; 4];
    r.read_exact(&mut b)?;
    Ok(u32::from_le_bytes(b))
}

fn invalid(msg: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

/// 讀 wad 開頭的元素目錄：`KIWAD`、版本、數量（版本 2 起多一個旗標位元組），再逐筆讀元素。
fn read_toc(r: &mut impl Read) -> io::Result<Vec<Element>> {
    let mut magic = [0u8; 5];
    r.read_exact(&mut magic)?;
    if &magic != MAGIC {
        return Err(invalid("not a KIWAD file".into()));
    }
    let version = read_u32(r)?;
    let count = read_u32(r)?;
    if version >= 2 {
        r.read_exact(&mut [0u8])?;
    }
    let mut out = Vec::new();
    for _ in 0..count {
        let (offset, size, zsize) = (read_u32(r)?, read_u32(r)?, read_u32(r)?);
        let mut compressed = [0u8];
        r.read_exact(&mut compressed)?;
        let (crc, name_len) = (read_u32(r)?, read_u32(r)?);
        if name_len > MAX_NAME {
            return Err(invalid(format!("element name too long: {name_len}")));
        }
        let mut name = vec![0u8; name_len as usize];
        r.read_exact(&mut name)?;
        // 名稱含結尾的 0
        let name = name.split(|&b| b == 0).next().unwrap_or_default();
        out.push(Element {
            name: name.iter().map(|&b| b as char).collect(),
            offset,
            size,
            stored: if compressed[0] != 0 { zsize } else { size },
            crc,
        });
    }
    Ok(out)
}

/// 新檔頭來自伺服器：檔頭與每個元素都要落在檔案大小之內，元素在檔頭之後。
fn check_layout(elements: &[Element], header_size: u32, size: u32) -> Result<(), String> {
    if header_size > size {
        return Err(format!("header of {header_size} bytes exceeds {size}"));
    }
    match elements.iter().find(|e| {
        e.offset < header_size || u64::from(e.offset) + u64::from(e.stored) > u64::from(size)
    }) {
        Some(e) => Err(format!(
            "element {} at {}+{} is outside {header_size}..{size}",
            e.name, e.offset, e.stored
        )),
        None => Ok(()),
    }
}

/// 舊檔的元素目錄；舊檔不在或壞掉就什麼都不沿用。
fn old_elements(file: Option<&mut File>) -> HashMap<String, Element> {
    let Some(file) = file else {
        return HashMap::new();
    };
    match read_toc(&mut BufReader::new(file)) {
        Ok(elements) => elements.into_iter().map(|e| (e.name.clone(), e)).collect(),
        Err(e) => {
            log(format!("[patch] old wad unreadable, reusing nothing: {e}"));
            HashMap::new()
        }
    }
}

/// `<dest>.utd`：列出內容有效的元素。
pub fn utd_path(dest: &Path) -> std::path::PathBuf {
    with_suffix(dest, ".utd")
}

fn utd_bytes(valid: &[&Element]) -> Vec<u8> {
    let mut out = Vec::with_capacity(valid.len() * 16);
    for e in valid {
        for n in [0, e.offset, e.stored, e.crc] {
            out.extend(n.to_le_bytes());
        }
    }
    out
}

/// 解壓下載的檔頭並驗長度與 CRC。
fn read_header(gz: &Path, entry: &FileEntry) -> Result<Vec<u8>, PatchFailure> {
    let mut header = Vec::new();
    GzDecoder::new(File::open(gz).map_err(io_failure)?)
        .take(u64::from(entry.header_size) + 1)
        .read_to_end(&mut header)
        .map_err(|e| PatchFailure::Download(format!("gunzip failed: {e}")))?;
    let crc = ki_crc(&header);
    if header.len() as u64 != u64::from(entry.header_size) || crc != entry.header_crc {
        log(format!(
            "[patch] wad header mismatch file={} expected_crc={:08x} actual_crc={crc:08x} expected_size={} actual_size={}",
            entry.src,
            entry.header_crc,
            entry.header_size,
            header.len()
        ));
        return Err(PatchFailure::Download(format!(
            "header CRC mismatch for {}: expected {:08x}/{} bytes, got {crc:08x}/{} bytes",
            entry.src,
            entry.header_crc,
            entry.header_size,
            header.len()
        )));
    }
    Ok(header)
}

/// 用下載的檔頭 `gz` 重建 `dest`（先寫到 `work`），換上後寫新的 `.utd`；回新檔的 `file_stamp`。
pub fn rebuild(
    entry: &FileEntry,
    gz: &Path,
    work: &Path,
    dest: &Path,
) -> Result<(u64, u64), PatchFailure> {
    let header = read_header(gz, entry)?;
    let elements = read_toc(&mut header.as_slice())
        .map_err(|e| PatchFailure::Protocol(format!("bad wad header for {}: {e}", entry.src)))?;
    check_layout(&elements, entry.header_size, entry.size)
        .map_err(|e| PatchFailure::Protocol(format!("bad wad header for {}: {e}", entry.src)))?;

    let mut old = File::open(dest).ok();
    let reusable = old_elements(old.as_mut());
    let mut out = File::create(work).map_err(io_failure)?;
    out.write_all(&header).map_err(io_failure)?;
    out.set_len(u64::from(entry.size)).map_err(io_failure)?;
    let mut valid = Vec::new();
    let mut buf = Vec::new();
    for e in &elements {
        let Some(prev) = reusable.get(&e.name) else {
            continue;
        };
        let Some(file) = old.as_mut() else {
            continue;
        };
        if (prev.size, prev.stored) != (e.size, e.stored) {
            continue;
        }
        buf.resize(e.stored as usize, 0);
        let read = file
            .seek(SeekFrom::Start(u64::from(prev.offset)))
            .and_then(|_| file.read_exact(&mut buf));
        // 補零或讀不到的元素 CRC 對不上，自然不會沿用
        if read.is_ok() && ki_crc(&buf) == e.crc {
            out.seek(SeekFrom::Start(u64::from(e.offset)))
                .and_then(|_| out.write_all(&buf))
                .map_err(io_failure)?;
            valid.push(e);
        }
    }
    out.sync_all().map_err(io_failure)?;
    drop((out, old));
    log(format!(
        "[patch] rebuilt {}: {} element(s), {} reused",
        entry.src,
        elements.len(),
        valid.len()
    ));

    // 先刪舊 .utd 再換檔：中斷時不會留下新目錄配舊清單
    let utd = utd_path(dest);
    match fs::remove_file(&utd) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(io_failure(e)),
        _ => {}
    }
    fs::rename(work, dest).map_err(io_failure)?;
    let utd_temp = with_suffix(&utd, ".w101tmp");
    fs::write(&utd_temp, utd_bytes(&valid))
        .and_then(|()| fs::rename(&utd_temp, &utd))
        .map_err(io_failure)?;
    file_stamp(dest).ok_or_else(|| PatchFailure::Io(format!("cannot stat {}", dest.display())))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::launcher::patch::fetch::tests::gzip;
    use crate::launcher::patch::list::DYNAMIC_WAD;

    /// 組一個 v1 wad：元素依序緊接在目錄後面，`zeroed` 列的元素內容補零。
    pub(crate) fn wad(elements: &[(&str, &[u8])], zeroed: &[&str]) -> (Vec<u8>, usize) {
        let toc_len = 13
            + elements
                .iter()
                .map(|(n, _)| 21 + n.len() + 1)
                .sum::<usize>();
        let mut toc = MAGIC.to_vec();
        toc.extend(1u32.to_le_bytes());
        toc.extend((elements.len() as u32).to_le_bytes());
        let mut body = Vec::new();
        for (name, data) in elements {
            let offset = (toc_len + body.len()) as u32;
            for n in [offset, data.len() as u32, data.len() as u32] {
                toc.extend(n.to_le_bytes());
            }
            toc.push(0);
            toc.extend(ki_crc(data).to_le_bytes());
            toc.extend((name.len() as u32 + 1).to_le_bytes());
            toc.extend(name.as_bytes());
            toc.push(0);
            if zeroed.contains(name) {
                body.extend(vec![0; data.len()]);
            } else {
                body.extend(*data);
            }
        }
        assert_eq!(toc.len(), toc_len);
        toc.extend(body);
        (toc, toc_len)
    }

    fn entry(full: &[u8], header_len: usize) -> FileEntry {
        FileEntry {
            package: "Base".into(),
            src: "Data/m.wad".into(),
            file_type: DYNAMIC_WAD,
            size: full.len() as u32,
            crc: ki_crc(full),
            header_size: header_len as u32,
            header_crc: ki_crc(&full[..header_len]),
            ..FileEntry::default()
        }
    }

    fn utd_offsets(dest: &Path) -> Vec<u32> {
        fs::read(utd_path(dest))
            .unwrap()
            .chunks(16)
            .map(|r| u32::from_le_bytes(r[4..8].try_into().unwrap()))
            .collect()
    }

    /// 沒變且內容有效的元素沿用，變了的、舊檔裡補零的、新增的都補零，`.utd` 只列沿用的。
    #[test]
    fn rebuild_keeps_valid_unchanged_elements_only() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("m.wad");
        let (old, _) = wad(&[("a", b"AAAA"), ("b", b"BBBB"), ("c", b"CCCC")], &["c"]);
        fs::write(&dest, old).unwrap();
        fs::write(utd_path(&dest), b"stale").unwrap();
        let new_elements: [(&str, &[u8]); 4] = [
            ("new", b"NN"),
            ("a", b"AAAA"),
            ("b", b"bbbb"),
            ("c", b"CCCC"),
        ];
        let (full, header_len) = wad(&new_elements, &[]);
        let gz = dir.path().join("m.wad.hdr.gz");
        fs::write(&gz, gzip(&full[..header_len])).unwrap();

        let stamp = rebuild(&entry(&full, header_len), &gz, &dir.path().join("w"), &dest).unwrap();
        let (expected, _) = wad(&new_elements, &["new", "b", "c"]);
        assert_eq!(fs::read(&dest).unwrap(), expected);
        assert_eq!(stamp.0, full.len() as u64);
        let offsets = new_elements.iter().scan(header_len as u32, |at, (_, d)| {
            let here = *at;
            *at += d.len() as u32;
            Some(here)
        });
        assert_eq!(utd_offsets(&dest), [offsets.clone().nth(1).unwrap()]);
        assert!(!dir.path().join("w").exists());
    }

    /// 沒有舊檔就全部補零、`.utd` 是空的。
    #[test]
    fn rebuild_without_an_old_wad_is_all_zeros() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("m.wad");
        let (full, header_len) = wad(&[("a", b"AAAA")], &[]);
        let gz = dir.path().join("h.gz");
        fs::write(&gz, gzip(&full[..header_len])).unwrap();

        rebuild(&entry(&full, header_len), &gz, &dir.path().join("w"), &dest).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), wad(&[("a", b"AAAA")], &["a"]).0);
        assert!(utd_offsets(&dest).is_empty());
    }

    #[test]
    fn a_header_that_fails_its_crc_keeps_the_old_wad() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("m.wad");
        fs::write(&dest, b"old").unwrap();
        let (full, header_len) = wad(&[("a", b"AAAA")], &[]);
        let gz = dir.path().join("h.gz");
        let mut bad = full[..header_len].to_vec();
        bad[13] ^= 1;
        fs::write(&gz, gzip(&bad)).unwrap();

        let result = rebuild(&entry(&full, header_len), &gz, &dir.path().join("w"), &dest);
        assert!(
            matches!(result, Err(PatchFailure::Download(_))),
            "{result:?}"
        );
        assert_eq!(fs::read(&dest).unwrap(), b"old");
    }

    /// 版本 2 起目錄多一個旗標位元組；壓縮的元素占的是壓縮後大小。
    #[test]
    fn toc_reads_version_2_and_compressed_elements() {
        let mut toc = MAGIC.to_vec();
        for n in [2u32, 1] {
            toc.extend(n.to_le_bytes());
        }
        toc.push(0);
        for n in [40u32, 100, 30] {
            toc.extend(n.to_le_bytes());
        }
        toc.push(1);
        toc.extend(7u32.to_le_bytes());
        toc.extend(2u32.to_le_bytes());
        toc.extend(b"a\0");
        let got = read_toc(&mut toc.as_slice()).unwrap();
        let want = Element {
            name: "a".into(),
            offset: 40,
            size: 100,
            stored: 30,
            crc: 7,
        };
        assert_eq!(got, [want]);
    }

    /// 伺服器檔頭裡的元素超出檔案範圍就拒絕，不照著寫。
    #[test]
    fn elements_outside_the_file_are_rejected() {
        let (full, header_len) = wad(&[("a", b"AAAA")], &[]);
        let elements = read_toc(&mut &full[..header_len]).unwrap();
        let size = full.len() as u32;
        assert!(check_layout(&elements, header_len as u32, size).is_ok());
        assert!(check_layout(&elements, header_len as u32, size - 1).is_err());
        assert!(check_layout(&elements, header_len as u32 + 1, size).is_err());
        assert!(check_layout(&[], size + 1, size).is_err());
    }

    /// 對真實動態 wad 原地重建一份到暫存資料夾：檔頭沒變時內容與 `.utd` 的元素都要一樣；用 `W101_WAD` 指定，不進 CI。
    #[test]
    #[ignore]
    fn real_wad_rebuilds_to_itself() {
        let src = std::path::PathBuf::from(std::env::var("W101_WAD").expect("W101_WAD"));
        let original = fs::read(&src).unwrap();
        let elements = read_toc(&mut original.as_slice()).unwrap();
        let header_len = elements.iter().map(|e| e.offset).min().unwrap() as usize;
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("x.wad");
        fs::write(&dest, &original).unwrap();
        let gz = dir.path().join("h.gz");
        fs::write(&gz, gzip(&original[..header_len])).unwrap();

        rebuild(
            &entry(&original, header_len),
            &gz,
            &dir.path().join("w"),
            &dest,
        )
        .unwrap();
        assert!(fs::read(&dest).unwrap() == original, "rebuilt wad differs");
        let mut got = utd_offsets(&dest);
        let mut want: Vec<u32> = fs::read(utd_path(&src))
            .unwrap()
            .chunks(16)
            .map(|r| u32::from_le_bytes(r[4..8].try_into().unwrap()))
            .collect();
        got.sort_unstable();
        want.sort_unstable();
        println!("elements={} valid={}", elements.len(), got.len());
        assert_eq!(got, want);
    }
}
