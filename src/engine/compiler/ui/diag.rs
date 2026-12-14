//! Structured diagnostics (`PUI1xx`..`PUI8xx`) for the Perceus-UI dialect
//! (`docs/perceus-ui/programming-model.md#16-dialect-rules-and-diagnostic-codes`,
//! `docs/perceus-ui/implementation.md#210-diagnostics`).
#![allow(dead_code)]

use std::fmt;

/// Diagnostic kind (`docs/perceus-ui/design.md#53-errors-findings-and-notes`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UiDiagnosticKind {
    /// An error: the construct has no meaning; fails both permissive and strict builds.
    Error,
    /// A finding: the program is correct and runs, paying in copying/allocation/collection;
    /// listed as a warning in permissive builds and fails strict builds.
    Finding,
    /// A note: the program runs and something may behave unexpectedly (e.g. `PUI130`, `PUI301`,
    /// `PUI610`, `PUI730`, `PUI810`); never an error.
    Note,
}

impl UiDiagnosticKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Finding => "finding",
            Self::Note => "note",
        }
    }
}

/// Canonical diagnostic kind table (`docs/perceus-ui/programming-model.md#16-diagnostic-codes`).
#[must_use]
pub fn diagnostic_kind_for_code(code: &str) -> UiDiagnosticKind {
    match code {
        "PUI130" | "PUI301" | "PUI610" | "PUI730" | "PUI810" => UiDiagnosticKind::Note,
        "PUI101" | "PUI102" | "PUI103" | "PUI104" | "PUI105" | "PUI107" | "PUI110" | "PUI111"
        | "PUI120" | "PUI210" | "PUI212" | "PUI213" | "PUI310" | "PUI312" | "PUI502" | "PUI705"
        | "PUI801" | "PUI802" => UiDiagnosticKind::Finding,
        _ => UiDiagnosticKind::Error,
    }
}

/// Diagnostic severity level.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UiSeverity {
    Error,
    Warning,
    Note,
}

impl UiSeverity {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Note => "note",
        }
    }
}

/// Exact byte and 1-based line/column span in an original `.tsx` / `.ts` file.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct UiSpan {
    pub file: String,
    pub start_byte: usize,
    pub end_byte: usize,
    pub start_line: u32,
    pub start_col: u32,
    pub end_line: u32,
    pub end_col: u32,
}

impl UiSpan {
    #[must_use]
    pub fn from_bytes(file: impl Into<String>, source: &str, start: usize, end: usize) -> Self {
        let start = start.min(source.len());
        let end = end.max(start).min(source.len());
        let (start_line, start_col) = byte_to_line_col(source, start);
        let (end_line, end_col) = byte_to_line_col(source, end);
        Self {
            file: file.into(),
            start_byte: start,
            end_byte: end,
            start_line,
            start_col,
            end_line,
            end_col,
        }
    }

    #[must_use]
    pub fn point(file: impl Into<String>, line: u32, col: u32) -> Self {
        Self {
            file: file.into(),
            start_byte: 0,
            end_byte: 0,
            start_line: line.max(1),
            start_col: col.max(1),
            end_line: line.max(1),
            end_col: col.max(1),
        }
    }
}

/// Machine-applicable text replacement edit suggested by a diagnostic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiFixEdit {
    pub description: String,
    pub span: UiSpan,
    pub replacement: String,
}

/// Related source note attached to a primary diagnostic.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiRelatedSpan {
    pub message: String,
    pub span: UiSpan,
}

/// One structured Perceus-UI compiler diagnostic (`PUI1xx`..`PUI8xx` or `SYNTAX`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UiDiagnostic {
    pub code: String,
    pub kind: UiDiagnosticKind,
    pub severity: UiSeverity,
    pub span: UiSpan,
    pub message: String,
    pub suggestion: String,
    pub fix: Option<UiFixEdit>,
    pub related: Vec<UiRelatedSpan>,
    pub doc_url: String,
}

impl UiDiagnostic {
    /// Construct a diagnostic whose `kind` and `severity` follow `strict_mode` (`D17`).
    #[must_use]
    pub fn for_code(
        code: impl Into<String>,
        strict_mode: bool,
        span: UiSpan,
        message: impl Into<String>,
        suggestion: impl Into<String>,
    ) -> Self {
        let code = code.into();
        let kind = diagnostic_kind_for_code(&code);
        let severity = match kind {
            UiDiagnosticKind::Error => UiSeverity::Error,
            UiDiagnosticKind::Finding => {
                if strict_mode {
                    UiSeverity::Error
                } else {
                    UiSeverity::Warning
                }
            }
            UiDiagnosticKind::Note => UiSeverity::Note,
        };
        let doc_url = doc_url_for_code(&code).to_owned();
        Self {
            code,
            kind,
            severity,
            span,
            message: message.into(),
            suggestion: suggestion.into(),
            fix: None,
            related: Vec::new(),
            doc_url,
        }
    }

    #[must_use]
    pub fn error(
        code: impl Into<String>,
        span: UiSpan,
        message: impl Into<String>,
        suggestion: impl Into<String>,
    ) -> Self {
        let code = code.into();
        let doc_url = doc_url_for_code(&code).to_owned();
        Self {
            code,
            kind: UiDiagnosticKind::Error,
            severity: UiSeverity::Error,
            span,
            message: message.into(),
            suggestion: suggestion.into(),
            fix: None,
            related: Vec::new(),
            doc_url,
        }
    }

    #[must_use]
    pub fn warning(
        code: impl Into<String>,
        span: UiSpan,
        message: impl Into<String>,
        suggestion: impl Into<String>,
    ) -> Self {
        let code = code.into();
        let kind = diagnostic_kind_for_code(&code);
        let severity = if kind == UiDiagnosticKind::Note {
            UiSeverity::Note
        } else {
            UiSeverity::Warning
        };
        let doc_url = doc_url_for_code(&code).to_owned();
        Self {
            code,
            kind,
            severity,
            span,
            message: message.into(),
            suggestion: suggestion.into(),
            fix: None,
            related: Vec::new(),
            doc_url,
        }
    }

    #[must_use]
    pub fn note(
        code: impl Into<String>,
        span: UiSpan,
        message: impl Into<String>,
        suggestion: impl Into<String>,
    ) -> Self {
        let code = code.into();
        let doc_url = doc_url_for_code(&code).to_owned();
        Self {
            code,
            kind: UiDiagnosticKind::Note,
            severity: UiSeverity::Note,
            span,
            message: message.into(),
            suggestion: suggestion.into(),
            fix: None,
            related: Vec::new(),
            doc_url,
        }
    }

    #[must_use]
    pub fn with_fix(mut self, fix: UiFixEdit) -> Self {
        self.fix = Some(fix);
        self
    }

    #[must_use]
    pub fn with_related(mut self, span: UiSpan, message: impl Into<String>) -> Self {
        self.related.push(UiRelatedSpan {
            message: message.into(),
            span,
        });
        self
    }

    /// Serialize this diagnostic as deterministic machine-readable JSON (`qjsc ui check --json`).
    #[must_use]
    pub fn to_json(&self) -> String {
        let mut out = String::with_capacity(256);
        out.push_str("{\"code\":\"");
        push_json_escaped(&mut out, &self.code);
        out.push_str("\",\"kind\":\"");
        out.push_str(self.kind.as_str());
        out.push_str("\",\"severity\":\"");
        out.push_str(self.severity.as_str());
        out.push_str("\",\"span\":");
        push_span_json(&mut out, &self.span);
        out.push_str(",\"message\":\"");
        push_json_escaped(&mut out, &self.message);
        out.push_str("\",\"suggestion\":\"");
        push_json_escaped(&mut out, &self.suggestion);
        out.push_str("\",\"docUrl\":\"");
        push_json_escaped(&mut out, &self.doc_url);
        out.push_str("\",\"fix\":");
        match &self.fix {
            Some(fix) => {
                out.push_str("{\"description\":\"");
                push_json_escaped(&mut out, &fix.description);
                out.push_str("\",\"span\":");
                push_span_json(&mut out, &fix.span);
                out.push_str(",\"replacement\":\"");
                push_json_escaped(&mut out, &fix.replacement);
                out.push('}');
            }
            None => out.push_str("null"),
        }
        out.push_str(",\"related\":[");
        for (i, rel) in self.related.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str("{\"message\":\"");
            push_json_escaped(&mut out, &rel.message);
            out.push_str("\",\"span\":");
            push_span_json(&mut out, &rel.span);
            out.push('}');
        }
        out.push_str("]}");
        out
    }

    /// Format this diagnostic for humans with source snippet, caret range, and fix suggestion.
    #[must_use]
    pub fn format_human(&self, source: Option<&str>) -> String {
        let mut out = String::new();
        let _ = writeln_str(
            &mut out,
            &format!(
                "{}[{}]: {}",
                self.severity.as_str(),
                self.code,
                self.message
            ),
        );
        let _ = writeln_str(
            &mut out,
            &format!(
                "  --> {}:{}:{}",
                self.span.file, self.span.start_line, self.span.start_col
            ),
        );
        if let Some(src) = source
            && let Some(line_text) = nth_line(src, self.span.start_line)
        {
            let line_no = self.span.start_line.to_string();
            let pad = " ".repeat(line_no.len());
            let _ = writeln_str(&mut out, &format!("  {pad} |"));
            let _ = writeln_str(&mut out, &format!("  {line_no} | {line_text}"));
            let caret_offset = (self.span.start_col.saturating_sub(1)) as usize;
            let caret_len = if self.span.end_line == self.span.start_line
                && self.span.end_col > self.span.start_col
            {
                (self.span.end_col - self.span.start_col) as usize
            } else {
                1
            };
            let spaces = " ".repeat(caret_offset);
            let carets = "^".repeat(caret_len.max(1));
            let _ = writeln_str(&mut out, &format!("  {pad} | {spaces}{carets}"));
        }
        if !self.suggestion.is_empty() {
            let _ = writeln_str(&mut out, &format!("  = help: {}", self.suggestion));
        }
        if let Some(fix) = &self.fix {
            let _ = writeln_str(
                &mut out,
                &format!("  = fix ({}): `{}`", fix.description, fix.replacement),
            );
        }
        for rel in &self.related {
            let _ = writeln_str(
                &mut out,
                &format!(
                    "  = note ({}:{}:{}): {}",
                    rel.span.file, rel.span.start_line, rel.span.start_col, rel.message
                ),
            );
        }
        let _ = writeln_str(&mut out, &format!("  = docs: {}", self.doc_url));
        out
    }
}

impl fmt::Display for UiDiagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}[{}] {}:{}:{}: {} ({})",
            self.severity.as_str(),
            self.code,
            self.span.file,
            self.span.start_line,
            self.span.start_col,
            self.message,
            self.suggestion
        )
    }
}

fn writeln_str(out: &mut String, line: &str) -> Result<(), fmt::Error> {
    out.push_str(line);
    out.push('\n');
    Ok(())
}

fn nth_line(source: &str, one_based_line: u32) -> Option<&str> {
    let idx = usize::try_from(one_based_line.checked_sub(1)?).ok()?;
    source
        .split('\n')
        .nth(idx)
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
}

#[must_use]
pub fn byte_to_line_col(source: &str, byte_offset: usize) -> (u32, u32) {
    let clamped = byte_offset.min(source.len());
    let mut line = 1u32;
    let mut col = 1u32;
    let bytes = source.as_bytes();
    let mut i = 0usize;
    while i < clamped {
        let b = bytes[i];
        if b == b'\r' {
            if i + 1 < clamped && bytes[i + 1] == b'\n' {
                i += 2;
            } else {
                i += 1;
            }
            line += 1;
            col = 1;
        } else if b == b'\n' {
            i += 1;
            line += 1;
            col = 1;
        } else {
            // Advance one UTF-8 scalar
            let step = if b < 0x80 {
                1
            } else if b < 0xE0 {
                2
            } else if b < 0xF0 {
                3
            } else {
                4
            };
            i = (i + step).min(clamped);
            col += 1;
        }
    }
    (line, col)
}

#[must_use]
pub fn doc_url_for_code(diagnostic_code: &str) -> &'static str {
    if diagnostic_code.starts_with("PUI1") {
        "docs/perceus-ui/programming-model.md#3-the-model"
    } else if diagnostic_code.starts_with("PUI2") {
        "docs/perceus-ui/programming-model.md#4-transactions"
    } else if diagnostic_code.starts_with("PUI32") {
        "docs/perceus-ui/programming-model.md#9-local-transient-state"
    } else if diagnostic_code.starts_with("PUI3") {
        "docs/perceus-ui/programming-model.md#6-components-and-views"
    } else if diagnostic_code.starts_with("PUI4") {
        "docs/perceus-ui/programming-model.md#5-event-handlers-and-dispatch"
    } else if diagnostic_code.starts_with("PUI5") {
        "docs/perceus-ui/programming-model.md#13-styles"
    } else if diagnostic_code == "PUI610" {
        "docs/perceus-ui/programming-model.md#11-subscriptions"
    } else if diagnostic_code.starts_with("PUI6") {
        "docs/perceus-ui/programming-model.md#10-effects-ports-and-commands"
    } else if diagnostic_code.starts_with("PUI7") {
        "docs/perceus-ui/programming-model.md#2-modules-and-the-entry-point"
    } else if diagnostic_code.starts_with("PUI8") {
        "docs/perceus-ui/implementation.md#28-ownership-check"
    } else {
        "docs/perceus-ui/programming-model.md#16-diagnostic-codes"
    }
}

pub fn push_json_escaped(out: &mut String, s: &str) {
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
}

fn push_span_json(out: &mut String, span: &UiSpan) {
    use std::fmt::Write as _;
    out.push_str("{\"file\":\"");
    push_json_escaped(out, &span.file);
    let _ = write!(
        out,
        "\",\"startByte\":{},\"endByte\":{},\"startLine\":{},\"startCol\":{},\"endLine\":{},\"endCol\":{}}}",
        span.start_byte,
        span.end_byte,
        span.start_line,
        span.start_col,
        span.end_line,
        span.end_col
    );
}

/// Format a slice of diagnostics as a JSON array (`qjsc ui check --json`).
#[must_use]
pub fn diagnostics_to_json(diagnostics: &[UiDiagnostic]) -> String {
    let mut out = String::from("[");
    for (i, d) in diagnostics.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&d.to_json());
    }
    out.push(']');
    out
}

#[must_use]
pub fn has_errors(diagnostics: &[UiDiagnostic]) -> bool {
    diagnostics.iter().any(|d| d.severity == UiSeverity::Error)
}

#[must_use]
pub fn finding_count(diagnostics: &[UiDiagnostic]) -> usize {
    diagnostics
        .iter()
        .filter(|d| d.kind == UiDiagnosticKind::Finding)
        .count()
}

#[must_use]
pub fn has_findings(diagnostics: &[UiDiagnostic]) -> bool {
    diagnostics
        .iter()
        .any(|d| d.kind == UiDiagnosticKind::Finding)
}
