//! 整份安裝的檢查與（官網版）更新流程。

use std::collections::{BTreeSet, HashMap};
use std::fs::{self, File};
use std::future::Future;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::time::MissedTickBehavior;
use windows_sys::Win32::Foundation::{ERROR_LOCK_VIOLATION, ERROR_SHARING_VIOLATION};

use super::PatchFailure;
use super::cache::{CacheRecord, PackageRecords, file_stamp, is_fresh, record_for, record_path};
use super::crc::{ki_crc, ki_crc_reader};
use super::fetch::{self, install_file};
use super::list::{DYNAMIC_WAD, FileEntry, parse_file_list, read_local_packages, select};
use super::server::{self, ListLocation};
use super::url::{file_url, header_url, is_gzip};
use super::wad;
use crate::launcher::install::{Install, InstallSource};
use crate::launcher::running;
use crate::local::download::{self, FREE_SPACE_MARGIN};
use crate::logs::log;
use crate::net;

/// 一份安裝的檢查進度與結果，送給介面顯示。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PatchStatus {
    Connecting,
    Checking { done: u64, total: u64 },
    Downloading { done: u64, total: u64 },
    UpToDate,
    Updated,
    Failed(PatchFailure),
}

/// 檢查通過的結果：有沒有下載、整個檢查花的秒數（四捨五入）。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PatchOutcome {
    pub downloaded: bool,
    pub seconds: u64,
}

/// 檢查流程對外的相依（連線、下載、程序與磁碟），測試時換成假的。
pub trait PatchEnv: Sync {
    fn list_location(
        &self,
        install: &Install,
    ) -> impl Future<Output = Result<ListLocation, PatchFailure>> + Send;
    /// 下載到 `temp`；收到超過 `limit` 位元組就失敗。
    fn fetch(
        &self,
        url: &str,
        temp: &Path,
        done: &AtomicU64,
        limit: Option<u64>,
    ) -> impl Future<Output = Result<(), PatchFailure>> + Send;
    /// 用 Range 下載 `url` 從 `start` 起的 `len` 位元組，每塊累加 `done`；伺服器不理 Range（回 200）時回 `None`。
    fn fetch_range(
        &self,
        url: &str,
        start: u64,
        len: u64,
        done: &AtomicU64,
    ) -> impl Future<Output = Result<Option<Vec<u8>>, PatchFailure>> + Send;
    fn install_busy(&self, root: &Path) -> impl Future<Output = bool> + Send;
    fn free_space(&self, dir: &Path) -> Result<u64, PatchFailure>;
    /// 算檔案 CRC 的函式；測試換成會模擬檔案被鎖住的版本。
    fn hasher(&self) -> Hasher {
        file_crc
    }
}

/// 實際連線、下載與查程序的 `PatchEnv`。
pub struct SystemPatchEnv {
    http: reqwest::Client,
}

impl SystemPatchEnv {
    pub fn new() -> Self {
        Self {
            http: net::download_client("http://versionak.us.wizard101.com"),
        }
    }
}

impl Default for SystemPatchEnv {
    fn default() -> Self {
        Self::new()
    }
}

impl PatchEnv for SystemPatchEnv {
    async fn list_location(&self, install: &Install) -> Result<ListLocation, PatchFailure> {
        let (host, port) = server::patch_server(&install.root)?;
        server::list_location(&host, port).await
    }

    async fn fetch(
        &self,
        url: &str,
        temp: &Path,
        done: &AtomicU64,
        limit: Option<u64>,
    ) -> Result<(), PatchFailure> {
        fetch::fetch_to(&self.http, url, temp, done, limit).await
    }

    async fn fetch_range(
        &self,
        url: &str,
        start: u64,
        len: u64,
        done: &AtomicU64,
    ) -> Result<Option<Vec<u8>>, PatchFailure> {
        fetch::fetch_range(&self.http, url, start, len, done).await
    }

    async fn install_busy(&self, root: &Path) -> bool {
        let root = root.to_path_buf();
        // 列舉程序是同步呼叫，不能卡住非同步執行緒；查不了就當成開著
        tokio::task::spawn_blocking(move || running::install_busy(&root))
            .await
            .unwrap_or_else(|e| {
                log(format!(
                    "[patch] install busy check failed, assuming busy: {e}"
                ));
                true
            })
    }

    fn free_space(&self, dir: &Path) -> Result<u64, PatchFailure> {
        download::free_space(dir).map_err(|e| PatchFailure::Io(format!("{}: {e}", dir.display())))
    }
}

/// 檢查一份安裝；官網版順便下載變動的檔案，Steam 版只檢查。
///
/// 一開始先回報 `Connecting`；成功回報 `UpToDate`／`Updated`、失敗回報 `Failed`，各恰好一次；無論成敗都會試著存已驗證的紀錄，存不了只記 log。
pub async fn check_install<E: PatchEnv>(
    install: &Install,
    env: &E,
    report: &(dyn Fn(PatchStatus) + Sync),
) -> Result<PatchOutcome, PatchFailure> {
    let started = Instant::now();
    let root = &install.root;
    log(format!(
        "[patch] check start: source={:?} root={}",
        install.source,
        root.display()
    ));
    report(PatchStatus::Connecting);
    let mut records = Records::new(root);
    let mut list_fetched = false;
    let result = run(install, env, report, &mut records, &mut list_fetched).await;
    // 失敗時也要存，已驗證或已下載的檔案下次不必重做
    let saved = blocking(move || records.save_dirty()).await;
    if result.is_ok() {
        let renamed = if list_fetched {
            fs::rename(list_temp(root), list_copy(root)).map_err(io_failure(&list_copy(root)))
        } else {
            Ok(())
        };
        // 紀錄與清單副本只是快取，留不住下次重算就好，不擋開遊戲
        if let Err(e) = saved.and(renamed) {
            log(format!(
                "[patch] cannot keep check cache: root={} error={e:?}",
                root.display()
            ));
        }
    }
    // 成功時已改名，這裡只清掉失敗留下的清單暫存
    let _ = fs::remove_file(list_temp(root));
    let seconds = started.elapsed().as_secs_f64().round() as u64;
    match &result {
        Ok(downloaded) => {
            log(format!(
                "[patch] check done: root={} downloaded={downloaded} elapsed={seconds}s",
                root.display()
            ));
            report(if *downloaded {
                PatchStatus::Updated
            } else {
                PatchStatus::UpToDate
            });
        }
        Err(e) => {
            log(format!(
                "[patch] check failed: root={} error={e:?} elapsed={seconds}s",
                root.display()
            ));
            report(PatchStatus::Failed(e.clone()));
        }
    }
    result.map(|downloaded| PatchOutcome {
        downloaded,
        seconds,
    })
}

const REPORT_INTERVAL: Duration = Duration::from_millis(100);

/// 暫時性失敗後每次重試前等的時間；連續 12 次沒有進展就放棄。
const RETRY_DELAYS: [Duration; 12] = {
    let s = Duration::from_secs;
    [
        s(1),
        s(2),
        s(3),
        s(5),
        s(5),
        s(5),
        s(5),
        s(5),
        s(5),
        s(5),
        s(5),
        s(5),
    ]
};
/// 依檔頭逐元素更新的重試次數；再失敗就改抓整檔（同官方：前 7 次走檔頭，之後整檔）。
const ELEMENT_RETRIES: usize = 6;
/// 一般 wad 每個 Range 請求的上限；中斷時只重抓沒寫完的那段。
const RANGE_CHUNK: u64 = 8 << 20;

/// 暫時性失敗（`Download`／`Io`）且還有次數時記 log 並等一下；回 `true` 表示要再試（暫存保留，下次接著下載）。
async fn retry<T>(retried: &mut usize, src: &str, result: &Result<T, PatchFailure>) -> bool {
    let (Err(e @ (PatchFailure::Download(_) | PatchFailure::Io(_))), Some(&delay)) =
        (result, RETRY_DELAYS.get(*retried))
    else {
        return false;
    };
    *retried += 1;
    log(format!(
        "[patch] retry {retried}/{} for {src}: {e:?}",
        RETRY_DELAYS.len()
    ));
    tokio::time::sleep(delay).await;
    true
}

/// 一般 wad 在這次檢查裡已寫進重組暫存的範圍，重試時跳過；伺服器不理 Range 時改成整檔續傳。
#[derive(Default)]
struct WadResume {
    written: Vec<(u64, u64)>,
    whole: bool,
}

impl WadResume {
    /// 重試時留得住的位元組數，用來判斷這次失敗前有沒有進展；暫存被丟掉就是 0。
    fn kept(&self, work: &Path) -> u64 {
        match fs::metadata(work) {
            Err(_) => 0,
            Ok(meta) if self.whole => meta.len(),
            Ok(_) => self.written.iter().map(|(_, len)| len).sum(),
        }
    }

    /// `start` 起 `len` 位元組裡還沒寫過的部分。
    fn uncovered(&self, start: u64, len: u64) -> Vec<(u64, u64)> {
        let end = start + len;
        let mut covered: Vec<(u64, u64)> = self
            .written
            .iter()
            .map(|&(s, l)| (s.max(start), (s + l).min(end)))
            .filter(|(s, e)| s < e)
            .collect();
        covered.sort_unstable();
        let (mut at, mut out) = (start, Vec::new());
        for (s, e) in covered {
            if s > at {
                out.push((at, s - at));
            }
            at = at.max(e);
        }
        if at < end {
            out.push((at, end - at));
        }
        out
    }
}

/// 一般 wad：抓檔頭、沿用沒變的元素，只用 Range 下載缺的部分到重組暫存；中斷時保留暫存，重試時從驗過的元素與寫過的範圍接著抓。
async fn fetch_wad<E: PatchEnv>(
    env: &E,
    url: &str,
    entry: &FileEntry,
    dest: &Path,
    done: &AtomicU64,
    resume: &mut WadResume,
) -> Result<(), PatchFailure> {
    let (temp, work) = (fetch::temp_path(dest), fetch::decoded_path(dest));
    if !work.exists() {
        *resume = WadResume::default();
    }
    let size = u64::from(entry.size);
    if resume.whole {
        return env.fetch(url, &work, done, Some(size)).await;
    }
    let read = |entry: &FileEntry, temp: &Path| {
        let (e, t) = (entry.clone(), temp.to_path_buf());
        blocking(move || wad::read_header(&t, &e))
    };
    let header = match read(entry, &temp).await {
        Ok(header) => header,
        Err(_) => {
            // 檔頭只有幾 MB：不完整就整個重抓
            let _ = fs::remove_file(&temp);
            let header_size = u64::from(entry.header_size);
            let limit = Some(header_size + header_size / 100 + 1024);
            env.fetch(&header_url(url), &temp, &AtomicU64::new(0), limit)
                .await?;
            read(entry, &temp).await?
        }
    };
    let (e, w, d) = (entry.clone(), work.clone(), dest.to_path_buf());
    let prepared = Arc::new(blocking(move || wad::prepare(&e, &header, &w, &d)).await?);
    let base = done.load(Ordering::Relaxed);
    done.fetch_add(
        size.saturating_sub(prepared.missing_bytes()),
        Ordering::Relaxed,
    );
    for (start, len) in prepared.ranges(RANGE_CHUNK) {
        let todo = resume.uncovered(start, len);
        // 這次跳過的範圍上次已寫好，進度要算進去
        let skipped = len - todo.iter().map(|(_, l)| l).sum::<u64>();
        done.fetch_add(skipped, Ordering::Relaxed);
        for (start, len) in todo {
            let Some(bytes) = env.fetch_range(url, start, len, done).await? else {
                log(format!(
                    "[patch] server ignored Range for {}; downloading the whole file",
                    entry.src
                ));
                resume.whole = true;
                resume.written.clear();
                done.store(base, Ordering::Relaxed);
                fs::remove_file(&work).map_err(io_failure(&work))?;
                return env.fetch(url, &work, done, Some(size)).await;
            };
            let w = work.clone();
            blocking(move || wad::write_at(&w, start, &bytes)).await?;
            resume.written.push((start, len));
        }
    }
    let (p, w) = (prepared.clone(), work.clone());
    let verified = blocking(move || wad::verify_missing(&p, &w)).await;
    if verified.is_err() {
        // 寫過的範圍裡有錯的資料：全部重抓
        resume.written.clear();
    }
    verified
}

fn io_failure(path: &Path) -> impl Fn(io::Error) -> PatchFailure + '_ {
    move |e| PatchFailure::Io(format!("{}: {e}", path.display()))
}

fn list_copy(root: &Path) -> PathBuf {
    root.join("PatchInfo").join("LatestFileList.bin")
}

fn list_temp(root: &Path) -> PathBuf {
    fetch::temp_path(&list_copy(root))
}

/// 在 blocking 執行緒跑讀檔、算 CRC 等同步工作。
async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, PatchFailure> + Send + 'static,
) -> Result<T, PatchFailure> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| PatchFailure::Io(e.to_string()))?
}

/// 回 `Ok(true)` 代表有下載檔案；紀錄的存檔與清單副本改名交給呼叫端。
async fn run<E: PatchEnv>(
    install: &Install,
    env: &E,
    report: &(dyn Fn(PatchStatus) + Sync),
    records: &mut Records,
    list_fetched: &mut bool,
) -> Result<bool, PatchFailure> {
    let loc = env.list_location(install).await?;
    let entries = load_list(&install.root, &loc, env, list_fetched).await?;
    let local_packages = read_local_packages(&install.root);
    let mut selected: Vec<FileEntry> = select(&entries, install.source, &local_packages)
        .into_iter()
        .cloned()
        .collect();
    // Steam 版從不下載，不會有暫存，也不碰它的遊戲檔
    if install.source == InstallSource::Official {
        let root = install.root.clone();
        selected = blocking(move || {
            for entry in &selected {
                fetch::remove_temps(&root.join(entry.local_path()));
            }
            Ok(selected)
        })
        .await?;
    }
    let Scanned { stale, locked } =
        scan(&install.root, selected, records, report, env.hasher()).await?;
    if let Some((_, first)) = locked.first() {
        // 只有這份安裝的程式開著時，被鎖住才是正在用；否則照一般讀檔錯誤處理
        if !env.install_busy(&install.root).await {
            return Err(first.clone());
        }
        log(format!(
            "[patch] {} file(s) in use by a running client, skipped: first={:?}",
            locked.len(),
            locked
                .iter()
                .take(5)
                .map(|(src, _)| src)
                .collect::<Vec<_>>()
        ));
    }
    if stale.is_empty() {
        return Ok(false);
    }
    if install.source == InstallSource::Steam {
        log(format!(
            "[patch] steam install is outdated: {} file(s) differ, first={:?}",
            stale.len(),
            stale
                .iter()
                .take(5)
                .map(|e| e.src.as_str())
                .collect::<Vec<_>>()
        ));
        return Err(PatchFailure::SteamOutdated);
    }
    if env.install_busy(&install.root).await {
        log(format!(
            "[patch] {} file(s) need download but the game or launcher is running",
            stale.len()
        ));
        return Err(PatchFailure::GameOpen);
    }
    // 動態 wad 只下載檔頭，但重建時暫存檔是完整大小
    let need = stale
        .iter()
        .map(|e| u64::from(e.size))
        .sum::<u64>()
        .saturating_add(FREE_SPACE_MARGIN);
    let free = env.free_space(&install.root)?;
    if free < need {
        log(format!(
            "[patch] not enough disk space: need={need} free={free}"
        ));
        return Err(PatchFailure::NoSpace { need, free });
    }
    let bytes = stale.iter().map(FileEntry::download_size).sum();
    download(&install.root, &loc, env, &stale, bytes, records, report).await?;
    Ok(true)
}

/// 本機副本的 CRC 吻合就用它，否則下載到暫存並驗大小與 CRC。
async fn load_list<E: PatchEnv>(
    root: &Path,
    loc: &ListLocation,
    env: &E,
    fetched: &mut bool,
) -> Result<Vec<FileEntry>, PatchFailure> {
    let (copy, crc) = (list_copy(root), loc.crc);
    let cached = blocking(move || Ok(fs::read(copy).ok().filter(|b| ki_crc(b) == crc))).await?;
    let bytes = match cached {
        Some(bytes) => {
            log(format!(
                "[patch] reusing local file list: {} bytes",
                bytes.len()
            ));
            bytes
        }
        None => {
            let temp = list_temp(root);
            let dir = root.join("PatchInfo");
            fs::create_dir_all(&dir).map_err(io_failure(&dir))?;
            *fetched = true;
            let limit = Some(u64::from(loc.size));
            let mut retried = 0;
            loop {
                let result = env.fetch(&loc.url, &temp, &AtomicU64::new(0), limit).await;
                if !retry(&mut retried, &loc.url, &result).await {
                    break result;
                }
            }?;
            let (size, crc) = (loc.size, loc.crc);
            blocking(move || {
                let bytes = fs::read(&temp).map_err(io_failure(&temp))?;
                let actual = ki_crc(&bytes);
                if bytes.len() as u64 != u64::from(size) || actual != crc {
                    log(format!(
                        "[patch] file list mismatch: expected_crc={crc:08x} actual_crc={actual:08x} expected_size={size} actual_size={}",
                        bytes.len()
                    ));
                    return Err(PatchFailure::Protocol(format!(
                        "file list CRC mismatch: expected {crc:08x}/{size} bytes, got {actual:08x}/{} bytes",
                        bytes.len()
                    )));
                }
                log(format!("[patch] downloaded file list: {} bytes", bytes.len()));
                Ok(bytes)
            })
            .await?
        }
    };
    blocking(move || parse_file_list(&bytes).map_err(PatchFailure::Protocol)).await
}

/// 在 blocking 執行緒跑整個比對；進度經 channel 轉給 `report`，紀錄不論成敗都放回 `records`。
async fn scan(
    root: &Path,
    selected: Vec<FileEntry>,
    records: &mut Records,
    report: &(dyn Fn(PatchStatus) + Sync),
    hash: Hasher,
) -> Result<Scanned, PatchFailure> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let mut taken = std::mem::replace(records, Records::new(root));
    let root = root.to_path_buf();
    let task = tokio::task::spawn_blocking(move || {
        let send = |status| {
            let _ = tx.send(status);
        };
        let stale = scan_files(&root, &selected, &mut taken, &send, hash);
        (taken, stale)
    });
    while let Some(status) = rx.recv().await {
        report(status);
    }
    let (taken, stale) = task.await.map_err(|e| PatchFailure::Io(e.to_string()))?;
    *records = taken;
    stale
}

/// 比對結果：仍不符或缺少的檔案，與被鎖住讀不了的檔案（檔名與讀檔錯誤）。
struct Scanned {
    stale: Vec<FileEntry>,
    locked: Vec<(String, PatchFailure)>,
}

/// 第一輪同時開檔的執行緒數：冷快取時每次開檔都要等很久，平行才不會一個個排隊。
const SCAN_THREADS: usize = 8;

/// 跨執行緒累計的比對進度，至多每 `REPORT_INTERVAL` 回報一次。
struct Progress<'a> {
    done: AtomicU64,
    total: u64,
    last: Mutex<Instant>,
    report: &'a (dyn Fn(PatchStatus) + Sync),
}

impl Progress<'_> {
    fn advance(&self) {
        self.done.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut last) = self.last.try_lock()
            && last.elapsed() >= REPORT_INTERVAL
        {
            *last = Instant::now();
            // 拿到鎖後才讀，回報的數字才不會倒退
            let done = self.done.load(Ordering::Relaxed);
            (self.report)(PatchStatus::Checking {
                done,
                total: self.total,
            });
        }
    }
}

/// 第一輪各執行緒累計花在讀紀錄檔與讀檔案資訊的時間（微秒），寫進 log 找瓶頸。
#[derive(Default)]
struct ScanTiming {
    records_us: AtomicU64,
    stat_us: AtomicU64,
}

impl ScanTiming {
    fn add(counter: &AtomicU64, since: Instant) {
        counter.fetch_add(since.elapsed().as_micros() as u64, Ordering::Relaxed);
    }
}

/// 一個套件第一輪的結果：新讀進來的紀錄（已載入過就是 `None`），與紀錄不符、要重算 CRC 的檔案（索引與檔案資訊）。
struct PackageScan<'a> {
    package: &'a str,
    loaded: Option<PackageRecords>,
    unsure: Vec<(usize, Option<(u64, u64)>)>,
}

/// 逐檔比對紀錄、必要時重算 CRC；被鎖住的檔案不改紀錄、留給呼叫端判斷。
///
/// 第一輪以套件為單位平行讀紀錄與檔案資訊，紀錄不符的再依清單順序逐一重算 CRC。
fn scan_files(
    root: &Path,
    selected: &[FileEntry],
    records: &mut Records,
    report: &(dyn Fn(PatchStatus) + Sync),
    hash: Hasher,
) -> Result<Scanned, PatchFailure> {
    let started = Instant::now();
    let total = selected.len() as u64;
    report(PatchStatus::Checking { done: 0, total });
    let progress = Progress {
        done: AtomicU64::new(0),
        total,
        last: Mutex::new(Instant::now()),
        report,
    };
    let timing = ScanTiming::default();
    let mut groups: Vec<(&str, Vec<usize>)> = Vec::new();
    let mut group_of: HashMap<&str, usize> = HashMap::new();
    for (i, entry) in selected.iter().enumerate() {
        let g = *group_of.entry(&entry.package).or_insert_with(|| {
            groups.push((&entry.package, Vec::new()));
            groups.len() - 1
        });
        groups[g].1.push(i);
    }
    let threads = SCAN_THREADS.min(groups.len());
    let next = AtomicUsize::new(0);
    let shared: &Records = records;
    let scans: Vec<Result<PackageScan, PatchFailure>> = std::thread::scope(|s| {
        let workers: Vec<_> = (0..threads)
            .map(|_| {
                s.spawn(|| {
                    let mut out = Vec::new();
                    while let Some((package, indices)) =
                        groups.get(next.fetch_add(1, Ordering::Relaxed))
                    {
                        let scan = scan_package(
                            root, shared, package, indices, selected, &timing, &progress,
                        );
                        out.push(scan);
                    }
                    out
                })
            })
            .collect();
        workers
            .into_iter()
            .flat_map(|w| w.join().unwrap_or_else(|e| std::panic::resume_unwind(e)))
            .collect()
    });
    let mut unsure = Vec::new();
    for scan in scans {
        let scan = scan?;
        if let Some(loaded) = scan.loaded {
            records.loaded.insert(scan.package.to_string(), loaded);
        }
        unsure.extend(scan.unsure);
    }
    unsure.sort_unstable_by_key(|(i, _)| *i);
    let first_pass = started.elapsed();
    let (mut hashed, mut stale, mut locked) = (0usize, Vec::new(), Vec::new());
    for (i, stamp) in unsure {
        let entry = &selected[i];
        let dest = root.join(entry.local_path());
        match (stamp, entry.expected_crc()) {
            (Some(stamp), Some((want, len))) if stamp.0 == u64::from(entry.size) => {
                hashed += 1;
                match hash(&dest, len) {
                    Ok(crc) if crc == want => {
                        records.set(entry, record_for(entry, stamp))?;
                    }
                    Ok(_) => stale.push(entry.clone()),
                    Err(e) if is_locked(&e) => {
                        locked.push((entry.src.clone(), io_failure(&dest)(e)));
                    }
                    Err(e) => {
                        log(format!("[patch] cannot read {}: {e}", dest.display()));
                        return Err(io_failure(&dest)(e));
                    }
                }
            }
            _ => stale.push(entry.clone()),
        }
        progress.advance();
    }
    report(PatchStatus::Checking { done: total, total });
    log(format!(
        "[patch] checked {total} file(s) in {} package(s): hashed={hashed} stale={} locked={} \
         elapsed={}ms first_pass={}ms records_read={}ms stat={}ms threads={threads}",
        groups.len(),
        stale.len(),
        locked.len(),
        started.elapsed().as_millis(),
        first_pass.as_millis(),
        timing.records_us.load(Ordering::Relaxed) / 1000,
        timing.stat_us.load(Ordering::Relaxed) / 1000,
    ));
    Ok(Scanned { stale, locked })
}

/// 第一輪的一個套件：讀它的紀錄（已載入過就沿用）與各檔的大小、修改時間，吻合的直接算完成。
fn scan_package<'a>(
    root: &Path,
    records: &Records,
    package: &'a str,
    indices: &[usize],
    selected: &[FileEntry],
    timing: &ScanTiming,
    progress: &Progress,
) -> Result<PackageScan<'a>, PatchFailure> {
    let since = Instant::now();
    let loaded = match records.loaded.get(package) {
        Some(_) => None,
        None => Some(load_records(root, package)?),
    };
    ScanTiming::add(&timing.records_us, since);
    let recs = loaded
        .as_ref()
        .or_else(|| records.loaded.get(package))
        .expect("loaded above or before");
    let mut unsure = Vec::new();
    for &i in indices {
        let entry = &selected[i];
        let since = Instant::now();
        let stamp = file_stamp(&root.join(entry.local_path()));
        ScanTiming::add(&timing.stat_us, since);
        if is_fresh(recs.get(entry), entry, stamp) {
            progress.advance();
        } else {
            unsure.push((i, stamp));
        }
    }
    Ok(PackageScan {
        package,
        loaded,
        unsure,
    })
}

/// 檔案被別的程式以不共用方式開著或鎖住區段。
fn is_locked(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error().map(|code| code as u32),
        Some(ERROR_SHARING_VIOLATION | ERROR_LOCK_VIOLATION)
    )
}

/// 算檔案開頭 `len` 個位元組的 CRC；`u64::MAX` 就是整個檔案。
type Hasher = fn(&Path, u64) -> io::Result<u32>;

fn file_crc(path: &Path, len: u64) -> io::Result<u32> {
    File::open(path).and_then(|f| ki_crc_reader(f.take(len)))
}

/// 逐檔下載、驗證、換上並立刻存該套件的紀錄。
async fn download<E: PatchEnv>(
    root: &Path,
    loc: &ListLocation,
    env: &E,
    stale: &[FileEntry],
    total: u64,
    records: &mut Records,
    report: &(dyn Fn(PatchStatus) + Sync),
) -> Result<(), PatchFailure> {
    let started = Instant::now();
    log(format!(
        "[patch] downloading {} file(s), {total} bytes",
        stale.len()
    ));
    let done = AtomicU64::new(0);
    let mut ticker = tokio::time::interval(REPORT_INTERVAL);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut finished = 0u64;
    for entry in stale {
        let dest = root.join(entry.local_path());
        let temp = fetch::temp_path(&dest);
        if let Some(dir) = dest.parent() {
            fs::create_dir_all(dir).map_err(io_failure(dir))?;
        }
        let url = file_url(loc, entry);
        let dynamic = entry.file_type == DYNAMIC_WAD;
        let size = u64::from(if dynamic {
            entry.header_size
        } else {
            entry.size
        });
        // gzip 檔（含動態 wad 的檔頭）的 size 是解壓後大小；難壓縮的資料壓完會比原檔略大
        let limit = Some(if is_gzip(entry) || dynamic {
            size + size / 100 + 1024
        } else {
            size
        });
        let (mut retried, mut kept_best) = (0, 0);
        let mut resume = WadResume::default();
        let mut by_elements = entry.by_elements() && {
            let d = dest.clone();
            blocking(move || Ok(wad::has_elements(&d))).await?
        };
        let installed = loop {
            // 失敗那次已收到的位元組不算進進度
            done.store(finished, Ordering::Relaxed);
            let fetched = {
                let fetch = async {
                    if by_elements {
                        fetch_wad(env, &url, entry, &dest, &done, &mut resume).await
                    } else {
                        env.fetch(&url, &temp, &done, limit).await
                    }
                };
                tokio::pin!(fetch);
                loop {
                    tokio::select! {
                        r = &mut fetch => break r,
                        _ = ticker.tick() => report(PatchStatus::Downloading {
                            done: done.load(Ordering::Relaxed),
                            total,
                        }),
                    }
                }
            };
            let installed = match fetched {
                // 下載途中才開的遊戲或啟動器會讀到換到一半的檔案
                Ok(()) if env.install_busy(root).await => Err(PatchFailure::GameOpen),
                Ok(()) => {
                    let (e, t, d) = (entry.clone(), temp.clone(), dest.clone());
                    blocking(move || install_file(&e, &t, &d, by_elements)).await
                }
                Err(e) => Err(e),
            };
            if installed.is_err() {
                let kept = if by_elements {
                    resume.kept(&fetch::decoded_path(&dest))
                } else {
                    fs::metadata(&temp).map_or(0, |m| m.len())
                };
                // 有進展就重新計算次數；只在超過目前最高紀錄時才算，紀錄有上限，所以一定會結束
                if kept > kept_best {
                    kept_best = kept;
                    if retried > 0 {
                        log(format!(
                            "[patch] {} made progress ({kept} bytes kept); retry count reset",
                            entry.src
                        ));
                    }
                    retried = 0;
                }
            }
            if !retry(&mut retried, &entry.src, &installed).await {
                break installed;
            }
            if by_elements && retried > ELEMENT_RETRIES {
                log(format!(
                    "[patch] {}: element update failed {retried} times; downloading the whole file",
                    entry.src
                ));
                fetch::remove_temps(&dest);
                (by_elements, kept_best) = (false, 0);
            }
        };
        let stamp = installed.inspect_err(|e| {
            fetch::remove_temps(&dest);
            log(format!(
                "[patch] download failed: file={} error={e:?}",
                entry.src
            ));
        })?;
        records.set(entry, record_for(entry, stamp))?;
        // 存不了就留在 dirty，結束時再試；紀錄只是快取，不中斷更新
        let _ = records.save(&entry.package);
        // gzip 檔收到的是壓縮後位元組，每檔完成時校正成與總數同一種算法的累計
        finished += entry.download_size();
        done.store(finished, Ordering::Relaxed);
    }
    report(PatchStatus::Downloading {
        done: done.load(Ordering::Relaxed),
        total,
    });
    log(format!(
        "[patch] downloaded {} file(s), {finished} bytes, elapsed={}s",
        stale.len(),
        started.elapsed().as_secs_f64().round() as u64
    ));
    Ok(())
}

/// 讀一個套件的檢查紀錄；讀不了要記 log。
fn load_records(root: &Path, package: &str) -> Result<PackageRecords, PatchFailure> {
    PackageRecords::load(root, package).map_err(|e| {
        log(format!(
            "[patch] cannot read check records: package={package} error={e}"
        ));
        io_failure(&record_path(root, package))(e)
    })
}

/// 依套件懶載入的檢查紀錄，記住哪些套件改過還沒存。
struct Records {
    root: PathBuf,
    loaded: HashMap<String, PackageRecords>,
    dirty: BTreeSet<String>,
}

impl Records {
    fn new(root: &Path) -> Self {
        Self {
            root: root.to_path_buf(),
            loaded: HashMap::new(),
            dirty: BTreeSet::new(),
        }
    }

    fn package(&mut self, package: &str) -> Result<&mut PackageRecords, PatchFailure> {
        if !self.loaded.contains_key(package) {
            let recs = load_records(&self.root, package)?;
            self.loaded.insert(package.to_string(), recs);
        }
        Ok(self.loaded.get_mut(package).expect("just inserted"))
    }

    fn set(&mut self, entry: &FileEntry, record: CacheRecord) -> Result<(), PatchFailure> {
        self.package(&entry.package)?.set(record);
        self.dirty.insert(entry.package.clone());
        Ok(())
    }

    fn save(&mut self, package: &str) -> Result<(), PatchFailure> {
        if let Some(recs) = self.loaded.get(package) {
            recs.save(&self.root, package).map_err(|e| {
                log(format!(
                    "[patch] cannot save check records: package={package} error={e}"
                ));
                io_failure(&record_path(&self.root, package))(e)
            })?;
        }
        self.dirty.remove(package);
        Ok(())
    }

    /// 存所有改過的套件；有失敗也繼續存其他的，回第一個錯誤。
    fn save_dirty(&mut self) -> Result<(), PatchFailure> {
        let mut first = Ok(());
        for package in std::mem::take(&mut self.dirty) {
            if let Err(e) = self.save(&package) {
                first = first.and(Err(e));
            }
        }
        first
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::launcher::patch::fetch::tests::gzip;
    use crate::launcher::patch::list::WAD;
    use crate::launcher::patch::list::tests::{PKG_FIELDS, header_row, row, schema};
    use crate::launcher::patch::wad::tests::wad;
    use crate::launcher::patch::wad::utd_path as wad_utd;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;

    const LIST_URL: &str = "http://list/LatestFileList.bin";
    const PREFIX: &str = "http://files";

    /// 依 (套件, 檔名, 內容) 組一份清單；同套件的列要相鄰。
    fn list_bytes(files: &[(&str, &str, &[u8])]) -> Vec<u8> {
        let mut out = 1u32.to_le_bytes().to_vec();
        let mut current = "";
        for (package, src, body) in files {
            if *package != current {
                out.extend(schema(package, &PKG_FIELDS));
                current = package;
            }
            out.extend(row(src, "", 1, body.len() as u32, ki_crc(body)));
        }
        out
    }

    struct FakeEnv {
        loc: ListLocation,
        bodies: HashMap<String, Vec<u8>>,
        /// 各網址接下來幾次下載依序回的錯誤；用完就正常下載。
        failures: Mutex<HashMap<String, Vec<PatchFailure>>>,
        /// 下載開始時暫存檔還在（重試前沒清掉）。
        saw_temp: AtomicBool,
        busy: AtomicBool,
        /// 下載這個網址後遊戲被開起來。
        busy_after: Option<String>,
        /// 伺服器不理 Range（回整檔）。
        ranges_ignored: bool,
        /// 失敗時暫存檔變長（模擬每次都收到更多再斷線）。
        grow_on_failure: bool,
        free: u64,
        hasher: Hasher,
        fetched: Mutex<Vec<String>>,
        limits: Mutex<HashMap<String, Option<u64>>>,
    }

    impl FakeEnv {
        /// 伺服器上的清單與檔案內容；檔案網址為 `PREFIX/src`。
        fn new(files: &[(&str, &str, &[u8])]) -> Self {
            let bodies = files
                .iter()
                .map(|(_, src, body)| (format!("{PREFIX}/{src}"), body.to_vec()))
                .collect();
            let loc = ListLocation {
                version: 1,
                size: 0,
                crc: 0,
                url: LIST_URL.into(),
                prefix: PREFIX.into(),
                suffix: String::new(),
            };
            let mut env = Self {
                loc,
                bodies,
                failures: Mutex::default(),
                saw_temp: AtomicBool::new(false),
                busy: AtomicBool::new(false),
                busy_after: None,
                ranges_ignored: false,
                grow_on_failure: false,
                free: u64::MAX,
                hasher: file_crc,
                fetched: Mutex::new(Vec::new()),
                limits: Mutex::default(),
            };
            env.set_list(list_bytes(files));
            env
        }

        fn set_list(&mut self, list: Vec<u8>) {
            self.loc.size = list.len() as u32;
            self.loc.crc = ki_crc(&list);
            self.bodies.insert(LIST_URL.into(), list);
        }

        fn list(&self) -> &[u8] {
            &self.bodies[LIST_URL]
        }

        fn entries(&self) -> Vec<FileEntry> {
            parse_file_list(self.list()).unwrap()
        }

        fn fetched(&self) -> Vec<String> {
            self.fetched.lock().unwrap().clone()
        }

        fn fetch_count(&self, url: &str) -> usize {
            self.fetched().iter().filter(|u| *u == url).count()
        }

        fn fail(&self, url: &str, errors: &[PatchFailure]) {
            self.failures
                .lock()
                .unwrap()
                .insert(url.into(), errors.to_vec());
        }
    }

    impl PatchEnv for FakeEnv {
        async fn list_location(&self, _install: &Install) -> Result<ListLocation, PatchFailure> {
            Ok(self.loc.clone())
        }

        async fn fetch(
            &self,
            url: &str,
            temp: &Path,
            done: &AtomicU64,
            limit: Option<u64>,
        ) -> Result<(), PatchFailure> {
            self.fetched.lock().unwrap().push(url.into());
            self.limits.lock().unwrap().insert(url.into(), limit);
            if self.busy_after.as_deref() == Some(url) {
                self.busy.store(true, Ordering::SeqCst);
            }
            self.saw_temp.fetch_or(temp.exists(), Ordering::SeqCst);
            let failure = self
                .failures
                .lock()
                .unwrap()
                .get_mut(url)
                .and_then(|errors| (!errors.is_empty()).then(|| errors.remove(0)));
            if let Some(failure) = failure {
                let mut kept = if self.grow_on_failure {
                    fs::read(temp).unwrap_or_default()
                } else {
                    Vec::new()
                };
                kept.extend_from_slice(b"partial");
                fs::write(temp, kept).unwrap();
                done.fetch_add(7, Ordering::Relaxed);
                return Err(failure);
            }
            let body = self
                .bodies
                .get(url)
                .ok_or_else(|| PatchFailure::Download("HTTP 404".into()))?;
            if let Some(l) = limit
                && body.len() as u64 > l
            {
                // 與實際下載一樣，中止前已寫了一部分
                fs::write(temp, &body[..l as usize]).unwrap();
                return Err(PatchFailure::Download(
                    "response larger than expected".into(),
                ));
            }
            fs::write(temp, body).map_err(|e| PatchFailure::Io(e.to_string()))?;
            done.fetch_add(body.len() as u64, Ordering::Relaxed);
            Ok(())
        }

        async fn fetch_range(
            &self,
            url: &str,
            start: u64,
            len: u64,
            done: &AtomicU64,
        ) -> Result<Option<Vec<u8>>, PatchFailure> {
            let key = format!("{url} bytes={start}-{}", start + len - 1);
            self.fetched.lock().unwrap().push(key.clone());
            let failure = self
                .failures
                .lock()
                .unwrap()
                .get_mut(&key)
                .and_then(|errors| (!errors.is_empty()).then(|| errors.remove(0)));
            if let Some(failure) = failure {
                return Err(failure);
            }
            let body = self
                .bodies
                .get(url)
                .ok_or_else(|| PatchFailure::Download("HTTP 404".into()))?;
            if self.ranges_ignored {
                return Ok(None);
            }
            let bytes = body[start as usize..(start + len) as usize].to_vec();
            done.fetch_add(len, Ordering::Relaxed);
            Ok(Some(bytes))
        }

        async fn install_busy(&self, _root: &Path) -> bool {
            self.busy.load(Ordering::SeqCst)
        }

        fn free_space(&self, _dir: &Path) -> Result<u64, PatchFailure> {
            Ok(self.free)
        }

        fn hasher(&self) -> Hasher {
            self.hasher
        }
    }

    fn install(dir: &tempfile::TempDir, source: InstallSource) -> Install {
        Install {
            source,
            root: dir.path().to_path_buf(),
        }
    }

    fn put(root: &Path, rel: &str, body: &[u8]) -> PathBuf {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, body).unwrap();
        path
    }

    /// 為本機檔案寫一筆吻合的紀錄，讓它被視為最新。
    fn mark_fresh(root: &Path, entry: &FileEntry) {
        let mut recs = PackageRecords::load(root, &entry.package).unwrap();
        let stamp = file_stamp(&root.join(entry.local_path())).unwrap();
        recs.set(record_for(entry, stamp));
        recs.save(root, &entry.package).unwrap();
    }

    fn record(root: &Path, entry: &FileEntry) -> Option<CacheRecord> {
        PackageRecords::load(root, &entry.package)
            .unwrap()
            .get(entry)
            .copied()
    }

    async fn run(
        install: &Install,
        env: &FakeEnv,
    ) -> (Result<PatchOutcome, PatchFailure>, Vec<PatchStatus>) {
        let statuses = Mutex::new(Vec::new());
        let result = check_install(install, env, &|s| statuses.lock().unwrap().push(s)).await;
        (result, statuses.into_inner().unwrap())
    }

    /// 結束狀態恰好一個且在最後。
    fn assert_terminal(statuses: &[PatchStatus], expected: PatchStatus) {
        let terminal = statuses
            .iter()
            .filter(|s| {
                !matches!(
                    s,
                    PatchStatus::Connecting
                        | PatchStatus::Checking { .. }
                        | PatchStatus::Downloading { .. }
                )
            })
            .count();
        assert_eq!(terminal, 1, "{statuses:?}");
        assert_eq!(statuses.first(), Some(&PatchStatus::Connecting));
        assert_eq!(statuses.last(), Some(&expected));
    }

    fn assert_no_list_copy(root: &Path) {
        assert!(!list_copy(root).exists());
        assert!(!list_temp(root).exists());
    }

    fn assert_send<T: Send>(_: T) {}

    /// 第一輪平行跨多個套件：不符的依清單順序回報、重算吻合的寫回紀錄、進度停在總數且不倒退。
    #[test]
    fn parallel_scan_keeps_list_order_and_records_hashed_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let names: Vec<(String, String)> = (0..24)
            .map(|j| (format!("P{}", j / 2), format!("Data/f{j}.dat")))
            .collect();
        let files: Vec<(&str, &str, &[u8])> = names
            .iter()
            .map(|(p, f)| (p.as_str(), f.as_str(), b"good".as_slice()))
            .collect();
        let entries = parse_file_list(&list_bytes(&files)).unwrap();
        for (j, e) in entries.iter().enumerate() {
            match j % 4 {
                0 => {
                    put(root, &e.src, b"good");
                    mark_fresh(root, e);
                }
                1 => _ = put(root, &e.src, b"bad!"),
                2 => _ = put(root, &e.src, b"good"),
                _ => {}
            }
        }
        let statuses = Mutex::new(Vec::new());
        let mut records = Records::new(root);
        let scanned = scan_files(
            root,
            &entries,
            &mut records,
            &|s| statuses.lock().unwrap().push(s),
            file_crc,
        )
        .unwrap();
        records.save_dirty().unwrap();

        let stale: Vec<&str> = scanned.stale.iter().map(|e| e.src.as_str()).collect();
        let expected: Vec<&str> = entries
            .iter()
            .enumerate()
            .filter(|(j, _)| j % 4 == 1 || j % 4 == 3)
            .map(|(_, e)| e.src.as_str())
            .collect();
        assert_eq!(stale, expected);
        assert!(scanned.locked.is_empty());
        for (j, e) in entries.iter().enumerate() {
            assert_eq!(record(root, e).is_some(), j % 4 == 0 || j % 4 == 2, "{j}");
        }
        let dones: Vec<u64> = statuses
            .into_inner()
            .unwrap()
            .iter()
            .map(|s| match s {
                PatchStatus::Checking { done, total: 24 } => *done,
                other => panic!("{other:?}"),
            })
            .collect();
        assert!(dones.is_sorted(), "{dones:?}");
        assert_eq!(dones.last(), Some(&24));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fresh_install_reports_up_to_date_without_fetching_files() {
        let dir = tempfile::tempdir().unwrap();
        let inst = install(&dir, InstallSource::Official);
        let env = FakeEnv::new(&[("Base", "Bin/a.dll", b"aaa")]);
        assert_send(check_install(&inst, &env, &|_| {}));
        put(dir.path(), "Bin/a.dll", b"aaa");
        mark_fresh(dir.path(), &env.entries()[0]);

        let (result, statuses) = run(&inst, &env).await;
        assert!(!result.unwrap().downloaded);
        assert_eq!(env.fetched(), [LIST_URL]);
        assert!(statuses.contains(&PatchStatus::Checking { done: 1, total: 1 }));
        assert_terminal(&statuses, PatchStatus::UpToDate);
        assert_eq!(fs::read(list_copy(dir.path())).unwrap(), env.list());
        assert!(!list_temp(dir.path()).exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn official_downloads_changed_file_and_updates_record() {
        let dir = tempfile::tempdir().unwrap();
        let inst = install(&dir, InstallSource::Official);
        let env = FakeEnv::new(&[
            ("Base", "Bin/a.dll", b"new!"),
            ("Base", "Data/GameData/b.wad", b"brand new"),
        ]);
        put(dir.path(), "Bin/a.dll", b"old");

        let (result, statuses) = run(&inst, &env).await;
        assert!(result.unwrap().downloaded);
        assert_eq!(fs::read(dir.path().join("Bin/a.dll")).unwrap(), b"new!");
        assert_eq!(
            fs::read(dir.path().join("Data/GameData/b.wad")).unwrap(),
            b"brand new"
        );
        for e in env.entries() {
            let rec = record(dir.path(), &e).unwrap();
            assert_eq!((rec.crc, rec.size), (e.crc, e.size));
            assert_eq!(
                Some(rec.mtime_ms),
                file_stamp(&dir.path().join(e.local_path())).map(|s| s.1)
            );
        }
        assert!(statuses.contains(&PatchStatus::Downloading {
            done: 13,
            total: 13
        }));
        assert_terminal(&statuses, PatchStatus::Updated);
        assert_eq!(fs::read(list_copy(dir.path())).unwrap(), env.list());
    }

    /// 伺服器上一個動態 wad：完整內容與檔頭長度。
    fn dynamic_env(body: &[u8], header_len: usize) -> FakeEnv {
        wad_env(DYNAMIC_WAD, body, header_len)
    }

    /// 伺服器上一個 wad（完整內容、檔頭、`.wad.hdr.gz`）。
    fn wad_env(file_type: u32, body: &[u8], header_len: usize) -> FakeEnv {
        let mut env = FakeEnv::new(&[("Base", "Data/m.wad", body)]);
        let mut list = 1u32.to_le_bytes().to_vec();
        list.extend(schema("Base", &PKG_FIELDS));
        let header = (header_len as u32, ki_crc(&body[..header_len]));
        let size = body.len() as u32;
        list.extend(header_row(
            "Data/m.wad",
            file_type,
            size,
            ki_crc(body),
            header,
        ));
        env.set_list(list);
        env.bodies.insert(
            format!("{PREFIX}/Data/m.wad.hdr.gz"),
            gzip(&body[..header_len]),
        );
        env
    }

    const WAD_URL: &str = "http://files/Data/m.wad";
    /// 放在最後、內容不變的元素，讓 wad 超過整檔下載的門檻（10 KiB），前面元素的位置不變。
    const PAD: (&str, &[u8]) = ("pad", &[0x5a; 0x2800]);

    /// 一般 wad：只抓檔頭與變動的元素，沒變的照搬，整檔吻合清單後換上並刪掉 `.utd`。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_official_wad_downloads_only_changed_elements() {
        let dir = tempfile::tempdir().unwrap();
        let inst = install(&dir, InstallSource::Official);
        let (old, _) = wad(&[("a", b"AAAA"), ("b", b"BBBB"), ("c", b"CCCC"), PAD], &[]);
        let dest = put(dir.path(), "Data/m.wad", &old);
        fs::write(wad_utd(&dest), b"x").unwrap();
        let new_elements: [(&str, &[u8]); 4] =
            [("a", b"AAAA"), ("b", b"bbbb"), ("c", b"CCCC"), PAD];
        let (full, header_len) = wad(&new_elements, &[]);
        let env = wad_env(WAD, &full, header_len);

        let (result, statuses) = run(&inst, &env).await;
        assert!(result.unwrap().downloaded);
        let b_at = header_len + 4;
        assert_eq!(
            env.fetched(),
            [
                LIST_URL.to_owned(),
                format!("{PREFIX}/Data/m.wad.hdr.gz"),
                format!("{WAD_URL} bytes={b_at}-{}", b_at + 3),
            ]
        );
        assert_eq!(fs::read(&dest).unwrap(), full);
        assert!(!wad_utd(&dest).exists());
        let entry = &env.entries()[0];
        let rec = record(dir.path(), entry).unwrap();
        assert_eq!((rec.crc, rec.size), (entry.crc, entry.size));
        assert!(statuses.contains(&PatchStatus::Downloading {
            done: full.len() as u64,
            total: full.len() as u64
        }));
        assert_terminal(&statuses, PatchStatus::Updated);
    }

    /// 中斷後重試只抓還沒驗過的那段，已下載的元素沿用暫存。
    #[tokio::test(start_paused = true)]
    async fn an_interrupted_wad_download_resumes_from_verified_elements() {
        let dir = tempfile::tempdir().unwrap();
        let inst = install(&dir, InstallSource::Official);
        let (old, _) = wad(&[("a", b"AAAA"), ("b", b"BBBB"), ("c", b"CCCC"), PAD], &[]);
        put(dir.path(), "Data/m.wad", &old);
        let new_elements: [(&str, &[u8]); 4] =
            [("a", b"aaaa"), ("b", b"BBBB"), ("c", b"cccc"), PAD];
        let (full, header_len) = wad(&new_elements, &[]);
        let env = wad_env(WAD, &full, header_len);
        let c_at = header_len + 8;
        let c_range = format!("{WAD_URL} bytes={c_at}-{}", c_at + 3);
        env.fail(
            &c_range,
            &[PatchFailure::Download("connection reset".into())],
        );

        let (result, _) = run(&inst, &env).await;
        assert!(result.unwrap().downloaded);
        let a_range = format!("{WAD_URL} bytes={header_len}-{}", header_len + 3);
        assert_eq!(
            (env.fetch_count(&a_range), env.fetch_count(&c_range)),
            (1, 2)
        );
        assert_eq!(fs::read(dir.path().join("Data/m.wad")).unwrap(), full);
    }

    /// 大元素跨好幾段：中斷後重試只補抓沒寫完的那段，進度不倒退。
    #[tokio::test(start_paused = true)]
    async fn a_large_element_resumes_from_its_written_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let inst = install(&dir, InstallSource::Official);
        put(dir.path(), "Data/m.wad", &wad(&[PAD], &[]).0);
        let big = vec![7u8; (RANGE_CHUNK + 1024) as usize];
        let (full, header_len) = wad(&[("big", &big)], &[]);
        let env = wad_env(WAD, &full, header_len);
        let second = header_len as u64 + RANGE_CHUNK;
        let first = format!("{WAD_URL} bytes={header_len}-{}", second - 1);
        let second = format!("{WAD_URL} bytes={second}-{}", full.len() - 1);
        env.fail(
            &second,
            &[PatchFailure::Download("connection reset".into())],
        );

        let (result, statuses) = run(&inst, &env).await;
        assert!(result.unwrap().downloaded);
        assert_eq!((env.fetch_count(&first), env.fetch_count(&second)), (1, 2));
        assert_eq!(fs::read(dir.path().join("Data/m.wad")).unwrap(), full);
        let total = full.len() as u64;
        let mut best = 0;
        for s in &statuses {
            if let PatchStatus::Downloading { done, .. } = s {
                assert!(*done <= total, "{statuses:?}");
                best = best.max(*done);
            }
        }
        assert_eq!(best, total);
    }

    /// 沒有舊檔、舊檔讀不出檔頭、或不超過 10 KiB：整檔下載，不抓檔頭（同官方）。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wad_is_downloaded_whole_unless_a_large_local_copy_has_a_header() {
        let (padded, padded_header) = wad(&[("a", b"AAAA"), PAD], &[]);
        let (small, small_header) = wad(&[("a", b"aaaa")], &[]);
        let (small_old, _) = wad(&[("a", b"AAAA")], &[]);
        let cases = [
            ("missing", &padded[..], padded_header, None),
            (
                "unreadable",
                &padded[..],
                padded_header,
                Some(&b"not a wad"[..]),
            ),
            ("small", &small[..], small_header, Some(&small_old[..])),
        ];
        for (case, full, header_len, old) in cases {
            let dir = tempfile::tempdir().unwrap();
            let inst = install(&dir, InstallSource::Official);
            if let Some(old) = old {
                put(dir.path(), "Data/m.wad", old);
            }
            let env = wad_env(WAD, full, header_len);

            let (result, _) = run(&inst, &env).await;
            assert!(result.unwrap().downloaded, "{case}");
            assert_eq!(
                env.fetched(),
                [LIST_URL.to_owned(), WAD_URL.to_owned()],
                "{case}"
            );
            assert_eq!(
                fs::read(dir.path().join("Data/m.wad")).unwrap(),
                full,
                "{case}"
            );
        }
    }

    /// 檔頭路徑連續失敗 7 次（例如 CDN 沒有 `.wad.hdr.gz`）就改抓整檔（同官方）。
    #[tokio::test(start_paused = true)]
    async fn a_wad_falls_back_to_the_whole_file_after_seven_element_failures() {
        let dir = tempfile::tempdir().unwrap();
        let inst = install(&dir, InstallSource::Official);
        let (old, _) = wad(&[("a", b"AAAA"), PAD], &[]);
        put(dir.path(), "Data/m.wad", &old);
        let (full, header_len) = wad(&[("a", b"aaaa"), PAD], &[]);
        let mut env = wad_env(WAD, &full, header_len);
        let header_url = format!("{PREFIX}/Data/m.wad.hdr.gz");
        env.bodies.remove(&header_url);

        let (result, _) = run(&inst, &env).await;
        assert!(result.unwrap().downloaded);
        assert_eq!(env.fetch_count(&header_url), 7);
        assert_eq!(env.fetch_count(WAD_URL), 1);
        assert_eq!(fs::read(dir.path().join("Data/m.wad")).unwrap(), full);
    }

    /// 伺服器不理 Range：改成整檔下載，整檔 CRC 對就換上。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wad_falls_back_to_a_whole_download_when_ranges_are_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let inst = install(&dir, InstallSource::Official);
        let (old, _) = wad(&[("a", b"AAAA"), ("b", b"BBBB"), PAD], &[]);
        put(dir.path(), "Data/m.wad", &old);
        let (full, header_len) = wad(&[("a", b"AAAA"), ("b", b"bbbb"), PAD], &[]);
        let mut env = wad_env(WAD, &full, header_len);
        env.ranges_ignored = true;

        let (result, statuses) = run(&inst, &env).await;
        assert!(result.unwrap().downloaded);
        assert_eq!(env.fetch_count(WAD_URL), 1);
        assert_eq!(fs::read(dir.path().join("Data/m.wad")).unwrap(), full);
        assert!(
            statuses
                .iter()
                .all(|s| !matches!(s, PatchStatus::Downloading { done, total } if done > total)),
            "{statuses:?}"
        );
    }

    /// 元素都對、整檔 CRC 卻不吻合清單：不換上，重試用完就失敗。
    #[tokio::test(start_paused = true)]
    async fn a_wad_that_fails_the_whole_file_crc_is_not_installed() {
        let dir = tempfile::tempdir().unwrap();
        let inst = install(&dir, InstallSource::Official);
        let (old, _) = wad(&[("a", b"AAAA"), PAD], &[]);
        put(dir.path(), "Data/m.wad", &old);
        let (full, header_len) = wad(&[("a", b"aaaa"), PAD], &[]);
        let mut env = FakeEnv::new(&[("Base", "Data/m.wad", &full)]);
        let mut list = 1u32.to_le_bytes().to_vec();
        list.extend(schema("Base", &PKG_FIELDS));
        let header = (header_len as u32, ki_crc(&full[..header_len]));
        let size = full.len() as u32;
        list.extend(header_row("Data/m.wad", WAD, size, 0x1234, header));
        env.set_list(list);
        env.bodies.insert(
            format!("{PREFIX}/Data/m.wad.hdr.gz"),
            gzip(&full[..header_len]),
        );

        let (result, _) = run(&inst, &env).await;
        assert!(matches!(result, Err(PatchFailure::Download(m)) if m.contains("CRC mismatch")));
        assert_eq!(fs::read(dir.path().join("Data/m.wad")).unwrap(), old);
        assert!(!fetch::decoded_path(&dir.path().join("Data/m.wad")).exists());
    }

    /// 每次失敗前都有收到更多資料：重試次數重新計算，不會因為斷線次數多而放棄。
    #[tokio::test(start_paused = true)]
    async fn retries_restart_counting_while_downloads_make_progress() {
        let dir = tempfile::tempdir().unwrap();
        let inst = install(&dir, InstallSource::Official);
        let mut env = FakeEnv::new(&[("Base", "Bin/a.dll", b"new!")]);
        env.grow_on_failure = true;
        let a = format!("{PREFIX}/Bin/a.dll");
        let reset = PatchFailure::Download("connection reset".into());
        env.fail(&a, &vec![reset; RETRY_DELAYS.len() * 2]);
        put(dir.path(), "Bin/a.dll", b"old");

        let (result, _) = run(&inst, &env).await;
        assert!(result.unwrap().downloaded);
        assert_eq!(env.fetch_count(&a), RETRY_DELAYS.len() * 2 + 1);
    }

    #[test]
    fn wad_resume_skips_written_ranges() {
        let resume = WadResume {
            written: vec![(20, 5), (10, 5)],
            whole: false,
        };
        assert_eq!(resume.uncovered(0, 30), [(0, 10), (15, 5), (25, 5)]);
        assert_eq!(resume.uncovered(11, 3), []);
        assert_eq!(resume.uncovered(8, 20), [(8, 2), (15, 5), (25, 3)]);
        assert_eq!(resume.uncovered(14, 8), [(15, 5)]);
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("w");
        assert_eq!(resume.kept(&work), 0);
        fs::write(&work, b"x").unwrap();
        assert_eq!(resume.kept(&work), 10);
    }

    /// 伺服器給的元素內容不對：重試用完就失敗，原檔與紀錄不動。
    #[tokio::test(start_paused = true)]
    async fn a_corrupt_wad_element_keeps_the_original() {
        let dir = tempfile::tempdir().unwrap();
        let inst = install(&dir, InstallSource::Official);
        let (old, _) = wad(&[("a", b"AAAA"), PAD], &[]);
        put(dir.path(), "Data/m.wad", &old);
        let (full, header_len) = wad(&[("a", b"aaaa"), PAD], &[]);
        let mut env = wad_env(WAD, &full, header_len);
        let mut bad = full.clone();
        bad[header_len] ^= 1;
        env.bodies.insert(WAD_URL.into(), bad);

        let (result, _) = run(&inst, &env).await;
        assert!(
            matches!(result, Err(PatchFailure::Download(_))),
            "{result:?}"
        );
        assert_eq!(fs::read(dir.path().join("Data/m.wad")).unwrap(), old);
        assert!(record(dir.path(), &env.entries()[0]).is_none());
        assert!(!fetch::decoded_path(&dir.path().join("Data/m.wad")).exists());
    }

    /// 包住真的下載，讓第 `fail_at` 個 Range 請求失敗一次，並數 Range 請求次數。
    struct FlakyEnv {
        inner: SystemPatchEnv,
        fail_at: usize,
        ranges: std::sync::atomic::AtomicUsize,
    }

    impl PatchEnv for FlakyEnv {
        async fn list_location(&self, install: &Install) -> Result<ListLocation, PatchFailure> {
            self.inner.list_location(install).await
        }

        async fn fetch(
            &self,
            url: &str,
            temp: &Path,
            done: &AtomicU64,
            limit: Option<u64>,
        ) -> Result<(), PatchFailure> {
            self.inner.fetch(url, temp, done, limit).await
        }

        async fn fetch_range(
            &self,
            url: &str,
            start: u64,
            len: u64,
            done: &AtomicU64,
        ) -> Result<Option<Vec<u8>>, PatchFailure> {
            if self.ranges.fetch_add(1, Ordering::SeqCst) + 1 == self.fail_at {
                return Err(PatchFailure::Download("simulated drop".into()));
            }
            self.inner.fetch_range(url, start, len, done).await
        }

        async fn install_busy(&self, _root: &Path) -> bool {
            false
        }

        fn free_space(&self, dir: &Path) -> Result<u64, PatchFailure> {
            self.inner.free_space(dir)
        }
    }

    /// 對官方伺服器實測一般 wad：複製本機的 `W101_WAD_SRC` 到暫存、清掉幾個元素，只補抓那幾段，中途斷一次也接得上；`W101_ROOT` 是官網版安裝。
    #[tokio::test]
    #[ignore = "downloads from the official patch server; run only with the user's consent"]
    async fn real_wad_downloads_only_cleared_elements() {
        let root = PathBuf::from(std::env::var("W101_ROOT").expect("W101_ROOT"));
        let src = std::env::var("W101_WAD_SRC").expect("W101_WAD_SRC");
        let env = FlakyEnv {
            inner: SystemPatchEnv::new(),
            fail_at: 2,
            ranges: Default::default(),
        };
        let install = Install {
            source: InstallSource::Official,
            root: root.clone(),
        };
        let loc = env.list_location(&install).await.unwrap();
        let list = fs::read(list_copy(&root)).unwrap();
        assert_eq!(ki_crc(&list), loc.crc, "local list is not current");
        let entries = parse_file_list(&list).unwrap();
        let entry = entries.iter().find(|e| e.src == src).unwrap().clone();
        assert!(entry.by_elements());

        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("x.wad");
        let mut bytes = fs::read(root.join(entry.local_path())).unwrap();
        let header = u64::from(entry.header_size);
        // 清掉三段：檔頭後、中間、檔尾各 1 MB
        let size = bytes.len() as u64;
        for at in [header, size / 2, size - (1 << 20)] {
            bytes[at as usize..(at + (1 << 20)) as usize].fill(0);
        }
        fs::write(&dest, &bytes).unwrap();
        drop(bytes);

        let url = file_url(&loc, &entry);
        let done = AtomicU64::new(0);
        let mut resume = WadResume::default();
        let first = fetch_wad(&env, &url, &entry, &dest, &done, &mut resume).await;
        println!("first attempt: {first:?}");
        assert!(first.is_err());
        let after_first = env.ranges.load(Ordering::SeqCst);
        fetch_wad(&env, &url, &entry, &dest, &done, &mut resume)
            .await
            .unwrap();
        let total = env.ranges.load(Ordering::SeqCst);
        println!("ranges: first attempt={after_first} total={total}");
        let stamp = install_file(&entry, &fetch::temp_path(&dest), &dest, true).unwrap();
        assert_eq!(stamp.0, u64::from(entry.size));
        assert_eq!(file_crc(&dest, u64::MAX).unwrap(), entry.crc);
    }

    /// 對官方伺服器實測整個流程：把 `W101_ROOT` 官網版的 Base 套件複製到暫存，清掉 Root.wad 幾段、改壞一個檔、刪一個 gzip 檔，
    /// 檢查應只補這幾個且全部吻合清單；再檢查一次應是最新。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "downloads from the official patch server; run only with the user's consent"]
    async fn real_install_updates_end_to_end() {
        let src = PathBuf::from(std::env::var("W101_ROOT").expect("W101_ROOT"));
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for rel in [
            "PatchInfo/LatestFileList.bin",
            "PatchClient/BankA/PatchConfig.xml",
        ] {
            put(root, rel, &fs::read(src.join(rel)).unwrap());
        }
        put(root, "LocalPackagesList.txt", b"");
        let entries = parse_file_list(&fs::read(list_copy(root)).unwrap()).unwrap();
        let base: Vec<&FileEntry> = entries.iter().filter(|e| e.package == "Base").collect();
        for e in &base {
            let dest = root.join(e.local_path());
            fs::create_dir_all(dest.parent().unwrap()).unwrap();
            fs::copy(src.join(e.local_path()), &dest).unwrap();
        }
        let wad = base.iter().find(|e| e.by_elements()).unwrap();
        let mut bytes = fs::read(root.join(wad.local_path())).unwrap();
        let (header, size) = (wad.header_size as usize, bytes.len());
        for at in [header, size / 2, size - (512 << 10)] {
            bytes[at..at + (512 << 10)].fill(0);
        }
        fs::write(root.join(wad.local_path()), bytes).unwrap();
        let plain = base
            .iter()
            .filter(|e| e.file_type == 1 && e.size > 10_000)
            .min_by_key(|e| e.size)
            .unwrap();
        let mut bytes = fs::read(root.join(plain.local_path())).unwrap();
        bytes[100] ^= 0xff;
        fs::write(root.join(plain.local_path()), bytes).unwrap();
        let gz = base
            .iter()
            .filter(|e| e.file_type == 4 && e.size < 5 << 20)
            .max_by_key(|e| e.size)
            .unwrap();
        fs::remove_file(root.join(gz.local_path())).unwrap();
        println!(
            "changed: {} (3 x 512 KiB), {}, removed {}",
            wad.src, plain.src, gz.src
        );

        let inst = Install {
            source: InstallSource::Official,
            root: root.to_path_buf(),
        };
        let env = SystemPatchEnv::new();
        let outcome = check_install(&inst, &env, &|_| {}).await.unwrap();
        assert!(outcome.downloaded);
        for e in &base {
            assert_eq!(
                file_crc(&root.join(e.local_path()), u64::MAX).unwrap(),
                e.crc,
                "{}",
                e.src
            );
        }
        assert!(!fetch::decoded_path(&root.join(wad.local_path())).exists());
        let again = check_install(&inst, &env, &|_| {}).await.unwrap();
        assert!(!again.downloaded);
        println!("first: {outcome:?}, second: {again:?}");
    }

    /// 對官方伺服器實測動態 wad：複製 `W101_ROOT` 的 `W101_WAD_PACKAGE` 套件到暫存並改壞檔頭，檢查應只下載檔頭重建，有效元素與 `.utd` 跟原本一樣。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "downloads from the official patch server; run only with the user's consent"]
    async fn real_dynamic_wad_rebuilds_end_to_end() {
        let src = PathBuf::from(std::env::var("W101_ROOT").expect("W101_ROOT"));
        let package = std::env::var("W101_WAD_PACKAGE").expect("W101_WAD_PACKAGE");
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        for rel in [
            "PatchInfo/LatestFileList.bin",
            "PatchClient/BankA/PatchConfig.xml",
        ] {
            put(root, rel, &fs::read(src.join(rel)).unwrap());
        }
        put(root, "LocalPackagesList.txt", package.as_bytes());
        let entries = parse_file_list(&fs::read(list_copy(root)).unwrap()).unwrap();
        for e in entries
            .iter()
            .filter(|e| e.package == "Base" || e.package == package)
        {
            let dest = root.join(e.local_path());
            fs::create_dir_all(dest.parent().unwrap()).unwrap();
            fs::copy(src.join(e.local_path()), &dest).unwrap();
        }
        let wad = entries
            .iter()
            .find(|e| e.package == package && e.file_type == DYNAMIC_WAD)
            .unwrap();
        let path = root.join(wad.local_path());
        fs::copy(wad_utd(&src.join(wad.local_path())), wad_utd(&path)).unwrap();
        let original_utd = fs::read(wad_utd(&path)).unwrap();
        let mut bytes = fs::read(&path).unwrap();
        bytes[wad.header_size as usize - 1] ^= 0xff;
        fs::write(&path, bytes).unwrap();

        let inst = Install {
            source: InstallSource::Official,
            root: root.to_path_buf(),
        };
        let env = SystemPatchEnv::new();
        let outcome = check_install(&inst, &env, &|_| {}).await.unwrap();
        assert!(outcome.downloaded);
        let (want, len) = wad.expected_crc().unwrap();
        assert_eq!(file_crc(&path, len).unwrap(), want);
        let mut got: Vec<_> = fs::read(wad_utd(&path))
            .unwrap()
            .chunks(16)
            .map(<[u8]>::to_vec)
            .collect();
        let mut was: Vec<_> = original_utd.chunks(16).map(<[u8]>::to_vec).collect();
        got.sort();
        was.sort();
        println!("utd records: before={} after={}", was.len(), got.len());
        assert_eq!(got, was);
        let again = check_install(&inst, &env, &|_| {}).await.unwrap();
        assert!(!again.downloaded);
    }

    /// 對官方伺服器實測一般檔案續傳：先用 Range 抓前段當暫存，續傳補完後要吻合清單；前段換成假資料則驗證不過（證明真的是接在後面）。
    #[tokio::test]
    #[ignore = "downloads from the official patch server; run only with the user's consent"]
    async fn real_plain_download_resumes() {
        let root = PathBuf::from(std::env::var("W101_ROOT").expect("W101_ROOT"));
        let env = SystemPatchEnv::new();
        let install = Install {
            source: InstallSource::Official,
            root: root.clone(),
        };
        let loc = env.list_location(&install).await.unwrap();
        let list = fs::read(list_copy(&root)).unwrap();
        assert_eq!(ki_crc(&list), loc.crc, "local list is not current");
        let entries = parse_file_list(&list).unwrap();
        let entry = entries
            .iter()
            .filter(|e| e.package == "Base" && e.file_type == 4 && e.size < 5 << 20)
            .max_by_key(|e| e.size)
            .unwrap();
        let url = file_url(&loc, entry);
        let head = env
            .fetch_range(&url, 0, 100_000, &AtomicU64::new(0))
            .await
            .unwrap()
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        for (prefix, should_pass) in [(head.clone(), true), (vec![0u8; head.len()], false)] {
            let dest = dir.path().join("f");
            let temp = fetch::temp_path(&dest);
            fs::write(&temp, &prefix).unwrap();
            let done = AtomicU64::new(0);
            env.fetch(&url, &temp, &done, None).await.unwrap();
            let size = fs::metadata(&temp).unwrap().len();
            let result = install_file(entry, &temp, &dest, false);
            println!(
                "{}: downloaded file {size} bytes, done={}, install={result:?}",
                entry.src,
                done.load(Ordering::Relaxed)
            );
            assert_eq!(result.is_ok(), should_pass);
        }
    }

    /// 對真實安裝核對動態 wad 的檔頭規則；用 `W101_ROOT` 指定遊戲資料夾，不進 CI。
    #[test]
    #[ignore]
    fn real_dynamic_wads_match_their_header() {
        let root = PathBuf::from(std::env::var("W101_ROOT").expect("W101_ROOT"));
        let entries = parse_file_list(&fs::read(list_copy(&root)).unwrap()).unwrap();
        let mut checked = 0;
        for e in entries.iter().filter(|e| e.file_type == DYNAMIC_WAD) {
            let path = root.join(e.local_path());
            let Some((size, _)) = file_stamp(&path) else {
                continue;
            };
            let (want, len) = e.expected_crc().unwrap();
            assert_eq!(size, u64::from(e.size), "{}", e.src);
            assert_eq!(file_crc(&path, len).unwrap(), want, "{}", e.src);
            checked += 1;
        }
        println!("dynamic wads checked: {checked}");
        assert!(checked > 0);
    }

    /// 遊戲邊玩邊抓、其餘補零的動態 wad，整檔 CRC 對不上，但檔頭對就是最新。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dynamic_wad_with_a_matching_header_is_up_to_date() {
        for source in [InstallSource::Official, InstallSource::Steam] {
            let dir = tempfile::tempdir().unwrap();
            let inst = install(&dir, source);
            let env = dynamic_env(b"HEADERbody-bytes", 6);
            put(
                dir.path(),
                "Data/m.wad",
                &[&b"HEADER"[..], &[0; 10]].concat(),
            );

            let (result, statuses) = run(&inst, &env).await;
            assert!(!result.unwrap().downloaded, "{source:?}");
            assert_eq!(env.fetched(), [LIST_URL]);
            let entry = &env.entries()[0];
            let rec = record(dir.path(), entry).unwrap();
            assert_eq!((rec.crc, rec.size), (entry.crc, entry.size));
            assert_terminal(&statuses, PatchStatus::UpToDate);
        }
    }

    /// 官網版的動態 wad 檔頭變了：只下載檔頭、沿用沒變的元素，紀錄寫清單的整檔 CRC。
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_official_dynamic_wad_is_rebuilt_from_its_header() {
        let dir = tempfile::tempdir().unwrap();
        let inst = install(&dir, InstallSource::Official);
        let (old, _) = wad(&[("a", b"AAAA"), ("b", b"BBBB")], &[]);
        put(dir.path(), "Data/m.wad", &old);
        let new_elements: [(&str, &[u8]); 2] = [("a", b"AAAA"), ("b", b"bbbb")];
        let (full, header_len) = wad(&new_elements, &[]);
        let mut env = dynamic_env(&full, header_len);
        let header_url = format!("{PREFIX}/Data/m.wad.hdr.gz");
        env.bodies
            .insert(header_url.clone(), gzip(&full[..header_len]));

        let (result, statuses) = run(&inst, &env).await;
        assert!(result.unwrap().downloaded);
        assert_eq!(env.fetched(), [LIST_URL.to_owned(), header_url]);
        let dest = dir.path().join("Data/m.wad");
        assert_eq!(fs::read(&dest).unwrap(), wad(&new_elements, &["b"]).0);
        assert_eq!(fs::read(wad_utd(&dest)).unwrap().len(), 16);
        let entry = &env.entries()[0];
        let rec = record(dir.path(), entry).unwrap();
        assert_eq!((rec.crc, rec.size), (entry.crc, entry.size));
        assert_terminal(&statuses, PatchStatus::Updated);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dynamic_wad_with_a_changed_header_or_size_is_stale() {
        let changed = [&b"HEADXR"[..], &[0; 10]].concat();
        for local in [&changed[..], &b"HEADER"[..]] {
            let dir = tempfile::tempdir().unwrap();
            let inst = install(&dir, InstallSource::Steam);
            let env = dynamic_env(b"HEADERbody-bytes", 6);
            put(dir.path(), "Data/m.wad", local);

            let (result, _) = run(&inst, &env).await;
            assert_eq!(result, Err(PatchFailure::SteamOutdated));
            assert!(record(dir.path(), &env.entries()[0]).is_none());
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn steam_mismatch_is_outdated_and_writes_nothing_but_records() {
        let dir = tempfile::tempdir().unwrap();
        let inst = install(&dir, InstallSource::Steam);
        let env = FakeEnv::new(&[
            ("Base", "Bin/a.dll", b"same"),
            ("Base", "Bin/b.dll", b"newer"),
            ("Other", "Data/c.wad", b"missing"),
        ]);
        put(dir.path(), "Bin/a.dll", b"same");
        put(dir.path(), "Bin/b.dll", b"older");
        let entries = env.entries();

        let (result, statuses) = run(&inst, &env).await;
        assert_eq!(result, Err(PatchFailure::SteamOutdated));
        assert_eq!(env.fetched(), [LIST_URL]);
        assert_eq!(fs::read(dir.path().join("Bin/b.dll")).unwrap(), b"older");
        assert!(!dir.path().join("Data/c.wad").exists());
        assert!(record(dir.path(), &entries[0]).is_some());
        assert!(record(dir.path(), &entries[1]).is_none());
        assert_no_list_copy(dir.path());
        assert_terminal(&statuses, PatchStatus::Failed(PatchFailure::SteamOutdated));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn steam_recompute_match_writes_record() {
        let dir = tempfile::tempdir().unwrap();
        let inst = install(&dir, InstallSource::Steam);
        let env = FakeEnv::new(&[("Base", "Bin/a.dll", b"same"), ("Other", "x.dat", b"x")]);
        put(dir.path(), "Bin/a.dll", b"same");
        put(dir.path(), "x.dat", b"x");

        let (result, statuses) = run(&inst, &env).await;
        assert!(!result.unwrap().downloaded);
        for e in env.entries() {
            let rec = record(dir.path(), &e).unwrap();
            assert_eq!((rec.crc, rec.size), (e.crc, e.size));
        }
        assert_terminal(&statuses, PatchStatus::UpToDate);
        assert!(list_copy(dir.path()).is_file());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn busy_install_blocks_only_when_download_needed() {
        let dir = tempfile::tempdir().unwrap();
        let inst = install(&dir, InstallSource::Official);
        let mut env = FakeEnv::new(&[("Base", "Bin/a.dll", b"new!")]);
        env.busy = AtomicBool::new(true);
        put(dir.path(), "Bin/a.dll", b"old");

        let (result, statuses) = run(&inst, &env).await;
        assert_eq!(result, Err(PatchFailure::GameOpen));
        assert_eq!(env.fetched(), [LIST_URL]);
        assert_eq!(fs::read(dir.path().join("Bin/a.dll")).unwrap(), b"old");
        assert_terminal(&statuses, PatchStatus::Failed(PatchFailure::GameOpen));

        put(dir.path(), "Bin/a.dll", b"new!");
        let (result, statuses) = run(&inst, &env).await;
        assert!(!result.unwrap().downloaded);
        assert_terminal(&statuses, PatchStatus::UpToDate);
    }

    /// `b.dll` 被別的程式鎖住（ERROR_SHARING_VIOLATION）。
    fn b_locked(path: &Path, len: u64) -> io::Result<u32> {
        if path.ends_with("b.dll") {
            return Err(io::Error::from_raw_os_error(32));
        }
        file_crc(path, len)
    }

    /// `b.dll` 讀不了，但不是被鎖住（存取被拒）。
    fn b_denied(path: &Path, len: u64) -> io::Result<u32> {
        if path.ends_with("b.dll") {
            return Err(io::Error::from_raw_os_error(5));
        }
        file_crc(path, len)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_file_locked_by_a_running_client_is_skipped() {
        let dir = tempfile::tempdir().unwrap();
        let inst = install(&dir, InstallSource::Official);
        let mut env = FakeEnv::new(&[("Base", "Bin/a.dll", b"aaa"), ("Base", "Bin/b.dll", b"bbb")]);
        env.hasher = b_locked;
        env.busy = AtomicBool::new(true);
        put(dir.path(), "Bin/a.dll", b"aaa");
        put(dir.path(), "Bin/b.dll", b"bbb");
        let entries = env.entries();

        let (result, statuses) = run(&inst, &env).await;
        assert!(!result.unwrap().downloaded);
        assert_eq!(env.fetched(), [LIST_URL]);
        assert!(record(dir.path(), &entries[0]).is_some());
        assert!(record(dir.path(), &entries[1]).is_none());
        assert_terminal(&statuses, PatchStatus::UpToDate);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unreadable_files_fail_unless_locked_by_a_running_client() {
        for (hasher, busy) in [(b_locked as Hasher, false), (b_denied, true)] {
            let dir = tempfile::tempdir().unwrap();
            let inst = install(&dir, InstallSource::Official);
            let mut env = FakeEnv::new(&[("Base", "Bin/b.dll", b"bbb")]);
            env.hasher = hasher;
            env.busy = AtomicBool::new(busy);
            put(dir.path(), "Bin/b.dll", b"bbb");

            let (result, statuses) = run(&inst, &env).await;
            let err = result.unwrap_err();
            assert!(
                matches!(&err, PatchFailure::Io(m) if m.contains("b.dll")),
                "{err:?}"
            );
            assert_terminal(&statuses, PatchStatus::Failed(err));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn download_failure_keeps_original_and_record() {
        let dir = tempfile::tempdir().unwrap();
        let inst = install(&dir, InstallSource::Official);
        let env = FakeEnv::new(&[
            ("Base", "Bin/a.dll", b"new a"),
            ("Base", "Bin/b.dll", b"new b"),
        ]);
        let reset = PatchFailure::Download("connection reset".into());
        env.fail(
            &format!("{PREFIX}/Bin/b.dll"),
            &vec![reset; RETRY_DELAYS.len() + 1],
        );
        put(dir.path(), "Bin/a.dll", b"old a");
        put(dir.path(), "Bin/b.dll", b"old b");
        let entries = env.entries();
        let old_b = CacheRecord {
            name_crc: ki_crc(b"Bin/b.dll"),
            size: 5,
            crc: 0x1234,
            mtime_ms: 1,
        };
        let mut recs = PackageRecords::default();
        recs.set(old_b);
        recs.save(dir.path(), "Base").unwrap();

        let (result, statuses) = run(&inst, &env).await;
        let err = result.unwrap_err();
        assert!(matches!(err, PatchFailure::Download(_)));
        assert_eq!(fs::read(dir.path().join("Bin/a.dll")).unwrap(), b"new a");
        assert_eq!(record(dir.path(), &entries[0]).unwrap().crc, entries[0].crc);
        assert_eq!(fs::read(dir.path().join("Bin/b.dll")).unwrap(), b"old b");
        assert_eq!(record(dir.path(), &entries[1]), Some(old_b));
        assert!(!dir.path().join("Bin/b.dll.w101tmp").exists());
        assert_eq!(
            env.fetch_count(&format!("{PREFIX}/Bin/b.dll")),
            RETRY_DELAYS.len() + 1
        );
        assert_no_list_copy(dir.path());
        assert_terminal(&statuses, PatchStatus::Failed(err));
    }

    #[tokio::test(start_paused = true)]
    async fn transient_failures_are_retried_after_a_delay() {
        let dir = tempfile::tempdir().unwrap();
        let inst = install(&dir, InstallSource::Official);
        let env = FakeEnv::new(&[("Base", "Bin/a.dll", b"new!")]);
        let a = format!("{PREFIX}/Bin/a.dll");
        env.fail(LIST_URL, &[PatchFailure::Io("disk hiccup".into())]);
        env.fail(
            &a,
            &[
                PatchFailure::Download("connection reset".into()),
                PatchFailure::Io("disk hiccup".into()),
            ],
        );
        put(dir.path(), "Bin/a.dll", b"old");
        let started = tokio::time::Instant::now();

        let (result, statuses) = run(&inst, &env).await;
        assert!(result.unwrap().downloaded);
        assert_eq!(fs::read(dir.path().join("Bin/a.dll")).unwrap(), b"new!");
        assert_eq!((env.fetch_count(LIST_URL), env.fetch_count(&a)), (2, 3));
        assert!(started.elapsed() >= Duration::from_secs(1 + 1 + 2));
        assert!(
            env.saw_temp.load(Ordering::SeqCst),
            "temps are kept for resuming"
        );
        assert!(!dir.path().join("Bin/a.dll.w101tmp").exists());
        assert!(
            statuses
                .iter()
                .all(|s| !matches!(s, PatchStatus::Downloading { done, total } if done > total)),
            "{statuses:?}"
        );
        assert_terminal(&statuses, PatchStatus::Updated);
    }

    #[tokio::test(start_paused = true)]
    async fn permanent_failures_are_not_retried() {
        let dir = tempfile::tempdir().unwrap();
        let inst = install(&dir, InstallSource::Official);
        let env = FakeEnv::new(&[("Base", "Bin/a.dll", b"new!")]);
        let a = format!("{PREFIX}/Bin/a.dll");
        let no_space = PatchFailure::NoSpace { need: 2, free: 1 };
        env.fail(&a, std::slice::from_ref(&no_space));
        put(dir.path(), "Bin/a.dll", b"old");

        let (result, _) = run(&inst, &env).await;
        assert_eq!(result, Err(no_space));
        assert_eq!(env.fetch_count(&a), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn corrupt_download_keeps_original_and_record() {
        let dir = tempfile::tempdir().unwrap();
        let inst = install(&dir, InstallSource::Official);
        let mut env = FakeEnv::new(&[("Base", "Bin/a.dll", b"new a")]);
        env.bodies
            .insert(format!("{PREFIX}/Bin/a.dll"), b"bad a".to_vec());
        put(dir.path(), "Bin/a.dll", b"old a");
        let entry = &env.entries()[0];
        let old = CacheRecord {
            name_crc: ki_crc(b"Bin/a.dll"),
            size: 5,
            crc: 0x1234,
            mtime_ms: 1,
        };
        let mut recs = PackageRecords::default();
        recs.set(old);
        recs.save(dir.path(), "Base").unwrap();

        let (result, statuses) = run(&inst, &env).await;
        let err = result.unwrap_err();
        assert!(matches!(&err, PatchFailure::Download(m) if m.contains("CRC mismatch")));
        assert_eq!(fs::read(dir.path().join("Bin/a.dll")).unwrap(), b"old a");
        assert_eq!(record(dir.path(), entry), Some(old));
        assert!(!dir.path().join("Bin/a.dll.w101tmp").exists());
        assert_no_list_copy(dir.path());
        assert_terminal(&statuses, PatchStatus::Failed(err));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn list_crc_mismatch_is_protocol_error() {
        let dir = tempfile::tempdir().unwrap();
        let inst = install(&dir, InstallSource::Official);
        let mut env = FakeEnv::new(&[("Base", "Bin/a.dll", b"new!")]);
        env.loc.crc ^= 1;
        put(dir.path(), "Bin/a.dll", b"old");

        let (result, statuses) = run(&inst, &env).await;
        let err = result.unwrap_err();
        assert!(matches!(err, PatchFailure::Protocol(_)), "{err:?}");
        assert_eq!(env.fetched(), [LIST_URL]);
        assert_eq!(fs::read(dir.path().join("Bin/a.dll")).unwrap(), b"old");
        assert_no_list_copy(dir.path());
        assert_terminal(&statuses, PatchStatus::Failed(err));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn no_space_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let inst = install(&dir, InstallSource::Official);
        let mut env = FakeEnv::new(&[("Base", "Bin/a.dll", b"new!")]);
        env.free = 10;
        put(dir.path(), "Bin/a.dll", b"old");

        let (result, statuses) = run(&inst, &env).await;
        let expected = PatchFailure::NoSpace {
            need: 4 + FREE_SPACE_MARGIN,
            free: 10,
        };
        assert_eq!(result, Err(expected.clone()));
        assert_eq!(env.fetched(), [LIST_URL]);
        assert_eq!(fs::read(dir.path().join("Bin/a.dll")).unwrap(), b"old");
        assert_terminal(&statuses, PatchStatus::Failed(expected));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fetches_are_capped_at_the_listed_size() {
        let dir = tempfile::tempdir().unwrap();
        let inst = install(&dir, InstallSource::Official);
        let mut env = FakeEnv::new(&[("Base", "Bin/a.dll", b"plain")]);
        let mut list = 1u32.to_le_bytes().to_vec();
        list.extend(schema("Base", &PKG_FIELDS));
        list.extend(row("Bin/a.dll", "", 1, 5, ki_crc(b"plain")));
        list.extend(row("Data/z.wad", "", 4, 3, ki_crc(b"zzz")));
        env.set_list(list);
        env.bodies
            .insert(format!("{PREFIX}/Data/z.wad.gz"), gzip(b"zzz"));

        let (result, _) = run(&inst, &env).await;
        assert!(result.unwrap().downloaded);
        assert_eq!(fs::read(dir.path().join("Data/z.wad")).unwrap(), b"zzz");
        let limits = env.limits.lock().unwrap();
        assert_eq!(limits[LIST_URL], Some(u64::from(env.loc.size)));
        assert_eq!(limits[&format!("{PREFIX}/Bin/a.dll")], Some(5));
        assert_eq!(limits[&format!("{PREFIX}/Data/z.wad.gz")], Some(3 + 1024));
    }

    #[tokio::test(start_paused = true)]
    async fn an_oversized_gzip_body_fails_without_leaving_a_temp() {
        let dir = tempfile::tempdir().unwrap();
        let inst = install(&dir, InstallSource::Official);
        let mut env = FakeEnv::new(&[]);
        let mut list = 1u32.to_le_bytes().to_vec();
        list.extend(schema("Base", &PKG_FIELDS));
        list.extend(row("Data/z.wad", "", 4, 3, ki_crc(b"zzz")));
        env.set_list(list);
        // 合法的 gzip 後面接填充：沒有上限就會解出正確內容
        let mut body = gzip(b"zzz");
        body.resize(3 + 1024 + 1, 0);
        env.bodies.insert(format!("{PREFIX}/Data/z.wad.gz"), body);

        let (result, _) = run(&inst, &env).await;
        assert!(
            matches!(result, Err(PatchFailure::Download(_))),
            "{result:?}"
        );
        assert!(!dir.path().join("Data/z.wad").exists());
        assert!(!dir.path().join("Data/z.wad.w101tmp").exists());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_game_started_mid_download_stops_before_the_next_swap() {
        let dir = tempfile::tempdir().unwrap();
        let inst = install(&dir, InstallSource::Official);
        let mut env = FakeEnv::new(&[
            ("Base", "Bin/a.dll", b"new a"),
            ("Base", "Bin/b.dll", b"new b"),
        ]);
        env.busy_after = Some(format!("{PREFIX}/Bin/b.dll"));
        put(dir.path(), "Bin/a.dll", b"old a");
        put(dir.path(), "Bin/b.dll", b"old b");
        let entries = env.entries();

        let (result, statuses) = run(&inst, &env).await;
        assert_eq!(result, Err(PatchFailure::GameOpen));
        assert_eq!(fs::read(dir.path().join("Bin/a.dll")).unwrap(), b"new a");
        assert_eq!(record(dir.path(), &entries[0]).unwrap().crc, entries[0].crc);
        assert_eq!(fs::read(dir.path().join("Bin/b.dll")).unwrap(), b"old b");
        assert!(record(dir.path(), &entries[1]).is_none());
        assert!(!dir.path().join("Bin/b.dll.w101tmp").exists());
        assert_eq!(env.fetch_count(&format!("{PREFIX}/Bin/b.dll")), 1);
        assert_terminal(&statuses, PatchStatus::Failed(PatchFailure::GameOpen));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn unsaveable_cache_does_not_fail_a_passed_check() {
        // 同名資料夾擋住紀錄暫存檔的寫入或清單副本的改名
        let blockers: [fn(&Path) -> PathBuf; 2] = [
            |root| record_path(root, "Base").with_extension("dat.w101tmp"),
            list_copy,
        ];
        for blocker in blockers {
            let dir = tempfile::tempdir().unwrap();
            let inst = install(&dir, InstallSource::Official);
            let env = FakeEnv::new(&[("Base", "Bin/a.dll", b"new!")]);
            put(dir.path(), "Bin/a.dll", b"old");
            fs::create_dir_all(blocker(dir.path()).join("x")).unwrap();

            let (result, statuses) = run(&inst, &env).await;
            assert!(result.unwrap().downloaded);
            assert_eq!(fs::read(dir.path().join("Bin/a.dll")).unwrap(), b"new!");
            assert!(!list_temp(dir.path()).exists());
            assert_terminal(&statuses, PatchStatus::Updated);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stale_temps_are_removed_on_official_installs_only() {
        for (source, removed) in [
            (InstallSource::Official, true),
            (InstallSource::Steam, false),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let inst = install(&dir, source);
            let env = FakeEnv::new(&[("Base", "Bin/a.dll", b"aaa")]);
            put(dir.path(), "Bin/a.dll", b"aaa");
            let temps = [
                put(dir.path(), "Bin/a.dll.w101tmp", b"x"),
                put(dir.path(), "Bin/a.dll.w101tmp2", b"x"),
            ];

            let (result, _) = run(&inst, &env).await;
            assert!(!result.unwrap().downloaded);
            for temp in temps {
                assert_eq!(temp.exists(), !removed, "{source:?} {}", temp.display());
            }
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn local_list_copy_is_reused_when_crc_matches() {
        let dir = tempfile::tempdir().unwrap();
        let inst = install(&dir, InstallSource::Official);
        let env = FakeEnv::new(&[("Base", "Bin/a.dll", b"aaa")]);
        put(dir.path(), r"PatchInfo\LatestFileList.bin", env.list());
        put(dir.path(), "Bin/a.dll", b"aaa");

        let (result, statuses) = run(&inst, &env).await;
        assert!(!result.unwrap().downloaded);
        assert!(env.fetched().is_empty());
        assert_terminal(&statuses, PatchStatus::UpToDate);
    }
}
