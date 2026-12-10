//! 補助プロセスの起動のしかた。

use std::{
    ffi::{OsStr, OsString},
    path::PathBuf,
    process::Command,
};

/// 補助プロセスの起動を示す引数。続く引数が役割の名前。
const HELPER_ARG: &str = "--helper";

/// 補助プロセスとして起動する実行ファイルと引数・環境変数。起動し直すたびに同じ値から作る。
#[derive(Clone, Debug)]
pub struct Launch {
    program: PathBuf,
    args: Vec<OsString>,
    /// 設定する環境変数。値がNoneなら本体から引き継がない。
    env: Vec<(OsString, Option<OsString>)>,
}
impl Launch {
    /// programを起動する。基盤が補助プロセスへ渡す環境変数のうち、起動するたびに基盤が決める
    /// もの（親のプロセスID・メモリー上限）以外の並列度は、[`Launch::parallelism`] で指定しない限り
    /// 本体の環境から受け継がない（利用者の環境の値で、補助プロセスのアフィニティが変わらない）。
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            env: vec![(crate::PARALLELISM_ENV.into(), None)],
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

    pub fn env(mut self, key: impl AsRef<OsStr>, value: impl AsRef<OsStr>) -> Self {
        self.env
            .push((key.as_ref().to_owned(), Some(value.as_ref().to_owned())));
        self
    }

    /// 補助プロセスの並列度P（1以上）。補助プロセスは準備の初めに、自分のCPUのアフィニティを本体から
    /// 受け継いだものの先頭からP個に絞る（[`crate::Connection::parallelism`]）。指定しなければ絞らない
    /// （本体の環境に同じ変数があっても渡さない）。
    pub fn parallelism(self, threads: usize) -> Self {
        self.env(crate::PARALLELISM_ENV, threads.max(1).to_string())
    }

    pub fn env_remove(mut self, key: impl AsRef<OsStr>) -> Self {
        self.env.push((key.as_ref().to_owned(), None));
        self
    }

    pub(crate) fn command(&self) -> Command {
        let mut command = Command::new(&self.program);
        command.args(&self.args);
        for (key, value) in &self.env {
            match value {
                Some(value) => command.env(key, value),
                None => command.env_remove(key),
            };
        }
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
    use super::Launch;
    use std::ffi::OsStr;

    /// 並列度の環境変数を、command()が設定するか取り除くか（Noneは取り除く）。
    fn parallelism(launch: &Launch) -> Option<Option<String>> {
        launch
            .command()
            .get_envs()
            .find(|(key, _)| *key == OsStr::new(crate::PARALLELISM_ENV))
            .map(|(_, value)| value.map(|value| value.to_string_lossy().into_owned()))
    }

    #[test]
    fn the_parallelism_is_not_inherited_unless_given() {
        // 指定しなければ、本体の環境の値を受け継がないように取り除く。
        assert_eq!(parallelism(&Launch::new("/bin/true")), Some(None));
        assert_eq!(parallelism(&Launch::helper("pdf")), Some(None));
        // 指定すれば、その値（0は1）。
        assert_eq!(
            parallelism(&Launch::helper("still").parallelism(8)),
            Some(Some("8".into()))
        );
        assert_eq!(
            parallelism(&Launch::new("/bin/true").parallelism(0)),
            Some(Some("1".into()))
        );
    }
}
