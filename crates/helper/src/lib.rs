//! 補助プロセスの基盤。形式によらず、起動・通信・権限の制限・資源制限と、本体側の仲介
//! （レーン）を受け持つ。デコーダー・PDFium・GPUI・翻訳には依存しない。
//!
//! - 本体側: [`Lane`] が1本の仲介スレッドと最大1つの補助プロセスを持ち、要求を種類
//!   （[`Class`]）の順に1件ずつ補助プロセスへ送る。起動のしかたは [`Launch`] で値として受け取る。
//!   補助プロセスへ渡すファイルは [`open_input`] で開く（検査を通った [`Input`] だけを渡せる）。画素は本体が作る転送バッファーで、
//!   [`Exchange::receive`] が帯（[`Band`]）ごとに頼んで読む。
//! - 補助プロセス側: [`Connection::accept`] で本体とつながり、役割の準備の後に
//!   [`Connection::restrict`] で権限を絞ってから、[`Connection::ready`] で準備完了を返し、
//!   [`Connection::serve`] で要求に応え続ける。出力は [`Outgoing`] が持ち、頼まれた帯を転送バッファーへ
//!   書く。
//!
//! 設計はdocs/decode-isolation.mdを参照。

mod child;
mod files;
mod ipc;
mod lane;
mod launch;
#[cfg(any(test, feature = "probe"))]
pub mod probe;
pub mod sandbox;
mod transfer;

pub use child::{
    Afterwards, Connection, Ended, affinity_count, release_free_memory, tune_allocator,
};
pub use files::{Input, on_pseudo_file_system, open_input};
pub use lane::{Class, Error, Exchange, Identity, Lane, Protocol, Settings, printable};
pub use launch::{COMMON, Inherit, Launch, requested_role};
#[cfg(any(test, feature = "probe"))]
pub use transfer::Slot;
pub use transfer::{Band, Outgoing};

/// 補助プロセスへ渡すソケットの記述子番号。
const SOCKET: i32 = 3;
/// 本体のプロセスIDと、メモリー上限（バイト）の環境変数。
const PARENT_ENV: &str = "NAGAME_HELPER_PARENT";
const LIMIT_ENV: &str = "NAGAME_HELPER_LIMIT";
/// 本体が決めた補助プロセスの並列度（[`Launch::parallelism`]）。
const PARALLELISM_ENV: &str = "NAGAME_HELPER_PARALLELISM";

/// 補助プロセスが最初に送る、準備の結果（役割によらない握手）。
#[derive(Debug, serde::Serialize, serde::Deserialize)]
enum Start {
    /// 準備ができ、掛けた制限はこの通り。
    Ready(sandbox::Report),
    /// 役割の準備ができなかった（PDFiumがない等）。
    Unavailable,
}

#[cfg(test)]
mod tests;
