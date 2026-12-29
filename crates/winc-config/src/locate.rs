//! 配置问题定位、行列换算、键名纠错建议与最小标识校验（自原 `plugin/` 子系统精简提取）。

use std::ops::Range;

use crate::tree::Node;

/// 文本中的位置，行与列都从 0 开始，列按 Unicode 标量计。
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Position {
    /// 行号。
    pub line: usize,
    /// 列号。
    pub column: usize,
}

/// 定位后的配置问题范围与说明。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Problem {
    /// 起始位置。
    pub start: Position,
    /// 结束位置，不含。
    pub end: Position,
    /// 问题说明。
    pub message: String,
}

/// 配置路径中的一步。
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Step {
    /// 对象的键。
    Key(String),
    /// 数组的序号，从 0 开始。
    Index(usize),
}

/// 问题在配置文件中的位置。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Spot {
    /// 从顶层起的路径。
    pub steps: Vec<Step>,
    /// 是否指向路径最后一个键本身，而不是它的值。
    pub key: bool,
    /// 值为字符串时要标出的其中一段文字。
    pub needle: Option<String>,
    /// 直接给出的字节偏移，用于无法按路径定位的问题。
    pub offset: Option<usize>,
}

/// 字节位置与行列的换算。
pub(crate) struct Lines<'a> {
    text: &'a str,
    starts: Vec<usize>,
}

impl<'a> Lines<'a> {
    /// 记录每行起点，连续的回车和换行只计一次。
    pub(crate) fn new(text: &'a str) -> Self {
        let starts = std::iter::once(0)
            .chain(text.match_indices(['\n', '\r']).filter_map(|(at, ch)| {
                (ch == "\n" || text.as_bytes().get(at + 1) != Some(&b'\n')).then_some(at + 1)
            }))
            .collect();
        Self { text, starts }
    }

    fn line_of(&self, offset: usize) -> usize {
        self.starts.partition_point(|&start| start <= offset) - 1
    }

    fn position(&self, offset: usize) -> Position {
        let offset = offset.min(self.text.len());
        let line = self.line_of(offset);
        let start = self.starts[line];
        let column = self
            .text
            .get(start..offset)
            .map_or(0, |part| part.chars().count());
        Position { line, column }
    }

    /// 返回第 `line` 行（从 0 开始）的字节范围，不含换行符。
    fn line(&self, line: usize) -> Range<usize> {
        let line = line.min(self.starts.len() - 1);
        let start = self.starts[line];
        let end = self.text[start..]
            .find(['\r', '\n'])
            .map_or(self.text.len(), |at| start + at);
        start..end
    }

    /// 把范围截到起始行之内，没有内容时延伸到行尾。
    pub(crate) fn problem(&self, span: Range<usize>, message: String) -> Problem {
        let line = self.line(self.line_of(span.start.min(self.text.len())));
        let start = span.start.clamp(line.start, line.end);
        let mut end = span.end.min(line.end);
        if end <= start {
            end = line.end;
        }
        Problem {
            start: self.position(start),
            end: self.position(end),
            message,
        }
    }
}

/// 在宽容 JSONC 树上定位 `spot` 对应的字节范围。
pub(crate) fn locate(text: &str, tree: Option<&Node>, spot: &Spot) -> Range<usize> {
    if let Some(offset) = spot.offset {
        return tree
            .and_then(|tree| key_at(tree, offset))
            .unwrap_or(offset..offset);
    }
    let Some(mut node) = tree else {
        return 0..0;
    };
    for (index, step) in spot.steps.iter().enumerate() {
        let last = index + 1 == spot.steps.len();
        node = match step {
            Step::Key(key) => {
                let Some(member) = node.member(key) else {
                    break;
                };
                match &member.value {
                    Some(value) if !(last && spot.key) => value,
                    _ => return member.key_start..member.key_end,
                }
            }
            Step::Index(at) => match node.items().and_then(|items| items.get(*at)) {
                Some(item) => item,
                None => break,
            },
        };
        if last
            && let Some(needle) = &spot.needle
            && let Some(at) = text
                .get(node.start..node.end)
                .and_then(|raw| raw.find(needle))
        {
            let start = node.start + at;
            return start..start + needle.len();
        }
    }
    node.start..node.end
}

fn key_at(node: &Node, offset: usize) -> Option<Range<usize>> {
    if let Some(members) = node.members() {
        return members.iter().find_map(|member| {
            if member.key_start == offset {
                return Some(member.key_start..member.key_end);
            }
            key_at(member.value.as_ref()?, offset)
        });
    }
    node.items()?.iter().find_map(|item| key_at(item, offset))
}

/// 把路径写成 `a.b[2].c`，序号从 1 开始。
pub(crate) fn display(steps: &[Step]) -> String {
    let mut out = String::new();
    for step in steps {
        match step {
            Step::Key(key) => {
                if !out.is_empty() {
                    out.push('.');
                }
                out.push_str(key);
            }
            Step::Index(index) => out.push_str(&format!("[{}]", index + 1)),
        }
    }
    out
}

/// 返回 `allowed` 中与 `key` 拼写相近的键：只差大小写，或编辑距离不超过 2。
pub(crate) fn suggestion(
    key: &str,
    allowed: impl IntoIterator<Item = &'static str>,
) -> Option<&'static str> {
    let lower = key.to_ascii_lowercase();
    allowed
        .into_iter()
        .filter(|name| lower.len().abs_diff(name.len()) <= 2 || !key.is_ascii())
        .map(|name| (distance(&lower, &name.to_ascii_lowercase()), name))
        .filter(|(distance, name)| *distance <= 2.min(name.len() / 2))
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, name)| name)
}

fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, left) in a.chars().enumerate() {
        let mut previous = row[0];
        row[0] = i + 1;
        for (j, right) in b.iter().enumerate() {
            let current = row[j + 1];
            row[j + 1] = (previous + usize::from(left != *right))
                .min(row[j] + 1)
                .min(current + 1);
            previous = current;
        }
    }
    row[b.len()]
}

/// 校验语言标识：非空，只含小写字母、数字、`.`、`-` 与 `_`，不以点号结尾。
pub(crate) fn valid_language_id(id: &str) -> bool {
    !id.is_empty()
        && !id.ends_with('.')
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b".-_".contains(&b))
}

/// 校验插件标识（保留配置键合法性检查，避免跨平台保留设备名与非法路径段）。
pub(crate) fn valid_id(id: &str) -> bool {
    if !valid_language_id(id) || id == ".." || id == "." {
        return false;
    }
    let stem = id
        .split('.')
        .next()
        .unwrap_or_default()
        .to_ascii_uppercase();
    !matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        && !["COM", "LPT"].iter().any(|prefix| {
            stem.strip_prefix(prefix).is_some_and(|suffix| {
                matches!(
                    suffix,
                    "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                )
            })
        })
}
