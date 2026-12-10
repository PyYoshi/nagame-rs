//! 全形式に共通の失敗の種類。利用者へ示す文言は本体が翻訳する（補助プロセスは言語設定を持たない）。

use nagame_helper::Error;

/// 開けない・読めない・描けない理由。補助プロセスが名乗れるのは入力に関する種類（読めない・
/// 壊れている・上限・寸法が不正・中身がない・PDFに固有のもの）だけで、起動できない・異常終了・
/// 時間切れ・中止は本体（レーン）だけが決める。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Failure {
    /// ファイルを開けない・読めない。本体が転送バッファーを用意できない・読めない場合も含める。
    Io,
    /// デコーダーがエラーを返した。画像では、デコーダーの詳細の文（長さを切り詰め、表示できない
    /// 文字を除いたもの）を添える。PDFには詳細がない。
    Corrupt(Option<String>),
    /// 展開後の大きさが展開上限を超える。値は本体が決めた上限（バイト）で、補助プロセスが返した
    /// 数値は使わない。
    Limit(u64),
    /// 幅か高さが16,384を超える（画像とPDFのページ）。
    Oversize,
    /// 幅か高さが0。
    Size,
    /// 表示できる中身がない（フレームがない、表示できるアイコンがない、PDFにページがない）。
    Empty,
    /// PDFが利用者パスワードで暗号化されている、または未対応の暗号化。
    Encrypted,
    /// PDFiumが見つからない、または読み込めない。
    Library,
    /// PDFのページを読めない、または描けない。
    Page,
    /// 補助プロセスを起動できない（実行できない、握手の前に終わった、権限の制限を掛けられなかった）。
    Startup,
    /// 補助プロセスが異常終了した（パニック、メモリーの上限、デコーダーの不具合）。
    Crashed,
    /// 制限時間内に終わらなかった。
    Timeout,
    /// 呼び出し側が待つのをやめた、または新しい要求に置き換えられた。
    Cancelled,
}

impl From<Error> for Failure {
    fn from(error: Error) -> Self {
        match error {
            Error::Io | Error::Buffer => Self::Io,
            // 呼び出し側の誤り（送れない数の記述子、空の出力）は、どの仕事も検査で防いでいる。
            // 起きたら本体の不具合なので、開発中は止め、製品では原因を追えるよう標準エラーへ
            // 1行残して「読めない」にする（入力に由来する文字列は含めない）。
            Error::Invalid => {
                if cfg!(debug_assertions) {
                    panic!("a helper request was invalid");
                }
                eprintln!("nagame: a helper request was invalid (a bug in the viewer)");
                Self::Io
            }
            Error::Unavailable => Self::Library,
            Error::Startup => Self::Startup,
            Error::Crashed => Self::Crashed,
            Error::Timeout => Self::Timeout,
            Error::Cancelled => Self::Cancelled,
        }
    }
}
