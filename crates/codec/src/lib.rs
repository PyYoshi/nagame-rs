//! 信頼できない入力の解釈と、本体が使うクライアント。解釈は補助プロセスの中だけで行い、本体は
//! クライアント（[`still::Client`]・[`animation::Client`]・[`pdf::Client`]）を通して結果だけを
//! 受け取る。デコーダー（`decode`）はcrateの外へ公開しない。
//! GPUI・翻訳・本体のメモリー予算には依存しない（上限・並列度は引数で受け取り、失敗は翻訳せずに
//! 種類（[`Failure`]）で返す）。

use std::ffi::OsStr;

pub mod animation;
mod client;
mod decode;
mod failure;
pub mod pdf;
pub mod still;

pub use client::Target;
pub use failure::Failure;

pub use nagame_helper::{Class, Launch};

/// 補助プロセス（`--helper <role>`）として起動されたら、その役割の処理を行って終了コードを返す。
/// mainの最初に呼ぶ。
pub fn helper_main() -> Option<i32> {
    nagame_helper::requested_role().map(|role| run_helper(&role))
}

/// roleの補助プロセスの処理を行い、終了コードを返す。テストでは、テストバイナリーを補助プロセス
/// として起動し直したときに呼ぶ。
pub fn run_helper(role: &OsStr) -> i32 {
    if role == pdf::ROLE {
        pdf::run_helper()
    } else if role == still::ROLE {
        still::run_helper()
    } else if role == animation::ROLE {
        animation::run_helper()
    } else {
        2
    }
}

/// 補助プロセスへ届く環境変数を、役割ごとに確かめるテストの共通の部分。
#[cfg(test)]
pub(crate) mod environment_tests {
    use nagame_helper::Launch;

    /// 本体の環境の代わり。どの役割の表にもない名前（秘密に見える名前、libheifの上限を外す変数、
    /// スレッドを増やす変数、ライブラリーの読み込みを変える変数、並列度）と、どれかの役割の表にある
    /// 名前を含む。profilingなら診断の出力を求めている（`NAGAME_PROFILE` がある）。値はどれも明示的に
    /// 付ける値と違う（並列度は3、ほかは `/x`）。
    pub(crate) fn source(profiling: bool) -> Vec<(String, String)> {
        [
            "SECRET_TOKEN",
            "LIBHEIF_SECURITY_LIMITS",
            "OPJ_NUM_THREADS",
            "LD_PRELOAD",
            "GLIBC_TUNABLES",
            "FREETYPE_PROPERTIES",
            "NAGAME_HELPER_PARALLELISM",
            "LD_LIBRARY_PATH",
            "LIBHEIF_PLUGIN_PATH",
            "HOME",
            "XDG_DATA_HOME",
            "XDG_CONFIG_HOME",
            "XDG_CACHE_HOME",
            "XDG_DATA_DIRS",
            "FONTCONFIG_FILE",
            "FONTCONFIG_PATH",
            "FONTCONFIG_SYSROOT",
            "FC_LANG",
            "LC_ALL",
            "LC_CTYPE",
            "LANG",
            "FC_DEBUG",
            "RUST_BACKTRACE",
            "NAGAME_PROFILE",
        ]
        .into_iter()
        .filter(|name| profiling || *name != "NAGAME_PROFILE")
        .map(|name| {
            let value = if name == "NAGAME_HELPER_PARALLELISM" {
                "3"
            } else {
                "/x"
            };
            (name.to_owned(), value.to_owned())
        })
        .collect()
    }

    /// 期待する名前の一覧: alwaysに、profilingならprofiled_namesを足して並べ替えたもの。
    pub(crate) fn expected(
        always: &[&str],
        profiled_names: &[&str],
        profiling: bool,
    ) -> Vec<String> {
        let mut names: Vec<String> = always.iter().map(|name| (*name).to_owned()).collect();
        if profiling {
            names.extend(profiled_names.iter().map(|name| (*name).to_owned()));
        }
        names.sort();
        names
    }

    /// launchで起動する補助プロセスへ届く環境変数nameの値（UTF-8として読めるもの）。
    pub(crate) fn value(launch: &Launch, name: &str) -> Option<String> {
        launch
            .environment_of_helper_for_tests()
            .into_iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.to_string_lossy().into_owned())
    }

    /// launchで起動する補助プロセスへ届く環境変数の名前（並べ替えたもの）。
    pub(crate) fn names(launch: &Launch) -> Vec<String> {
        let mut names: Vec<String> = launch
            .environment_of_helper_for_tests()
            .into_iter()
            .map(|(key, _)| key.to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}
