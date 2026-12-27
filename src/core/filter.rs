use std::{collections::HashSet, path::Path};

#[derive(Clone, Debug, Default)]
pub struct FilterRules {
    pub include: Vec<String>,
    selected_files: HashSet<String>,
    selected_dirs: HashSet<String>,
    pub exclude: Vec<String>,
    includes: Vec<Pattern>,
    excludes: Vec<Pattern>,
}

/// A per-operation snapshot of filter indexes. Directory scans prepare it once
/// and reuse the normalization and glob buffers for every file.
#[derive(Clone, Debug, Default)]
pub struct FilterMatcher {
    selected_files: HashSet<String>,
    selected_dirs: HashSet<String>,
    includes: Vec<Pattern>,
    excludes: Vec<Pattern>,
    exclude_all: bool,
}

impl FilterRules {
    pub fn from_text(include: &str, exclude: &str) -> Self {
        let parse = |text: &str| {
            text.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty() && !line.starts_with('#'))
                .map(str::to_string)
                .collect::<Vec<_>>()
        };
        let mut rules = Self {
            exclude: parse(exclude),
            ..Self::default()
        };
        // File-browser selections are indexed by path so each file is not
        // compared against every selected item during a large scan.
        for pattern in parse(include) {
            if let Some(rooted) = pattern.strip_prefix("./") {
                let dir = rooted.strip_suffix("/**");
                let key = dir.unwrap_or(rooted);
                if !key.contains(['*', '?', '/', '\\']) {
                    if dir.is_some() {
                        rules.selected_dirs.insert(key.to_lowercase());
                    } else {
                        rules.selected_files.insert(key.to_lowercase());
                    }
                    continue;
                }
            }
            rules.include.push(pattern);
        }
        rules.includes = rules.include.iter().map(|p| Pattern::new(p)).collect();
        rules.excludes = rules.exclude.iter().map(|p| Pattern::new(p)).collect();
        rules
    }

    /// Prepare matching indexes once for a scan.
    pub fn matcher(&self) -> FilterMatcher {
        let mut matcher = FilterMatcher {
            selected_files: self.selected_files.clone(),
            selected_dirs: self.selected_dirs.clone(),
            exclude_all: self.exclude.iter().any(|pattern| pattern == "**/*"),
            ..FilterMatcher::default()
        };
        matcher.includes = self
            .include
            .iter()
            .enumerate()
            .map(|(i, pattern)| {
                self.includes
                    .get(i)
                    .filter(|compiled| compiled.original == *pattern)
                    .cloned()
                    .unwrap_or_else(|| Pattern::new(pattern))
            })
            .collect();
        matcher.excludes = self
            .exclude
            .iter()
            .enumerate()
            .map(|(i, pattern)| {
                self.excludes
                    .get(i)
                    .filter(|compiled| compiled.original == *pattern)
                    .cloned()
                    .unwrap_or_else(|| Pattern::new(pattern))
            })
            .collect();
        matcher
    }

    pub fn allows(&self, relative: &Path) -> bool {
        let mut normalized = String::new();
        let mut row = Vec::new();
        self.matcher()
            .allows_with(relative, &mut normalized, &mut row)
    }

    /// Convenience matching for callers that have a single path. Repeated
    /// scans should prepare a `FilterMatcher` once and reuse its buffers.
    #[allow(dead_code)]
    pub fn allows_with(
        &self,
        relative: &Path,
        normalized: &mut String,
        row: &mut Vec<bool>,
    ) -> bool {
        self.matcher().allows_with(relative, normalized, row)
    }
}

impl FilterMatcher {
    pub fn excludes_all(&self) -> bool {
        self.exclude_all
    }

    pub fn allows(&self, relative: &Path) -> bool {
        let mut normalized = String::new();
        let mut row = Vec::new();
        self.allows_with(relative, &mut normalized, &mut row)
    }

    pub fn allows_with(
        &self,
        relative: &Path,
        normalized: &mut String,
        row: &mut Vec<bool>,
    ) -> bool {
        let selects = !self.selected_files.is_empty() || !self.selected_dirs.is_empty();
        if !selects && self.includes.is_empty() && self.excludes.is_empty() {
            return true;
        }
        normalized.clear();
        for ch in relative.to_string_lossy().chars() {
            match ch {
                '\\' => normalized.push('/'),
                c => normalized.extend(c.to_lowercase()),
            }
        }
        // 常见扩展名和前缀不分配匹配状态。复杂模式在同一路径的所有规则间复用。
        !self
            .excludes
            .iter()
            .any(|pattern| pattern.matches(normalized, row))
            && ((!selects && self.includes.is_empty())
                || (selects
                    && match normalized.split_once('/') {
                        Some((parent, _)) => self.selected_dirs.contains(parent),
                        None => self.selected_files.contains(normalized),
                    })
                || self
                    .includes
                    .iter()
                    .any(|pattern| pattern.matches(normalized, row)))
    }
}

#[derive(Clone, Debug)]
struct Pattern {
    original: String,
    segments: bool,
    matcher: Matcher,
}

#[derive(Clone, Debug)]
enum Matcher {
    Literal(String),
    Suffix(String),
    Tree(String),
    Glob(Vec<Token>),
}

#[derive(Clone, Copy, Debug)]
enum Token {
    Literal(char),
    One,
    Star(bool),
}

impl Pattern {
    fn new(raw: &str) -> Self {
        let normalized = raw.replace('\\', "/").to_lowercase();
        let segments = !normalized.contains('/');
        let text = normalized.strip_prefix("./").unwrap_or(&normalized);
        let simple = |s: &&str| !s.contains(['*', '?']);
        let matcher = if simple(&text) {
            Matcher::Literal(text.to_owned())
        } else if let Some(s) = text.strip_prefix('*').filter(simple).filter(|_| segments) {
            Matcher::Suffix(s.to_owned())
        } else if let Some(s) = text.strip_suffix("**").filter(simple) {
            Matcher::Tree(s.to_owned())
        } else {
            let mut chars = text.chars().peekable();
            let mut tokens = Vec::new();
            while let Some(c) = chars.next() {
                tokens.push(match c {
                    '*' => Token::Star(chars.next_if_eq(&'*').is_some()),
                    '?' => Token::One,
                    c => Token::Literal(c),
                })
            }
            Matcher::Glob(tokens)
        };
        Self {
            original: raw.to_owned(),
            segments,
            matcher,
        }
    }

    fn matches(&self, text: &str, row: &mut Vec<bool>) -> bool {
        let mut check = |part: &str| match &self.matcher {
            Matcher::Literal(s) => part == s,
            Matcher::Suffix(s) => part.ends_with(s),
            Matcher::Tree(s) => part.starts_with(s),
            Matcher::Glob(tokens) => glob_match(tokens, part, row),
        };
        if self.segments {
            text.split('/').any(check)
        } else {
            check(text)
        }
    }
}

// row[i] 表示模式前 i 项能否匹配已经读过的字符。保留左上角即可原地更新。
fn glob_match(tokens: &[Token], text: &str, row: &mut Vec<bool>) -> bool {
    row.clear();
    row.push(true);
    for (i, token) in tokens.iter().enumerate() {
        row.push(row[i] && matches!(token, Token::Star(_)));
    }
    for ch in text.chars() {
        let mut diagonal = row[0];
        row[0] = false;
        for (i, &token) in tokens.iter().enumerate() {
            let old = row[i + 1];
            row[i + 1] = match token {
                Token::Literal(c) => diagonal && c == ch,
                Token::One => diagonal && ch != '/',
                Token::Star(crosses) => row[i] || (old && (crosses || ch != '/')),
            };
            diagonal = old;
        }
    }
    row[tokens.len()]
}
