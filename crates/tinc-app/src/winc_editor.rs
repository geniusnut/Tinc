//! `tinc-app` 内部精简的 `winc_editor` 模块（原 `shims/winc-editor` 合并而来，仅保留终端查找与行号锚点解析）。

/// 返回按原文匹配 `text` 的查询：`regex` 为真时转义正则表达式特殊字符。
pub(crate) fn literal_query(text: &str, regex: bool) -> String {
    if regex {
        regex_lite::escape(text)
    } else {
        text.to_owned()
    }
}

/// 轻量文本查找器（使用 `regex-lite` + 原生子串扫描，避免引入 `winc-search` / `fancy-regex` / 全量 Unicode 正则表）。
#[derive(Debug, Clone)]
pub struct TextSearch {
    mode: SearchMode,
    whole_word: bool,
}

#[derive(Debug, Clone)]
enum SearchMode {
    Empty,
    LiteralExact(String),
    LiteralAsciiFold(String),
    LiteralUnicodeFold(String),
    Regex(regex_lite::Regex),
}

impl TextSearch {
    /// 构造文本查找器（支持纯文本、区分大小写、全字匹配与正则表达式）。
    ///
    /// # Errors
    ///
    /// 正则语法错误或写法不被支持时返回错误说明。
    pub fn new(
        query: &str,
        case_sensitive: bool,
        whole_word: bool,
        regex: bool,
    ) -> Result<Self, String> {
        if query.is_empty() {
            return Ok(Self {
                mode: SearchMode::Empty,
                whole_word,
            });
        }
        let mode = if regex {
            let compiled = regex_lite::RegexBuilder::new(query)
                .case_insensitive(!case_sensitive)
                .multi_line(true)
                .build()
                .map_err(|e| e.to_string())?;
            SearchMode::Regex(compiled)
        } else if case_sensitive {
            SearchMode::LiteralExact(query.to_owned())
        } else if query.is_ascii() {
            SearchMode::LiteralAsciiFold(query.to_owned())
        } else {
            SearchMode::LiteralUnicodeFold(query.to_lowercase())
        };
        Ok(Self { mode, whole_word })
    }

    /// 返回 `haystack` 中所有匹配的字节范围。
    pub fn find_all(&self, haystack: &str) -> Vec<(usize, usize)> {
        if haystack.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::new();
        match &self.mode {
            SearchMode::Empty => {}
            SearchMode::LiteralExact(needle) => {
                for (start, matched) in haystack.match_indices(needle.as_str()) {
                    let end = start + matched.len();
                    if !self.whole_word || is_whole_word(haystack, start, end) {
                        out.push((start, end));
                    }
                }
            }
            SearchMode::LiteralAsciiFold(needle) => {
                let hb = haystack.as_bytes();
                let nb = needle.as_bytes();
                let mut i = 0;
                while i + nb.len() <= hb.len() {
                    if hb[i..i + nb.len()].eq_ignore_ascii_case(nb) {
                        let end = i + nb.len();
                        if !self.whole_word || is_whole_word(haystack, i, end) {
                            out.push((i, end));
                            i = end;
                            continue;
                        }
                    }
                    i += 1;
                }
            }
            SearchMode::LiteralUnicodeFold(needle_lower) => {
                let needle_chars: Vec<char> = needle_lower.chars().collect();
                let hay_indices: Vec<(usize, char)> = haystack.char_indices().collect();
                let mut i = 0;
                while i + needle_chars.len() <= hay_indices.len() {
                    let matched = needle_chars.iter().enumerate().all(|(k, &nc)| {
                        let hc = hay_indices[i + k].1;
                        hc == nc || hc.to_lowercase().next() == Some(nc)
                    });
                    if matched {
                        let start = hay_indices[i].0;
                        let end = if i + needle_chars.len() < hay_indices.len() {
                            hay_indices[i + needle_chars.len()].0
                        } else {
                            haystack.len()
                        };
                        if !self.whole_word || is_whole_word(haystack, start, end) {
                            out.push((start, end));
                            i += needle_chars.len();
                            continue;
                        }
                    }
                    i += 1;
                }
            }
            SearchMode::Regex(re) => {
                for m in re.find_iter(haystack) {
                    let (start, end) = (m.start(), m.end());
                    if start < end && (!self.whole_word || is_whole_word(haystack, start, end)) {
                        out.push((start, end));
                    }
                }
            }
        }
        out
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

fn is_whole_word(haystack: &str, start: usize, end: usize) -> bool {
    let before_ok = haystack[..start]
        .chars()
        .next_back()
        .is_none_or(|c| !is_word_char(c));
    let after_ok = haystack[end..]
        .chars()
        .next()
        .is_none_or(|c| !is_word_char(c));
    before_ok && after_ok
}

/// 路径行列号解析工具。
pub mod goto {
    /// 文件中的目标位置（行号、列号从 1 起）。
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct TargetPos {
        /// 行号（从 1 起）。
        pub line: u32,
        /// 列号（从 1 起）。
        pub col: Option<usize>,
    }

    /// 解析 `#L42`、`#L42C5`、`#L12C5-L20C9`、`#42` 形式的行号锚点（与上游 `winc-editor` 对齐）。
    pub fn parse_anchor(fragment: &str) -> Option<TargetPos> {
        let point = |text: &str| -> Option<(u32, Option<usize>)> {
            let s = text.strip_prefix(['L', 'l']).unwrap_or(text);
            match s.split_once(['C', 'c']) {
                Some((l, c)) => {
                    let line = l.parse::<u32>().ok().filter(|&n| n > 0)?;
                    let col = c.parse::<usize>().ok().filter(|&n| n > 0)?;
                    Some((line, Some(col)))
                }
                None => {
                    let line = s.parse::<u32>().ok().filter(|&n| n > 0)?;
                    Some((line, None))
                }
            }
        };
        let (start, end) = match fragment.split_once('-') {
            Some((start, end)) => (start, Some(end)),
            None => (fragment, None),
        };
        let (line, col) = point(start)?;
        if let Some(end) = end {
            let _ = point(end)?;
        }
        Some(TargetPos { line, col })
    }
}

#[cfg(test)]
mod tests {
    use super::TextSearch;

    #[test]
    fn literal_and_case_insensitive_search() {
        let s = TextSearch::new("foo", false, false, false).unwrap();
        assert_eq!(s.find_all("Foo bar FOO"), vec![(0, 3), (8, 11)]);

        let s_case = TextSearch::new("Foo", true, false, false).unwrap();
        assert_eq!(s_case.find_all("Foo bar FOO"), vec![(0, 3)]);
    }

    #[test]
    fn whole_word_search() {
        let s = TextSearch::new("err", false, true, false).unwrap();
        assert_eq!(s.find_all("error err err_code ERR"), vec![(6, 9), (19, 22)]);
    }

    #[test]
    fn regex_search_and_invalid_pattern() {
        let s = TextSearch::new(r"err(or)?\s+\d+", false, false, true).unwrap();
        assert_eq!(
            s.find_all("WARN 1; Error 404; err 500"),
            vec![(8, 17), (19, 26)]
        );
        assert!(TextSearch::new("[unclosed", false, false, true).is_err());
    }

    #[test]
    fn empty_query_returns_no_matches() {
        let s = TextSearch::new("", false, false, false).unwrap();
        assert!(s.find_all("hello").is_empty());
    }

    #[test]
    fn literal_query_escapes_regex_metacharacters() {
        let escaped = super::literal_query("[config].*", true);
        let s = TextSearch::new(&escaped, false, false, true).unwrap();
        assert_eq!(s.find_all("[config].* [config]XY"), vec![(0, 10)]);
        assert_eq!(super::literal_query("[config].*", false), "[config].*");
    }
}
