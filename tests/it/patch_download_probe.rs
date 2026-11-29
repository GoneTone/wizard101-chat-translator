//! 手動驗證下載規則：連官方更新伺服器，下載清單與每種 FileType 各兩個最小的檔並核對 CRC。

use std::io::Read;

use flate2::read::GzDecoder;
use wizard101_chat_translator::launcher::patch::crc::ki_crc;
use wizard101_chat_translator::launcher::patch::list::{DYNAMIC_WAD, FileEntry, parse_file_list};
use wizard101_chat_translator::launcher::patch::server::list_location;
use wizard101_chat_translator::launcher::patch::url::{file_url, is_gzip};
use wizard101_chat_translator::net::download_client;

const HOST: &str = "patch.us.wizard101.com";
const PORT: u16 = 12500;
const PROBED_TYPES: [u32; 4] = [1, 3, 4, 5];
const PER_TYPE: usize = 2;

/// 下載一個檔，回傳（原始位元組, HTTP 狀態, 下載位元組數）；失敗回傳錯誤字串。
async fn fetch(client: &reqwest::Client, url: &str) -> Result<(Vec<u8>, u16, usize), String> {
    let resp = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("GET failed: {e}"))?;
    let status = resp.status().as_u16();
    if !resp.status().is_success() {
        return Err(format!("HTTP {status}"));
    }
    let raw = resp
        .bytes()
        .await
        .map_err(|e| format!("body failed: {e}"))?;
    Ok((raw.to_vec(), status, raw.len()))
}

fn decode(entry: &FileEntry, raw: Vec<u8>) -> Result<Vec<u8>, String> {
    if !is_gzip(entry) && entry.file_type != DYNAMIC_WAD {
        return Ok(raw);
    }
    let mut out = Vec::new();
    GzDecoder::new(raw.as_slice())
        .read_to_end(&mut out)
        .map_err(|e| format!("gunzip failed: {e}"))?;
    Ok(out)
}

#[tokio::test]
#[ignore = "connects to the official patch server; run only with the user's consent"]
async fn probe_download_rules() {
    let loc = list_location(HOST, PORT).await.expect("list location");
    println!("list location: {loc:?}");
    let client = download_client(&loc.url);

    let (list_bytes, status, _) = fetch(&client, &loc.url).await.expect("download list");
    println!(
        "list: url={} status={status} bytes={}",
        loc.url,
        list_bytes.len()
    );
    assert_eq!(list_bytes.len() as u64, u64::from(loc.size), "list size");
    assert_eq!(ki_crc(&list_bytes), loc.crc, "list crc");
    let entries = parse_file_list(&list_bytes).expect("parse list");

    // 每個檔的結果先收集，最後一次斷言，避免一種型別失敗就蓋掉其他型別的觀察。
    let mut failures = Vec::new();
    for file_type in PROBED_TYPES {
        let mut candidates: Vec<&FileEntry> = entries
            .iter()
            .filter(|e| e.file_type == file_type && e.size > 0)
            .collect();
        candidates.sort_by_key(|e| e.size);
        if candidates.is_empty() {
            println!("type {file_type}: no entries");
            failures.push(format!("type {file_type}: no entries in list"));
        }
        for entry in candidates.into_iter().take(PER_TYPE) {
            let url = file_url(&loc, entry);
            let result = async {
                let (raw, status, downloaded) = fetch(&client, &url).await?;
                let bytes = decode(entry, raw)?;
                // 動態 wad 只下載檔頭，比的是檔頭的長度與 CRC
                let (size, crc) = if entry.file_type == DYNAMIC_WAD {
                    (entry.header_size, entry.header_crc)
                } else {
                    (entry.size, entry.crc)
                };
                let crc_ok = ki_crc(&bytes) == crc;
                let size_ok = bytes.len() as u64 == u64::from(size);
                println!(
                    "type {file_type}: url={url} status={status} downloaded={downloaded} decoded={} expected={size} crc_ok={crc_ok}",
                    bytes.len()
                );
                if crc_ok && size_ok {
                    Ok(())
                } else {
                    Err(format!("crc_ok={crc_ok} size_ok={size_ok}"))
                }
            }
            .await;
            if let Err(e) = result {
                println!("type {file_type}: url={url} FAILED {e}");
                failures.push(format!("type {file_type} {url}: {e}"));
            }
        }
    }
    assert!(failures.is_empty(), "probe failures: {failures:#?}");
}

/// 只抓一個動態 wad 的檔頭：清單用 `W101_ROOT` 安裝裡與伺服器 CRC 相同的那份，解壓後要等於本機檔頭；`W101_WAD_SRC` 指定檔名。
#[tokio::test]
#[ignore = "connects to the official patch server; run only with the user's consent"]
async fn probe_dynamic_wad_header() {
    let root = std::path::PathBuf::from(std::env::var("W101_ROOT").expect("W101_ROOT"));
    let src = std::env::var("W101_WAD_SRC").expect("W101_WAD_SRC");
    let loc = list_location(HOST, PORT).await.expect("list location");
    let list = std::fs::read(root.join("PatchInfo/LatestFileList.bin")).expect("local list");
    assert_eq!(
        ki_crc(&list),
        loc.crc,
        "local list is not the server's current list"
    );
    let entries = parse_file_list(&list).expect("parse list");
    let entry = entries.iter().find(|e| e.src == src).expect("entry");
    assert_eq!(entry.file_type, DYNAMIC_WAD);

    let url = file_url(&loc, entry);
    let client = download_client(&url);
    let (raw, status, downloaded) = fetch(&client, &url).await.expect("download header");
    let header = decode(entry, raw).expect("gunzip");
    let local = std::fs::read(root.join(entry.local_path())).expect("local wad");
    println!(
        "url={url} status={status} downloaded={downloaded} compressed_header_size={} decoded={} header_size={}",
        entry.compressed_header_size,
        header.len(),
        entry.header_size
    );
    assert_eq!(ki_crc(&header), entry.header_crc, "header crc");
    assert!(
        header == local[..header.len()],
        "header differs from the local wad"
    );
}

/// 整檔下載一個大檔，中斷就用 Range 從已收到的位置續傳，記下每次中斷的位置與耗時；`W101_ROOT` 提供清單，`W101_WAD_SRC` 指定檔名，`W101_PROBE_DIR` 放下載結果。
#[tokio::test]
#[ignore = "downloads a large file from the official patch server; run only with the user's consent"]
async fn probe_large_download_resume() {
    use futures_util::StreamExt;
    use std::io::Write;
    use std::time::Instant;

    let root = std::path::PathBuf::from(std::env::var("W101_ROOT").expect("W101_ROOT"));
    let src = std::env::var("W101_WAD_SRC").expect("W101_WAD_SRC");
    let out = std::path::PathBuf::from(std::env::var("W101_PROBE_DIR").expect("W101_PROBE_DIR"));
    let loc = list_location(HOST, PORT).await.expect("list location");
    let list = std::fs::read(root.join("PatchInfo/LatestFileList.bin")).expect("local list");
    assert_eq!(ki_crc(&list), loc.crc, "local list is not current");
    let entries = parse_file_list(&list).expect("parse list");
    let entry = entries.iter().find(|e| e.src == src).expect("entry");
    let url = format!("{}/{}{}", loc.prefix, entry.src, loc.suffix);
    let client = download_client(&url);
    let path = out.join("probe.bin");
    let mut file = std::fs::File::create(&path).unwrap();
    let size = u64::from(entry.size);
    let mut have = 0u64;
    let started = Instant::now();
    for attempt in 1..=20 {
        let begun = Instant::now();
        let mut req = client.get(&url);
        if have > 0 {
            req = req.header("Range", format!("bytes={have}-"));
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                println!(
                    "attempt {attempt}: send failed after {:?}: {e:?}",
                    begun.elapsed()
                );
                continue;
            }
        };
        println!(
            "attempt {attempt}: status={} content-length={:?} content-range={:?} accept-ranges={:?} from={have}",
            resp.status(),
            resp.content_length(),
            resp.headers().get("content-range"),
            resp.headers().get("accept-ranges")
        );
        let start_have = have;
        let mut stream = resp.bytes_stream();
        let mut error = None;
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(b) => {
                    file.write_all(&b).unwrap();
                    have += b.len() as u64;
                }
                Err(e) => {
                    error = Some(format!("{e:?}"));
                    break;
                }
            }
        }
        let secs = begun.elapsed().as_secs_f64();
        println!(
            "attempt {attempt}: received={} total={have}/{size} elapsed={secs:.1}s rate={:.1}MB/s error={error:?}",
            have - start_have,
            (have - start_have) as f64 / secs / 1e6
        );
        if error.is_none() && have >= size {
            break;
        }
    }
    file.sync_all().unwrap();
    drop(file);
    let crc = ki_crc(&std::fs::read(&path).unwrap());
    println!(
        "done: bytes={have} expected={size} crc_ok={} total_elapsed={:.1}s",
        crc == entry.crc,
        started.elapsed().as_secs_f64()
    );
    assert_eq!(crc, entry.crc);
}

/// 對一個檔送幾個 Range 請求，印狀態、標頭、收到的位元組與錯誤；`W101_RANGES` 以逗號分隔，如 `0-1048575,121634816-`，`-` 開頭代表不帶 Range。
#[tokio::test]
#[ignore = "contacts the official patch server; run only with the user's consent"]
async fn probe_ranges() {
    use futures_util::StreamExt;
    use std::time::Instant;

    let root = std::path::PathBuf::from(std::env::var("W101_ROOT").expect("W101_ROOT"));
    let src = std::env::var("W101_WAD_SRC").expect("W101_WAD_SRC");
    let ranges = std::env::var("W101_RANGES").expect("W101_RANGES");
    let loc = list_location(HOST, PORT).await.expect("list location");
    let list = std::fs::read(root.join("PatchInfo/LatestFileList.bin")).expect("local list");
    assert_eq!(ki_crc(&list), loc.crc, "local list is not current");
    let entries = parse_file_list(&list).expect("parse list");
    let entry = entries.iter().find(|e| e.src == src).expect("entry");
    let url = format!("{}/{}{}", loc.prefix, entry.src, loc.suffix);
    let client = download_client(&url);
    for range in ranges.split(',') {
        let begun = Instant::now();
        let mut req = client.get(&url);
        if range != "-" {
            req = req.header("Range", format!("bytes={range}"));
        }
        let resp = match req.send().await {
            Ok(r) => r,
            Err(e) => {
                println!(
                    "range {range}: send failed after {:?}: {e:?}",
                    begun.elapsed()
                );
                continue;
            }
        };
        let head = format!(
            "status={} content-length={:?} content-range={:?}",
            resp.status(),
            resp.content_length(),
            resp.headers().get("content-range")
        );
        let mut stream = resp.bytes_stream();
        let (mut got, mut error) = (0u64, None);
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(b) => got += b.len() as u64,
                Err(e) => {
                    error = Some(format!("{e:?}"));
                    break;
                }
            }
        }
        println!(
            "range {range}: {head} received={got} elapsed={:.1}s error={error:?}",
            begun.elapsed().as_secs_f64()
        );
    }
}
