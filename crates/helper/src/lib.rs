//! 補助プロセスの基盤。形式によらず、起動・通信・権限の制限・資源制限と、本体側の仲介
//! （レーン）を受け持つ。デコーダー・PDFium・GPUI・翻訳には依存しない。
//!
//! - 本体側: [`Lane`] が1本の仲介スレッドと最大1つの補助プロセスを持ち、要求を種類
//!   （[`Class`]）の順に1件ずつ補助プロセスへ送る。起動のしかたは [`Launch`] で値として受け取る。
//! - 補助プロセス側: [`Connection::accept`] で本体とつながり、役割の準備の後に
//!   [`sandbox::restrict`] で権限を絞ってから要求を待つ。
//!
//! 設計はdocs/decode-isolation.mdを参照。

mod child;
mod ipc;
mod lane;
mod launch;
pub mod sandbox;

pub use child::{Connection, Ended, release_free_memory};
pub use lane::{Class, Error, Exchange, Identity, Lane, Protocol, Settings};
pub use launch::{Launch, requested_role};

/// 補助プロセスへ渡すソケットの記述子番号と、メモリー上限（バイト）の環境変数。
const FD_ENV: &str = "NAGAME_HELPER_FD";
const LIMIT_ENV: &str = "NAGAME_HELPER_LIMIT";

#[cfg(test)]
mod tests;
