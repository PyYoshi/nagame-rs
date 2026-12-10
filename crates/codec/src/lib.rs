//! 信頼できない入力の解釈と、本体が使うクライアント。解釈は補助プロセスの中だけで行い、本体は
//! クライアント（[`still::Client`]・[`pdf::Client`]）を通して結果だけを受け取る。デコーダー
//! （`decode`）はcrateの外へ公開しない（例外は段階4までの一時的な公開の [`animation`]）。
//! GPUI・翻訳・本体のメモリー予算には依存しない（上限・並列度は引数で受け取り、失敗は翻訳せずに
//! 種類（[`Failure`]）で返す）。

use std::ffi::OsStr;

mod client;
mod decode;
mod failure;
pub mod pdf;
pub mod still;

pub use client::Target;
pub use failure::Failure;

/// GIFのフレーム列を本体の中で読む。**段階4までの一時的な公開**（アニメーションの補助プロセスへ
/// 移したら消す）。再生（`animation::Stream`）と保存の読み直しだけが使う。
pub mod animation {
    pub use crate::decode::gif::{GifFrames, gif_frames};
}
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
    } else {
        2
    }
}
