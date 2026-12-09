//! 画像比較モードの組（基準・現在・差分画像）と、命名規則からの相方の検出。
//! 検出はファイルの一覧だけを見て、画像を開かない。設計と規則の出所はdocs/compare.mdを参照。

use crate::model::supported;
use std::path::{Path, PathBuf};

/// 組の中での画像の役割。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Role {
    /// 基準（VRTの期待値）。
    Baseline,
    /// 現在（VRTの実際の画面）。
    Current,
    /// VRTツールが出力した差分画像。
    Diff,
}

/// 役割を表す語。先頭ほど優先する。Playwrightは `-expected` `-actual` `-diff` `-previous`、
/// reg-cliは `expected` `actual` `diff` のディレクトリーを使う。
const WORDS: [(Role, &[&str]); 3] = [
    (
        Role::Baseline,
        &[
            "expected",
            "baseline",
            "reference",
            "golden",
            "before",
            "previous",
        ],
    ),
    (Role::Current, &["actual", "received", "current", "after"]),
    (Role::Diff, &["diff"]),
];

/// ファイル名の本体と役割の語の間に置く区切り。
const SEPARATORS: [char; 3] = ['-', '_', '.'];

/// 役割の語を探してさかのぼるディレクトリーの段数。
const DEPTH: usize = 4;

/// 比較する組のパス。
#[derive(Clone, Debug, PartialEq)]
pub struct Pair {
    pub baseline: PathBuf,
    pub current: PathBuf,
    pub diff: Option<PathBuf>,
}

/// 語が表す役割と、その役割の中での優先順位（大文字小文字は区別しない）。
fn role_of_word(word: &str) -> Option<(Role, usize)> {
    let word = word.to_ascii_lowercase();
    WORDS.iter().find_map(|(role, words)| {
        words
            .iter()
            .position(|w| *w == word)
            .map(|rank| (*role, rank))
    })
}

/// `名前-actual` のような、役割の語で終わるファイル名の本体。
struct Name<'a> {
    prefix: &'a str,
    separator: char,
    role: Role,
    rank: usize,
}

fn parse(stem: &str) -> Option<Name<'_>> {
    let (index, separator) = stem
        .char_indices()
        .rev()
        .find(|(_, c)| SEPARATORS.contains(c))?;
    let (role, rank) = role_of_word(&stem[index + separator.len_utf8()..])?;
    let prefix = &stem[..index];
    (!prefix.is_empty()).then_some(Name {
        prefix,
        separator,
        role,
        rank,
    })
}

/// 役割ごとの相方の候補。小さいキーを優先する（同じ拡張子、語の優先順位、パスの順）。
#[derive(Default)]
struct Found([Option<(bool, usize, PathBuf)>; 3]);

impl Found {
    fn offer(&mut self, role: Role, other_extension: bool, rank: usize, path: PathBuf) {
        let slot = &mut self.0[role as usize];
        let key = (other_extension, rank, path);
        if slot.as_ref().is_none_or(|best| key < *best) {
            *slot = Some(key);
        }
    }

    /// 開いている画像を含めて、基準と現在がそろえば組にする。
    fn pair(mut self, own: Role, path: &Path) -> Option<Pair> {
        let mut member = |role: Role| {
            if role == own {
                Some(path.to_path_buf())
            } else {
                self.0[role as usize].take().map(|(_, _, path)| path)
            }
        };
        Some(Pair {
            baseline: member(Role::Baseline)?,
            current: member(Role::Current)?,
            diff: member(Role::Diff),
        })
    }
}

/// ディレクトリーにある対応形式のファイル（`detect` に渡す一覧の実装）。
pub fn files(directory: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| supported(path) && path.is_file())
        .collect()
}

/// 命名規則から、pathと組になる画像を探す。listはディレクトリーにある対応形式のファイルを返す。
/// 1. 同じディレクトリーの接尾辞違い（`名前-expected.png` と `名前-actual.png`）。
/// 2. 役割の語を名前に持つ祖先のディレクトリーを置き換えた、同じ相対パス
///    （`expected/a/b.png` と `actual/a/b.png`）。拡張子は違ってよい。
///
/// 基準と現在がそろわなければNone。
pub fn detect(path: &Path, list: &dyn Fn(&Path) -> Vec<PathBuf>) -> Option<Pair> {
    if !supported(path) {
        return None;
    }
    by_suffix(path, list).or_else(|| by_directory(path, list))
}

fn by_suffix(path: &Path, list: &dyn Fn(&Path) -> Vec<PathBuf>) -> Option<Pair> {
    let own = parse(path.file_stem()?.to_str()?)?;
    let mut found = Found::default();
    for sibling in list(path.parent()?) {
        let Some(name) = sibling.file_stem().and_then(|s| s.to_str()).and_then(parse) else {
            continue;
        };
        if name.prefix == own.prefix && name.separator == own.separator && name.role != own.role {
            let other_extension = sibling.extension() != path.extension();
            found.offer(name.role, other_extension, name.rank, sibling.clone());
        }
    }
    found.pair(own.role, path)
}

/// 語を、手本と同じ大文字小文字の書き方にしたもの（`Actual` に対して `Expected`）。
fn styled(word: &str, like: &str) -> String {
    let mut letters = like.chars().filter(|c| c.is_alphabetic());
    let first_upper = letters.next().is_some_and(char::is_uppercase);
    if first_upper && letters.all(char::is_uppercase) {
        word.to_uppercase()
    } else if first_upper {
        let mut styled = word.to_owned();
        styled[..1].make_ascii_uppercase();
        styled
    } else {
        word.to_owned()
    }
}

fn by_directory(path: &Path, list: &dyn Fn(&Path) -> Vec<PathBuf>) -> Option<Pair> {
    let stem = path.file_stem()?;
    // 役割の語を持つディレクトリーから、ファイルのあるディレクトリーまでの相対パス。
    let mut relative = PathBuf::new();
    let mut directory = path.parent()?;
    for _ in 0..DEPTH {
        let name = directory.file_name()?.to_str()?;
        let root = directory.parent()?;
        if let Some((own, _)) = role_of_word(name) {
            let mut found = Found::default();
            for (role, words) in WORDS.iter().filter(|(role, _)| *role != own) {
                for (rank, word) in words.iter().enumerate() {
                    let other = root.join(styled(word, name)).join(&relative);
                    for candidate in list(&other) {
                        if candidate.file_stem() == Some(stem) {
                            let other_extension = candidate.extension() != path.extension();
                            found.offer(*role, other_extension, rank, candidate);
                        }
                    }
                }
            }
            if let Some(pair) = found.pair(own, path) {
                return Some(pair);
            }
        }
        relative = Path::new(directory.file_name()?).join(&relative);
        directory = root;
    }
    None
}

/// 名前（接尾辞、または祖先のディレクトリー）から分かる役割。
fn role_of(path: &Path) -> Option<Role> {
    let suffix = path
        .file_stem()
        .and_then(|s| s.to_str())
        .and_then(parse)
        .map(|name| name.role);
    suffix.or_else(|| {
        path.ancestors()
            .skip(1)
            .take(DEPTH)
            .filter_map(|directory| directory.file_name()?.to_str())
            .find_map(|name| role_of_word(name).map(|(role, _)| role))
    })
}

impl Pair {
    /// 利用者が指定した2〜3個のパスを組にする。名前から役割が重複なく分かればそれに従い、
    /// 分からなければ指定の順（基準・現在・差分画像）にする。ドロップの順はファイル
    /// マネージャーが決めるので、名前を優先する。対応形式でないパスを含むならNone。
    pub fn from_paths(paths: &[PathBuf]) -> Option<Self> {
        if !(2..=3).contains(&paths.len()) || !paths.iter().all(|path| supported(path)) {
            return None;
        }
        let named = |role: Role| {
            let mut matching = paths.iter().filter(|path| role_of(path) == Some(role));
            matching.next().filter(|_| matching.next().is_none())
        };
        let roles = (
            named(Role::Baseline),
            named(Role::Current),
            named(Role::Diff),
        );
        Some(match (roles, paths.len()) {
            ((Some(baseline), Some(current), None), 2) => Self {
                baseline: baseline.clone(),
                current: current.clone(),
                diff: None,
            },
            ((Some(baseline), Some(current), Some(diff)), 3) => Self {
                baseline: baseline.clone(),
                current: current.clone(),
                diff: Some(diff.clone()),
            },
            _ => Self {
                baseline: paths[0].clone(),
                current: paths[1].clone(),
                diff: paths.get(2).cloned(),
            },
        })
    }

    /// 基準と現在を入れ替える。
    pub fn swapped(self) -> Self {
        Self {
            baseline: self.current,
            current: self.baseline,
            diff: self.diff,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 与えたパスだけがあるファイルシステムの一覧。
    fn lister(files: &[&str]) -> impl Fn(&Path) -> Vec<PathBuf> {
        let files: Vec<PathBuf> = files.iter().map(PathBuf::from).collect();
        move |directory| {
            files
                .iter()
                .filter(|file| file.parent() == Some(directory))
                .cloned()
                .collect()
        }
    }

    fn pair(baseline: &str, current: &str, diff: Option<&str>) -> Option<Pair> {
        Some(Pair {
            baseline: baseline.into(),
            current: current.into(),
            diff: diff.map(Into::into),
        })
    }

    #[test]
    fn detects_partners_by_suffix_from_any_member() {
        // Playwrightの出力。
        let list = lister(&[
            "/r/login-1-actual.png",
            "/r/login-1-expected.png",
            "/r/login-1-diff.png",
            "/r/login-2-actual.png",
            "/r/other.png",
        ]);
        let expected = pair(
            "/r/login-1-expected.png",
            "/r/login-1-actual.png",
            Some("/r/login-1-diff.png"),
        );
        for member in ["actual", "expected", "diff"] {
            let path = format!("/r/login-1-{member}.png");
            assert_eq!(detect(Path::new(&path), &list), expected, "{member}");
        }
        // 相方が片方だけ（基準が無い）なら組にしない。役割の語が無い名前も同じ。
        assert_eq!(detect(Path::new("/r/login-2-actual.png"), &list), None);
        assert_eq!(detect(Path::new("/r/other.png"), &list), None);
    }

    #[test]
    fn suffix_rule_accepts_separators_case_and_other_words() {
        let list = lister(&[
            "/r/a_Baseline.png",
            "/r/a_CURRENT.png",
            "/r/b.before.png",
            "/r/b.after.png",
            // 区切りが違う名前と、本体が違う名前は組にしない。
            "/r/c-expected.png",
            "/r/c_actual.png",
            "/r/d-expected.png",
            "/r/dd-actual.png",
        ]);
        assert_eq!(
            detect(Path::new("/r/a_CURRENT.png"), &list),
            pair("/r/a_Baseline.png", "/r/a_CURRENT.png", None)
        );
        assert_eq!(
            detect(Path::new("/r/b.before.png"), &list),
            pair("/r/b.before.png", "/r/b.after.png", None)
        );
        assert_eq!(detect(Path::new("/r/c-expected.png"), &list), None);
        assert_eq!(detect(Path::new("/r/d-expected.png"), &list), None);
        // 語だけの名前（本体が無い）は接尾辞として扱わない。
        assert_eq!(detect(Path::new("/r/-actual.png"), &list), None);
    }

    #[test]
    fn suffix_rule_prefers_the_same_extension_then_the_word_order() {
        let list = lister(&[
            "/r/a-actual.png",
            "/r/a-previous.png",
            "/r/a-expected.webp",
            "/r/a-baseline.png",
            "/r/a-diff.webp",
        ]);
        // 同じ拡張子の候補（baseline、previous）のうち、語の順が先のもの。
        assert_eq!(
            detect(Path::new("/r/a-actual.png"), &list),
            pair(
                "/r/a-baseline.png",
                "/r/a-actual.png",
                Some("/r/a-diff.webp")
            )
        );
    }

    #[test]
    fn detects_partners_in_role_named_directories() {
        // reg-cliの出力。差分画像はWebPにもなる。
        let list = lister(&[
            "/w/.reg/expected/pages/top.png",
            "/w/.reg/actual/pages/top.png",
            "/w/.reg/diff/pages/top.webp",
            "/w/.reg/actual/pages/new.png",
            "/w/Expected/x.png",
            "/w/Actual/x.png",
        ]);
        let expected = pair(
            "/w/.reg/expected/pages/top.png",
            "/w/.reg/actual/pages/top.png",
            Some("/w/.reg/diff/pages/top.webp"),
        );
        for member in ["expected/pages/top.png", "diff/pages/top.webp"] {
            let path = format!("/w/.reg/{member}");
            assert_eq!(detect(Path::new(&path), &list), expected, "{member}");
        }
        // 新規の画像（基準が無い）は組にしない。
        assert_eq!(
            detect(Path::new("/w/.reg/actual/pages/new.png"), &list),
            None
        );
        // ディレクトリー名の大文字小文字の書き方を、相方にも使う。
        assert_eq!(
            detect(Path::new("/w/Actual/x.png"), &list),
            pair("/w/Expected/x.png", "/w/Actual/x.png", None)
        );
    }

    #[test]
    fn directory_rule_is_bounded_and_yields_to_the_suffix_rule() {
        let list = lister(&[
            "/expected/1/2/3/4/deep.png",
            "/actual/1/2/3/4/deep.png",
            "/expected/1/2/3/near.png",
            "/actual/1/2/3/near.png",
            "/actual/s-actual.png",
            "/actual/s-expected.png",
            "/expected/s-actual.png",
        ]);
        // さかのぼるのは4段まで。
        assert_eq!(detect(Path::new("/actual/1/2/3/4/deep.png"), &list), None);
        assert_eq!(
            detect(Path::new("/actual/1/2/3/near.png"), &list),
            pair("/expected/1/2/3/near.png", "/actual/1/2/3/near.png", None)
        );
        // 同じディレクトリーの接尾辞が、ディレクトリー名より優先する。
        assert_eq!(
            detect(Path::new("/actual/s-actual.png"), &list),
            pair("/actual/s-expected.png", "/actual/s-actual.png", None)
        );
        // 対応形式でないファイルは調べない。
        assert_eq!(detect(Path::new("/actual/1/2/3/near.txt"), &list), None);
    }

    #[test]
    fn explicit_paths_use_names_before_order() {
        let paths = |names: &[&str]| names.iter().map(PathBuf::from).collect::<Vec<_>>();
        // 名前から役割が決まる（順序は逆）。
        assert_eq!(
            Pair::from_paths(&paths(&[
                "/r/a-actual.png",
                "/r/a-diff.png",
                "/r/a-expected.png"
            ])),
            pair(
                "/r/a-expected.png",
                "/r/a-actual.png",
                Some("/r/a-diff.png")
            )
        );
        assert_eq!(
            Pair::from_paths(&paths(&["/w/actual/a.png", "/w/expected/a.png"])),
            pair("/w/expected/a.png", "/w/actual/a.png", None)
        );
        // 名前から決まらなければ指定の順。役割が重複する場合も同じ。
        assert_eq!(
            Pair::from_paths(&paths(&["/r/old.png", "/r/new.png"])),
            pair("/r/old.png", "/r/new.png", None)
        );
        assert_eq!(
            Pair::from_paths(&paths(&["/r/b-actual.png", "/r/a-actual.png", "/r/x.png"])),
            pair("/r/b-actual.png", "/r/a-actual.png", Some("/r/x.png"))
        );
        // 1個、4個以上、対応形式でないパス（PDFを含む）は組にしない。
        assert_eq!(Pair::from_paths(&paths(&["/r/a.png"])), None);
        assert_eq!(
            Pair::from_paths(&paths(&["/a.png", "/b.png", "/c.png", "/d.png"])),
            None
        );
        assert_eq!(Pair::from_paths(&paths(&["/a.png", "/b.pdf"])), None);
        assert_eq!(
            pair("/a.png", "/b.png", Some("/d.png")).map(Pair::swapped),
            pair("/b.png", "/a.png", Some("/d.png"))
        );
    }

    #[test]
    fn files_lists_supported_files_only() {
        let directory = std::env::temp_dir().join(format!("nagame-compare-{}", std::process::id()));
        std::fs::create_dir_all(directory.join("sub.png")).unwrap();
        for name in ["a.png", "b.txt", "c.WEBP"] {
            std::fs::write(directory.join(name), b"").unwrap();
        }
        let mut listed = files(&directory);
        listed.sort();
        assert_eq!(listed, [directory.join("a.png"), directory.join("c.WEBP")]);
        assert!(files(&directory.join("missing")).is_empty());
        std::fs::remove_dir_all(directory).unwrap();
    }
}
