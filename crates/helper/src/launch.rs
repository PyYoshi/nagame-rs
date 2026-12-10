//! 補助プロセスの起動のしかた。
//!
//! 補助プロセスは本体の環境変数を受け継がない。本体の環境から写すのは、基盤の共通の表（[`COMMON`]）と
//! 役割が足す表（[`Launch::inherit`]）にある名前だけで、そのうえで基盤と役割が明示的に付けるもの
//! （[`Launch::env`]。並列度・メモリー上限・PDFiumの場所など）を付ける。利用者の環境の値で、補助
//! プロセスの中のライブラリーの挙動（libheifの上限を外す `LIBHEIF_SECURITY_LIMITS`、スレッドを増やす
//! `OPJ_NUM_THREADS`、`LD_PRELOAD`・`GLIBC_TUNABLES` など）が変わらないようにし、乗っ取られた補助
//! プロセスが本体の環境の値（秘密の値を含みうる）を読めないようにする。

use std::{
    ffi::{OsStr, OsString},
    path::PathBuf,
    process::Command,
};

/// 補助プロセスの起動を示す引数。続く引数が役割の名前。
const HELPER_ARG: &str = "--helper";

/// 診断の出力を求める環境変数。本体にあるときだけ補助プロセスへ写し、補助プロセスの標準エラーを
/// 本体が受けて出す（`lane::helper`）。
pub(crate) const PROFILE_ENV: &str = "NAGAME_PROFILE";

/// 本体の環境から補助プロセスへ写す変数の名前の表。本体にない名前は付けない（空の値を作らない）。
/// 値はUTF-8でなくてもそのまま写す。
#[derive(Clone, Copy, Debug)]
pub struct Inherit {
    /// いつも写すもの。
    pub always: &'static [&'static str],
    /// 本体に `NAGAME_PROFILE` があるときだけ写すもの（診断の出力の設定）。
    pub profiling: &'static [&'static str],
}

/// 全部の役割に写すもの。`LD_LIBRARY_PATH` は、実行ファイルにライブラリーの探索先（RUNPATH）がなく、
/// 配布物（AppImage）の `AppRun` が同梱のライブラリーを指すために設定するので、補助プロセスの起動
/// （動的リンク）そのものに要る。`NAGAME_PROFILE` は補助プロセスの診断の出力、`RUST_BACKTRACE` は
/// そのときのパニックの表示。
pub const COMMON: Inherit = Inherit {
    always: &["LD_LIBRARY_PATH"],
    profiling: &[PROFILE_ENV, "RUST_BACKTRACE"],
};

/// 補助プロセスとして起動する実行ファイルと引数・環境変数。起動し直すたびに同じ値から作る。
#[derive(Clone, Debug)]
pub struct Launch {
    program: PathBuf,
    args: Vec<OsString>,
    /// 明示的に付ける環境変数（本体の環境の値によらない）。
    env: Vec<(OsString, OsString)>,
    /// 本体の環境から写す変数の表（基盤の共通の表と、役割が足したもの）。
    inherit: Vec<Inherit>,
    /// 写し元の環境。Noneは本体の環境（テストだけが差し替える）。
    source: Option<Vec<(OsString, OsString)>>,
    /// 補助プロセスの標準エラーを出す先。Noneは本体の標準エラー（テストだけが差し替える）。
    stderr: Option<Sink>,
    /// 試験用: 補助プロセスごとに本体が作るスレッド（標準エラーの転送・回収）を作れないようにする。
    #[cfg(any(test, feature = "probe"))]
    threads_fail: bool,
}

/// 補助プロセスの標準エラーの出し先（試験用。[`Launch::stderr_for_tests`]）。
#[derive(Clone)]
pub(crate) struct Sink(pub(crate) std::sync::Arc<std::sync::Mutex<dyn std::io::Write + Send>>);
impl std::fmt::Debug for Sink {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Sink")
    }
}
impl Launch {
    /// programを起動する。本体の環境から写すのは [`COMMON`] の名前だけ（役割は [`Launch::inherit`] で
    /// 足す）。
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            env: Vec::new(),
            inherit: vec![COMMON],
            source: None,
            stderr: None,
            #[cfg(any(test, feature = "probe"))]
            threads_fail: false,
        }
    }

    /// 同じ実行ファイルを `--helper <role>` で起動し直す（本番の起動のしかた）。
    pub fn helper(role: &str) -> Self {
        Self::new("/proc/self/exe").args([HELPER_ARG, role])
    }

    pub fn args(mut self, args: impl IntoIterator<Item = impl AsRef<OsStr>>) -> Self {
        self.args
            .extend(args.into_iter().map(|arg| arg.as_ref().to_owned()));
        self
    }

    /// 補助プロセスに環境変数を明示的に付ける（本体の環境の値によらない）。
    pub fn env(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.env
            .push((key.as_ref().to_owned(), value.as_ref().to_owned()));
        self
    }

    /// 本体の環境から写す変数の表を足す（役割に要るもの。libheifのプラグインの場所、fontconfigの
    /// 設定など）。
    pub fn inherit(mut self, names: Inherit) -> Self {
        self.inherit.push(names);
        self
    }

    /// 補助プロセスの並列度P（1以上）。補助プロセスは準備の初めに、自分のCPUのアフィニティを本体から
    /// 受け継いだものの先頭からP個に絞る（[`crate::Connection::parallelism`]）。指定しなければ絞らない
    /// （本体の環境に同じ変数があっても渡さない）。
    pub fn parallelism(self, threads: usize) -> Self {
        self.env(crate::PARALLELISM_ENV, threads.max(1).to_string())
    }

    /// 試験用: 写し元の環境を、本体の環境の代わりにvarsにする（テストが本体の環境を書き換えずに、
    /// 補助プロセスへ届く変数を確かめる）。製品のビルドからは呼べない。
    #[cfg(any(test, feature = "probe"))]
    pub fn environment_for_tests(
        mut self,
        vars: impl IntoIterator<Item = (impl Into<OsString>, impl Into<OsString>)>,
    ) -> Self {
        self.source = Some(
            vars.into_iter()
                .map(|(key, value)| (key.into(), value.into()))
                .collect(),
        );
        self
    }

    /// 試験用: 補助プロセスの標準エラー（`NAGAME_PROFILE` のとき）を、本体の標準エラーの代わりに
    /// sinkへ書く。製品のビルドからは呼べない。
    #[cfg(any(test, feature = "probe"))]
    pub fn stderr_for_tests(
        mut self,
        sink: std::sync::Arc<std::sync::Mutex<dyn std::io::Write + Send>>,
    ) -> Self {
        self.stderr = Some(Sink(sink));
        self
    }

    /// 試験用: 補助プロセスごとに本体が作るスレッド（`NAGAME_PROFILE` のときの標準エラーの転送と、
    /// 止めた補助プロセスの回収）の作成を、実際に失敗させる（作れないほど大きなスタックを求める）。
    /// 製品のビルドからは呼べない。
    #[cfg(any(test, feature = "probe"))]
    pub fn threads_fail_for_tests(mut self) -> Self {
        self.threads_fail = true;
        self
    }

    /// 試験用: 補助プロセスが受け取る環境変数（[`Launch::command`] が設定するもの。基盤が起動のたびに
    /// 付ける親のプロセスIDとメモリー上限を除く）。製品のビルドからは呼べない。
    #[cfg(any(test, feature = "probe"))]
    pub fn environment_of_helper_for_tests(&self) -> Vec<(OsString, OsString)> {
        self.environment()
    }

    /// 写し元の環境のnameの値。
    fn lookup(&self, name: &str) -> Option<OsString> {
        match &self.source {
            Some(source) => source
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone()),
            None => std::env::var_os(name),
        }
    }

    /// 本体（写し元の環境）に `NAGAME_PROFILE` があるか。補助プロセスの標準エラーを受けて出すかも
    /// これで決める。
    pub(crate) fn profiling(&self) -> bool {
        self.lookup(PROFILE_ENV).is_some()
    }

    /// 補助プロセスの標準エラーを出す先（Noneは本体の標準エラー）。
    pub(crate) fn stderr_sink(&self) -> Option<Sink> {
        self.stderr.clone()
    }

    /// 試験用: 補助プロセスごとのスレッドの作成を失敗させるか（[`Launch::threads_fail_for_tests`]）。
    #[cfg(any(test, feature = "probe"))]
    pub(crate) fn threads_fail(&self) -> bool {
        self.threads_fail
    }

    /// 補助プロセスが受け取る環境変数: 表にあって写し元の環境にあるものと、明示的に付けるもの
    /// （同じ名前なら明示的なほう）。
    fn environment(&self) -> Vec<(OsString, OsString)> {
        let profiling = self.profiling();
        let mut environment: Vec<(OsString, OsString)> = Vec::new();
        let names = self.inherit.iter().flat_map(|table| {
            let profiling: &[&str] = if profiling { table.profiling } else { &[] };
            table.always.iter().chain(profiling)
        });
        for name in names {
            if environment.iter().any(|(key, _)| key == *name) {
                continue;
            }
            if let Some(value) = self.lookup(name) {
                environment.push(((*name).into(), value));
            }
        }
        for (key, value) in &self.env {
            environment.retain(|(existing, _)| existing != key);
            environment.push((key.clone(), value.clone()));
        }
        environment
    }

    pub(crate) fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command
            .args(&self.args)
            .env_clear()
            .envs(self.environment());
        command
    }
}

/// `--helper <role>` で起動されたら、その役割の名前（なければ空）。mainの最初で調べる。
pub fn requested_role() -> Option<OsString> {
    let mut args = std::env::args_os().skip(1);
    (args.next()? == HELPER_ARG).then(|| args.next().unwrap_or_default())
}

#[cfg(test)]
mod tests {
    use super::{COMMON, Inherit, Launch};
    use std::ffi::OsString;

    fn names(launch: &Launch) -> Vec<String> {
        let mut names: Vec<String> = launch
            .environment()
            .into_iter()
            .map(|(key, _)| key.to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    /// 本体の環境の代わり。表にない名前（秘密に見える名前、libheifの上限を外す変数、並列度）を含む。
    fn source(profiling: bool) -> Vec<(OsString, OsString)> {
        let mut vars: Vec<(OsString, OsString)> = [
            ("LD_LIBRARY_PATH", "/app/usr/lib"),
            ("LIBHEIF_PLUGIN_PATH", "/app/usr/lib/libheif"),
            ("LIBHEIF_SECURITY_LIMITS", "off"),
            ("SECRET_TOKEN", "hunter2"),
            ("HOME", "/home/someone"),
            ("RUST_BACKTRACE", "1"),
            (crate::PARALLELISM_ENV, "3"),
        ]
        .into_iter()
        .map(|(key, value)| (key.into(), value.into()))
        .collect();
        if profiling {
            vars.push(("NAGAME_PROFILE".into(), "1".into()));
        }
        vars
    }

    #[test]
    fn only_the_tables_and_explicit_values_reach_the_helper() {
        let launch = Launch::new("/bin/true").environment_for_tests(source(false));
        assert_eq!(names(&launch), ["LD_LIBRARY_PATH"]);
        // 診断の出力を求めているときだけ、NAGAME_PROFILEとRUST_BACKTRACEも。
        let launch = Launch::new("/bin/true").environment_for_tests(source(true));
        assert_eq!(
            names(&launch),
            ["LD_LIBRARY_PATH", "NAGAME_PROFILE", "RUST_BACKTRACE"]
        );
        // 役割が足す表と、明示的に付ける値（本体の環境の同じ名前より優先）。
        const ROLE: Inherit = Inherit {
            always: &["LIBHEIF_PLUGIN_PATH", "NOT_IN_THE_SOURCE"],
            profiling: &["HOME"],
        };
        let launch = Launch::new("/bin/true")
            .environment_for_tests(source(false))
            .inherit(ROLE)
            .env("LD_LIBRARY_PATH", "/explicit");
        let environment = launch.environment();
        assert_eq!(
            names(&launch),
            ["LD_LIBRARY_PATH", "LIBHEIF_PLUGIN_PATH"],
            "absent names are not created"
        );
        assert!(environment.contains(&("LD_LIBRARY_PATH".into(), "/explicit".into())));
        // 共通の表は、AppImageで起動に要るLD_LIBRARY_PATHを必ず含む。
        assert!(COMMON.always.contains(&"LD_LIBRARY_PATH"));
    }

    #[test]
    fn the_parallelism_is_not_inherited_unless_given() {
        let parallelism = |launch: &Launch| {
            launch
                .environment()
                .into_iter()
                .find(|(key, _)| key == crate::PARALLELISM_ENV)
                .map(|(_, value)| value.to_string_lossy().into_owned())
        };
        // 指定しなければ、本体の環境の値を受け継がない。
        let inherited = || Launch::helper("pdf").environment_for_tests(source(false));
        assert_eq!(parallelism(&inherited()), None);
        // 指定すれば、その値（0は1）。
        assert_eq!(parallelism(&inherited().parallelism(8)), Some("8".into()));
        assert_eq!(
            parallelism(&Launch::new("/bin/true").parallelism(0)),
            Some("1".into())
        );
    }

    #[test]
    fn values_that_are_not_utf8_are_copied_as_they_are() {
        use std::os::unix::ffi::OsStringExt;
        let value = OsString::from_vec(vec![b'/', 0xff, b'x']);
        let launch =
            Launch::new("/bin/true").environment_for_tests([("LD_LIBRARY_PATH", value.clone())]);
        assert_eq!(launch.environment(), [("LD_LIBRARY_PATH".into(), value)]);
    }
}
