//! 信頼できない入力の解釈と、本体が使うクライアント。解釈は補助プロセスの中だけで行い、本体は
//! クライアント（[`pdf::Client`]）を通して結果だけを受け取る。GPUI・翻訳・本体のメモリー予算には
//! 依存しない（上限は引数で受け取り、失敗は翻訳せずに種類で返す）。

use std::ffi::OsStr;

pub mod pdf;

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
    } else {
        2
    }
}
