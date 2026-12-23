use gpui::{App, ClipboardItem, Context, Entity, FontWeight, Window, div, prelude::*};
use language::Buffer;
use ui::{Button, ButtonStyle, Label, LabelSize, h_flex, prelude::*, v_flex};

use crate::outputs::OutputContent;

/// Renders `text/latex` outputs (e.g. SymPy / IPython `Math` / `Latex`) cleanly
/// with Unicode mathematical typesetting and a toggle to view raw LaTeX source.
pub struct LatexView {
    raw_latex: String,
    rendered: String,
    is_display: bool,
    show_source: bool,
}

impl LatexView {
    pub fn from(latex: String) -> Self {
        let trimmed = latex.trim();
        let is_display = trimmed.starts_with("$$")
            || trimmed.starts_with(r"\[")
            || trimmed.starts_with(r"\begin{");
        let rendered = render_latex_to_unicode(&latex);

        Self {
            raw_latex: latex,
            rendered,
            is_display,
            show_source: false,
        }
    }

    #[cfg(test)]
    pub fn rendered_text(&self) -> &str {
        &self.rendered
    }
}

impl Render for LatexView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let show_source = self.show_source;
        let toggle_label = if show_source { "Rendered" } else { "LaTeX" };
        let content_text = if show_source {
            self.raw_latex.clone()
        } else {
            self.rendered.clone()
        };

        v_flex()
            .w_full()
            .gap_1()
            .p_2()
            .rounded_md()
            .border_1()
            .border_color(cx.theme().colors().border_variant)
            .bg(cx.theme().colors().surface_background)
            .child(
                h_flex()
                    .w_full()
                    .justify_between()
                    .items_center()
                    .child(
                        Label::new(if self.is_display {
                            "Math (LaTeX)"
                        } else {
                            "LaTeX"
                        })
                        .size(LabelSize::XSmall)
                        .color(Color::Muted),
                    )
                    .child(
                        Button::new("toggle-latex-source", toggle_label)
                            .style(ButtonStyle::Subtle)
                            .label_size(LabelSize::XSmall)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_source = !this.show_source;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .px_2()
                    .py_1()
                    .when(self.is_display && !show_source, |this| {
                        this.flex().justify_center()
                    })
                    .when(show_source, |this| this.font_buffer(cx))
                    .child(
                        v_flex().gap_1().children(
                            content_text.lines().map(|line| {
                                Label::new(line.to_string())
                                    .size(if show_source {
                                        LabelSize::Small
                                    } else if self.is_display {
                                        LabelSize::Large
                                    } else {
                                        LabelSize::Default
                                    })
                                    .weight(if !show_source && self.is_display {
                                        FontWeight::MEDIUM
                                    } else {
                                        FontWeight::NORMAL
                                    })
                            }),
                        ),
                    ),
            )
    }
}

impl OutputContent for LatexView {
    fn clipboard_content(&self, _window: &Window, _cx: &App) -> Option<ClipboardItem> {
        Some(ClipboardItem::new_string(self.raw_latex.clone()))
    }

    fn has_clipboard_content(&self, _window: &Window, _cx: &App) -> bool {
        true
    }

    fn has_buffer_content(&self, _window: &Window, _cx: &App) -> bool {
        true
    }

    fn buffer_content(&mut self, _window: &mut Window, cx: &mut App) -> Option<Entity<Buffer>> {
        let source = self.raw_latex.clone();
        let buffer = cx.new(|cx| {
            let mut buffer =
                Buffer::local(source, cx).with_language(language::PLAIN_TEXT.clone(), cx);
            buffer.set_capability(language::Capability::ReadOnly, cx);
            buffer
        });
        Some(buffer)
    }
}

/// Converts a LaTeX math expression into readable Unicode mathematical notation.
pub fn render_latex_to_unicode(input: &str) -> String {
    let stripped = strip_math_delimiters(input.trim());
    let mut parser = LatexParser::new(stripped);
    let rendered = parser.parse_until(None);
    collapse_extra_spaces(&rendered)
}

/// Preprocesses Markdown text so `$...$` and `$$...$$` math spans render as
/// clean Unicode mathematical notation while leaving fenced and inline code untouched.
pub fn preprocess_markdown_math(markdown: &str) -> String {
    let mut out = String::with_capacity(markdown.len());
    let lines: Vec<&str> = markdown.split_inclusive('\n').collect();
    let mut in_fence: Option<(char, usize)> = None;
    let mut in_display_math = false;
    let mut display_math_buf = String::new();

    for line in lines {
        let trimmed_start = line.trim_start();

        if !in_display_math {
            if let Some((fence_char, fence_len)) = in_fence {
                out.push_str(line);
                if trimmed_start
                    .chars()
                    .take_while(|&c| c == fence_char)
                    .count()
                    >= fence_len
                    && trimmed_start.trim_matches(fence_char).trim().is_empty()
                {
                    in_fence = None;
                }
                continue;
            }

            if let Some(fence) = detect_code_fence(trimmed_start) {
                in_fence = Some(fence);
                out.push_str(line);
                continue;
            }
        }

        if in_display_math {
            if let Some(end_idx) = line.find("$$") {
                display_math_buf.push_str(&line[..end_idx]);
                let rendered = render_latex_to_unicode(&display_math_buf);
                push_display_math_block(&mut out, &rendered);
                display_math_buf.clear();
                in_display_math = false;
                let rest = &line[end_idx + 2..];
                if !rest.trim().is_empty() {
                    out.push_str(&replace_inline_math_in_line(rest));
                }
            } else {
                display_math_buf.push_str(line);
            }
            continue;
        }

        // Single-line display math `$$ ... $$`
        let trimmed = line.trim();
        if let Some(after_open) = trimmed.strip_prefix("$$") {
            if let Some(close_idx) = after_open.find("$$") {
                let math_content = &after_open[..close_idx];
                let rendered = render_latex_to_unicode(math_content);
                push_display_math_block(&mut out, &rendered);
                continue;
            } else {
                in_display_math = true;
                display_math_buf.clear();
                display_math_buf.push_str(after_open);
                display_math_buf.push('\n');
                continue;
            }
        }

        out.push_str(&replace_inline_math_in_line(line));
    }

    if in_display_math {
        // Unclosed `$$`: preserve original text
        out.push_str("$$");
        out.push_str(&display_math_buf);
    }

    out
}

fn push_display_math_block(out: &mut String, rendered: &str) {
    for line in rendered.lines() {
        out.push_str("> **");
        out.push_str(line);
        out.push_str("**\n");
    }
    if rendered.is_empty() {
        out.push('\n');
    }
}

fn detect_code_fence(trimmed_start: &str) -> Option<(char, usize)> {
    let first = trimmed_start.chars().next()?;
    if first == '`' || first == '~' {
        let count = trimmed_start.chars().take_while(|&c| c == first).count();
        if count >= 3 {
            return Some((first, count));
        }
    }
    None
}

fn replace_inline_math_in_line(line: &str) -> String {
    let bytes = line.as_bytes();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;

    while i < bytes.len() {
        // Preserve inline code spans verbatim
        if bytes[i] == b'`' {
            let start = i;
            let ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            i += ticks;
            let mut closed = false;
            while i < bytes.len() {
                if bytes[i] == b'`' {
                    let close_ticks = bytes[i..].iter().take_while(|&&b| b == b'`').count();
                    i += close_ticks;
                    if close_ticks == ticks {
                        closed = true;
                        break;
                    }
                } else {
                    i += 1;
                }
            }
            if !closed {
                i = bytes.len();
            }
            out.push_str(&line[start..i]);
            continue;
        }

        // Preserve escaped dollar signs `\$`
        if bytes[i] == b'\\' && i + 1 < bytes.len() && bytes[i + 1] == b'$' {
            out.push_str(r"\$");
            i += 2;
            continue;
        }

        // Inline display math `$$...$$`
        if bytes[i] == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'$' {
            if let Some(rel_end) = line[i + 2..].find("$$") {
                let expr = &line[i + 2..i + 2 + rel_end];
                if !expr.trim().is_empty() {
                    out.push_str(&render_latex_to_unicode(expr));
                    i = i + 2 + rel_end + 2;
                    continue;
                }
            }
        }

        // Inline math `$...$` (skip `$ ` and currency like `$5`)
        if bytes[i] == b'$' {
            let next_byte = bytes.get(i + 1).copied();
            if let Some(next) = next_byte
                && next != b'$'
                && !next.is_ascii_whitespace()
                && let Some(close_offset) = find_closing_inline_dollar(&line[i + 1..])
            {
                let expr = &line[i + 1..i + 1 + close_offset];
                if looks_like_math(expr) {
                    out.push_str(&render_latex_to_unicode(expr));
                    i = i + 1 + close_offset + 1;
                    continue;
                }
            }
        }

        let ch = line[i..].chars().next().unwrap_or(' ');
        out.push(ch);
        i += ch.len_utf8();
    }

    out
}

fn find_closing_inline_dollar(slice: &str) -> Option<usize> {
    let bytes = slice.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == b'$' {
            // Closing `$` cannot be preceded by whitespace
            if i > 0 && !bytes[i - 1].is_ascii_whitespace() {
                return Some(i);
            }
            return None;
        }
        if bytes[i] == b'\n' {
            return None;
        }
        i += 1;
    }
    None
}

fn looks_like_math(expr: &str) -> bool {
    let trimmed = expr.trim();
    if trimmed.is_empty() {
        return false;
    }
    // Avoid treating currency ranges like "$5 and $10" as math when it starts
    // with digits followed by spaces and words with no LaTeX operators.
    if trimmed.starts_with(|c: char| c.is_ascii_digit())
        && trimmed.contains(' ')
        && !trimmed.contains('\\')
        && !trimmed.contains('^')
        && !trimmed.contains('_')
        && !trimmed.contains('=')
        && !trimmed.contains('+')
        && !trimmed.contains('*')
    {
        return false;
    }
    true
}

fn strip_math_delimiters(input: &str) -> &str {
    let mut s = input.trim();
    if let Some(inner) = s.strip_prefix("$$").and_then(|s| s.strip_suffix("$$")) {
        s = inner.trim();
    } else if let Some(inner) = s.strip_prefix('$').and_then(|s| s.strip_suffix('$')) {
        s = inner.trim();
    } else if let Some(inner) = s.strip_prefix(r"\[").and_then(|s| s.strip_suffix(r"\]")) {
        s = inner.trim();
    } else if let Some(inner) = s.strip_prefix(r"\(").and_then(|s| s.strip_suffix(r"\)")) {
        s = inner.trim();
    }
    s
}

struct LatexParser<'a> {
    input: &'a str,
    pos: usize,
}

impl<'a> LatexParser<'a> {
    fn new(input: &'a str) -> Self {
        Self { input, pos: 0 }
    }

    fn peek(&self) -> Option<char> {
        self.input[self.pos..].chars().next()
    }

    fn next_char(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    fn skip_whitespace(&mut self) {
        while let Some(ch) = self.peek() {
            if ch.is_whitespace() {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
    }

    fn parse_until(&mut self, stop: Option<char>) -> String {
        let mut out = String::new();
        while let Some(ch) = self.peek() {
            if stop == Some(ch) {
                self.pos += ch.len_utf8();
                break;
            }
            match ch {
                '\\' => {
                    self.pos += 1;
                    self.parse_command(&mut out);
                }
                '{' => {
                    self.pos += 1;
                    let group = self.parse_until(Some('}'));
                    out.push_str(&group);
                }
                '}' => {
                    self.pos += 1;
                }
                '^' => {
                    self.pos += 1;
                    let arg = self.parse_script_arg();
                    out.push_str(&to_superscript(&arg));
                }
                '_' => {
                    self.pos += 1;
                    let arg = self.parse_script_arg();
                    out.push_str(&to_subscript(&arg));
                }
                '&' => {
                    self.pos += 1;
                    out.push_str("  ");
                }
                '~' => {
                    self.pos += 1;
                    out.push(' ');
                }
                _ => {
                    self.pos += ch.len_utf8();
                    out.push(ch);
                }
            }
        }
        out
    }

    fn parse_group_or_token(&mut self) -> String {
        self.skip_whitespace();
        match self.peek() {
            Some('{') => {
                self.pos += 1;
                self.parse_until(Some('}'))
            }
            Some('\\') => {
                self.pos += 1;
                let mut buf = String::new();
                self.parse_command(&mut buf);
                buf
            }
            Some(ch) => {
                self.pos += ch.len_utf8();
                ch.to_string()
            }
            None => String::new(),
        }
    }

    fn parse_script_arg(&mut self) -> String {
        self.parse_group_or_token()
    }

    fn parse_optional_bracket_arg(&mut self) -> Option<String> {
        self.skip_whitespace();
        if self.peek() == Some('[') {
            self.pos += 1;
            Some(self.parse_until(Some(']')))
        } else {
            None
        }
    }

    fn parse_command(&mut self, out: &mut String) {
        let Some(first) = self.peek() else {
            return;
        };

        if !first.is_ascii_alphabetic() {
            self.pos += first.len_utf8();
            match first {
                '\\' => out.push('\n'),
                ',' | ';' | ':' | ' ' => out.push(' '),
                '!' => {}
                '{' | '}' | '%' | '$' | '#' | '&' | '_' => out.push(first),
                '|' => out.push('‖'),
                _ => out.push(first),
            }
            return;
        }

        let start = self.pos;
        while let Some(ch) = self.peek() {
            if ch.is_ascii_alphabetic() {
                self.pos += ch.len_utf8();
            } else {
                break;
            }
        }
        let cmd = &self.input[start..self.pos];

        match cmd {
            "frac" | "dfrac" | "tfrac" | "cfrac" => {
                let num = self.parse_group_or_token();
                let den = self.parse_group_or_token();
                let num = num.trim();
                let den = den.trim();
                let num_simple = num.chars().count() <= 2 && !num.contains(' ');
                let den_simple = den.chars().count() <= 2 && !den.contains(' ');
                if num_simple && den_simple {
                    out.push_str(&format!("{num}/{den}"));
                } else if num_simple {
                    out.push_str(&format!("{num}/({den})"));
                } else if den_simple {
                    out.push_str(&format!("({num})/{den}"));
                } else {
                    out.push_str(&format!("({num})/({den})"));
                }
            }
            "sqrt" => {
                let root = self.parse_optional_bracket_arg();
                let arg = self.parse_group_or_token();
                if let Some(n) = root {
                    out.push_str(&to_superscript(n.trim()));
                }
                let trimmed = arg.trim();
                if trimmed.chars().count() == 1 {
                    out.push('√');
                    out.push_str(trimmed);
                } else {
                    out.push_str(&format!("√({trimmed})"));
                }
            }
            "text" | "textrm" | "textit" | "textbf" | "mathrm" | "mathbf" | "mathit" | "mathsf"
            | "mathtt" | "mathcal" | "mathfrak" | "boldsymbol" | "operatorname" | "mbox" => {
                let arg = self.parse_group_or_token();
                out.push_str(&arg);
            }
            "mathbb" => {
                let arg = self.parse_group_or_token();
                for ch in arg.chars() {
                    out.push(blackboard_bold(ch));
                }
            }
            "hat" | "widehat" => {
                let arg = self.parse_group_or_token();
                push_combining(out, &arg, '\u{0302}');
            }
            "bar" | "overline" => {
                let arg = self.parse_group_or_token();
                push_combining(out, &arg, '\u{0304}');
            }
            "vec" | "overrightarrow" => {
                let arg = self.parse_group_or_token();
                push_combining(out, &arg, '\u{20D7}');
            }
            "tilde" | "widetilde" => {
                let arg = self.parse_group_or_token();
                push_combining(out, &arg, '\u{0303}');
            }
            "dot" => {
                let arg = self.parse_group_or_token();
                push_combining(out, &arg, '\u{0307}');
            }
            "ddot" => {
                let arg = self.parse_group_or_token();
                push_combining(out, &arg, '\u{0308}');
            }
            "begin" => {
                let env = self.parse_group_or_token();
                match env.trim() {
                    "pmatrix" => out.push('('),
                    "bmatrix" => out.push('['),
                    "Bmatrix" => out.push('{'),
                    "vmatrix" => out.push('|'),
                    "Vmatrix" => out.push('‖'),
                    "cases" => out.push_str("{ "),
                    _ => {}
                }
            }
            "end" => {
                let env = self.parse_group_or_token();
                match env.trim() {
                    "pmatrix" => out.push(')'),
                    "bmatrix" => out.push(']'),
                    "Bmatrix" => out.push('}'),
                    "vmatrix" => out.push('|'),
                    "Vmatrix" => out.push('‖'),
                    _ => {}
                }
            }
            "left" | "right" | "big" | "Big" | "bigg" | "Bigg" | "bigl" | "bigr" | "Bigl"
            | "Bigr" | "displaystyle" | "textstyle" | "scriptstyle" | "limits" | "nolimits"
            | "nonumber" | "notag" => {
                // Sizing/layout directives: drop cleanly; handle `\left.` / `\right.` invisible delimiter
                self.skip_whitespace();
                if self.peek() == Some('.') {
                    self.next_char();
                }
            }
            "quad" => out.push_str("  "),
            "qquad" => out.push_str("    "),
            "hspace" | "vspace" | "label" | "tag" => {
                let _ = self.parse_group_or_token();
            }
            "binom" | "dbinom" | "tbinom" => {
                let n = self.parse_group_or_token();
                let k = self.parse_group_or_token();
                out.push_str(&format!("C({}, {})", n.trim(), k.trim()));
            }
            _ => {
                if let Some(symbol) = lookup_latex_symbol(cmd) {
                    out.push_str(symbol);
                } else {
                    out.push_str(cmd);
                }
            }
        }
    }
}

fn push_combining(out: &mut String, arg: &str, combining: char) {
    let trimmed = arg.trim();
    if let Some(ch) = trimmed.chars().next()
        && trimmed.chars().count() == 1
    {
        out.push(ch);
        out.push(combining);
    } else {
        out.push_str(trimmed);
        out.push(combining);
    }
}

fn blackboard_bold(ch: char) -> char {
    match ch {
        'C' => 'ℂ',
        'E' => '𝔼',
        'H' => 'ℍ',
        'N' => 'ℕ',
        'P' => 'ℙ',
        'Q' => 'ℚ',
        'R' => 'ℝ',
        'Z' => 'ℤ',
        other => other,
    }
}

fn to_superscript(s: &str) -> String {
    let trimmed = s.trim();
    let mut converted = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        if let Some(sup) = match ch {
            '0' => Some('⁰'),
            '1' => Some('¹'),
            '2' => Some('²'),
            '3' => Some('³'),
            '4' => Some('⁴'),
            '5' => Some('⁵'),
            '6' => Some('⁶'),
            '7' => Some('⁷'),
            '8' => Some('⁸'),
            '9' => Some('⁹'),
            '+' => Some('⁺'),
            '-' => Some('⁻'),
            '=' => Some('⁼'),
            '(' => Some('⁽'),
            ')' => Some('⁾'),
            'n' => Some('ⁿ'),
            'i' => Some('ⁱ'),
            'T' => Some('ᵀ'),
            ' ' => Some(' '),
            _ => None,
        } {
            converted.push(sup);
        } else {
            return if trimmed.chars().count() == 1 {
                format!("^{trimmed}")
            } else {
                format!("^({trimmed})")
            };
        }
    }
    converted
}

fn to_subscript(s: &str) -> String {
    let trimmed = s.trim();
    let mut converted = String::with_capacity(trimmed.len());
    for ch in trimmed.chars() {
        if let Some(sub) = match ch {
            '0' => Some('₀'),
            '1' => Some('₁'),
            '2' => Some('₂'),
            '3' => Some('₃'),
            '4' => Some('₄'),
            '5' => Some('₅'),
            '6' => Some('₆'),
            '7' => Some('₇'),
            '8' => Some('₈'),
            '9' => Some('₉'),
            '+' => Some('₊'),
            '-' => Some('₋'),
            '=' => Some('₌'),
            '(' => Some('₍'),
            ')' => Some('₎'),
            'a' => Some('ₐ'),
            'e' => Some('ₑ'),
            'h' => Some('ₕ'),
            'i' => Some('ᵢ'),
            'j' => Some('ⱼ'),
            'k' => Some('ₖ'),
            'l' => Some('ₗ'),
            'm' => Some('ₘ'),
            'n' => Some('ₙ'),
            'o' => Some('ₒ'),
            'p' => Some('ₚ'),
            'r' => Some('ᵣ'),
            's' => Some('ₛ'),
            't' => Some('ₜ'),
            'u' => Some('ᵤ'),
            'v' => Some('ᵥ'),
            'x' => Some('ₓ'),
            ' ' => Some(' '),
            _ => None,
        } {
            converted.push(sub);
        } else {
            return if trimmed.chars().count() == 1 {
                format!("_{trimmed}")
            } else {
                format!("_({trimmed})")
            };
        }
    }
    converted
}

fn lookup_latex_symbol(cmd: &str) -> Option<&'static str> {
    Some(match cmd {
        // Lowercase Greek
        "alpha" => "α",
        "beta" => "β",
        "gamma" => "γ",
        "delta" => "δ",
        "epsilon" => "ϵ",
        "varepsilon" => "ε",
        "zeta" => "ζ",
        "eta" => "η",
        "theta" => "θ",
        "vartheta" => "ϑ",
        "iota" => "ι",
        "kappa" => "κ",
        "lambda" => "λ",
        "mu" => "μ",
        "nu" => "ν",
        "xi" => "ξ",
        "pi" => "π",
        "varpi" => "ϖ",
        "rho" => "ρ",
        "varrho" => "ϱ",
        "sigma" => "σ",
        "varsigma" => "ς",
        "tau" => "τ",
        "upsilon" => "υ",
        "phi" => "ϕ",
        "varphi" => "φ",
        "chi" => "χ",
        "psi" => "ψ",
        "omega" => "ω",
        // Uppercase Greek
        "Gamma" => "Γ",
        "Delta" => "Δ",
        "Theta" => "Θ",
        "Lambda" => "Λ",
        "Xi" => "Ξ",
        "Pi" => "Π",
        "Sigma" => "Σ",
        "Upsilon" => "Υ",
        "Phi" => "Φ",
        "Psi" => "Ψ",
        "Omega" => "Ω",
        // Calculus & big operators
        "sum" => "∑",
        "prod" => "∏",
        "coprod" => "∐",
        "int" => "∫",
        "iint" => "∬",
        "iiint" => "∭",
        "oint" => "∮",
        "partial" => "∂",
        "nabla" => "∇",
        "infty" => "∞",
        // Binary ops & relations
        "pm" => "±",
        "mp" => "∓",
        "times" => "×",
        "div" => "÷",
        "cdot" => "·",
        "cdots" => "⋯",
        "ldots" | "dots" => "…",
        "vdots" => "⋮",
        "ddots" => "⋱",
        "circ" => "∘",
        "bullet" => "•",
        "ast" => "∗",
        "star" => "⋆",
        "oplus" => "⊕",
        "otimes" => "⊗",
        "odot" => "⊙",
        "leq" | "le" => "≤",
        "geq" | "ge" => "≥",
        "neq" | "ne" => "≠",
        "approx" => "≈",
        "equiv" => "≡",
        "sim" => "∼",
        "simeq" => "≃",
        "cong" => "≅",
        "propto" => "∝",
        "ll" => "≪",
        "gg" => "≫",
        "in" => "∈",
        "notin" => "∉",
        "ni" => "∋",
        "subset" => "⊂",
        "subseteq" => "⊆",
        "supset" => "⊃",
        "supseteq" => "⊇",
        "cup" | "bigcup" => "∪",
        "cap" | "bigcap" => "∩",
        "setminus" => "∖",
        "emptyset" | "varnothing" => "∅",
        "forall" => "∀",
        "exists" => "∃",
        "nexists" => "∄",
        "neg" | "lnot" => "¬",
        "land" | "wedge" => "∧",
        "lor" | "vee" => "∨",
        "implies" | "Rightarrow" => "⇒",
        "Leftarrow" => "⇐",
        "iff" | "Leftrightarrow" => "⇔",
        "to" | "rightarrow" => "→",
        "leftarrow" | "gets" => "←",
        "leftrightarrow" => "↔",
        "mapsto" => "↦",
        "uparrow" => "↑",
        "downarrow" => "↓",
        "perp" => "⊥",
        "parallel" => "∥",
        "angle" => "∠",
        "degree" => "°",
        "prime" => "′",
        "dagger" => "†",
        "hbar" => "ℏ",
        "ell" => "ℓ",
        "Re" => "ℜ",
        "Im" => "ℑ",
        "aleph" => "ℵ",
        "langle" => "⟨",
        "rangle" => "⟩",
        "lfloor" => "⌊",
        "rfloor" => "⌋",
        "lceil" => "⌈",
        "rceil" => "⌉",
        "mid" => "∣",
        // Common standard math functions
        "sin" => "sin",
        "cos" => "cos",
        "tan" => "tan",
        "cot" => "cot",
        "sec" => "sec",
        "csc" => "csc",
        "arcsin" => "arcsin",
        "arccos" => "arccos",
        "arctan" => "arctan",
        "sinh" => "sinh",
        "cosh" => "cosh",
        "tanh" => "tanh",
        "exp" => "exp",
        "log" => "log",
        "ln" => "ln",
        "lim" => "lim",
        "sup" => "sup",
        "inf" => "inf",
        "min" => "min",
        "max" => "max",
        "arg" => "arg",
        "det" => "det",
        "dim" => "dim",
        "ker" => "ker",
        "Pr" => "Pr",
        _ => return None,
    })
}

fn collapse_extra_spaces(input: &str) -> String {
    input
        .lines()
        .map(|line| {
            let mut result = String::with_capacity(line.len());
            let mut prev_space = false;
            for ch in line.trim().chars() {
                if ch == ' ' {
                    if !prev_space {
                        result.push(ch);
                    }
                    prev_space = true;
                } else {
                    result.push(ch);
                    prev_space = false;
                }
            }
            result
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_render_latex_to_unicode_equations() {
        assert_eq!(render_latex_to_unicode(r"$$E = mc^2$$"), "E = mc²");
        assert_eq!(
            render_latex_to_unicode(r"\sum_{i=1}^{n} \alpha_i x_i \leq \infty"),
            "∑ᵢ₌₁ⁿ αᵢ xᵢ ≤ ∞"
        );
        assert_eq!(
            render_latex_to_unicode(r"\frac{\partial L}{\partial \theta} = 0"),
            "(∂ L)/(∂ θ) = 0"
        );
        assert_eq!(
            render_latex_to_unicode(r"\forall x \in \mathbb{R}, \sqrt{x^2} \geq 0"),
            "∀ x ∈ ℝ, √(x²) ≥ 0"
        );
    }

    #[test]
    fn test_preprocess_markdown_math_preserves_code_and_currency() {
        let md = "Energy is $E = mc^2$ and cost is $5 and $10.\n\n```python\nx = \"$alpha$\"\n```\n\n$$\\int_0^1 x^2 dx = \\frac{1}{3}$$\n";
        let processed = preprocess_markdown_math(md);
        assert!(processed.contains("Energy is E = mc²"));
        assert!(processed.contains("$5 and $10"));
        assert!(processed.contains("\"$alpha$\""));
        assert!(processed.contains("∫₀¹ x² dx = 1/3"));
    }
}
