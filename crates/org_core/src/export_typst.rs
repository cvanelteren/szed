use std::sync::OnceLock;

use regex::Regex;

use crate::model::OrgDocument;
use crate::parser::strip_prefix_ignore_ascii_case;

#[derive(Debug, Clone)]
pub struct TypstExportOptions {
    pub page_paper: String,
    pub font_size_pt: u8,
    pub include_title_block: bool,
}

impl Default for TypstExportOptions {
    fn default() -> Self {
        Self {
            page_paper: "a4".to_string(),
            font_size_pt: 11,
            include_title_block: true,
        }
    }
}

/// Transpiles an `OrgDocument` into a clean, compilable Typst document suitable for
/// `extensions/typst-sync` (`typst watch`) live preview and 1-click PDF export.
pub fn export_org_to_typst(document: &OrgDocument, options: &TypstExportOptions) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "#set page(paper: \"{}\", margin: (x: 2.2cm, y: 2.2cm))\n",
        options.page_paper
    ));
    out.push_str(&format!(
        "#set text(size: {}pt)\n#set heading(numbering: \"1.1\")\n\n",
        options.font_size_pt
    ));

    if options.include_title_block {
        let title_escaped = escape_typst_string(&document.title);
        out.push_str(&format!(
            "#align(center)[\n  #text(size: 18pt, weight: \"bold\")[{title_escaped}]\n"
        ));
        if let Some(author) = &document.author {
            out.push_str(&format!(
                "  #v(0.3em)\n  #text(size: 11pt)[{}]\n",
                escape_typst_string(author)
            ));
        }
        if let Some(date) = &document.date {
            out.push_str(&format!(
                "  #v(0.2em)\n  #text(size: 10pt, fill: luma(100))[{}]\n",
                escape_typst_string(date)
            ));
        }
        out.push_str("]\n#v(1em)\n\n");
    }

    let lines: Vec<&str> = document.raw_text.lines().collect();
    let mut idx = 0usize;
    let mut in_drawer = false;

    while idx < lines.len() {
        let line = lines[idx];
        let trimmed = line.trim();

        // Skip property/logbook drawers.
        if trimmed.eq_ignore_ascii_case(":PROPERTIES:")
            || trimmed.eq_ignore_ascii_case(":LOGBOOK:")
        {
            in_drawer = true;
            idx += 1;
            continue;
        }
        if in_drawer {
            if trimmed.eq_ignore_ascii_case(":END:") {
                in_drawer = false;
            }
            idx += 1;
            continue;
        }

        // Skip top-level metadata/planning lines.
        if trimmed.starts_with("SCHEDULED:")
            || trimmed.starts_with("DEADLINE:")
            || trimmed.starts_with("CLOSED:")
        {
            idx += 1;
            continue;
        }

        if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "#+BEGIN_SRC") {
            let lang = rest.split_whitespace().next().unwrap_or("");
            let mut body_lines = Vec::new();
            idx += 1;
            while idx < lines.len()
                && strip_prefix_ignore_ascii_case(lines[idx].trim(), "#+END_SRC").is_none()
            {
                body_lines.push(lines[idx]);
                idx += 1;
            }
            out.push_str(&format!("```{lang}\n{}\n```\n\n", body_lines.join("\n")));
            idx += 1;
            continue;
        }

        if strip_prefix_ignore_ascii_case(trimmed, "#+BEGIN_QUOTE").is_some() {
            let mut quote_lines = Vec::new();
            idx += 1;
            while idx < lines.len()
                && strip_prefix_ignore_ascii_case(lines[idx].trim(), "#+END_QUOTE").is_none()
            {
                quote_lines.push(convert_inline_org_to_typst(lines[idx]));
                idx += 1;
            }
            out.push_str(&format!(
                "#quote(block: true)[\n  {}\n]\n\n",
                quote_lines.join(" \\\n  ")
            ));
            idx += 1;
            continue;
        }

        if strip_prefix_ignore_ascii_case(trimmed, "#+BEGIN_EXAMPLE").is_some() {
            let mut body = Vec::new();
            idx += 1;
            while idx < lines.len()
                && strip_prefix_ignore_ascii_case(lines[idx].trim(), "#+END_EXAMPLE").is_none()
            {
                body.push(lines[idx]);
                idx += 1;
            }
            out.push_str(&format!("```\n{}\n```\n\n", body.join("\n")));
            idx += 1;
            continue;
        }

        if trimmed.starts_with("#+") {
            idx += 1;
            continue;
        }

        // Display math blocks $$ ... $$ or \[ ... \]
        if trimmed == "$$" || trimmed == r"\[" {
            let close = if trimmed == "$$" { "$$" } else { r"\]" };
            let mut math_lines = Vec::new();
            idx += 1;
            while idx < lines.len() && lines[idx].trim() != close {
                math_lines.push(lines[idx]);
                idx += 1;
            }
            let typst_math = latex_to_typst_math(&math_lines.join("\n"));
            out.push_str(&format!("$ {typst_math} $\n\n"));
            idx += 1;
            continue;
        }

        // Org tables -> #table(...)
        if trimmed.starts_with('|') {
            let mut table_rows: Vec<Vec<String>> = Vec::new();
            let mut has_header_sep = false;
            while idx < lines.len() && lines[idx].trim().starts_with('|') {
                let row = lines[idx].trim();
                let inner = row.trim_matches('|');
                if !inner.is_empty() && inner.chars().all(|c| matches!(c, '-' | '+' | '=' | ' ')) {
                    if table_rows.len() == 1 {
                        has_header_sep = true;
                    }
                } else {
                    let cells = row
                        .trim_start_matches('|')
                        .trim_end_matches('|')
                        .split('|')
                        .map(|c| convert_inline_org_to_typst(c.trim()))
                        .collect();
                    table_rows.push(cells);
                }
                idx += 1;
            }
            if !table_rows.is_empty() {
                let cols = table_rows.iter().map(Vec::len).max().unwrap_or(1);
                out.push_str(&format!("#table(\n  columns: {cols},\n"));
                for (row_idx, row) in table_rows.iter().enumerate() {
                    if row_idx == 0 && has_header_sep {
                        let header_cells: Vec<String> = row
                            .iter()
                            .map(|c| format!("[*{c}*]"))
                            .collect();
                        out.push_str(&format!("  table.header({}),\n", header_cells.join(", ")));
                    } else {
                        let cells: Vec<String> = (0..cols)
                            .map(|c| {
                                let val = row.get(c).map(String::as_str).unwrap_or("");
                                format!("[{val}]")
                            })
                            .collect();
                        out.push_str(&format!("  {},\n", cells.join(", ")));
                    }
                }
                out.push_str(")\n\n");
            }
            continue;
        }

        // Fixed-width result lines (`: output`)
        if let Some(code_line) = trimmed.strip_prefix(": ") {
            let mut block = vec![code_line];
            idx += 1;
            while idx < lines.len() {
                if let Some(next_code) = lines[idx].trim().strip_prefix(": ") {
                    block.push(next_code);
                    idx += 1;
                } else {
                    break;
                }
            }
            out.push_str(&format!("```\n{}\n```\n\n", block.join("\n")));
            continue;
        }

        // Headings
        let stars = line.bytes().take_while(|&b| b == b'*').count();
        if stars > 0 && line.as_bytes().get(stars) == Some(&b' ') {
            let heading_text = line[stars + 1..].trim();
            let converted = convert_inline_org_to_typst(heading_text);
            out.push_str(&format!("{} {}\n\n", "=".repeat(stars), converted));
            idx += 1;
            continue;
        }

        // Image embed line: ![[img.png]] or [[file:img.png]]
        if let Some(img_path) = extract_standalone_image_path(trimmed) {
            out.push_str(&format!(
                "#figure(image(\"{}\", width: 85%))\n\n",
                escape_typst_path(&img_path)
            ));
            idx += 1;
            continue;
        }

        // Checkboxes and bullet lists
        if let Some(rest) = trimmed.strip_prefix("- [X] ").or_else(|| trimmed.strip_prefix("- [x] "))
        {
            out.push_str(&format!("- [x] {}\n", convert_inline_org_to_typst(rest)));
            idx += 1;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("- [ ] ") {
            out.push_str(&format!("- [ ] {}\n", convert_inline_org_to_typst(rest)));
            idx += 1;
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("- ") {
            out.push_str(&format!("- {}\n", convert_inline_org_to_typst(rest)));
            idx += 1;
            continue;
        }

        if trimmed.is_empty() {
            out.push('\n');
        } else {
            out.push_str(&convert_inline_org_to_typst(line));
            out.push('\n');
        }
        idx += 1;
    }

    if let Some(bib) = &document.bibliography {
        out.push_str(&format!("\n#bibliography(\"{}\")\n", escape_typst_path(bib)));
    }

    out
}

fn extract_standalone_image_path(trimmed: &str) -> Option<String> {
    let inner = trimmed
        .strip_prefix("![[")
        .or_else(|| trimmed.strip_prefix("[["))?
        .strip_suffix("]]")?;
    let target = inner.split("][").next()?.split('|').next()?;
    let path = strip_prefix_ignore_ascii_case(target, "file:").unwrap_or(target);
    let lower = path.to_ascii_lowercase();
    if lower.ends_with(".png")
        || lower.ends_with(".jpg")
        || lower.ends_with(".jpeg")
        || lower.ends_with(".svg")
        || lower.ends_with(".webp")
    {
        Some(path.to_string())
    } else {
        None
    }
}

fn convert_inline_org_to_typst(text: &str) -> String {
    // Convert display/inline math spans first, then Org links and inline styles.
    let mut output = convert_inline_math(text);

    // Org links [[target][desc]] and [[target]]
    static LINK_RE: OnceLock<Regex> = OnceLock::new();
    let link_re = LINK_RE.get_or_init(|| {
        Regex::new(r"!?\[\[([^\[\]]+?)\](?:\[([^\[\]]*?)\])?\]").expect("link regex")
    });
    output = link_re
        .replace_all(&output, |caps: &regex::Captures<'_>| {
            let target = caps.get(1).map(|m| m.as_str()).unwrap_or("");
            let desc = caps.get(2).map(|m| m.as_str());
            if target.starts_with("http://") || target.starts_with("https://") {
                let label = desc.unwrap_or(target);
                format!("#link(\"{target}\")[{label}]")
            } else if let Some(label) = desc {
                label.to_string()
            } else if let Some((_, alias)) = target.split_once('|') {
                alias.to_string()
            } else {
                target
                    .trim_start_matches("id:")
                    .trim_start_matches("file:")
                    .to_string()
            }
        })
        .into_owned();

    // Org inline verbatim =code= and ~code~ -> `code`
    static CODE_RE: OnceLock<Regex> = OnceLock::new();
    let code_re = CODE_RE.get_or_init(|| {
        Regex::new(r"(?P<pre>^|[ \t(])[=~](?P<body>[^ \t=~][^=~]*?[^ \t=~]|[^ \t=~])[=~]")
            .expect("code re")
    });
    output = code_re
        .replace_all(&output, "${pre}`${body}`")
        .into_owned();

    // Org italic /text/ -> _text_
    static ITALIC_RE: OnceLock<Regex> = OnceLock::new();
    let italic_re = ITALIC_RE.get_or_init(|| {
        Regex::new(r"(?P<pre>^|[ \t(])/(?P<body>[^ \t/][^/]*?[^ \t/]|[^ \t/])/")
            .expect("italic re")
    });
    output = italic_re
        .replace_all(&output, "${pre}_${body}_")
        .into_owned();

    output
}

fn convert_inline_math(text: &str) -> String {
    static MATH_RE: OnceLock<Regex> = OnceLock::new();
    let math_re = MATH_RE.get_or_init(|| {
        Regex::new(
            r"\$\$(?P<dd>[^$]+?)\$\$|\\\[(?P<db>.+?)\\\]|\\\((?P<ip>.+?)\\\)|\$(?P<id>[^ \t\r\n$][^$]*?[^ \t\r\n$]|[^ \t\r\n$])\$",
        )
        .expect("inline math re")
    });

    math_re
        .replace_all(text, |caps: &regex::Captures<'_>| {
            if let Some(m) = caps.name("dd").or_else(|| caps.name("db")) {
                let converted = latex_to_typst_math(m.as_str().trim());
                format!("$ {converted} $")
            } else if let Some(m) = caps.name("ip").or_else(|| caps.name("id")) {
                let converted = latex_to_typst_math(m.as_str().trim());
                format!("${converted}$")
            } else {
                caps.get(0).map(|m| m.as_str()).unwrap_or("").to_string()
            }
        })
        .into_owned()
}

/// Converts common LaTeX math syntax to Typst math syntax (MiTeX-style lightweight transpiler)
/// while passing through native Typst math cleanly.
pub fn latex_to_typst_math(input: &str) -> String {
    let mut result = input.trim().to_string();
    if result.is_empty() {
        return result;
    }

    // Strip \begin{equation}...\end{equation} and \begin{align*}...\end{align*} wrappers.
    for env in [
        "equation*",
        "equation",
        "align*",
        "align",
        "gather*",
        "gather",
    ] {
        result = result.replace(&format!("\\begin{{{env}}}"), "");
        result = result.replace(&format!("\\end{{{env}}}"), "");
    }

    // \frac{a}{b} -> frac(a, b)
    result = convert_two_arg_command(&result, "\\frac", "frac");
    result = convert_two_arg_command(&result, "\\dfrac", "frac");
    result = convert_two_arg_command(&result, "\\tfrac", "frac");
    result = convert_two_arg_command(&result, "\\binom", "binom");

    // Single-arg commands: \sqrt{x}, \text{x}, \mathbb{R}, \mathbf{x}, \hat{x}, \bar{x}, \vec{x}
    result = convert_one_arg_command(&result, "\\sqrt", |arg| format!("sqrt({arg})"));
    result = convert_one_arg_command(&result, "\\text", |arg| format!("\"{arg}\""));
    result = convert_one_arg_command(&result, "\\mathrm", |arg| format!("upright({arg})"));
    result = convert_one_arg_command(&result, "\\mathbf", |arg| format!("bold({arg})"));
    result = convert_one_arg_command(&result, "\\boldsymbol", |arg| format!("bold({arg})"));
    result = convert_one_arg_command(&result, "\\mathbb", |arg| format!("bb({arg})"));
    result = convert_one_arg_command(&result, "\\mathcal", |arg| format!("cal({arg})"));
    result = convert_one_arg_command(&result, "\\hat", |arg| format!("hat({arg})"));
    result = convert_one_arg_command(&result, "\\bar", |arg| format!("overline({arg})"));
    result = convert_one_arg_command(&result, "\\tilde", |arg| format!("tilde({arg})"));
    result = convert_one_arg_command(&result, "\\vec", |arg| format!("arrow({arg})"));
    result = convert_one_arg_command(&result, "\\dot", |arg| format!("dot({arg})"));

    // Braced superscripts/subscripts: ^{...} -> ^(...), _{...} -> _(...)
    result = replace_braced_scripts(&result);

    // Strip sizing prefixes \left, \right
    result = result.replace("\\left", "").replace("\\right", "");
    result = result.replace("\\\\", " \\ ");

    // Common LaTeX symbols -> Typst math identifiers.
    let replacements: &[(&str, &str)] = &[
        ("\\infty", "infinity"),
        ("\\partial", "diff"),
        ("\\nabla", "nabla"),
        ("\\cdot", "dot.op"),
        ("\\times", "times"),
        ("\\pm", "plus.minus"),
        ("\\mp", "minus.plus"),
        ("\\leq", "<="),
        ("\\le", "<="),
        ("\\geq", ">="),
        ("\\ge", ">="),
        ("\\neq", "!="),
        ("\\ne", "!="),
        ("\\approx", "approx"),
        ("\\equiv", "equiv"),
        ("\\sim", "tilde.op"),
        ("\\propto", "prop"),
        ("\\to", "->"),
        ("\\rightarrow", "->"),
        ("\\leftarrow", "<-"),
        ("\\Rightarrow", "=>"),
        ("\\Leftarrow", "<="),
        ("\\iff", "<=>"),
        ("\\leftrightarrow", "<->"),
        ("\\mapsto", "|->"),
        ("\\in", "in"),
        ("\\notin", "in.not"),
        ("\\subset", "subset"),
        ("\\subseteq", "subset.eq"),
        ("\\cup", "union"),
        ("\\cap", "sect"),
        ("\\forall", "forall"),
        ("\\exists", "exists"),
        ("\\sum", "sum"),
        ("\\prod", "product"),
        ("\\int", "integral"),
        ("\\oint", "integral.cont"),
        ("\\lim", "lim"),
        ("\\log", "log"),
        ("\\ln", "ln"),
        ("\\exp", "exp"),
        ("\\sin", "sin"),
        ("\\cos", "cos"),
        ("\\tan", "tan"),
        ("\\min", "min"),
        ("\\max", "max"),
        ("\\arg", "arg"),
        ("\\ldots", "dots.h"),
        ("\\cdots", "dots.c"),
        ("\\vdots", "dots.v"),
        ("\\quad", "quad"),
        ("\\qquad", "wide"),
        ("\\,", "thin"),
        ("\\;", "med"),
        ("\\alpha", "alpha"),
        ("\\beta", "beta"),
        ("\\gamma", "gamma"),
        ("\\delta", "delta"),
        ("\\epsilon", "epsilon"),
        ("\\varepsilon", "epsilon.alt"),
        ("\\zeta", "zeta"),
        ("\\eta", "eta"),
        ("\\theta", "theta"),
        ("\\iota", "iota"),
        ("\\kappa", "kappa"),
        ("\\lambda", "lambda"),
        ("\\mu", "mu"),
        ("\\nu", "nu"),
        ("\\xi", "xi"),
        ("\\pi", "pi"),
        ("\\rho", "rho"),
        ("\\sigma", "sigma"),
        ("\\tau", "tau"),
        ("\\phi", "phi"),
        ("\\varphi", "phi.alt"),
        ("\\chi", "chi"),
        ("\\psi", "psi"),
        ("\\omega", "omega"),
        ("\\Gamma", "Gamma"),
        ("\\Delta", "Delta"),
        ("\\Theta", "Theta"),
        ("\\Lambda", "Lambda"),
        ("\\Xi", "Xi"),
        ("\\Pi", "Pi"),
        ("\\Sigma", "Sigma"),
        ("\\Phi", "Phi"),
        ("\\Psi", "Psi"),
        ("\\Omega", "Omega"),
    ];

    for (latex_sym, typst_sym) in replacements {
        result = replace_latex_command(&result, latex_sym, typst_sym);
    }

    result.trim().to_string()
}

fn replace_latex_command(input: &str, cmd: &str, replacement: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find(cmd) {
        output.push_str(&rest[..pos]);
        let after = &rest[pos + cmd.len()..];
        let boundary_ok = after
            .chars()
            .next()
            .is_none_or(|ch| !ch.is_ascii_alphabetic());
        if boundary_ok {
            output.push_str(replacement);
            if after.chars().next().is_some_and(|ch| ch.is_ascii_alphanumeric()) {
                output.push(' ');
            }
        } else {
            output.push_str(cmd);
        }
        rest = after;
    }
    output.push_str(rest);
    output
}

fn convert_one_arg_command(
    input: &str,
    cmd: &str,
    format_fn: impl Fn(&str) -> String,
) -> String {
    let mut current = input.to_string();
    for _ in 0..16 {
        let Some(pos) = current.find(cmd) else {
            break;
        };
        let after_cmd = pos + cmd.len();
        if current[after_cmd..].starts_with('{') {
            if let Some((arg, end_idx)) = extract_braced_group(&current, after_cmd) {
                let replacement = format_fn(&arg);
                current.replace_range(pos..end_idx, &replacement);
                continue;
            }
        }
        break;
    }
    current
}

fn convert_two_arg_command(input: &str, cmd: &str, typst_fn: &str) -> String {
    let mut current = input.to_string();
    for _ in 0..16 {
        let Some(pos) = current.find(cmd) else {
            break;
        };
        let after_cmd = pos + cmd.len();
        if let Some((arg1, next_idx)) = extract_braced_group(&current, after_cmd)
            && let Some((arg2, end_idx)) = extract_braced_group(&current, next_idx)
        {
            let replacement = format!("{typst_fn}({arg1}, {arg2})");
            current.replace_range(pos..end_idx, &replacement);
            continue;
        }
        break;
    }
    current
}

fn extract_braced_group(input: &str, start_idx: usize) -> Option<(String, usize)> {
    let slice = input.get(start_idx..)?;
    let trimmed_offset = slice.len() - slice.trim_start().len();
    let brace_start = start_idx + trimmed_offset;
    if !input.get(brace_start..)?.starts_with('{') {
        return None;
    }
    let mut depth = 0usize;
    for (rel_idx, ch) in input[brace_start..].char_indices() {
        match ch {
            '{' => depth += 1,
            '}' => {
                depth -= 1;
                if depth == 0 {
                    let inner = input[brace_start + 1..brace_start + rel_idx].to_string();
                    return Some((inner, brace_start + rel_idx + 1));
                }
            }
            _ => {}
        }
    }
    None
}

fn replace_braced_scripts(input: &str) -> String {
    let mut current = input.to_string();
    for prefix in ["^{", "_{"] {
        let script_char = &prefix[..1];
        for _ in 0..32 {
            let Some(pos) = current.find(prefix) else {
                break;
            };
            if let Some((inner, end_idx)) = extract_braced_group(&current, pos + 1) {
                current.replace_range(pos..end_idx, &format!("{script_char}({inner})"));
            } else {
                break;
            }
        }
    }
    current
}

fn escape_typst_string(input: &str) -> String {
    input.replace('\\', "\\\\").replace('#', "\\#")
}

fn escape_typst_path(input: &str) -> String {
    input.replace('\\', "/").replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::parser::parse_org_note;

    #[test]
    fn converts_latex_math_to_typst() {
        assert_eq!(
            latex_to_typst_math(r"\frac{\alpha + 1}{\sqrt{n}} = \sum_{i=1}^{n} x_i"),
            "frac(alpha + 1, sqrt(n)) = sum_(i=1)^(n) x_i"
        );
    }

    #[test]
    fn exports_org_document_to_typst() {
        let org = r#"#+TITLE: Complex Systems
#+AUTHOR: Ada Lovelace
* Introduction
Energy is $E = \frac{1}{2} m v^2$.

| Method | Score |
|--------+-------|
| Baseline | 0.81 |

#+BEGIN_SRC python
print(42)
#+END_SRC
"#;
        let doc = parse_org_note(Path::new("paper.org"), org);
        let typ = export_org_to_typst(&doc, &TypstExportOptions::default());
        assert!(typ.contains("Complex Systems"));
        assert!(typ.contains("= Introduction"));
        assert!(typ.contains("$E = frac(1, 2) m v^2$"));
        assert!(typ.contains("#table("));
        assert!(typ.contains("```python"));
    }
}
