//! Shared by the driver, generated Rust programs and the ELF error table.
//! No runtime dependency or source-file access. Locations count Unicode scalars.
pub fn quote(s: &str) -> String {
    let mut out = String::new();
    write_quoted(&mut out, s).unwrap();
    out
}

pub(crate) fn write_quoted(out: &mut impl std::fmt::Write, s: &str) -> std::fmt::Result {
    out.write_char('"')?;
    for c in s.chars() {
        match c {
            '"' => out.write_str("\\\"")?,
            '\\' => out.write_str("\\\\")?,
            c if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') => {
                write!(out, "\\u{:04x}", c as u32)?;
            }
            c => out.write_char(c)?,
        }
    }
    out.write_char('"')
}

// Match whole messages, not substrings of user-supplied identifiers or paths.
pub(crate) fn classify(message: &str) -> (&'static str, Option<&'static str>) {
    let (code, hint) = match message {
        "i32 overflow" => (
            "JX1001",
            "Check the operands and intermediate results against -2147483648..2147483647.",
        ),
        "remainder by zero" => ("JX1002", "Check that the right operand of % is nonzero."),
        "shift count must be in 0..31" => ("JX1003", "Use a shift count from 0 through 31."),
        "index out of bounds" => ("JX1004", "Check that 0 <= index < length at this access."),
        "call depth exceeded" => ("JX1005", "Check the recursion base case or use a loop."),
        "i64 overflow" => (
            "JX1006",
            "Check the operands and intermediate results against the signed 64-bit range.",
        ),
        "shift count must be in 0..63" => ("JX1007", "Use a shift count from 0 through 63."),
        "expected an in-range i64 integer" => (
            "JX1008",
            "Use an integer-valued finite number within the signed 64-bit range.",
        ),
        "unsupported JX backend operator '/'" => (
            "JX2001",
            "Division returns a floating-point value. Run this source with the VM.",
        ),
        s if s.starts_with("unsupported JX backend ") => (
            "JX2002",
            "Use the VM or rewrite this operation for the scalar backend.",
        ),
        s if s.starts_with("unknown variable '")
            || s.starts_with("unknown or uninitialized local '") =>
        {
            (
                "JX2003",
                "Check the spelling, scope and imports of this name.",
            )
        }
        "expected ')' to close argument list" => {
            ("JX2004", "Close the call with ')' after the last argument.")
        }
        s if (s.starts_with("JX backend: expected ") || s.starts_with("strict AOT expected "))
            && s.contains(", got ") =>
        {
            (
                "JX2005",
                "Check the operand or return type against the expected type.",
            )
        }
        "unsupported operator '==='; use '=='" | "unsupported operator '!=='; use '!='" => (
            "JX2006",
            "Preview changes with jx fmt FILE.jx --migrate. Add --write to apply them.",
        ),
        s if s.starts_with("unknown method 'operator ") => (
            "JX2007",
            "Define this operator on the left operand's class. Operands are not swapped.",
        ),
        s if s.starts_with("cannot overload '")
            || s.starts_with("duplicate method 'operator ")
            || s.starts_with("operator requires ")
            || s.starts_with("operator must return ")
            || s.ends_with("after 'operator'") =>
        {
            (
                "JX2008",
                "Declare one class method per symbol (+ - * / %) with one required parameter and a return value.",
            )
        }
        "operator overloads are not allowed in updates or restricted borrow expressions" => (
            "JX2009",
            "Use an explicit binary expression outside the borrow, for example x = x + y.",
        ),
        s if s.starts_with("right operand of operator ") => (
            "JX2010",
            "Check the right operand against the operator parameter on the left operand's class.",
        ),
        "compareTo must return i32" | "unknown method 'compareTo'" => (
            "JX2011",
            "Define compareTo(rhs) on the left operand and return a negative, zero or positive i32.",
        ),
        s if s.starts_with("expected '") => (
            "JX2004",
            "Check the token here and the preceding delimiter.",
        ),
        _ => return ("JX0000", None),
    };
    (code, Some(hint))
}

// Split the invariant prefix from individual sites so a standalone ELF only
// stores the file name and reproduction steps once, even for large functions.
pub fn source(file: Option<&str>) -> String {
    format!("\"source\":{},", file.map_or_else(|| "null".into(), quote))
}

pub fn detail(pos: Option<(usize, usize)>, message: &str) -> String {
    let (code, hint) = classify(message);
    let coords = match pos {
        Some((line, col)) => format!("\"line\":{line},\"column\":{col}"),
        None => "\"line\":null,\"column\":null".into(),
    };
    format!(
        "{coords},\"code\":\"{code}\",\"message\":{},\"hint\":{}}}",
        quote(message),
        hint.map_or_else(|| "null".into(), quote)
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn json_strings_escape_controls_not_unicode_identifiers() {
        assert_eq!(
            super::quote("a\n\u{1b}\"\\\u{2028}甲"),
            r#""a\u000a\u001b\"\\\u2028甲""#
        );
    }
}
