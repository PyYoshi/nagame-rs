//! 表示サーバーを使わない起動。どの場合もGPUIはヘッドレスになり、ウィンドウを開かない。

use std::{
    io::Read,
    process::{Command, Stdio},
    time::{Duration, Instant},
};

/// 環境変数を空にしてから `envs` だけを渡して起動し、終了コードと標準エラーを返す。
/// 残り続けたら止めて失敗にする。
fn run(envs: &[(&str, &str)]) -> (Option<i32>, String) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_nagame"));
    command
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .env("HOME", "/nonexistent")
        .env("LANG", "C.UTF-8");
    for (key, value) in envs {
        command.env(key, value);
    }
    let mut child = command
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // 出力が多くてもパイプが詰まらないよう、終了を待つ間に読み続ける。
    let mut stderr = child.stderr.take().unwrap();
    let reader = std::thread::spawn(move || {
        let mut text = String::new();
        stderr.read_to_string(&mut text).unwrap();
        text
    });
    let deadline = Instant::now() + Duration::from_secs(20);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            child.kill().unwrap();
            child.wait().unwrap();
            panic!("nagame kept running instead of exiting");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    (status.code(), reader.join().unwrap())
}

/// 表示サーバーが無ければ、ウィンドウを開けないエラーを出して0以外で終わる（残り続けない）。
#[test]
fn exits_with_error_without_display() {
    let (code, stderr) = run(&[]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("Cannot open window"), "{stderr}");
    assert!(stderr.contains("no display server"), "{stderr}");
}

/// GPUI_HEADLESSのときは、表示サーバーの指定があっても接続せず、その理由を出す。
#[test]
fn names_gpui_headless_as_the_reason() {
    // GPUI_HEADLESSのため、このDISPLAYへは接続しない。
    let (code, stderr) = run(&[("GPUI_HEADLESS", "1"), ("DISPLAY", ":9999")]);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("GPUI_HEADLESS is set"), "{stderr}");
}

/// ウィンドウを開く前のエラーも、保存した言語の指定に従う。
#[test]
fn uses_saved_language_before_window() {
    let config = std::env::temp_dir().join(format!("nagame-startup-{}", std::process::id()));
    std::fs::create_dir_all(config.join("nagame")).unwrap();
    std::fs::write(config.join("nagame/settings.json"), r#"{"language":"ja"}"#).unwrap();
    let (code, stderr) = run(&[(
        "XDG_CONFIG_HOME",
        config.to_str().expect("temporary path is UTF-8"),
    )]);
    let _ = std::fs::remove_dir_all(&config);
    assert_eq!(code, Some(1), "{stderr}");
    assert!(stderr.contains("ウィンドウを開けません"), "{stderr}");
}
