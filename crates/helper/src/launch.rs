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
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            env: Vec::new(),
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
