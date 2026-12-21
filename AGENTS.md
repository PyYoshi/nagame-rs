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
- GPUIへ渡す画像の1辺は、GPUのテクスチャの上限（GPUの申告値。`gpu_limit` で読んだ `Viewer.texture_side`）までにする。元の画像が超えるときは `resample::State::prepare` が上限に収めて縮める（`Limits` に上限を渡し、逼迫の段階2でも `resample::exceeds` なら呼ぶ）。縮めた画像より大きく表示するときは、元の画像を `tiles::Tiles` の小片に分けて `gpu_limit::tiled` で描く（静止画・見開き・PDFのページと比較モードのメンバー。GIFは縮めた画像だけ）。見える小片は描画の中で切り抜き（content mask）から選ぶ。`paint_image` は見えない画像もアトラスへ載せるので、見えない小片を描かない。小片には周りに1画素の縁を付けたまま描く（GPUIの共有のアトラスは画像の間に余白が無く、縁が無いと端の補間が隣の画像を拾う）。小片も台帳・`live_images`・退役の遅延に乗せる。画像は `img` ではなく `gpu_limit::picture` で描く（GPUIが描けなかったら記録し、ステータスバーに出す。`img` はログへ出すだけ）。位置・大きさ・不透明度は `picture` が返すDivに付ける（GPUI 0.3.0では `canvas` に直接 `opacity` を付けても効かない）。GPUIが描画している間に、wgpuのインスタンスを作らない（Vulkanのローダーが競合して異常終了する）。アダプターの列挙は `gpu_limit::adapters` で、最初の窓を開く前の1回だけにする。理由は [GPUのテクスチャの上限](docs/architecture.md#gpuのテクスチャの上限) を参照する。
- `Rgba32FImage` の補間入力は **0〜1**。アルファも正規化し、補間後に色・アルファとも8bitへ戻す。
- 表示用リサイズは非同期。元画像を維持し、保存・コピーに表示解像度の画像を使わない。
- 古いデコード・補間結果を現在の画像へ反映させない。世代管理を維持する。
- テクスチャを `render` 中に即時解放しない。現在の2フレームの遅延解放と、再利用中画像の除外を維持する。遅延はGPUI 0.2.2（Blade）のパニックを避けるために入れた。0.3.0ではGPUIが `drop_image` を自分で遅らせるので要らなくなった可能性があるが、見直すまで残す（[テクスチャの退役](docs/architecture.md#テクスチャの退役)）。
- 画素データの上限は固定値を増やさず `memory::Budget` から取る。保持する画像が変わったら台帳（`memory::Ledger`）を更新する。理由と導出は [メモリー予算](docs/architecture.md#メモリー予算) を参照する。
- GIFはチャンク（数フレームの `RenderImage`）単位で保持・退役し、`Player` が選んだフレームを `canvas` で描く。複数フレームの画像をGPUIの `img` に渡さない（自前でコマ送りし続けるため）。
- 画像ファイルの形式の判定・寸法・復号は、静止画の補助プロセス（`nagame_codec::still`。本体側は `src/still.rs`）だけが行う。デコーダーは `crates/codec/src/decode/` で、crateの外へ公開しない。imageクレートへ通す形式は `decode::IMAGE_FORMATS` の表で決め、featureの宣言に頼らない（gpuiが有効にする形式のfeatureと統合される）。本体にデコーダーや画像の形式の依存（libheif・jxl・hayro-jpeg2000・gif）を戻さない（imageクレートは画素の操作と保存の符号化にだけ使う）。GIFのフレーム列（再生と保存の読み直し）は、アニメーションの補助プロセス（`nagame_codec::animation`。本体側は `src/animation.rs` の `client`・`set_budget`）が「セッションの番号・ループ内の位置・最大の枚数」で引いたものを使う。流れ制御（チャンク化・先読み・ループ・全フレーム保持と逐次デコードの切り替え）と利用者の回転は本体の復号スレッドに残す。補助プロセスはデコーダーを2つまで持つが、入力の記述子は要求の間だけ借りて持ち続けない（`decode::gif::Source`）。再生の引きは「現在」、保存の読み直しは「開く」。本体は頼んだ枚数分だけを確保し、書いたと答えた枚数だけを読む（`Exchange::receive_parts`）。GIFの先頭フレームだけを使う所（見開き・比較・先読みの判定）は静止画の補助プロセスを通す。GIFの解釈は `decode::gif` の1系統（静止画の「調べる」と先頭フレームも同じ。imageクレートのGIFのデコーダーは製品のコードで使わない）。拡張子のないファイルを一覧に載せるか・PDFとして開くかも、静止画の補助プロセスの「見分ける」（`still::Client::identify`。調べる・復号と同じ中身の判定 `decode::detect`）で決め、本体で先頭のバイト列を見ない。静止画の補助プロセスへ渡すファイルも `nagame_helper::open_input` で開く（PDFの項と同じ規則）。役割によらないクライアントの部分（レーンの保持・転送バッファーの大きさ・メモリー上限・事前起動・trim・forget・起動できなかった記録・仕事を頼む手順）は `crates/codec/src/client.rs` の `RoleClient` にあり、役割ごとに複製しない。本体側の層（`src/still.rs`・`src/pdf.rs`）も同じ形にする。クライアントは `helpers::Helpers`（役割ごとに1つ）にまとめて `Viewer` が持ち、ワーカー・比較・情報画面・描き直し・保存・一覧の解決へ渡す（大域の `static` に置かない。テストは `Helpers::new()` で自分のクライアントを作る。製品とテストで違うのは起動のしかた `helpers::launch` だけ）。予算の反映・逼迫・F5・台帳に数える転送バッファー・事前起動は `Helpers` のメソッド（`set_budget`・`trim`・`forget`・`transfer_bytes`・`start`）で全役割へ回し、役割を足したらそこへ加える（アニメーションは逼迫で止めず、事前起動もしない。代わりに使っているもの（再生の復号スレッドと保存の読み直しが持つ番人 `animation::Using`）がなくなったら手放す）。静止画の補助プロセスの並列度Pは本体が `min(本体のCPUのアフィニティの数, 32)`（`still::MAX_PARALLELISM`。`RLIMIT_DATA` の余裕から）で決めて渡し、補助プロセスは基盤の初期化で自分のアフィニティをP個に絞る（JPEG XLの並列実行とAV1のデコーダーはP、libheifのタイルはmin(P, 4)）。静止画とアニメーションの補助プロセスは入力のファイルを要求をまたいで持たず、権限を絞った後はファイルを開けない（seccompで `open`・`openat` を拒否）。権限を絞った後に開こうとするものは準備で済ませる（libheifのプラグインは役割の準備 `still::helper::prepare`、glibcのアリーナの数は基盤の準備 `tune_helper_allocator`）。役割の受信ループは `Connection::serve` を使い、役割ごとに書かない。補助プロセスは本体の環境変数を受け継がない。写すのは基盤の表（`nagame_helper::COMMON`）と役割が `Launch::inherit` で足す表だけで、役割ごとに `env_clear` や写す処理を書かない。表に名前を足すときは理由を [コード構成と設計](docs/architecture.md#環境変数と標準エラー) の表に書き、`*_gets_only_*` のテストを一緒に直す。補助プロセスの標準エラーは `NAGAME_PROFILE` のときだけ本体が受け、`printable` を通して出す（補助プロセス由来の文字列をそのまま端末へ出す経路を作らない）。試験用の異常終了（featureの `fault-injection`）は `ui-smoke` だけが有効にし、製品のビルドに入れない。
- PDFiumは補助プロセス（`crates/codec/src/pdf/helper.rs`）だけが呼ぶ。本体へPDFiumのハンドルや `pdfium-render` の型を持ち込まず、補助プロセスへ渡すファイルは `nagame_helper::open_input` で開き（magic linkを経由するもの（`openat2` を使えないとき＝ENOSYS・EPERMだけは通常の開き方に戻り、ほかの検査は掛ける）、通常のファイルでないもの、リンクの数が0のもの、カーネルが作る擬似的なファイルシステムの上のものは渡さない。仕事の対象は `open_input` だけが作れる `nagame_helper::Input` 型で、`Lane::call` はこの型しか受け取らない。検査を迂回する作り方を、テスト用にも足さない。補助プロセスへ渡る記述子は、この入力と基盤が付ける転送バッファーだけで、`Exchange::call` は任意の記述子を付けられない（追加の記述子を付けるのは試験用の `call_with_descriptors_for_tests` だけ）。この形を崩さない）、補助プロセスの応答は仲介スレッドで長さ・失敗の種類・寸法・記述子・大きさを検査してから使う。画素は本体が作る転送バッファー（レーンごとに1つ、`Budget::transfer` の大きさで固定）で受け取り、描く寸法を検査してから `Exchange::receive` で帯ごとに書かせ、本体が決めた帯の長さだけを仲介スレッドの中で読む（補助プロセス側は `Outgoing`）。バッファーを手放す・作り直すときは補助プロセスも止め、止めた補助プロセスは回収（`waitpid`）を確かめて、頼んだ帯の範囲を0で埋め後ろに穴を開けてから同じバッファーを渡す（確かめられなければ作り直す）。帯を残して受け取りを終えるときは補助プロセスを止める（例外は `Exchange::receive_parts` で補助プロセスが「書いていない」と申告した部分で、本体はその帯を頼まず読まず、補助プロセスも止めない。補助プロセスは書いた範囲の終わりを含む帯を書いたら、残りの出力を捨てる）。待機に入った補助プロセスは `SIGSTOP` で止め、止めている間は `Settings::watch` ごとに止まったまま（状態T）であることを確かめ、次の仕事の最初の要求の前に `SIGCONT` で動かす（自分で動き出す経路は、SIGCONTを送るPOSIXタイマー（`timer_create`）と、自分宛てのSIGCONTの送信（止めるシグナルと競合させる。`kill`・`tgkill`・`rt_tgsigqueueinfo`）で、どちらもseccompで拒否する。SIGCONTの処理関数の登録の拒否は念のための備え）。使い捨てのmemfdを足さない。補助プロセスにmemfdを作らせない（seccompで `memfd_create`・`ftruncate`・`fallocate` を拒否）。`RLIMIT_DATA` のソフトリミットは本体が外から仕事の最初の要求の前に設定し（`Exchange::set_data_limit`。指定がなければハードリミットの値に戻す）、補助プロセス自身の変更はseccompで拒否する。転送バッファーで確保されたページは台帳の画像以外の保持量に数える。補助プロセスの準備の順序と権限の制限（`nagame_helper::Connection`・`sandbox`）を崩さない。seccompを掛けられない補助プロセスは使わず（起動の失敗。PDFium不在とは分ける）、応答は封筒の番号を照合する。PDFの役割は（アニメーションの役割も）スレッドを作れず（seccompで `clone` を拒否）、PDFの役割はフォントのディレクトリーから `/`・ホームディレクトリー・その祖先を `(st_dev, st_ino)` で比べて除き、擬似的なファイルシステムの上のもの（`nagame_helper::on_pseudo_file_system`）も除く（ホームディレクトリーの候補は本体が求めて渡し、補助プロセスの中でNSSを呼ばない）。seccompの項目を足したら `sandbox::verify_rules` の検査に乗せ、拒否を監査ログへ記録させて（`SECCOMP_FILTER_FLAG_LOG`）、実経路で、設計どおり残るもの（補助プロセスごとの `clone3` と、glibcの `/proc/sys/vm/overcommit_memory` の `openat`）のほかに拒否が0件であることを確かめる。PDFのページは基準解像度で描いた画像を通常の画像として扱い、表示解像度の描き直しを保存・コピーに使わない。理由と未決事項は [PDF対応](docs/pdf-support.md) を参照する。
- 比較モードのセッション（`compare::Session`）は `Session::retire` でだけ手放し、全画像（メンバー・補間結果・差分マップとその拡大）を `Viewer::live_images` に含める。組は読み終えてから切り替え、比較中は `load()` で通常側を読まない。読み込み結果は `compare_generation`、差分マップは `Field` の同一性とキーで照合する（世代は中止に使う）。理由と未決事項は [画像比較モード](docs/compare.md) を参照する。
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
