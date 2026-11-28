//! 手動驗證：以真實帳號對官方登入伺服器確認帳號類型判斷與密碼錯誤的回應。
//!
//! 環境變數 `W101_CONFIG` 指向設定檔；取其中第一個 Steam 帳號，只印判斷結果，不印帳號名稱與密碼。
//! 執行：`cargo test --test it login_platform_probe -- --ignored --nocapture`。

use std::path::PathBuf;

use wizard101_chat_translator::config::load_config;
use wizard101_chat_translator::launcher::AccountKind;
use wizard101_chat_translator::launcher::accounts::{decrypt_password, stored};
use wizard101_chat_translator::launcher::login::{LoginError, machine_id, verify_account};

#[tokio::test]
#[ignore = "signs in to the official login server with a real account; run only with the user's consent"]
async fn steam_account_is_detected_and_wrong_password_is_rejected() {
    let path = PathBuf::from(std::env::var("W101_CONFIG").expect("W101_CONFIG is not set"));
    let account = stored(&load_config(&path))
        .into_iter()
        .find(|a| a.kind == AccountKind::Steam)
        .expect("config has no Steam account");
    let password = decrypt_password(&account.password_dpapi).expect("decrypt stored password");
    let machine = machine_id();

    let detected = verify_account(&account.name, &password, &machine).await;
    println!("correct password -> {detected:?}");
    assert_eq!(detected, Ok(AccountKind::Steam));

    let wrong = verify_account(&account.name, "not-the-password", &machine).await;
    println!("wrong password -> {wrong:?}");
    assert_eq!(wrong, Err(LoginError::WrongCredentials));
}
