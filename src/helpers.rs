//! 補助プロセスのクライアント（役割ごとに1つ）をまとめて持つ型と、その起動のしかた。持ち主は
//! `Viewer` で、読み込みのワーカー・比較の読み込み・情報画面・表示解像度の描き直し・保存・一覧の
//! 解決へ渡す（テストは自分で作って渡す）。予算の反映・逼迫・F5・台帳に数える量・事前起動は、
//! この型のメソッドで全部の役割へ同じに回す（役割を足すときに、呼び忘れる場所を増やさない）。
//! 役割ごとの値の決め方は `still`・`animation`・`pdf` にある。製品とテストで違うのは起動のしかた（[`launch`]）
//! だけ。

use crate::{animation, memory::Budget, pdf, still};
use nagame_codec::Launch;
use std::path::Path;

/// 補助プロセスのクライアント。
pub struct Helpers {
    /// 静止画（画像ファイルの形式の判定・寸法・復号。GIFは先頭フレーム）。
    pub still: still::Client,
    /// アニメーション（GIFのフレーム列。再生と保存の読み直し）。
    pub animation: animation::Client,
    /// PDF（ページ数・寸法・描画）。
    pub pdf: pdf::Client,
}

impl Helpers {
    /// クライアントを作る（補助プロセスはまだ起動しない。[`Helpers::start`] で先に起動できる）。
    /// メモリー上限は逼迫していないときの予算から、転送バッファーの大きさは現在の予算から決める
    /// （アニメーションは転送バッファーも逼迫していないときの予算から。[`Helpers::set_budget`]）。
    pub fn new() -> Self {
        let (current, base) = (crate::memory::current(0), crate::memory::base());
        Self {
            still: still::client(&current, &base),
            animation: animation::client(&current, &base),
            pdf: pdf::client(&current, &base),
        }
    }

    /// 最初の要求を待たずに起動しておく役割を起動する。静止画だけ（libheifの読み込みを最初の
    /// 画像から隠す）。アニメーションは起動が速い（libheifを読み込まない）ので、最初のGIFで起動する。
    /// PDFはPDFiumがない環境もあり、開くことも少ないので、最初のPDFで起動する。
    pub fn start(&self) {
        self.still.start();
    }

    /// 予算を求め直すたびに呼ぶ。補助プロセスのメモリー上限は逼迫していないときの予算から決める。
    /// 転送バッファーの大きさ（保持の上限）は、静止画・PDFは現在の予算から（下がれば手放し、補助
    /// プロセスも止める）、アニメーションは逼迫していないときの予算から（逼迫でも手放さず、補助
    /// プロセスも止めない。[`Helpers::trim`] と同じ理由）。
    pub fn set_budget(&self, current: &Budget, base: &Budget) {
        still::set_budget(&self.still, current, base);
        animation::set_budget(&self.animation, current, base);
        pdf::set_budget(&self.pdf, current, base);
    }

    /// メモリー逼迫への対応。転送バッファーを手放し、補助プロセスを止める（次の要求で起動し直す）。
    /// アニメーションのレーンは、転送バッファーも補助プロセスもそのままにする（止めると再生中のGIFを
    /// 先頭から復号し直すことになる）。アニメーションの補助プロセスは使っているもの（再生の復号
    /// スレッドと保存の読み直し。`animation::Using`）がある間だけ動き、なければ既に手放している。
    pub fn trim(&self) {
        self.still.trim();
        self.pdf.trim();
    }

    /// pathで記録した異常終了・時間切れと、補助プロセスを起動できなかったことを消し、もう一度
    /// 試せるようにする（F5）。どの役割で記録したかは問わない。ファイルを開いて同一性を求めるのは
    /// 1回だけ（役割ごとに開き直さない）。
    pub fn forget(&self, path: &Path) {
        let target = nagame_codec::Target::of(path);
        self.still.forget(&target);
        self.animation.forget(&target);
        self.pdf.forget(&target);
    }

    /// 転送バッファーのうち、実際に確保されているページの量（バイト）。台帳の画像以外の保持量に
    /// 数える。
    pub fn transfer_bytes(&self) -> u64 {
        self.still.transfer_bytes() + self.animation.transfer_bytes() + self.pdf.transfer_bytes()
    }
}

/// roleの補助プロセスの起動のしかた。製品では自分の実行ファイルを `--helper <role>` で起動し直す。
#[cfg(not(test))]
pub fn launch(role: &str) -> Launch {
    Launch::helper(role)
}

/// テストでは、テストバイナリーの `helpers::tests::helper_process` を補助プロセスとして動かす。
#[cfg(test)]
pub fn launch(role: &str) -> Launch {
    Launch::new("/proc/self/exe")
        .args([
            "--exact",
            "helpers::tests::helper_process",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(tests::ROLE_ENV, role)
}

#[cfg(test)]
mod tests {
    /// テスト用の補助プロセスとして起動されたことを示す環境変数（値は役割の名前）。
    pub const ROLE_ENV: &str = "NAGAME_TEST_HELPER";

    /// 補助プロセスとして起動されたときだけ処理を行う。通常のテスト実行では何もしない。
    #[test]
    fn helper_process() {
        if let Some(role) = std::env::var_os(ROLE_ENV) {
            // libtestのメインスレッドが残るので、スレッドが1本であることの確認だけを緩める。
            nagame_helper::sandbox::allow_threads();
            std::process::exit(nagame_codec::run_helper(&role));
        }
    }
}
