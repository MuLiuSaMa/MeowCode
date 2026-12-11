//! 三个纯解析器（↔ `git.ts` 的 `parsePorcelainV2` / `parseNumstatZ` / `parseLog`）。
//!
//! 全部先按字节收 stdout，再整体按 UTF-8 解码：`-z` 输出里路径与记录分隔都靠 NUL，
//! 先转字符串会丢信息。记录内部的路径可能含空格，所以分割必须「固定字段数 + 尾部整段」。

use std::collections::HashMap;

use meow_store::js::trim_js;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileStatus {
    Modified,
    Added,
    Deleted,
    Renamed,
    Copied,
    Typechange,
    Untracked,
    Conflicted,
}

impl FileStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Modified => "modified",
            Self::Added => "added",
            Self::Deleted => "deleted",
            Self::Renamed => "renamed",
            Self::Copied => "copied",
            Self::Typechange => "typechange",
            Self::Untracked => "untracked",
            Self::Conflicted => "conflicted",
        }
    }

    pub fn from_code(code: char) -> Option<Self> {
        match code {
            'M' => Some(Self::Modified),
            'T' => Some(Self::Typechange),
            'A' => Some(Self::Added),
            'D' => Some(Self::Deleted),
            'R' => Some(Self::Renamed),
            'C' => Some(Self::Copied),
            'U' => Some(Self::Conflicted),
            '?' => Some(Self::Untracked),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictKind {
    BothModified,
    BothAdded,
    BothDeleted,
    AddedByUs,
    AddedByThem,
    DeletedByUs,
    DeletedByThem,
}

impl ConflictKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::BothModified => "both_modified",
            Self::BothAdded => "both_added",
            Self::BothDeleted => "both_deleted",
            Self::AddedByUs => "added_by_us",
            Self::AddedByThem => "added_by_them",
            Self::DeletedByUs => "deleted_by_us",
            Self::DeletedByThem => "deleted_by_them",
        }
    }

    fn from_code(code: &str) -> Option<Self> {
        match code {
            "UU" => Some(Self::BothModified),
            "AA" => Some(Self::BothAdded),
            "DD" => Some(Self::BothDeleted),
            "AU" => Some(Self::AddedByUs),
            "UA" => Some(Self::AddedByThem),
            "DU" => Some(Self::DeletedByUs),
            "UD" => Some(Self::DeletedByThem),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct ParsedEntry {
    pub path: String,
    pub orig_path: Option<String>,
    pub index: Option<FileStatus>,
    pub worktree: Option<FileStatus>,
    pub conflict: Option<ConflictKind>,
}

#[derive(Debug, Default)]
pub struct ParsedStatus {
    pub branch: Option<String>,
    pub upstream: Option<String>,
    pub ahead: i64,
    pub behind: i64,
    pub detached: bool,
    pub entries: Vec<ParsedEntry>,
}

/// 解析 `git status --porcelain=v2 -z --branch`。
///
/// `-z` 下所有记录以 NUL 分隔；rename 的源路径是**下一条独立记录**（不是拼在同行）。
pub fn parse_porcelain_v2(buffer: &[u8]) -> ParsedStatus {
    let text = String::from_utf8_lossy(buffer);
    let records: Vec<&str> = text.split('\0').collect();
    let mut parsed = ParsedStatus::default();
    let mut index = 0;

    while index < records.len() {
        let record = records[index];
        index += 1;
        if record.is_empty() {
            continue;
        }

        // oid 只用于判断是否空仓库，Node 解析后也没用；这里直接跳过
        if record.starts_with("# branch.oid ") {
            continue;
        }
        if let Some(head) = record.strip_prefix("# branch.head ") {
            if head == "(detached)" {
                parsed.detached = true;
            } else {
                parsed.branch = Some(head.to_owned());
            }
            continue;
        }
        if let Some(upstream) = record.strip_prefix("# branch.upstream ") {
            parsed.upstream = Some(upstream.to_owned());
            continue;
        }
        if record.starts_with("# branch.ab ") {
            if let Some((ahead, behind)) = parse_ahead_behind(record) {
                parsed.ahead = ahead;
                parsed.behind = behind;
            }
            continue;
        }
        if let Some(path) = record.strip_prefix("? ") {
            parsed.entries.push(ParsedEntry {
                path: path.to_owned(),
                orig_path: None,
                index: None,
                worktree: Some(FileStatus::Untracked),
                conflict: None,
            });
            continue;
        }
        if let Some(rest) = record.strip_prefix("u ") {
            // u <XY> <sub> <m1> <m2> <m3> <mW> <h1> <h2> <h3> <path> → 10 个字段
            let Some(fields) = split_fields(rest, 10) else {
                continue;
            };
            parsed.entries.push(ParsedEntry {
                path: fields[9].to_owned(),
                orig_path: None,
                index: Some(FileStatus::Conflicted),
                worktree: Some(FileStatus::Conflicted),
                conflict: ConflictKind::from_code(fields[0]),
            });
            continue;
        }
        if let Some(rest) = record.strip_prefix("2 ") {
            // 2 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <Xscore> <path> → 9 个字段
            let Some(fields) = split_fields(rest, 9) else {
                continue;
            };
            let orig_path = records.get(index).filter(|path| !path.is_empty());
            index += 1;
            let (index_status, worktree_status) = status_pair(fields[0]);
            parsed.entries.push(ParsedEntry {
                path: fields[8].to_owned(),
                orig_path: orig_path.map(|path| (*path).to_owned()),
                index: index_status,
                worktree: worktree_status,
                conflict: None,
            });
            continue;
        }
        if let Some(rest) = record.strip_prefix("1 ") {
            // 1 <XY> <sub> <mH> <mI> <mW> <hH> <hI> <path> → 8 个字段
            let Some(fields) = split_fields(rest, 8) else {
                continue;
            };
            let (index_status, worktree_status) = status_pair(fields[0]);
            parsed.entries.push(ParsedEntry {
                path: fields[7].to_owned(),
                orig_path: None,
                index: index_status,
                worktree: worktree_status,
                conflict: None,
            });
            continue;
        }
        // `!` ignored 记录以及未知行直接忽略
    }

    parsed
}

/// `# branch.ab +<ahead> -<behind>`
fn parse_ahead_behind(record: &str) -> Option<(i64, i64)> {
    let rest = record.strip_prefix("# branch.ab +")?;
    let (ahead, behind) = rest.split_once(" -")?;
    let ahead = ahead.parse().ok()?;
    let behind = behind.parse().ok()?;
    Some((ahead, behind))
}

/// 取前 `count` 个空格分隔字段，最后一个是「剩余整段」（路径可能含空格）。
/// 任一前段为空（连续空格）时按 Node 的正则不匹配处理，返回 `None`。
fn split_fields(rest: &str, count: usize) -> Option<Vec<&str>> {
    let mut fields: Vec<&str> = Vec::with_capacity(count);
    let mut remaining = rest;
    for _ in 0..count - 1 {
        let (head, tail) = remaining.split_once(' ')?;
        if head.is_empty() {
            return None;
        }
        fields.push(head);
        remaining = tail;
    }
    if remaining.is_empty() {
        return None;
    }
    fields.push(remaining);
    Some(fields)
}

fn status_pair(xy: &str) -> (Option<FileStatus>, Option<FileStatus>) {
    let mut chars = xy.chars();
    let index = chars
        .next()
        .filter(|code| *code != '.')
        .and_then(FileStatus::from_code);
    let worktree = chars
        .next()
        .filter(|code| *code != '.')
        .and_then(FileStatus::from_code);
    (index, worktree)
}

#[derive(Debug, Clone, Copy)]
pub struct Numstat {
    pub added: u64,
    pub removed: u64,
    pub binary: bool,
}

/// 解析 `git diff --numstat -z`。
///
/// 普通记录：`<added>\t<removed>\t<path>\0`；
/// rename 记录是 `<added>\t<removed>\t\0<src>\0<dst>\0` —— 路径为空时往后吃两条。
pub fn parse_numstat_z(buffer: &[u8]) -> HashMap<String, Numstat> {
    let text = String::from_utf8_lossy(buffer);
    let records: Vec<&str> = text.split('\0').collect();
    let mut stats: HashMap<String, Numstat> = HashMap::new();
    let mut index = 0;

    while index < records.len() {
        let record = records[index];
        index += 1;
        if record.is_empty() {
            continue;
        }
        let mut parts = record.splitn(3, '\t');
        let (Some(added), Some(removed), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let Some(added) = number_or_dash(added) else {
            continue;
        };
        let Some(removed) = number_or_dash(removed) else {
            continue;
        };
        let binary = added.is_none() && removed.is_none();
        let added = added.unwrap_or(0);
        let removed = removed.unwrap_or(0);
        let stat = Numstat {
            added,
            removed,
            binary,
        };
        if path.is_empty() {
            // rename：本记录路径为空，源与目标各占一条
            let from = records.get(index).copied().unwrap_or("");
            let to = records.get(index + 1).copied().unwrap_or("");
            index += 2;
            if to.is_empty() {
                continue;
            }
            if !from.is_empty() {
                stats.insert(from.to_owned(), stat);
            }
            stats.insert(to.to_owned(), stat);
        } else {
            stats.insert(path.to_owned(), stat);
        }
    }
    stats
}

/// `(\d+|-)`：数字返回 `Some(Some(n))`，`-` 返回 `Some(None)`，其它返回 `None`。
fn number_or_dash(token: &str) -> Option<Option<u64>> {
    if token == "-" {
        return Some(None);
    }
    if token.is_empty() || !token.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    token.parse::<u64>().ok().map(Some)
}

#[derive(Debug, Clone)]
pub struct ParsedCommit {
    pub sha: String,
    pub short: String,
    pub author: String,
    pub email: String,
    pub time: i64,
    pub parents: Vec<String>,
    pub subject: String,
    pub body: Option<String>,
}

/// 解析 `--format=%H%x00%h%x00%an%x00%ae%x00%at%x00%P%x00%s%x00%b%x1e` 的输出。
///
/// body 可能含换行：用记录分隔符 `\x1e` 切开，而不是按行切。
pub fn parse_log(stdout: &str) -> Vec<ParsedCommit> {
    let mut commits = Vec::new();
    for record in stdout.split('\x1e') {
        let line = trim_js(record);
        if line.is_empty() {
            continue;
        }
        let mut fields = line.split('\0');
        let Some(sha) = fields.next() else {
            continue;
        };
        if sha.is_empty() {
            continue;
        }
        let short = fields.next();
        let author = fields.next();
        let email = fields.next();
        let time = fields.next();
        let parents = fields.next();
        let subject = fields.next();
        let body = fields.next();
        let body = body
            .filter(|text| !trim_js(text).is_empty())
            .map(|text| trim_js(text).to_owned());
        commits.push(ParsedCommit {
            sha: sha.to_owned(),
            short: short.map_or_else(|| sha.chars().take(7).collect(), str::to_owned),
            author: author.unwrap_or("").to_owned(),
            email: email.unwrap_or("").to_owned(),
            time: time
                .and_then(|value| value.parse::<i64>().ok())
                .unwrap_or(0),
            parents: parents
                .map(|value| {
                    value
                        .split(' ')
                        .filter(|part| !part.is_empty())
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
            subject: subject.unwrap_or("").to_owned(),
            body,
        });
    }
    commits
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn porcelain_v2_handles_plain_rename_and_conflict_records() {
        let buffer = b"# branch.oid abc\0# branch.head main\0# branch.upstream origin/main\0# branch.ab +2 -3\0\
1 M. N... 100644 100644 100644 h1 h2 a.txt\0\
2 R. N... 100644 100644 100644 h1 h2 R77 new name.txt\0old name.txt\0\
u UU N... 100644 100644 100644 100644 h1 h2 h3 conflict b.txt\0\
? untracked.txt\0";
        let parsed = parse_porcelain_v2(buffer);
        assert_eq!(parsed.branch.as_deref(), Some("main"));
        assert_eq!(parsed.upstream.as_deref(), Some("origin/main"));
        assert_eq!((parsed.ahead, parsed.behind), (2, 3));
        assert!(!parsed.detached);
        assert_eq!(parsed.entries.len(), 4);
        assert_eq!(parsed.entries[0].path, "a.txt");
        assert_eq!(parsed.entries[0].index, Some(FileStatus::Modified));
        assert_eq!(parsed.entries[0].worktree, None);
        assert_eq!(parsed.entries[1].path, "new name.txt");
        assert_eq!(parsed.entries[1].orig_path.as_deref(), Some("old name.txt"));
        assert_eq!(parsed.entries[2].conflict, Some(ConflictKind::BothModified));
        assert_eq!(parsed.entries[3].worktree, Some(FileStatus::Untracked));
    }

    #[test]
    fn detached_head_is_flagged() {
        let parsed = parse_porcelain_v2(b"# branch.head (detached)\0");
        assert!(parsed.detached);
        assert!(parsed.branch.is_none());
    }

    #[test]
    fn numstat_handles_binary_and_rename_records() {
        let stats = parse_numstat_z(b"3\t2\ta.txt\0-\t-\timg.png\0");
        assert_eq!(stats["a.txt"].added, 3);
        assert_eq!(stats["a.txt"].removed, 2);
        assert!(stats["img.png"].binary);

        let stats = parse_numstat_z(b"1\t0\t\0old.txt\0new.txt\0");
        assert_eq!(stats["old.txt"].added, 1);
        assert_eq!(stats["new.txt"].added, 1);
    }

    #[test]
    fn log_records_split_on_the_record_separator() {
        let text = "sha1\0abc1234\0A\0a@b\x001700000000\0p1 p2\0subject\0body line\n\x1e\n";
        let commits = parse_log(text);
        assert_eq!(commits.len(), 1);
        assert_eq!(commits[0].sha, "sha1");
        assert_eq!(commits[0].time, 1_700_000_000);
        assert_eq!(commits[0].parents, vec!["p1", "p2"]);
        assert_eq!(commits[0].body.as_deref(), Some("body line"));
    }
}
