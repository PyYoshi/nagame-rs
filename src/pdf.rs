//! PDFの補助プロセスのクライアント（`nagame_codec::pdf`）を使う本体側の層。
//! PDFiumは補助プロセスだけがロードし、本体はページ数・寸法と、検査済みのBGRAの画素だけを
//! 受け取る。失敗の種類の翻訳と、補助プロセスのメモリー上限の決定を受け持つ。

use crate::i18n::tr;
use nagame_codec::{Launch, pdf::Client};
use std::{path::Path, sync::OnceLock};

#[cfg(any(test, feature = "ui-smoke"))]
pub use nagame_codec::pdf::synthetic;
pub use nagame_codec::pdf::{Class, Failure, MAX_SIDE, Mode, Rendered, is_pdf};

/// 利用者へ示す文言。
pub fn message(failure: Failure) -> String {
    match failure {
        Failure::Library => tr!("pdf-library-missing"),
        Failure::Startup => tr!("pdf-helper-start-failed"),
        Failure::Encrypted => tr!("pdf-encrypted"),
        Failure::Corrupt => tr!("pdf-corrupt"),
        Failure::Empty => tr!("pdf-empty"),
        Failure::Page => tr!("pdf-page-error"),
        Failure::Crashed => tr!("pdf-crashed"),
        Failure::Timeout => tr!("pdf-timeout"),
        Failure::Io => tr!("pdf-io"),
        Failure::Cancelled => "cancelled".into(),
    }
}

/// PDFを開き、ページごとの論理寸法を返す。一覧の解決（バックグラウンド）から呼ぶ。
pub fn open(path: &Path) -> Result<Vec<[f32; 2]>, Failure> {
    client().open(path)
}

/// pageを描く。cancelledがtrueになったら待つのをやめる（描画中の処理は最後まで続く）。
pub fn render(
    path: &Path,
    page: u32,
    mode: Mode,
    class: Class,
    cancelled: impl Fn() -> bool,
) -> Result<Rendered, Failure> {
    client().render(path, page, mode, class, cancelled)
}

/// メモリー逼迫への対応。aggressiveでなければ開いている文書を閉じさせ、aggressiveなら
/// 補助プロセスを停止させる（次の要求で起動し直す）。PDFを開く前はクライアントを作らない。
pub fn trim(aggressive: bool) {
    if let Some(client) = CLIENT.get() {
        client.trim(aggressive);
    }
}

/// pathの文書で記録した異常終了・時間切れを消し、もう一度試せるようにする（F5）。
pub fn forget(path: &Path) {
    if let Some(client) = CLIENT.get() {
        client.forget(path);
    }
}

/// 補助プロセスの常駐メモリー（バイト）。動いていなければ0。NAGAME_PROFILEのログ用。
pub fn helper_rss() -> u64 {
    CLIENT.get().map_or(0, Client::helper_rss)
}

/// アプリが使うクライアント。最初のPDFで作る。テストもこの1つを共有する（同じ種類の要求は
/// 最新の1件に置き換わるので、先読み・表示解像度の種類を使うテストを足すときは干渉に注意する）。
static CLIENT: OnceLock<Client> = OnceLock::new();

fn client() -> &'static Client {
    CLIENT.get_or_init(|| Client::new(launch(), helper_limit()))
}

/// 補助プロセスのメモリー上限（RLIMIT_DATA）。RAMの1/4を1〜4 GiBに収める。
fn helper_limit() -> u64 {
    const GIB: u64 = 1024 * 1024 * 1024;
    crate::memory::system().map_or(2 * GIB, |system| (system.total / 4).clamp(GIB, 4 * GIB))
}

#[cfg(not(test))]
fn launch() -> Launch {
    Launch::helper(nagame_codec::pdf::ROLE)
}

/// テストでは、テストバイナリーの `pdf::tests::helper_process` を補助プロセスとして動かす。
#[cfg(test)]
fn launch() -> Launch {
    Launch::new("/proc/self/exe")
        .args([
            "--exact",
            "pdf::tests::helper_process",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(tests::ROLE_ENV, nagame_codec::pdf::ROLE)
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
