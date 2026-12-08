//! Escape Haven code and mark keywords (`k`) and comments (`e`) for the static
//! HTML renderer. Nothing else is coloured. This scanner tolerates incomplete
//! examples, unlike the compiler parser.

pub(super) fn haven(code: &str) -> String {
    let mut output = String::with_capacity(code.len());
    let mut offset = 0;
    while offset < code.len() {
        let remaining = &code[offset..];
        let bytes = remaining.as_bytes();
        let (len, class) = if remaining.starts_with("//") {
            (
                remaining.find('\n').unwrap_or(remaining.len()),
                Some("e"),
            )
        } else if bytes[0] == b'"' {
            // Strings are skipped whole so a `//` or keyword inside one is not
            // taken for a comment or keyword. They carry no class.
            let mut end = 1;
            while end < bytes.len() {
                if bytes[end] == b'\\' {
                    end = (end + 2).min(bytes.len());
                } else if bytes[end] == b'"' {
                    end += 1;
                    break;
                } else {
                    end += 1;
                }
            }
            (end, None)
        } else if bytes[0].is_ascii_alphanumeric() || bytes[0] == b'_' {
            let len = bytes
                .iter()
                .take_while(|b| b.is_ascii_alphanumeric() || **b == b'_')
                .count();
            let word = &remaining[..len];
            let class = match word {
                "let" | "if" | "else" | "return" | "while" | "for" | "break" | "continue"
                | "fn" | "extern" | "const" | "struct" | "enum" | "import" | "pub" | "match"
                | "extend" | "trait" | "where" | "type" | "with" | "without" | "in" => Some("k"),
                _ => None,
            };
            (len, class)
        } else {
            (remaining.chars().next().unwrap().len_utf8(), None)
        };
        let fragment = &remaining[..len];
        if let Some(class) = class {
            output.push_str("<span class=\"");
            output.push_str(class);
            output.push_str("\">");
        }
        escape_into(&mut output, fragment);
        if class.is_some() {
            output.push_str("</span>");
        }
        offset += len;
    }
    output
}

fn escape_into(output: &mut String, value: &str) {
    for character in value.chars() {
        match character {
            '&' => output.push_str("&amp;"),
            '<' => output.push_str("&lt;"),
            '>' => output.push_str("&gt;"),
            '"' => output.push_str("&quot;"),
            '\'' => output.push_str("&#39;"),
            other => output.push(other),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::haven;

    #[test]
    fn highlights_tokens_and_escapes_source() {
        let html = haven("pub fn f(x: i32) -> bool { return x < 3; } // <unsafe>\n\"a&b // fn\"");
        assert!(html.contains("<span class=\"k\">fn</span>"));
        assert!(html.contains("<span class=\"k\">return</span>"));
        assert!(html.contains("<span class=\"e\">// &lt;unsafe&gt;</span>"));
        assert!(html.contains("&quot;a&amp;b // fn&quot;"));
        assert!(html.contains("i32"));
        assert!(!html.contains("<unsafe>"));
        // a keyword inside an identifier or number is not a keyword
        assert!(!haven("format 1in").contains("class"));
    }
}
