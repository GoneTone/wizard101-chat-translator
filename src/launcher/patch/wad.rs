//! wad 的更新：依新檔頭沿用舊檔裡沒變的元素；一般 wad 只下載缺的元素，動態 wad（FileType 5）的缺漏補零留給遊戲邊玩邊抓。
//!
//! 本機的動態 wad 只有檔頭（元素目錄）與遊戲抓過的元素；`<wad>.utd` 列出內容有效的元素，
//! 每筆 16 位元組 `{0, 位置, 存放大小, CRC}`，沒列到的由遊戲需要時再下載。

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufReader, Read, Seek, SeekFrom, Write};
use std::path::Path;

use flate2::read::GzDecoder;

use super::PatchFailure;
use super::cache::file_stamp;
use super::crc::{ki_crc, ki_crc_reader};
use super::fetch::io_failure;
use super::list::FileEntry;
use crate::logs::log;
use crate::util::with_suffix;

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

/// 本機舊檔讀得出至少一個元素；讀不出時官方改整檔下載。
pub fn has_elements(dest: &Path) -> bool {
    !old_elements(File::open(dest).ok().as_mut()).is_empty()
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
pub fn read_header(gz: &Path, entry: &FileEntry) -> Result<Vec<u8>, PatchFailure> {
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

/// 依新檔頭組好的暫存檔：內容已有效的元素與還缺的元素。
pub struct Prepared {
    valid: Vec<Element>,
    missing: Vec<Element>,
}

impl Prepared {
    /// 還缺的位元組數。
    pub fn missing_bytes(&self) -> u64 {
        self.missing.iter().map(|e| u64::from(e.stored)).sum()
    }

    /// 要下載的範圍：相鄰的缺漏元素合併，每段最多 `cap` 位元組。
    pub fn ranges(&self, cap: u64) -> Vec<(u64, u64)> {
        let mut spans: Vec<(u64, u64)> = Vec::new();
        let mut missing: Vec<&Element> = self.missing.iter().filter(|e| e.stored > 0).collect();
        missing.sort_by_key(|e| e.offset);
        for e in missing {
            let (start, len) = (u64::from(e.offset), u64::from(e.stored));
            match spans.last_mut() {
                Some((s, l)) if *s + *l == start => *l += len,
                _ => spans.push((start, len)),
            }
        }
        spans
            .into_iter()
            .flat_map(|(start, len)| {
                (0..len.div_ceil(cap)).map(move |i| (start + i * cap, cap.min(len - i * cap)))
            })
            .collect()
    }
}

/// 依新檔頭組出 `work`：寫入檔頭並撐到完整大小；`work` 裡 CRC 已對的元素保留（續傳），
/// 舊檔 `dest` 裡同名、大小相同且 CRC 對的元素照搬，其餘留給呼叫端處理。
pub fn prepare(
    entry: &FileEntry,
    header: &[u8],
    work: &Path,
    dest: &Path,
) -> Result<Prepared, PatchFailure> {
    let bad_header =
        |e: String| PatchFailure::Protocol(format!("bad wad header for {}: {e}", entry.src));
    let elements = read_toc(&mut &header[..]).map_err(|e| bad_header(e.to_string()))?;
    check_layout(&elements, entry.header_size, entry.size).map_err(bad_header)?;

    let mut out = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(work)
        .map_err(io_failure)?;
    let had = out.metadata().map_err(io_failure)?.len();
    out.write_all(header).map_err(io_failure)?;
    out.set_len(u64::from(entry.size)).map_err(io_failure)?;
    let mut old = File::open(dest).ok();
    let reusable = old_elements(old.as_mut());
    let (mut valid, mut missing) = (Vec::new(), Vec::new());
    let mut resumed = 0usize;
    for e in elements {
        let end = u64::from(e.offset) + u64::from(e.stored);
        if end <= had && crc_at(&mut out, e.offset, e.stored).ok() == Some(e.crc) {
            resumed += 1;
            valid.push(e);
            continue;
        }
        let reused = match (reusable.get(&e.name), old.as_mut()) {
            (Some(prev), Some(file)) if (prev.size, prev.stored) == (e.size, e.stored) => {
                // 補零或讀不到的元素 CRC 對不上，自然不會沿用
                crc_at(file, prev.offset, e.stored).ok() == Some(e.crc)
                    && copy_at(file, prev.offset, &mut out, e.offset, e.stored)
                        .map(|()| true)
                        .map_err(io_failure)?
            }
            _ => false,
        };
        if reused {
            valid.push(e);
        } else {
            missing.push(e);
        }
    }
    out.sync_all().map_err(io_failure)?;
    log(format!(
        "[patch] prepared {}: {} element(s), {} resumed, {} reused, {} missing",
        entry.src,
        valid.len() + missing.len(),
        resumed,
        valid.len() - resumed,
        missing.len()
    ));
    Ok(Prepared { valid, missing })
}

/// `file` 從 `offset` 起 `len` 位元組的 CRC；讀不滿算錯。串流計算，大元素也不整個讀進記憶體。
fn crc_at(file: &mut File, offset: u32, len: u32) -> io::Result<u32> {
    file.seek(SeekFrom::Start(u64::from(offset)))?;
    let mut part = file.take(u64::from(len));
    let crc = ki_crc_reader(&mut part)?;
    if part.limit() != 0 {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(crc)
}

/// 把 `from` 的 `from_offset` 起 `len` 位元組串流複製到 `to` 的 `to_offset`。
fn copy_at(
    from: &mut File,
    from_offset: u32,
    to: &mut File,
    to_offset: u32,
    len: u32,
) -> io::Result<()> {
    from.seek(SeekFrom::Start(u64::from(from_offset)))?;
    to.seek(SeekFrom::Start(u64::from(to_offset)))?;
    if io::copy(&mut from.take(u64::from(len)), to)? != u64::from(len) {
        return Err(io::ErrorKind::UnexpectedEof.into());
    }
    Ok(())
}

/// 把下載到的一段寫進 `work` 的 `offset`。
pub fn write_at(work: &Path, offset: u64, bytes: &[u8]) -> Result<(), PatchFailure> {
    let mut file = OpenOptions::new()
        .write(true)
        .open(work)
        .map_err(io_failure)?;
    file.seek(SeekFrom::Start(offset))
        .and_then(|_| file.write_all(bytes))
        .and_then(|()| file.sync_data())
        .map_err(io_failure)
}

/// 下載完的缺漏元素逐一驗 CRC；有錯就回 `Download`，重試時 `prepare` 會保留驗過的部分。
pub fn verify_missing(prepared: &Prepared, work: &Path) -> Result<(), PatchFailure> {
    let mut file = File::open(work).map_err(io_failure)?;
    // 空元素沒有內容可下載，整檔 CRC 會把關
    for e in prepared.missing.iter().filter(|e| e.stored > 0) {
        let crc = crc_at(&mut file, e.offset, e.stored).map_err(io_failure)?;
        if crc != e.crc {
            log(format!(
                "[patch] downloaded element CRC mismatch: element={} offset={} size={} expected_crc={:08x} actual_crc={crc:08x}",
                e.name, e.offset, e.stored, e.crc
            ));
            return Err(PatchFailure::Download(format!(
                "CRC mismatch for element {} at {}",
                e.name, e.offset
            )));
        }
    }
    Ok(())
}

/// 動態 wad：缺的元素維持補零留給遊戲抓，換上 `work` 後寫新的 `.utd`；回新檔的 `file_stamp`。
pub fn rebuild(
    entry: &FileEntry,
    gz: &Path,
    work: &Path,
    dest: &Path,
) -> Result<(u64, u64), PatchFailure> {
    let header = read_header(gz, entry)?;
    // 動態 wad 每次都從頭組，免得沿用到上次換檔失敗留下的元素
    let _ = fs::remove_file(work);
    let prepared = prepare(entry, &header, work, dest)?;
    let valid: Vec<&Element> = prepared.valid.iter().collect();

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

    /// 相鄰的缺漏元素合併成一段，超過上限就切開；空元素不下載。
    #[test]
    fn ranges_merge_adjacent_elements_and_split_at_the_cap() {
        let e = |offset, stored| Element {
            name: String::new(),
            offset,
            size: stored,
            stored,
            crc: 0,
        };
        let prepared = Prepared {
            valid: vec![],
            missing: vec![e(30, 5), e(10, 10), e(20, 10), e(40, 0), e(50, 3)],
        };
        assert_eq!(prepared.missing_bytes(), 28);
        assert_eq!(
            prepared.ranges(8),
            [(10, 8), (18, 8), (26, 8), (34, 1), (50, 3)]
        );
    }

    /// 重試時暫存裡 CRC 已對的元素保留，不用再抓。
    #[test]
    fn prepare_resumes_verified_elements_from_the_work_file() {
        let dir = tempfile::tempdir().unwrap();
        let (dest, work) = (dir.path().join("m.wad"), dir.path().join("w"));
        let (full, header_len) = wad(&[("a", b"AAAA"), ("b", b"BBBB")], &[]);
        let mut half = full.clone();
        half[header_len + 4..].fill(0);
        fs::write(&work, &half).unwrap();
        let entry = FileEntry {
            file_type: crate::launcher::patch::list::WAD,
            ..entry(&full, header_len)
        };

        let prepared = prepare(&entry, &full[..header_len], &work, &dest).unwrap();
        assert_eq!(prepared.valid.len(), 1);
        assert_eq!(prepared.missing.len(), 1);
        assert_eq!(prepared.missing[0].name, "b");
        assert!(verify_missing(&prepared, &work).is_err());
        write_at(&work, (header_len + 4) as u64, b"BBBB").unwrap();
        verify_missing(&prepared, &work).unwrap();
        assert_eq!(fs::read(&work).unwrap(), full);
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
