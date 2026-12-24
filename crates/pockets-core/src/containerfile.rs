//! Read logical Containerfile instructions without treating embedded files or
//! shell scripts as instructions. Keep byte positions for lossless edits.

use std::collections::HashSet;

pub(crate) struct Instruction {
    pub line: usize,
    pub text: String,
    pub heredoc: bool,
    // (logical byte offset, original byte offset) for each continuation.
    parts: Vec<(usize, usize)>,
}

impl Instruction {
    fn source_offset(&self, index: usize) -> usize {
        let &(logical, source) = self
            .parts
            .iter()
            .rev()
            .find(|(start, _)| *start <= index)
            .unwrap();
        source + (index - logical)
    }
}

pub(crate) fn instructions(input: &str) -> impl Iterator<Item = Instruction> + '_ {
    let mut offset = 0;
    let mut lines = input
        .split_inclusive('\n')
        .enumerate()
        .map(move |(n, raw)| {
            let start = offset;
            offset += raw.len();
            (n + 1, start, raw.trim_end_matches(['\r', '\n']))
        });
    let mut escape = '\\';
    let mut header = true;
    std::iter::from_fn(move || {
        let mut text = String::new();
        let mut parts = Vec::new();
        let mut line = 0;
        for (n, start, raw) in lines.by_ref() {
            let trimmed = raw.trim_start();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(comment) = trimmed.strip_prefix('#') {
                if header {
                    if let Some((key, value)) = comment.split_once('=') {
                        if key.trim().eq_ignore_ascii_case("escape") && value.trim() == "`" {
                            escape = '`';
                        }
                    }
                }
                continue;
            }
            header = false;
            if parts.is_empty() {
                line = n;
            }
            parts.push((text.len(), start));
            let tail = raw.trim_end();
            if let Some(prefix) = tail.strip_suffix(escape).filter(|s| !s.ends_with(escape)) {
                text.push_str(prefix);
                continue;
            }
            text.push_str(raw);
            break;
        }
        if parts.is_empty() {
            return None;
        }
        let mut heredoc = false;
        let keyword = text.split_whitespace().next().unwrap_or_default();
        if text.contains("<<")
            && ["RUN", "COPY", "ADD"]
                .iter()
                .any(|k| keyword.eq_ignore_ascii_case(k))
        {
            // Dockerfile permits multiple quoted or tab-indented delimiters.
            // Read their bodies in order, never interpreting the body as code.
            let words = shlex::split(&text)
                .unwrap_or_else(|| text.split_whitespace().map(str::to_owned).collect());
            for word in &words {
                let Some(marker) = word
                    .trim_start_matches(|c: char| c.is_ascii_digit())
                    .strip_prefix("<<")
                else {
                    continue;
                };
                let (tabs, end) = marker
                    .strip_prefix('-')
                    .map_or((false, marker), |end| (true, end));
                if end.is_empty() || end.starts_with('<') {
                    continue;
                }
                heredoc = true;
                for (_, _, body) in lines.by_ref() {
                    let body = if tabs {
                        body.trim_start_matches('\t')
                    } else {
                        body
                    };
                    if body == end {
                        break;
                    }
                }
            }
        }
        Some(Instruction {
            line,
            text,
            heredoc,
            parts,
        })
    })
}

/// External FROM references and their exact insertion points in the source.
pub(crate) fn base_images(input: &str) -> impl Iterator<Item = (usize, String)> + '_ {
    let mut stages = HashSet::new();
    instructions(input).filter_map(move |instruction| {
        let (keyword, rest) = instruction
            .text
            .trim_start()
            .split_once(char::is_whitespace)?;
        if !keyword.eq_ignore_ascii_case("FROM") {
            return None;
        }
        let mut rest = rest.trim_start();
        while rest.starts_with("--") {
            rest = rest.split_once(char::is_whitespace)?.1.trim_start();
        }
        let index = instruction.text.len() - rest.len();
        let mut words = rest.split_whitespace();
        let image = words.next()?;
        let local = stages.contains(&image.to_ascii_lowercase());
        if let Some(keyword) = words.next() {
            if !keyword.eq_ignore_ascii_case("AS") {
                return None;
            }
            let alias = words.next()?;
            if words.next().is_some() {
                return None;
            }
            stages.insert(alias.to_ascii_lowercase());
        }
        if local || image.eq_ignore_ascii_case("scratch") {
            return None;
        }
        Some((instruction.source_offset(index), image.to_owned()))
    })
}
