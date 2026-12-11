//! 読み込みの失敗（`nagame_codec::Failure`）の翻訳。画像とPDFで共通の1か所。補助プロセスは言語設定を
//! 持たないので、失敗は種類で受け取り、ここで利用者へ示す文言にする。

use crate::i18n::tr;
use nagame_codec::Failure;

/// 利用者へ示す文言。
pub fn message(failure: Failure) -> String {
    match failure {
        Failure::Io => tr!("file-unreadable"),
        Failure::Corrupt(None) => tr!("file-corrupt"),
        Failure::Corrupt(Some(detail)) => tr!("file-corrupt-detail", error = detail),
        Failure::Limit(limit) => {
            let limit = limit / (1024 * 1024);
            tr!("decoded-size-limit", limit = limit)
        }
        Failure::Oversize => tr!("too-large"),
        Failure::Size => tr!("dimensions-invalid"),
        Failure::Empty => tr!("nothing-to-show"),
        Failure::Encrypted => tr!("pdf-encrypted"),
        Failure::Library => tr!("pdf-library-missing"),
        Failure::Page => tr!("pdf-page-error"),
        Failure::Startup => tr!("helper-start-failed"),
        Failure::Crashed => tr!("decode-crashed"),
        Failure::Timeout => tr!("decode-timeout"),
        Failure::Cancelled => tr!("loading-cancelled"),
    }
}
