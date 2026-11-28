//! 執行中程序偵測：從遊戲命令列取出帳號名，並判斷某份安裝是否有程式開著。

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use windows_sys::Win32::Foundation::LocalFree;
use windows_sys::Win32::UI::Shell::CommandLineToArgvW;

use crate::game::process::{
    PROCESS_NAME, is_game_process_path, process_command_line, process_exe_path, process_ids,
};
use crate::logs::log;
use crate::util::lock;

/// 介面開著時重新掃描執行中帳號的間隔（秒）；掃描要列舉程序，不能每幀做。
pub const RUNNING_REFRESH_SECS: f64 = 3.0;

/// 官方啟動器的執行檔名。
const LAUNCHER_NAME: &str = "WizardLauncher.exe";

/// 依用戶端的切法拆命令列。
fn split_args(cmdline: &str) -> Vec<String> {
    // 空字串會被 CommandLineToArgvW 換成本程式路徑
    if cmdline.trim().is_empty() {
        return Vec::new();
    }
    let wide: Vec<u16> = cmdline.encode_utf16().chain([0]).collect();
    let mut count = 0i32;
    // SAFETY：wide 以 NUL 結尾；回傳的陣列以 LocalFree 一次釋放。
    unsafe {
        let argv = CommandLineToArgvW(wide.as_ptr(), &mut count);
        if argv.is_null() {
            return Vec::new();
        }
        let args = (0..count as usize)
            .map(|i| {
                let p = *argv.add(i);
                let len = (0..).take_while(|&n| *p.add(n) != 0).count();
                String::from_utf16_lossy(std::slice::from_raw_parts(p, len))
            })
            .collect();
        LocalFree(argv.cast());
        args
    }
}

/// `exes` 裡是否有 `root` 底下的遊戲用戶端或官方啟動器（不分大小寫）；列舉失敗（`None`）當成有。
fn busy_paths(root: &Path, exes: Option<&[String]>) -> bool {
    let Some(exes) = exes else {
        return true;
    };
    let root = PathBuf::from(root.to_string_lossy().to_lowercase());
    let names = [PROCESS_NAME, LAUNCHER_NAME].map(str::to_lowercase);
    exes.iter().any(|exe| {
        // Path::starts_with 比整段路徑元件，`Wizard101-Test` 不會被當成 `Wizard101` 底下
        let exe = PathBuf::from(exe.to_lowercase());
        exe.starts_with(&root)
            && exe
                .file_name()
                .is_some_and(|n| names.iter().any(|name| n == name.as_str()))
    })
}

/// `root` 底下是否有遊戲用戶端或官方啟動器在執行。
pub fn install_busy(root: &Path) -> bool {
    let exes: Option<Vec<String>> =
        process_ids().map(|pids| pids.into_iter().filter_map(process_exe_path).collect());
    let busy = busy_paths(root, exes.as_deref());
    // 下載時每換上一個檔案前都會查，沒在執行就不記
    if busy {
        let processes = exes.map_or_else(|| "enumeration failed".into(), |e| e.len().to_string());
        log(format!(
            "[patch] install busy: root={} processes={processes}",
            root.display()
        ));
    }
    busy
}

/// 從遊戲命令列取出帳號名（`-U ..{UserID} {ck2} {帳號}` 的第三段）；沒有就回 `None`，絕不回傳 ck2。
pub fn account_in_command_line(cmdline: &str) -> Option<String> {
    let args = split_args(cmdline);
    let u = args.iter().position(|a| a == "-U")?;
    // 其他啟動器參數順序可能不同，UserID 段不對就不當帳號名
    if !args.get(u + 1)?.starts_with("..") {
        return None;
    }
    args.get(u + 3).cloned()
}

/// 帳號名在不在執行中清單裡（不分 ASCII 大小寫）。
pub fn is_listed(names: &[String], name: &str) -> bool {
    names.iter().any(|n| n.eq_ignore_ascii_case(name))
}

/// 一次執行中帳號掃描的結果。
pub struct RunningScan {
    pub names: Vec<String>,
    /// 程序列舉失敗，或有遊戲用戶端的命令列讀不到：`names` 可能漏帳號。
    pub incomplete: bool,
}

impl RunningScan {
    /// 帳號可能正在執行：在清單裡，或掃描不完整無法排除。
    pub fn may_be_running(&self, name: &str) -> bool {
        self.incomplete || is_listed(&self.names, name)
    }
}

/// 掃描執行中遊戲用戶端的帳號名（不論是誰開的），並回報掃描是否完整。
pub fn scan_running() -> RunningScan {
    let pids = process_ids();
    let mut incomplete = pids.is_none();
    let mut names = Vec::new();
    for pid in pids.unwrap_or_default() {
        if !process_exe_path(pid).is_some_and(|p| is_game_process_path(&p)) {
            continue;
        }
        match process_command_line(pid) {
            Some(cmdline) => names.extend(account_in_command_line(&cmdline)),
            None => incomplete = true,
        }
    }
    // 設定頁會定時輪詢，只在清單變動時記錄
    static LAST: Mutex<Option<(Vec<String>, bool)>> = Mutex::new(None);
    let mut last = lock(&LAST);
    if last.as_ref() != Some(&(names.clone(), incomplete)) {
        log(format!(
            "[launch] {} running account(s), incomplete={incomplete}",
            names.len()
        ));
        *last = Some((names.clone(), incomplete));
    }
    RunningScan { names, incomplete }
}

/// 目前執行中遊戲用戶端的帳號名（不論是誰開的）。
pub fn running_accounts() -> Vec<String> {
    scan_running().names
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ck2() -> String {
        "Ab+/".repeat(22)
    }

    fn line() -> String {
        format!(
            r#""D:\Games\Wizard101\Bin\WizardGraphicalClient.exe" -L login.us.wizard101.com 12000 -A en-US -ST -P 0 -PT 0 -U ..1234567890123 {} alice"#,
            ck2()
        )
    }

    #[test]
    fn install_busy_matches_client_and_launcher_under_root() {
        let root = Path::new(r"D:\Games\Wizard101");
        let busy = |exe: &str| busy_paths(root, Some(&[exe.to_string()]));
        assert!(busy(r"D:\Games\Wizard101\Bin\WizardGraphicalClient.exe"));
        assert!(busy(r"d:\games\WIZARD101\bin\wizardgraphicalclient.EXE"));
        assert!(busy(r"D:\Games\Wizard101\WizardLauncher.exe"));
        assert!(busy(r"D:\Games\Wizard101\PatchClient\WizardLauncher.exe"));
        assert!(!busy(r"D:\Games\Wizard101\Bin\Other.exe"));
        assert!(!busy(
            r"D:\Games\Wizard101-Test\Bin\WizardGraphicalClient.exe"
        ));
        assert!(!busy(r"C:\Steam\Wizard101\Bin\WizardGraphicalClient.exe"));
        assert!(busy_paths(
            Path::new("c:/program files (x86)/steam/steamapps/common/Wizard101"),
            Some(&[
                r"C:\Windows\explorer.exe".into(),
                r"C:\Program Files (x86)\Steam\steamapps\common\Wizard101\Bin\WizardGraphicalClient.exe".into(),
            ])
        ));
        assert!(!busy_paths(root, Some(&[])));
        assert!(busy_paths(root, None), "enumeration failure counts as busy");
    }

    #[test]
    fn incomplete_scan_may_hide_any_account() {
        let scan = |incomplete| RunningScan {
            names: vec!["Alice".into()],
            incomplete,
        };
        assert!(scan(false).may_be_running("alice"));
        assert!(!scan(false).may_be_running("bob"));
        assert!(scan(true).may_be_running("bob"));
    }

    #[test]
    fn listed_check_ignores_ascii_case() {
        let names = vec!["Alice".to_string()];
        assert!(is_listed(&names, "alice"));
        assert!(!is_listed(&names, "alicia"));
    }

    #[test]
    fn account_in_command_line_extracts_name() {
        assert_eq!(account_in_command_line(&line()).as_deref(), Some("alice"));
    }

    #[test]
    fn account_in_command_line_ignores_ck2() {
        let name = account_in_command_line(&line()).unwrap();
        assert_ne!(name, ck2());
        assert!(!name.contains(&ck2()));
    }

    #[test]
    fn account_in_command_line_handles_missing_u() {
        assert_eq!(
            account_in_command_line(
                r#""C:\W\Bin\WizardGraphicalClient.exe" -L login.us.wizard101.com 12000"#
            ),
            None
        );
        assert_eq!(account_in_command_line("x.exe -U ..1 ck2"), None);
        assert_eq!(account_in_command_line(""), None);
        assert_eq!(
            account_in_command_line("x.exe -U alice 1234 ck2 extra"),
            None
        );
    }
}
