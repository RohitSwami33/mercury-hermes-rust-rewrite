//! Optional Markdown table grouping for adapters with UTF-16 message limits.
//! Only original source lines can provide a header. Neither cells nor inline
//! markup are rewritten, including escaped pipes and pipes inside code spans.

use std::str::SplitInclusive;

fn units(text: &str) -> usize {
    text.encode_utf16().count()
}

fn row(line: &str) -> bool {
    if !line.contains('|') || line.starts_with("    ") || line.starts_with('\t') {
        return false;
    }
    let text = line.trim_start_matches(' ');
    if text.starts_with("```") || text.starts_with("~~~") {
        return false;
    }
    // Look only for a structural pipe. We never need to split or re-join
    // cells, so a row may contain empty cells or literal pipes of its own.
    let mut code = 0;
    let mut bytes = text.bytes().peekable();
    while let Some(byte) = bytes.next() {
        match byte {
            b'|' if code == 0 => return true,
            b'\\' if code == 0 => {
                bytes.next();
            }
            b'`' => {
                let mut width = 1;
                while bytes.next_if_eq(&b'`').is_some() {
                    width += 1;
                }
                if code == 0 {
                    code = width;
                } else if code == width {
                    code = 0;
                }
            }
            _ => {}
        }
    }
    false
}

fn divider(line: &str) -> bool {
    if !row(line) {
        return false;
    }
    let text = line.trim();
    let text = text.strip_prefix('|').unwrap_or(text);
    let text = text.strip_suffix('|').unwrap_or(text);
    text.split('|').all(|cell| {
        let cell = cell.trim();
        let cell = cell.strip_prefix(':').unwrap_or(cell);
        let cell = cell.strip_suffix(':').unwrap_or(cell);
        !cell.is_empty() && cell.bytes().all(|byte| byte == b'-')
    })
}

/// Consume a table only if the current line, a divider and a body row are
/// present. Call outside fenced blocks. A chunk longer than the limit is a
/// single oversized row or header for the adapter's usual Unicode splitter.
pub fn take<'a>(
    heading: &'a str,
    lines: &mut SplitInclusive<'a, char>,
    limit: usize,
) -> Option<impl Iterator<Item = String> + 'a> {
    if !row(heading) {
        return None;
    }
    let mut ahead = lines.clone();
    let separator = ahead.next().filter(|line| divider(line))?;
    let mut rows = Vec::new();
    while let Some(line) = ahead.next().filter(|line| row(line)) {
        rows.push((line, units(line)));
        *lines = ahead.clone();
    }
    if rows.is_empty() {
        return None;
    }

    let header = [heading, separator].concat();
    let header_size = units(&header);
    let mut first = true;
    let mut rows = rows.into_iter().peekable();
    Some(std::iter::from_fn(move || {
        let (_, next_size) = rows.peek()?;
        let (mut chunk, mut size) = if first || header_size + next_size <= limit {
            (header.clone(), header_size)
        } else {
            let (line, size) = rows.next()?;
            (line.to_owned(), size)
        };
        first = false;
        while let Some((line, length)) = rows.next_if(|(_, length)| size + length <= limit) {
            chunk.push_str(line);
            size += length;
        }
        Some(chunk)
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_unescaped_pipes_outside_code_start_a_table() {
        for line in [
            "without pipes",
            "  ```a|b",
            "~~~a|b",
            "    a|b",
            "\ta|b",
            "try `a|b`",
            "use ``a`|b``",
            r"escape \| here",
        ] {
            assert!(!row(line), "{line}");
        }
        for line in ["   a|b", r"left \\| right", "`a|b`|c", "``a`|b`` | c", "|"] {
            assert!(row(line), "{line}");
        }
    }

    #[test]
    fn invalid_dividers_and_absent_rows_leave_the_source_untouched() {
        for source in [
            "",
            "no\n",
            "----\n|x|\n",
            "|:-|--x:|\n|x|\n",
            "|:|---|\n|x|\n",
            "|---||\n|x|\n",
            "|---|---|\n",
            "|---|---|\n\n|x|\n",
        ] {
            let mut lines = source.split_inclusive('\n');
            assert!(take("a | b\n", &mut lines, 50).is_none(), "{source:?}");
            assert_eq!(lines.collect::<String>(), source);
        }
    }

    #[test]
    fn an_exact_fit_carries_the_complete_header_and_preserves_every_cell() {
        for space in [" ", "\t", "\u{a0}", "\u{3000}"] {
            let heading = "name | use | note\n";
            let divider = ":--- | ---: | :---:\n";
            let row = format!("| it`s{space}|{space}run`a | b`now | |\n");
            let block = format!("{heading}{divider}{row}");
            let source = format!("{divider}{row}{row}\nprose | follows");
            let mut lines = source.split_inclusive('\n');
            let actual = take(heading, &mut lines, units(&block))
                .unwrap()
                .collect::<Vec<_>>();
            assert_eq!(actual, [block.clone(), block]);
            assert_eq!(lines.collect::<String>(), "\nprose | follows");
        }
    }
}
