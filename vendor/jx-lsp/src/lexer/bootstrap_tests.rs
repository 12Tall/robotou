use super::{Kind, lex};

#[path = "../../tests/fixtures/lexer.rs"]
mod fixtures;
use fixtures::{INVALID, VALID};

#[test]
fn tokens_match_reference() {
    for &(source, expected) in VALID {
        let tokens = lex(source).unwrap();
        assert_eq!(tokens.len(), expected.len(), "{source:?}");
        for (token, row) in tokens.iter().zip(expected) {
            let (kind, value) = match &token.kind {
                Kind::Word(s) => ("Word", s.as_str()),
                Kind::Number(s) => ("Number", s.as_str()),
                Kind::Text(s) => ("Text", s.as_str()),
                Kind::Symbol(s) => ("Symbol", *s),
                Kind::End => ("End", ""),
                other => panic!("outside bootstrap subset: {other:?} in {source:?}"),
            };
            let start = token.pos;
            let actual = (
                kind,
                value,
                start.line,
                start.col,
                token.end_line,
                token.end_col,
            );
            assert_eq!(actual, *row, "{source:?}");
        }
    }
}

#[test]
fn first_error_matches_reference() {
    for &(source, line, col, message, incomplete) in INVALID {
        let error = lex(source).unwrap_err();
        assert_eq!((error.pos.line, error.pos.col), (line, col), "{source:?}");
        assert_eq!(error.message, message, "{source:?}");
        assert_eq!(error.incomplete, incomplete, "{source:?}");
    }
}
