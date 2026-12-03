//! 下載單一遊戲檔到暫存，CRC 驗證後換上正式位置。

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use flate2::read::GzDecoder;
use futures_util::StreamExt;

use super::PatchFailure;
use super::cache::file_stamp;
use super::crc::ki_crc_reader;
use super::list::{DYNAMIC_WAD, FileEntry, WAD};
use super::url::is_gzip;
use super::wad;
use crate::logs::log;
use crate::net::{content_range, error_chain};
use crate::util::with_suffix;

/// 下載暫存檔路徑：`<dest>.w101tmp`。
pub fn temp_path(dest: &Path) -> PathBuf {
    with_suffix(dest, ".w101tmp")
}

/// gzip 檔解壓、wad 重組用的暫存路徑：`<dest>.w101tmp2`。
pub fn decoded_path(dest: &Path) -> PathBuf {
    with_suffix(dest, ".w101tmp2")
}

/// 刪掉 `dest` 上次中斷留下的下載、解壓與 `.utd` 暫存。
pub fn remove_temps(dest: &Path) {
    let utd_temp = with_suffix(&wad::utd_path(dest), ".w101tmp");
    for temp in [temp_path(dest), decoded_path(dest), utd_temp] {
        if let Err(e) = fs::remove_file(&temp)
            && e.kind() != io::ErrorKind::NotFound
        {
            log(format!(
                "[patch] cannot remove stale temp {}: {e}",
                temp.display()
            ));
        }
    }
}

pub(crate) fn io_failure(e: io::Error) -> PatchFailure {
    PatchFailure::Io(e.to_string())
}

/// 串流下載 `url` 到 `temp`，每塊累加 `done`：`temp` 已有內容就用 Range 從結尾續傳（伺服器回 200 就從頭寫）。
///
/// 總長超過 `limit` 會刪掉暫存並中止；連線中斷則保留暫存，重試時接著下載。
pub async fn fetch_to(
    http: &reqwest::Client,
    url: &str,
    temp: &Path,
    done: &AtomicU64,
    limit: Option<u64>,
) -> Result<(), PatchFailure> {
    let have = fs::metadata(temp).map_or(0, |m| m.len());
    let mut request = http.get(url);
    if have > 0 {
        request = request.header("Range", format!("bytes={have}-"));
    }
    let response = request.send().await.map_err(|e| {
        let e = error_chain(e);
        log(format!(
            "[patch] download failed: url={url} from={have} error={e}"
        ));
        PatchFailure::Download(e)
    })?;
    let status = response.status();
    let from = match status {
        reqwest::StatusCode::OK => 0,
        reqwest::StatusCode::PARTIAL_CONTENT
            if have > 0 && content_range(&response).map(|r| r.0) == Some(have) =>
        {
            have
        }
        // 上次其實已收完：交給 CRC 驗證，不對就整個重下
        reqwest::StatusCode::RANGE_NOT_SATISFIABLE if have > 0 => {
            log(format!(
                "[patch] download already complete: url={url} bytes={have}"
            ));
            done.fetch_add(have, Ordering::Relaxed);
            return Ok(());
        }
        _ => {
            log(format!(
                "[patch] download HTTP {status} url={url} from={have} content_range={:?}",
                response.headers().get(reqwest::header::CONTENT_RANGE)
            ));
            let _ = fs::remove_file(temp);
            return Err(PatchFailure::Download(format!("HTTP {status}")));
        }
    };
    write_stream(response, url, temp, from, done, limit).await
}

async fn write_stream(
    response: reqwest::Response,
    url: &str,
    temp: &Path,
    from: u64,
    done: &AtomicU64,
    limit: Option<u64>,
) -> Result<(), PatchFailure> {
    let mut file = if from == 0 {
        File::create(temp)
    } else {
        OpenOptions::new().append(true).open(temp)
    }
    .map_err(io_failure)?;
    done.fetch_add(from, Ordering::Relaxed);
    let mut stream = response.bytes_stream();
    let mut received = from;
    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| {
            let e = error_chain(e);
            log(format!(
                "[patch] download interrupted: url={url} from={from} received={received} error={e}"
            ));
            PatchFailure::Download(e)
        })?;
        received += bytes.len() as u64;
        if let Some(limit) = limit
            && received > limit
        {
            log(format!(
                "[patch] download larger than expected: url={url} limit={limit} received={received}"
            ));
            drop(file);
            let _ = fs::remove_file(temp);
            return Err(PatchFailure::Download(format!(
                "response larger than the expected {limit} bytes"
            )));
        }
        // 不用 block_in_place：current-thread runtime 會 panic，且每塊都很小。
        file.write_all(&bytes).map_err(io_failure)?;
        done.fetch_add(bytes.len() as u64, Ordering::Relaxed);
    }
    file.sync_all().map_err(io_failure)
}

/// 用 Range 下載 `url` 從 `start` 起的 `len` 位元組；伺服器要回 206、範圍相符，且剛好收到 `len` 位元組。
///
/// 伺服器不理 Range、回整檔（200）時回 `None`，由呼叫端改用整檔下載。
pub async fn fetch_range(
    http: &reqwest::Client,
    url: &str,
    start: u64,
    len: u64,
    done: &AtomicU64,
) -> Result<Option<Vec<u8>>, PatchFailure> {
    let end = start + len - 1;
    let fail = |what: String| {
        log(format!(
            "[patch] range download failed: url={url} range={start}-{end} {what}"
        ));
        PatchFailure::Download(what)
    };
    let response = http
        .get(url)
        .header("Range", format!("bytes={start}-{end}"))
        .send()
        .await
        .map_err(|e| fail(error_chain(e)))?;
    let status = response.status();
    if status == reqwest::StatusCode::OK {
        log(format!(
            "[patch] range ignored by server: url={url} range={start}-{end}"
        ));
        return Ok(None);
    }
    if status != reqwest::StatusCode::PARTIAL_CONTENT
        || content_range(&response) != Some((start, end))
    {
        return Err(fail(format!(
            "HTTP {status} content_range={:?}",
            response.headers().get(reqwest::header::CONTENT_RANGE)
        )));
    }
    let mut out = Vec::with_capacity(len as usize);
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let bytes =
            chunk.map_err(|e| fail(format!("{} after {} bytes", error_chain(e), out.len())))?;
        if (out.len() + bytes.len()) as u64 > len {
            return Err(fail("server sent more than requested".into()));
        }
        out.extend_from_slice(&bytes);
        done.fetch_add(bytes.len() as u64, Ordering::Relaxed);
    }
    if out.len() as u64 != len {
        return Err(fail(format!("received {} of {len} bytes", out.len())));
    }
    Ok(Some(out))
}

/// 驗證下載內容的 CRC 與大小後換上 `dest`，回新檔的 `file_stamp`；失敗時 `dest` 不動。
///
/// `by_elements` 表示這次是依檔頭逐元素組成（內容在 `decoded_path`），否則是整檔下載到 `temp`。
pub fn install_file(
    entry: &FileEntry,
    temp: &Path,
    dest: &Path,
    by_elements: bool,
) -> Result<(u64, u64), PatchFailure> {
    let decoded = decoded_path(dest);
    if entry.file_type == DYNAMIC_WAD {
        let result = wad::rebuild(entry, temp, &decoded, dest);
        let _ = fs::remove_file(&decoded);
        let _ = fs::remove_file(temp);
        return result;
    }
    if by_elements {
        // 整檔 CRC 對才換上；不對就整個丟掉，重試時從頭組
        let outcome = verify_and_swap(entry, &decoded, dest);
        let _ = fs::remove_file(&decoded);
        let _ = fs::remove_file(temp);
        outcome?;
        let _ = fs::remove_file(wad::utd_path(dest));
        return file_stamp(dest)
            .ok_or_else(|| PatchFailure::Io(format!("cannot stat {}", dest.display())));
    }
    let outcome = if is_gzip(entry) {
        gunzip(temp, &decoded, u64::from(entry.size))
            .map_err(|e| PatchFailure::Download(format!("gunzip failed: {e}")))
            .and_then(|()| verify_and_swap(entry, &decoded, dest))
    } else {
        verify_and_swap(entry, temp, dest)
    };
    let _ = fs::remove_file(&decoded);
    let _ = fs::remove_file(temp);
    outcome?;
    if entry.file_type == WAD {
        let _ = fs::remove_file(wad::utd_path(dest));
    }
    file_stamp(dest).ok_or_else(|| PatchFailure::Io(format!("cannot stat {}", dest.display())))
}

/// 解壓到 `to`，最多寫 `max + 1` 位元組（多出的一個位元組讓大小檢查擋下）。
fn gunzip(from: &Path, to: &Path, max: u64) -> io::Result<()> {
    let mut decoder = GzDecoder::new(File::open(from)?).take(max + 1);
    let mut out = File::create(to)?;
    io::copy(&mut decoder, &mut out)?;
    out.sync_all()
}

fn verify_and_swap(entry: &FileEntry, source: &Path, dest: &Path) -> Result<(), PatchFailure> {
    let size = fs::metadata(source).map_err(io_failure)?.len();
    let crc = ki_crc_reader(File::open(source).map_err(io_failure)?).map_err(io_failure)?;
    if crc != entry.crc || size != u64::from(entry.size) {
        log(format!(
            "[patch] CRC mismatch file={} expected_crc={:08x} actual_crc={crc:08x} expected_size={} actual_size={size}",
            entry.src, entry.crc, entry.size
        ));
        return Err(PatchFailure::Download(format!(
            "CRC mismatch for {}: expected {:08x}/{} bytes, got {crc:08x}/{size} bytes",
            entry.src, entry.crc, entry.size
        )));
    }
    if let Some(parent) = dest.parent() {
        fs::create_dir_all(parent).map_err(io_failure)?;
    }
    fs::rename(source, dest).map_err(io_failure)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::launcher::patch::crc::ki_crc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn entry(file_type: u32, body: &[u8]) -> FileEntry {
        FileEntry {
            package: String::new(),
            src: "f.dat".into(),
            tar: String::new(),
            file_type,
            size: body.len() as u32,
            crc: ki_crc(body),
            ..FileEntry::default()
        }
    }

    pub(crate) fn gzip(data: &[u8]) -> Vec<u8> {
        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        enc.write_all(data).unwrap();
        enc.finish().unwrap()
    }

    #[test]
    fn install_file_replaces_after_crc_check() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("sub/f.dat");
        let temp = temp_path(&dest);
        fs::create_dir_all(dest.parent().unwrap()).unwrap();
        fs::write(&dest, b"old").unwrap();
        fs::write(&temp, b"new content").unwrap();
        let stamp = install_file(&entry(1, b"new content"), &temp, &dest, false).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"new content");
        assert_eq!(stamp.0, 11);
        assert!(!temp.exists());
    }

    #[test]
    fn install_file_creates_missing_parent_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("a/b/f.dat");
        let temp = dir.path().join("f.w101tmp");
        fs::write(&temp, b"abc").unwrap();
        install_file(&entry(1, b"abc"), &temp, &dest, false).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"abc");
    }

    #[test]
    fn install_file_rejects_bad_crc_and_keeps_original() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("f.dat");
        let temp = temp_path(&dest);
        fs::write(&dest, b"old").unwrap();
        fs::write(&temp, b"corrupted!!").unwrap();
        let err = install_file(&entry(1, b"new content"), &temp, &dest, false).unwrap_err();
        assert!(matches!(err, PatchFailure::Download(m) if m.contains("CRC mismatch")));
        assert_eq!(fs::read(&dest).unwrap(), b"old");
        assert!(!temp.exists());
        assert!(!with_suffix(&dest, ".w101tmp2").exists());
    }

    #[test]
    fn install_file_gunzips_type_4() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("f.dat");
        let temp = temp_path(&dest);
        fs::write(&temp, gzip(b"plain bytes")).unwrap();
        install_file(&entry(4, b"plain bytes"), &temp, &dest, false).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), b"plain bytes");
        assert!(!temp.exists());
        assert!(!with_suffix(&dest, ".w101tmp2").exists());
    }

    #[test]
    fn install_file_removes_utd_for_type_3() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("Foo-WorldData.wad");
        let utd = with_suffix(&dest, ".utd");
        fs::write(&utd, b"x").unwrap();
        fs::write(temp_path(&dest), b"wad").unwrap();
        install_file(&entry(3, b"wad"), &temp_path(&dest), &dest, false).unwrap();
        assert!(!utd.exists());

        let other = dir.path().join("g.dat");
        let other_utd = with_suffix(&other, ".utd");
        fs::write(&other_utd, b"x").unwrap();
        fs::write(temp_path(&other), b"abc").unwrap();
        install_file(&entry(1, b"abc"), &temp_path(&other), &other, false).unwrap();
        assert!(other_utd.exists());
    }

    #[test]
    fn install_file_rejects_corrupt_gzip_and_keeps_original() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("f.dat");
        let temp = temp_path(&dest);
        fs::write(&dest, b"old").unwrap();
        fs::write(&temp, b"definitely not gzip").unwrap();
        let err = install_file(&entry(4, b"plain bytes"), &temp, &dest, false).unwrap_err();
        assert!(matches!(err, PatchFailure::Download(m) if m.contains("gunzip")));
        assert_eq!(fs::read(&dest).unwrap(), b"old");
        assert!(!temp.exists());
        assert!(!with_suffix(&dest, ".w101tmp2").exists());
    }

    #[test]
    fn install_file_rejects_oversized_gzip_output() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("f.dat");
        let temp = temp_path(&dest);
        fs::write(&dest, b"old").unwrap();
        fs::write(&temp, gzip(&vec![0u8; 100_000])).unwrap();
        let err = install_file(&entry(4, b"tiny"), &temp, &dest, false).unwrap_err();
        assert!(matches!(err, PatchFailure::Download(m) if m.contains("CRC mismatch")));
        assert_eq!(fs::read(&dest).unwrap(), b"old");
        assert!(!with_suffix(&dest, ".w101tmp2").exists());
    }

    #[tokio::test]
    async fn fetch_to_keeps_partial_temp_on_disconnect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            read_request(&mut s).await;
            s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\nshort")
                .await
                .unwrap();
            let _ = s.shutdown().await;
        });
        let url = format!("http://127.0.0.1:{port}/f");
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join("f.w101tmp");
        let http = crate::net::download_client(&url);
        let err = fetch_to(&http, &url, &temp, &AtomicU64::new(0), None)
            .await
            .unwrap_err();
        assert!(matches!(err, PatchFailure::Download(_)));
        assert_eq!(fs::read(&temp).unwrap(), b"short");
    }

    /// 讀完整個請求標頭：沒讀完就關連線，Windows 會送 reset 讓用戶端讀不到回應。
    async fn read_request(s: &mut tokio::net::TcpStream) -> String {
        let mut request = Vec::new();
        let mut buf = [0u8; 1024];
        while !request.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = s.read(&mut buf).await.unwrap();
            if n == 0 {
                break;
            }
            request.extend_from_slice(&buf[..n]);
        }
        String::from_utf8_lossy(&request).to_ascii_lowercase()
    }

    async fn serve_once(status: &'static str, body: Vec<u8>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            read_request(&mut s).await;
            let head = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            s.write_all(head.as_bytes()).await.unwrap();
            s.write_all(&body).await.unwrap();
            let _ = s.shutdown().await;
        });
        format!("http://127.0.0.1:{port}/f")
    }

    #[tokio::test]
    async fn fetch_to_streams_and_counts() {
        let body = vec![7u8; 200_000];
        let url = serve_once("200 OK", body.clone()).await;
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join("f.w101tmp");
        fs::write(&temp, b"stale and longer than nothing").unwrap();
        let done = AtomicU64::new(0);
        let http = crate::net::download_client(&url);
        fetch_to(&http, &url, &temp, &done, Some(200_000))
            .await
            .unwrap();
        assert_eq!(fs::read(&temp).unwrap(), body);
        assert_eq!(done.load(Ordering::Relaxed), 200_000);
    }

    #[tokio::test]
    async fn fetch_to_reports_http_status() {
        let url = serve_once("404 Not Found", b"nope".to_vec()).await;
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join("f.w101tmp");
        let http = crate::net::download_client(&url);
        let err = fetch_to(&http, &url, &temp, &AtomicU64::new(0), None)
            .await
            .unwrap_err();
        assert_eq!(err, PatchFailure::Download("HTTP 404 Not Found".into()));
        assert!(!temp.exists());
    }

    #[tokio::test]
    async fn fetch_to_stops_past_the_expected_size() {
        let url = serve_once("200 OK", vec![1u8; 100]).await;
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join("f.w101tmp");
        let http = crate::net::download_client(&url);
        let err = fetch_to(&http, &url, &temp, &AtomicU64::new(0), Some(99))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, PatchFailure::Download(m) if m.contains("larger")),
            "{err:?}"
        );
        assert!(!temp.exists());
    }

    /// 只接一個連線：把請求的 Range 標頭（沒有就是空字串）交給 `respond`，送回它組的回應。
    async fn serve_range(respond: impl FnOnce(&str) -> Vec<u8> + Send + 'static) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut s, _) = listener.accept().await.unwrap();
            let request = read_request(&mut s).await;
            let range = request
                .lines()
                .find_map(|l| l.strip_prefix("range: bytes="))
                .unwrap_or("")
                .to_owned();
            s.write_all(&respond(&range)).await.unwrap();
            let _ = s.shutdown().await;
        });
        format!("http://127.0.0.1:{port}/f")
    }

    fn partial(start: u64, end: u64, total: u64, body: &[u8]) -> Vec<u8> {
        let mut out = format!(
            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{total}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            body.len()
        )
        .into_bytes();
        out.extend_from_slice(body);
        out
    }

    #[tokio::test]
    async fn fetch_to_resumes_from_the_partial_temp() {
        let url = serve_range(|range| {
            assert_eq!(range, "5-");
            partial(5, 9, 10, b"56789")
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join("f.w101tmp");
        fs::write(&temp, b"01234").unwrap();
        let done = AtomicU64::new(0);
        let http = crate::net::download_client(&url);
        fetch_to(&http, &url, &temp, &done, Some(10)).await.unwrap();
        assert_eq!(fs::read(&temp).unwrap(), b"0123456789");
        assert_eq!(done.load(Ordering::Relaxed), 10);
    }

    /// 伺服器回的範圍不是要的起點：丟掉暫存，重試時從頭來。
    #[tokio::test]
    async fn fetch_to_drops_the_temp_on_a_mismatched_range() {
        let url = serve_range(|_| partial(0, 9, 10, b"0123456789")).await;
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join("f.w101tmp");
        fs::write(&temp, b"01234").unwrap();
        let http = crate::net::download_client(&url);
        let err = fetch_to(&http, &url, &temp, &AtomicU64::new(0), Some(10))
            .await
            .unwrap_err();
        assert!(matches!(err, PatchFailure::Download(_)), "{err:?}");
        assert!(!temp.exists());
    }

    /// 上次其實已收完（416）：保留暫存交給 CRC 驗證。
    #[tokio::test]
    async fn fetch_to_keeps_a_complete_temp_on_416() {
        let url = serve_range(|_| {
            b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                .to_vec()
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join("f.w101tmp");
        fs::write(&temp, b"0123456789").unwrap();
        let done = AtomicU64::new(0);
        let http = crate::net::download_client(&url);
        fetch_to(&http, &url, &temp, &done, Some(10)).await.unwrap();
        assert_eq!(fs::read(&temp).unwrap(), b"0123456789");
        assert_eq!(done.load(Ordering::Relaxed), 10);
    }

    #[tokio::test]
    async fn fetch_range_returns_exactly_the_requested_bytes() {
        let url = serve_range(|range| {
            assert_eq!(range, "3-6");
            partial(3, 6, 10, b"3456")
        })
        .await;
        let done = AtomicU64::new(0);
        let http = crate::net::download_client(&url);
        let bytes = fetch_range(&http, &url, 3, 4, &done).await.unwrap();
        assert_eq!(bytes.as_deref(), Some(&b"3456"[..]));
        assert_eq!(done.load(Ordering::Relaxed), 4);
    }

    /// 伺服器不理 Range 回整檔（200）：回 `None` 讓呼叫端改整檔下載。
    #[tokio::test]
    async fn fetch_range_reports_an_ignored_range() {
        let url = serve_range(|_| {
            b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n0123456789".to_vec()
        })
        .await;
        let http = crate::net::download_client(&url);
        let result = fetch_range(&http, &url, 3, 4, &AtomicU64::new(0)).await;
        assert_eq!(result, Ok(None));
    }

    /// 伺服器回 Range 時 200 就從頭寫，不接在舊內容後面。
    #[tokio::test]
    async fn fetch_to_restarts_when_the_server_ignores_the_range() {
        let url = serve_range(|range| {
            assert_eq!(range, "5-");
            b"HTTP/1.1 200 OK\r\nContent-Length: 10\r\nConnection: close\r\n\r\n0123456789".to_vec()
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join("f.w101tmp");
        fs::write(&temp, b"xxxxx").unwrap();
        let done = AtomicU64::new(0);
        let http = crate::net::download_client(&url);
        fetch_to(&http, &url, &temp, &done, Some(10)).await.unwrap();
        assert_eq!(fs::read(&temp).unwrap(), b"0123456789");
        assert_eq!(done.load(Ordering::Relaxed), 10);
    }

    /// 回的範圍不對或少給：失敗，不寫錯位置。
    #[tokio::test]
    async fn fetch_range_rejects_anything_but_the_exact_range() {
        let responses: [Vec<u8>; 2] = [partial(2, 5, 10, b"2345"), partial(3, 6, 10, b"34")];
        for response in responses {
            let url = serve_range(move |_| response).await;
            let http = crate::net::download_client(&url);
            let result = fetch_range(&http, &url, 3, 4, &AtomicU64::new(0)).await;
            assert!(
                matches!(result, Err(PatchFailure::Download(_))),
                "{result:?}"
            );
        }
    }
}
