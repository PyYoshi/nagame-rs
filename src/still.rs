//! 静止画の補助プロセスのクライアント（`nagame_codec::still`）を使う本体側の層。
//! 画像ファイルの形式の判定・寸法・復号（GIFは先頭フレーム）は補助プロセスだけが行い、本体は
//! 検査した形式名・寸法と、BGRAの画素だけを受け取る。クライアントの持ち主は `Viewer`
//! （`helpers::Helpers`）。並列度・メモリー上限・転送バッファーを保持する上限の決定を受け持つ
//! （PDFの同じ層は `pdf`、失敗の翻訳は `failure`）。

use crate::memory::Budget;

pub use nagame_codec::Class;
pub use nagame_codec::still::{Client, Content, Decoded, Probed};

/// 補助プロセスの並列度の上限。JPEG XLの並列実行は1本あたりVmDataを約3.3 MiB、AV1のデコーダーは
/// 約1.2 MiB使い（RLIMIT_DATAに数えられる）、「展開上限×4＋256 MiB」の余裕に収める。1枚の復号で
/// これを超える効果は小さい。
const MAX_PARALLELISM: usize = 32;

/// クライアントを作る（補助プロセスはまだ起動しない。[`Client::start`] で先に起動できる）。
/// メモリー上限は逼迫していないときの予算（base）から、転送バッファーの大きさは現在の予算
/// （current）から決める。
pub fn client(current: &Budget, base: &Budget) -> Client {
    Client::new(
        crate::helpers::launch(nagame_codec::still::ROLE),
        base.still,
        current.transfer,
        parallelism(),
    )
}

/// 予算を求め直すたびに呼ぶ。転送バッファーの大きさ（保持の上限）を現在の予算から、補助プロセスの
/// メモリー上限を逼迫していないときの展開上限から決める（「展開上限×4＋256 MiB」。要求ごとの
/// ソフトリミットは、その要求の展開上限から同じ式で決まる）。保持しているバッファーより小さく
/// なれば手放して、上限が変われば（設定で予算を変えた）、補助プロセスを止める（次の要求で起動し
/// 直す）。
pub fn set_budget(client: &Client, current: &Budget, base: &Budget) {
    client.set_transfer_limit(current.transfer);
    client.set_limit(base.still);
}

/// 補助プロセスの並列度P（JPEG XLの並列実行、AV1のデコーダーのスレッド、libheifのタイルは
/// min(P, 4)）。本体のCPUのアフィニティの数を [`MAX_PARALLELISM`] までに収める。
fn parallelism() -> usize {
    nagame_helper::affinity_count().clamp(1, MAX_PARALLELISM)
}

#[cfg(test)]
mod tests {
    use crate::memory::{Budget, MIB};

    #[test]
    fn budgets_set_the_transfer_buffer_and_restart_on_a_new_limit() {
        let path =
            std::env::temp_dir().join(format!("nagame-still-budget-{}.png", std::process::id()));
        image::RgbaImage::new(64, 64).save(&path).unwrap();
        let base = Budget::from_total(1024 * MIB);
        let current = Budget {
            transfer: 8 * MIB,
            ..base
        };
        let client = super::client(&current, &base);
        let decode = || {
            client
                .decode(&path, base.still, super::Class::Open, || false)
                .unwrap()
        };
        // 仲介スレッドは、仕事を終えてから補助プロセスの状態を書く。
        let wait = |done: &dyn Fn() -> bool| {
            let start = std::time::Instant::now();
            while !done() && start.elapsed() < std::time::Duration::from_secs(10) {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!(done());
        };
        decode();
        wait(&|| client.helper_rss() > 0 && client.transfer_bytes() > 0);
        // 転送バッファーの大きさは現在の予算から。保持しているものより小さくなれば手放し、補助
        // プロセスも止める。
        let tight = Budget {
            transfer: 4 * MIB,
            ..current
        };
        super::set_budget(&client, &tight, &base);
        wait(&|| client.transfer_bytes() == 0 && client.helper_rss() == 0);
        decode();
        wait(&|| client.helper_rss() > 0);
        // メモリー上限は逼迫していないときの展開上限から。変われば（設定で予算を変えた）補助
        // プロセスを止め、次の仕事で新しい上限で起動し直す。
        let smaller = Budget::from_total(512 * MIB);
        assert_ne!(smaller.still, base.still);
        super::set_budget(&client, &tight, &smaller);
        wait(&|| client.helper_rss() == 0);
        decode();
        wait(&|| client.helper_rss() > 0);
        std::fs::remove_file(path).unwrap();
    }
}
