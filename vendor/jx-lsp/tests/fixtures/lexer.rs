//! Reference inputs for the first JX lexer. Keep the expected values independent of lex().

// Kind, decoded value, one-based start and exclusive end in Unicode scalars.
pub(crate) type TokenRow<'a> = (&'a str, &'a str, usize, usize, usize, usize);

pub(crate) const VALID: &[(&str, &[TokenRow<'_>])] = &[
    ("", &[("End", "", 1, 1, 1, 1)]),
    (
        "1..3",
        &[
            ("Number", "1", 1, 1, 1, 2),
            ("Symbol", "..", 1, 2, 1, 4),
            ("Number", "3", 1, 4, 1, 5),
            ("End", "", 1, 5, 1, 5),
        ],
    ),
    (
        "\t //甲🙂\r\n/*one\r二*/\u{2028}\u{2029} ",
        &[("End", "", 5, 2, 5, 2)],
    ),
    (
        "print(\"甲\")\nprint(\"乙\")\n",
        &[
            ("Word", "print", 1, 1, 1, 6),
            ("Symbol", "(", 1, 6, 1, 7),
            ("Text", "甲", 1, 7, 1, 10),
            ("Symbol", ")", 1, 10, 1, 11),
            ("Word", "print", 2, 1, 2, 6),
            ("Symbol", "(", 2, 6, 2, 7),
            ("Text", "乙", 2, 7, 2, 10),
            ("Symbol", ")", 2, 10, 2, 11),
            ("End", "", 3, 1, 3, 1),
        ],
    ),
    (
        "_a9=$b2\t/*🌕*/1_02..3 // x\r\n'甲🙂e\u{301}\\n'!=0",
        &[
            ("Word", "_a9", 1, 1, 1, 4),
            ("Symbol", "=", 1, 4, 1, 5),
            ("Word", "$b2", 1, 5, 1, 8),
            ("Number", "102", 1, 14, 1, 18),
            ("Symbol", "..", 1, 18, 1, 20),
            ("Number", "3", 1, 20, 1, 21),
            ("Text", "甲🙂e\u{301}\n", 2, 1, 2, 9),
            ("Symbol", "!=", 2, 9, 2, 11),
            ("Number", "0", 2, 11, 2, 12),
            ("End", "", 2, 12, 2, 12),
        ],
    ),
    (
        "[{},:];\r+ - * / == ...",
        &[
            ("Symbol", "[", 1, 1, 1, 2),
            ("Symbol", "{", 1, 2, 1, 3),
            ("Symbol", "}", 1, 3, 1, 4),
            ("Symbol", ",", 1, 4, 1, 5),
            ("Symbol", ":", 1, 5, 1, 6),
            ("Symbol", "]", 1, 6, 1, 7),
            ("Symbol", ";", 1, 7, 1, 8),
            ("Symbol", "+", 2, 1, 2, 2),
            ("Symbol", "-", 2, 3, 2, 4),
            ("Symbol", "*", 2, 5, 2, 6),
            ("Symbol", "/", 2, 7, 2, 8),
            ("Symbol", "==", 2, 9, 2, 11),
            ("Symbol", "...", 2, 12, 2, 15),
            ("End", "", 2, 15, 2, 15),
        ],
    ),
    (
        "//x\u{2028}\"x\u{2029}y\"",
        &[("Text", "x\u{2029}y", 2, 1, 3, 3), ("End", "", 3, 3, 3, 3)],
    ),
    (
        r#""\n\t\r\"\'\\""#,
        &[
            ("Text", "\n\t\r\"'\\", 1, 1, 1, 15),
            ("End", "", 1, 15, 1, 15),
        ],
    ),
];

// Source, first error position, full message and REPL continuation flag.
pub(crate) const INVALID: &[(&str, usize, usize, &str, bool)] = &[
    (
        "\t1__0 🙂",
        1,
        3,
        "numeric separator must be between digits",
        false,
    ),
    (
        "x\r\n 2_",
        2,
        3,
        "numeric separator must be between digits",
        false,
    ),
    ("x\r '\\q'", 2, 2, "invalid string escape", false),
    ("  \"甲", 1, 3, "unterminated string", false),
    ("x\r\n \"未\n\"", 2, 2, "unterminated string", false),
    ("a / /*x", 1, 5, "unterminated block comment", true),
    ("'甲'🙂", 1, 4, "unexpected character '🙂'", false),
    ("1===2", 1, 2, "unsupported operator '==='; use '=='", false),
    ("1!==2", 1, 2, "unsupported operator '!=='; use '!='", false),
];
