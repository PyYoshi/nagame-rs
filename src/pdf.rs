//! PDFの補助プロセスのクライアント（`nagame_codec::pdf`）を使う本体側の層。
//! PDFiumは補助プロセスだけがロードし、本体はページ数・寸法と、検査済みのBGRAの画素だけを
//! 受け取る。クライアントの持ち主は `Viewer`（`helpers::Helpers`）。補助プロセスのメモリー上限・
//! 転送バッファーを保持する上限の決定を受け持つ（失敗の種類の翻訳は `failure`、静止画の同じ層は
//! `still`）。

use crate::memory::Budget;

#[cfg(any(test, feature = "ui-smoke"))]
pub use nagame_codec::pdf::synthetic;
pub use nagame_codec::pdf::{Class, Client, MAX_SIDE, Mode, is_pdf};

/// クライアントを作る（補助プロセスは最初の要求で起動する）。メモリー上限は逼迫していないときの
/// 予算（base）から、転送バッファーの大きさは現在の予算（current）から決める。
pub fn client(current: &Budget, base: &Budget) -> Client {
    Client::new(
        crate::helpers::launch(nagame_codec::pdf::ROLE),
        data_limit(base),
        current.transfer,
    )
}

/// 予算を求め直すたびに呼ぶ。転送バッファーの大きさ（保持の上限）を現在の予算から、補助プロセスの
/// メモリー上限を逼迫していないときの予算から決める（[`data_limit`]）。保持しているバッファーより
/// 小さくなれば手放して、上限が変われば、補助プロセスを止める（次の要求で起動し直す）。
pub fn set_budget(client: &Client, current: &Budget, base: &Budget) {
    client.set_transfer_limit(current.transfer);
    client.set_data_limit(data_limit(base));
}

/// 補助プロセスのメモリー上限（RLIMIT_DATA）。逼迫していないときの予算の2倍を1〜4 GiBに収める
/// （自動の予算ではRAMの1/4。PDFiumの使用量は出力の大きさに比例しないので、展開上限からは導かない）。
fn data_limit(base: &Budget) -> u64 {
    const GIB: u64 = 1024 * crate::memory::MIB;
    base.total.saturating_mul(2).clamp(GIB, 4 * GIB)
}

#[cfg(test)]
mod tests {
    use crate::memory::{Budget, MIB};

    #[test]
    fn data_limit_follows_the_unpressured_budget() {
        let limit = |total| super::data_limit(&Budget::from_total(total));
        assert_eq!(limit(256 * MIB), 1024 * MIB);
        assert_eq!(limit(1024 * MIB), 2048 * MIB);
        assert_eq!(limit(8192 * MIB), 4096 * MIB);
    }
}
