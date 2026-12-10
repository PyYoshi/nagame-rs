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
