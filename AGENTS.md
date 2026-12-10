# Nagame 開発ガイド

## セッション開始時

1. 操作・機能・制限は [README.md](README.md)、設計は [docs/architecture.md](docs/architecture.md)、開発・検証は [docs/development.md](docs/development.md) を参照する。
2. 作業ディレクトリは、この `AGENTS.md` と `Cargo.toml` があるプロジェクトルート。表示名は **Nagame（ながめ）**、Cargoパッケージ・通常バイナリ・app_idは `nagame`。
3. 現在の実装と利用者の新しい依頼を起点に作業する。未依頼の機能を必須要件として増やさない。

## コードの発見

- 場所が分からない挙動を調べるときは、最初にjbcontextの `code_search` を使う。自然言語で、一度に一つの目的を検索する。
- 関連ファイルを見つけたら、まずそのファイルを読む。以後はその範囲を直接読むか `rg` で正確に検索する。
- ファイル・関数・シンボルが既知の場合、ビルド・設定変更・既知の差分レビューでは、意味検索を挟まず直接操作する。
- 同じ領域を再び意味検索する場合は `pathFilter` で絞る。

## 実装上の注意

- 利用者向け文言は `locales/{ja,en}/nagame.ftl` に置き、`src/i18n.rs` の `tr!` で参照する。初回はOSの主言語が日本語なら日本語、それ以外は英語。保存した手動指定を優先する。選定理由と検証上の注意は [多言語対応](docs/localization.md) を参照する。

- GPUIへ渡す画像は **BGRA**。保存・外部コピーのRGBA変換と混同しない。
- `Rgba32FImage` の補間入力は **0〜1**。アルファも正規化し、補間後に色・アルファとも8bitへ戻す。
- 表示用リサイズは非同期。元画像を維持し、保存・コピーに表示解像度の画像を使わない。
- 古いデコード・補間結果を現在の画像へ反映させない。世代管理を維持する。
- テクスチャを `render` 中に即時解放しない。現在の2フレームの遅延解放と、再利用中画像の除外を維持する。
- 画素データの上限は固定値を増やさず `memory::Budget` から取る。保持する画像が変わったら台帳（`memory::Ledger`）を更新する。理由と導出は [メモリー予算](docs/architecture.md#メモリー予算) を参照する。
- GIFはチャンク（数フレームの `RenderImage`）単位で保持・退役し、`Player` が選んだフレームを `canvas` で描く。複数フレームの画像をGPUIの `img` に渡さない（自前でコマ送りし続けるため）。
- JPEG XLの復号は `decoder::with_jxl`（`heap::Meter`）の中で行い、並列実行のスレッドも同じ `Meter` に入れる。`heap::Capped` が失敗させる確保の条件は、jxlクレートの確保のしかたに合わせてある。理由と、jxlクレートを更新するときの確認は [復号1回の確保量の上限](docs/architecture.md#復号1回の確保量の上限) を参照する。
- 静止画の補助プロセス（`nagame_codec::still`。デコーダーは `crates/codec/src/decode/` で、crateの外へ公開しない）は入ったが、本体の表示・比較・情報画面はまだ `decoder` で本体の中で復号する（移すのは段階3c。[復号の分離](docs/decode-isolation.md)）。それまでデコーダーを変えるときは、`crates/codec/src/decode/` と `src/decoder.rs`・`src/icon.rs` の両方を変え、同等性のテスト（`helper_equivalence`）を通す。静止画の補助プロセスへ渡すファイルも `nagame_helper::open_input` で開く（PDFの項と同じ規則）。役割によらないクライアントの部分（レーンの保持・転送バッファーの大きさ・trim・forget・起動できなかった記録・仕事を頼む手順）は `crates/codec/src/client.rs` の `RoleClient` にあり、役割ごとに複製しない。静止画の補助プロセスは入力のファイルを要求をまたいで持たず、権限を絞った後はファイルを開けない（seccompで `open`・`openat` を拒否）。権限を絞った後に開こうとするものは準備（`still::helper::prepare`）で済ませる。
- PDFiumは補助プロセス（`crates/codec/src/pdf/helper.rs`）だけが呼ぶ。本体へPDFiumのハンドルや `pdfium-render` の型を持ち込まず、補助プロセスへ渡すファイルは `nagame_helper::open_input` で開き（magic linkを経由するもの（`openat2` を使えないとき＝ENOSYS・EPERMだけは通常の開き方に戻り、ほかの検査は掛ける）、通常のファイルでないもの、リンクの数が0のもの、カーネルが作る擬似的なファイルシステムの上のものは渡さない。仕事の対象は `open_input` だけが作れる `nagame_helper::Input` 型で、`Lane::call` はこの型しか受け取らない。検査を迂回する作り方を、テスト用にも足さない。補助プロセスへ渡る記述子は、この入力と基盤が付ける転送バッファーだけで、`Exchange::call` は任意の記述子を付けられない（追加の記述子を付けるのは試験用の `call_with_descriptors_for_tests` だけ）。この形を崩さない）、補助プロセスの応答は仲介スレッドで長さ・失敗の種類・寸法・記述子・大きさを検査してから使う。画素は本体が作る転送バッファー（レーンごとに1つ、`Budget::transfer` の大きさで固定）で受け取り、描く寸法を検査してから `Exchange::receive` で帯ごとに書かせ、本体が決めた帯の長さだけを仲介スレッドの中で読む（補助プロセス側は `Outgoing`）。バッファーを手放す・作り直すときは補助プロセスも止め、止めた補助プロセスは回収（`waitpid`）を確かめて、頼んだ帯の範囲を0で埋め後ろに穴を開けてから同じバッファーを渡す（確かめられなければ作り直す）。帯を残して受け取りを終えるときは補助プロセスを止める。待機に入った補助プロセスは `SIGSTOP` で止め、止めている間は `Settings::watch` ごとに止まったまま（状態T）であることを確かめ、次の仕事の最初の要求の前に `SIGCONT` で動かす（自分で動き出す経路は、SIGCONTを送るPOSIXタイマー（`timer_create`）と、自分宛てのSIGCONTの送信（止めるシグナルと競合させる。`kill`・`tgkill`・`rt_tgsigqueueinfo`）で、どちらもseccompで拒否する。SIGCONTの処理関数の登録の拒否は念のための備え）。使い捨てのmemfdを足さない。補助プロセスにmemfdを作らせない（seccompで `memfd_create`・`ftruncate`・`fallocate` を拒否）。`RLIMIT_DATA` のソフトリミットは本体が外から仕事の最初の要求の前に設定し（`Exchange::set_data_limit`。指定がなければハードリミットの値に戻す）、補助プロセス自身の変更はseccompで拒否する。転送バッファーで確保されたページは台帳の画像以外の保持量に数える。補助プロセスの準備の順序と権限の制限（`nagame_helper::Connection`・`sandbox`）を崩さない。seccompを掛けられない補助プロセスは使わず（起動の失敗。PDFium不在とは分ける）、応答は封筒の番号を照合する。PDFの役割はスレッドを作れず、フォントのディレクトリーから `/`・ホームディレクトリー・その祖先を `(st_dev, st_ino)` で比べて除く（ホームディレクトリーの候補は本体が求めて渡し、補助プロセスの中でNSSを呼ばない）。seccompの項目を足したら `sandbox::verify_rules` の検査に乗せ、拒否を監査ログへ記録させて（`SECCOMP_FILTER_FLAG_LOG`）実経路で0件であることを確かめる。PDFのページは基準解像度で描いた画像を通常の画像として扱い、表示解像度の描き直しを保存・コピーに使わない。理由と未決事項は [PDF対応](docs/pdf-support.md) を参照する。
- 比較モードのセッション（`compare::Session`）は `Session::retire` でだけ手放し、全画像（メンバー・補間結果・差分マップとその拡大）を `Viewer::live_images` に含める。組は読み終えてから切り替え、比較中は `load()` で通常側を読まない。読み込み結果は `compare_generation`、差分マップは `Field` の同一性とキーで照合する（世代は中止に使う）。理由と未決事項は [画像比較モード](docs/compare.md) を参照する。
- `vendor/xattr` はGPUIの間接依存に対する互換性パッチ。現在の依存構成ではパッチと同梱ライセンスを保持する。理由・他プロジェクトの実例・削除条件は [開発・検証](docs/development.md#xattrの互換性パッチ) を参照する。
- システム依存ライブラリが必要になったら、理由と導入コマンドを利用者へ提案する。利用者がインストールする方針。

## 検証

変更に合ったチェックを行う。文書のみの変更でGUIテストを再実行する必要はない。

非公開の検証資料は原本を読み取り、リポジトリー・`target`・配布物へコピーしない。ファイル名、著者・タイトル等のメタデータ、本文、ページ画像を文書・ログ・スクリーンショット・コミットへ残さない。回帰テストには生成した合成データを使う。

開発コマンドは `just` で一覧を表示できる。PDFのテストと表示には `just pdfium` で取得する固定版のPDFiumが必要（`cargo test` の前に実行する）。`aqua install` の後、`just release` でリリースビルド、`just secrets` で秘密情報の混入確認、`just check` で以下の基本チェックと秘密情報検査をまとめて実行できる。固定版CLIと除外範囲は [開発・検証](docs/development.md#開発ツールと秘密情報の検査) を参照する。

```sh
cargo fmt --all --check
cargo check --locked -p nagame-helper -p nagame-codec --all-targets
cargo test --locked --workspace
cargo clippy --locked --workspace --all-targets --all-features -- -D warnings
cargo build --locked
```

描画・入力・設定の回帰確認には、`cargo build --locked --features ui-smoke` と `python3 tools/check_ui.py` を使う（既定は画面に出さない実行）。最後に `cargo build --locked` で通常バイナリへ戻す。実画面にウィンドウを開く実行（`--visible`、`target/debug/nagame` の直接の起動、実ウィンドウでの計測、`tools/stress_navigation.py`、配布物のホストでの検査など）をエージェントは行わない。必要なら `python3 tools/headless.py コマンド...` で包む。テストの範囲と手動確認項目は [開発・検証](docs/development.md) を参照する。

設計・コマンド・重要な制限を変更したら、`README.md`・該当する開発文書を現在の状態に更新する。
