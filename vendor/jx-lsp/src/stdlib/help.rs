//! Help for every export of the standard modules, shared by the REPL and
//! jx-lsp. Tests compare the names and parameters with the registry and run
//! each example as `.help NAME` shows it.
use super::{StandardModule, lookup};
use std::ops::Range;

pub(crate) struct Entry {
    pub name: &'static str,
    /// Everything after the name. As in JX, an f64 also takes an i32. `number`
    /// stands for the types that the text lists. A result `x, err` must be bound as a pair.
    /// Empty when the declaration in the embedded source says it all.
    signature: &'static str,
    pub text: &'static str,
    /// Runs after the import of this name.
    example: &'static str,
    /// What the example prints, or empty when that varies.
    output: &'static str,
}

const fn h(
    name: &'static str,
    signature: &'static str,
    text: &'static str,
    example: &'static str,
    output: &'static str,
) -> Entry {
    Entry {
        name,
        signature,
        text,
        example,
        output,
    }
}

/// The standard modules in order, for lookup by name.
/// These tables are static: each user of a const would get its own copy.
pub(crate) static MODULES: &[(&str, &[Entry])] = &[
    ("std.ascii", ASCII),
    ("std.bytes", BYTES),
    ("std.collections", COLLECTIONS),
    ("std.compare", COMPARE),
    ("std.compress", COMPRESS),
    ("std.crypto", CRYPTO),
    ("std.db", DB),
    ("std.device", DEVICE),
    ("std.fs", FS),
    ("std.io", IO),
    ("std.json", JSON),
    ("std.log", LOG),
    ("std.math", MATH),
    ("std.modbus", MODBUS),
    ("std.net", NET),
    ("std.numeric", NUMERIC),
    ("std.os", OS),
    ("std.path", PATH),
    ("std.process", PROCESS),
    ("std.random", RANDOM),
    ("std.regex", REGEX),
    ("std.resource", RESOURCE),
    ("std.string", STRING),
    ("std.task", TASK),
    ("std.time", TIME),
    ("std.tui", TUI),
    ("std.unicode", UNICODE),
];

pub(crate) fn module(path: &str) -> Option<&'static [Entry]> {
    MODULES.iter().find(|m| m.0 == path).map(|m| m.1)
}

pub(crate) fn find(path: &str, name: &str) -> Option<&'static Entry> {
    module(path)?.iter().find(|e| e.name == name)
}

/// Every module that exports `name`, with its entry.
pub(crate) fn named(name: &str) -> impl Iterator<Item = (&'static str, &'static Entry)> {
    MODULES
        .iter()
        .flat_map(|&(path, entries)| entries.iter().map(move |e| (path, e)))
        .filter(move |(_, e)| e.name == name)
}

/// The byte range of each parameter in a signature on one line.
pub(crate) fn parameters(label: &str) -> Vec<Range<usize>> {
    let Some(open) = label.find('(') else {
        return vec![];
    };
    let (mut found, mut depth, mut start) = (vec![], 0, open + 1);
    for (i, c) in label.char_indices().skip_while(|&(i, _)| i <= open) {
        match c {
            ')' if depth == 0 => {
                if start < i {
                    found.push(start..i);
                }
                break;
            }
            '(' | '[' | '<' => depth += 1,
            ')' | ']' | '>' => depth -= 1,
            ',' if depth == 0 => {
                found.push(start..i);
                start = i + 2; // Skip the space too.
            }
            _ => {}
        }
    }
    found
}

/// The public methods of a collection for these type arguments, such as
/// `push(value: i32): i32`. Its source keeps each signature on one line.
pub(crate) fn methods(class: &str, types: &[&str]) -> Option<Vec<String>> {
    let replace = |word: &str| {
        let i = match word {
            "T" | "K" => 0,
            "V" => 1,
            _ => return word.to_owned(),
        };
        types.get(i).map_or(word, |t| *t).to_owned()
    };
    let source = crate::syntax::collection_source(class)?;
    let methods = source.lines().filter_map(|line| {
        let line = line.strip_prefix("    ")?;
        let name = line.starts_with(|c: char| c.is_ascii_lowercase());
        let method = line[..line.find('(')?].chars().all(char::is_alphanumeric);
        let line = line
            .split_once(" =>")
            .or_else(|| line.split_once(" {"))
            .filter(|_| name && method)?
            .0;
        let words = line.split_inclusive(|c: char| !c.is_alphanumeric());
        Some(
            words
                .map(|part| {
                    let word = part.trim_end_matches(|c: char| !c.is_alphanumeric());
                    replace(word) + &part[word.len()..]
                })
                .collect(),
        )
    });
    Some(methods.collect())
}

impl Entry {
    /// Written in JX, so that its arguments can be given by name.
    pub fn is_source(&self) -> bool {
        self.signature.is_empty()
    }

    /// How to call it, such as `min(a: number, b: number): number`.
    pub fn usage(&self, path: &str) -> String {
        let name = self.name;
        if let Some((params, pair)) = self.signature.rsplit_once("): ")
            && pair.ends_with(", err")
        {
            return format!("const {pair} = {name}{params})");
        }
        if !self.signature.is_empty() {
            return format!("{name}{}", self.signature);
        }
        // The first line of a declaration holds its whole signature.
        let Some(StandardModule::Source(source, _)) = lookup(path) else {
            return name.into();
        };
        let start = format!("export fn {name}(");
        source
            .lines()
            .find(|line| line.starts_with(&start))
            .map_or(name.into(), |line| {
                let line = &line["export fn ".len()..];
                let line = line.split_once(" =>").map_or(line, |l| l.0);
                line.trim_end_matches(['{', ' ']).into()
            })
    }

    pub fn import(&self, path: &str) -> String {
        format!("import {{ {} }} from \"{path}\"", self.name)
    }

    /// The editor's hover text.
    pub fn hover(&self, path: &str) -> String {
        format!(
            "{}\n\n{}\n\n{}\n{}",
            self.usage(path),
            self.text,
            self.import(path),
            self.example()
        )
    }

    /// The example, with its output as comments. It can be pasted as it is.
    pub fn example(&self) -> String {
        let mut out = self.example.to_owned();
        for line in self.output.lines() {
            out.push_str("\n// ");
            out.push_str(line);
        }
        out
    }
}

static ASCII: &[Entry] = &[
    h(
        "codeAt",
        "(text: string, index: i32): i32",
        "The ASCII code of one character. Fails for an index out of range or non-ASCII text.",
        r#"print(codeAt("JX", 0))"#,
        "74",
    ),
    h(
        "fromCode",
        "(code: i32): string",
        "The one-character string for an ASCII code from 0 to 127.",
        "print(fromCode(88))",
        "X",
    ),
    h(
        "isAscii",
        "(text: string): bool",
        "Whether every character is ASCII. An empty string is.",
        r#"print(isAscii("JX"), isAscii("é"))"#,
        "true false",
    ),
    h(
        "toLower",
        "(text: string): string",
        "Change A-Z to lower case. Fails for non-ASCII text.",
        r#"print(toLower("Jx-42"))"#,
        "jx-42",
    ),
    h(
        "toUpper",
        "(text: string): string",
        "Change a-z to upper case. Fails for non-ASCII text.",
        r#"print(toUpper("Jx-42"))"#,
        "JX-42",
    ),
];

static BYTES: &[Entry] = &[
    h(
        "isValidUtf8",
        "",
        "Whether the bytes, each from 0 to 255, are complete and valid UTF-8.",
        "print(isValidUtf8([74, 88]), isValidUtf8([255]))",
        "true false",
    ),
    h(
        "readU16BE",
        "",
        "Read 2 bytes at offset as an unsigned number, high byte first.",
        "print(readU16BE([1, 2], 0))",
        "258",
    ),
    h(
        "readU16LE",
        "",
        "Read 2 bytes at offset as an unsigned number, low byte first.",
        "print(readU16LE([1, 2], 0))",
        "513",
    ),
    h(
        "readU32BE",
        "",
        "Read 4 bytes at offset as an unsigned number, high byte first.",
        "print(readU32BE([0, 0, 1, 2], 0))",
        "258",
    ),
    h(
        "readU32LE",
        "",
        "Read 4 bytes at offset as an unsigned number, low byte first.",
        "print(readU32LE([1, 2, 0, 0], 0))",
        "513",
    ),
    h(
        "readU64BE",
        "",
        "Read 8 bytes at offset as an unsigned number, high byte first.",
        "print(readU64BE([0, 0, 0, 0, 0, 0, 1, 2], 0))",
        "258",
    ),
    h(
        "readU64LE",
        "",
        "Read 8 bytes at offset as an unsigned number, low byte first.",
        "print(readU64LE([1, 2, 0, 0, 0, 0, 0, 0], 0))",
        "513",
    ),
    h(
        "toU16BE",
        "",
        "The 2 bytes of a number from 0 to 65535, high byte first.",
        "print(toU16BE(258))",
        "[1, 2]",
    ),
    h(
        "toU16LE",
        "",
        "The 2 bytes of a number from 0 to 65535, low byte first.",
        "print(toU16LE(258))",
        "[2, 1]",
    ),
    h(
        "toU32BE",
        "",
        "The 4 bytes of a number from 0 to 4294967295, high byte first.",
        "print(toU32BE(258))",
        "[0, 0, 1, 2]",
    ),
    h(
        "toU32LE",
        "",
        "The 4 bytes of a number from 0 to 4294967295, low byte first.",
        "print(toU32LE(258))",
        "[2, 1, 0, 0]",
    ),
    h(
        "toU64BE",
        "",
        "The 8 bytes of a u64, high byte first.",
        "print(toU64BE(u64(258)))",
        "[0, 0, 0, 0, 0, 0, 1, 2]",
    ),
    h(
        "toU64LE",
        "",
        "The 8 bytes of a u64, low byte first.",
        "print(toU64LE(u64(258)))",
        "[2, 1, 0, 0, 0, 0, 0, 0]",
    ),
];

static COLLECTIONS: &[Entry] = &[
    h(
        "HashMap",
        "<K, V>()",
        "Another name for Map.",
        "const ages = HashMap<string, i32>()\nages.set(\"Li\", 30)\nprint(ages.get(\"Li\"))",
        "30",
    ),
    h(
        "HashSet",
        "<T>()",
        "Another name for Set.",
        "const seen = HashSet<i32>()\nprint(seen.add(7), seen.add(7), seen.size())",
        "true false 1",
    ),
    h(
        "Map",
        "<K, V>()",
        "Values by key, in insertion order. Keys are i32, i64, bool or string.",
        "const ages = Map<string, i32>()\nages.set(\"Li\", 30)\nprint(ages.get(\"Li\"), ages.getOr(\"Wu\", 0), ages.has(\"Wu\"))",
        "30 0 false",
    ),
    h(
        "Queue",
        "<T>()",
        "First in, first out.",
        "const jobs = Queue<string>()\njobs.enqueue(\"a\")\njobs.enqueue(\"b\")\nprint(jobs.dequeue(), jobs.size())",
        "a 1",
    ),
    h(
        "Set",
        "<T>()",
        "Distinct values, in insertion order: i32, i64, bool or string.",
        "const seen = Set<string>()\nprint(seen.add(\"a\"), seen.add(\"a\"), seen.has(\"a\"))",
        "true false true",
    ),
    h(
        "Stack",
        "<T>()",
        "Last in, first out.",
        "const pages = Stack<i32>()\npages.push(3)\npages.push(7)\nprint(pages.pop(), pages.peek())",
        "7 3",
    ),
    h(
        "Vector",
        "<T>()",
        "A growing list with insert, remove, reserve and other methods.",
        "const v = Vector<i32>()\nv.push(3)\nv.insert(0, 1)\nprint(v.get(0), v.values())",
        "1 [1, 3]",
    ),
];

static COMPARE: &[Entry] = &[h(
    "deepEqual",
    "(a, b): bool",
    "Compare arrays, structs, classes and objects by content. Checks at most 65536 pairs.",
    "print(deepEqual([1, 2], [1, 2]), [1, 2] == [1, 2])",
    "true false",
)];

static COMPRESS: &[Entry] = &[
    h(
        "gunzip",
        "(bytes: i32[], limit: i32): i32[]",
        "Unpack gzip data of at most limit bytes, up to 262144. Needs /usr/bin/python3.",
        "import { gzip } from \"std.compress\"\nprint(gunzip(gzip([74, 88]), 16))",
        "[74, 88]",
    ),
    h(
        "gzip",
        "(bytes: i32[]): i32[]",
        "Compress up to 256 KiB. Needs /usr/bin/python3.",
        "const packed = gzip([74, 88])\nprint(packed[0], packed[1])",
        "31 139",
    ),
];

static CRYPTO: &[Entry] = &[h(
    "sha256",
    "(data: string | i32[]): string",
    "The SHA-256 digest as 64 hexadecimal digits. Needs /usr/bin/python3.",
    r#"print(sha256("abc").slice(0, 8))"#,
    "ba7816bf",
)];

static DB: &[Entry] = &[
    h(
        "openSnapshot",
        "(bytes: i32[]): device",
        "Read a register bank back from SQLite bytes. Open only data you trust.",
        "import { sqliteSnapshot } from \"std.db\"\nimport { registerBank, readRegisters } from \"std.device\"\nconst copy = openSnapshot(sqliteSnapshot(registerBank(17, 107, [555, 0])))\nprint(readRegisters(copy, 107, 2))",
        "[555, 0]",
    ),
    h(
        "sqliteSnapshot",
        "(bank: device): i32[]",
        "Save a register bank as the bytes of an SQLite file. Needs /usr/bin/python3.",
        "import { registerBank } from \"std.device\"\nconst bytes = sqliteSnapshot(registerBank(17, 107, [555, 0]))\nprint(bytes[0], bytes.length > 0)",
        "83 true",
    ),
];

static DEVICE: &[Entry] = &[
    h(
        "bankInfo",
        "(bank: device): object",
        "The unit, first address and count of a register bank.",
        "import { registerBank } from \"std.device\"\nconst info = bankInfo(registerBank(17, 107, [555, 0]))\nprint(info.unit, info.first, info.count)",
        "17 107 2",
    ),
    h(
        "exchange",
        "(bank: device, request: i32[]): i32[]",
        "Answer a Modbus request in memory. Nothing is sent to real hardware.",
        "import { registerBank } from \"std.device\"\nimport { readHoldingRequest, decodeHoldingResponse } from \"std.modbus\"\nconst request = readHoldingRequest(42, 17, 107, 2)\nprint(decodeHoldingResponse(request, exchange(registerBank(17, 107, [555, 0]), request)))",
        "[555, 0]",
    ),
    h(
        "readRegisters",
        "(bank: device, start: i32, count: i32): i32[]",
        "Copy registers, by absolute address.",
        "import { registerBank } from \"std.device\"\nprint(readRegisters(registerBank(17, 107, [555, 0, 100]), 108, 2))",
        "[0, 100]",
    ),
    h(
        "registerBank",
        "(unit: i32, first: i32, values: i32[]): device",
        "A simulated read-only device with 1 to 4096 registers of 16 bits.",
        "import { readRegisters } from \"std.device\"\nconst bank = registerBank(17, 107, [555, 0])\nprint(readRegisters(bank, 107, 1))",
        "[555]",
    ),
];

static FS: &[Entry] = &[
    h(
        "makeDir",
        "(path: string): made, err",
        "Create one directory. The parent must exist.",
        "const made, err = makeDir(\"reports\")\nif err == null { print(made) } else { print(err) }",
        "reports",
    ),
    h(
        "readDir",
        "(path: string, limit: i32): names, err",
        "The names in a directory, unsorted and separated by fromCode(0). limit counts bytes.",
        "const names, err = readDir(\"photos\", 4096)\nif err == null { print(names) } else { print(err) }",
        "a.png",
    ),
    h(
        "readText",
        "(path: string, limit: i32): text, err",
        "Read a UTF-8 file of at most limit bytes. err is null or a name such as NotFound.",
        "const text, err = readText(\"notes.txt\", 65536)\nif err == null { print(text) } else { print(err) }",
        "hello",
    ),
    h(
        "removeDir",
        "(path: string): removed, err",
        "Delete an empty directory.",
        "const removed, err = removeDir(\"photos\")\nif err == null { print(removed) } else { print(err) }",
        "NotEmpty",
    ),
    h(
        "replaceTextIfUnchanged",
        "(path: string, original: string, text: string): bytes, err",
        "Replace a file only if it still holds the original text. bytes is the new size.",
        "const bytes, err = replaceTextIfUnchanged(\"notes.txt\", \"hello\", \"bye\")\nif err == null { print(bytes) } else { print(err) }",
        "3",
    ),
    h(
        "writeTextNew",
        "(path: string, text: string): bytes, err",
        "Write a new file. Never replaces one: err is then AlreadyExists.",
        "const bytes, err = writeTextNew(\"new.txt\", \"hello\")\nif err == null { print(bytes) } else { print(err) }",
        "5",
    ),
];

static IO: &[Entry] = &[
    h(
        "readStdin",
        "(limit: i32): text, err",
        "Read standard input to its end, at most limit bytes of UTF-8.",
        "const text, err = readStdin(65536)\nif err == null { print(text.length) } else { print(err) }",
        "",
    ),
    h(
        "writeStderr",
        "(text: string): bytes, err",
        "Write to standard error, without adding a newline.",
        "const _, err = writeStderr(\"working\\n\")\nif err != null { print(err) }",
        "",
    ),
    h(
        "writeStdout",
        "(text: string): bytes, err",
        "Write to standard output, without adding a newline.",
        "const _, err = writeStdout(\"JX\\n\")\nif err != null { print(err) }",
        "JX",
    ),
];

static JSON: &[Entry] = &[
    h(
        "has",
        "",
        "Whether an object, struct or class has this public field, even if it is null.",
        "print(has({ delay: null }, \"delay\"), has({ delay: null }, \"note\"))",
        "true false",
    ),
    h(
        "parse",
        "",
        "Turn JSON text into objects, arrays and values. Same as JSON.parse.",
        "const site = parse('{\"name\": \"JX\", \"ports\": [80]}')\nprint(site.name, site.ports[0])",
        "JX 80",
    ),
    h(
        "stringify",
        "",
        "Turn a value into compact JSON. Same as JSON.stringify.",
        "print(stringify({ name: \"JX\", ports: [80] }))",
        "{\"name\":\"JX\",\"ports\":[80]}",
    ),
];

static LOG: &[Entry] = &[h(
    "logLine",
    "(level: string, event: string, unit: i32, count: i32): string",
    "One JSON log line. level is info, warn or error. Print it yourself.",
    "print(logLine(\"info\", \"registers.read\", 17, 3))",
    "{\"level\":\"info\",\"event\":\"registers.read\",\"unit\":17,\"count\":3}",
)];

static MATH: &[Entry] = &[
    h(
        "abs",
        "(x: number): number",
        "The absolute value of an i32, i64 or f64. The smallest i32 and i64 overflow.",
        "print(abs(-7), abs(-2.5))",
        "7 2.5",
    ),
    h(
        "acos",
        "(x: f64): f64",
        "The angle in radians whose cosine is x. NaN outside -1 to 1.",
        "print(acos(1))",
        "0",
    ),
    h(
        "asin",
        "(x: f64): f64",
        "The angle in radians whose sine is x. NaN outside -1 to 1.",
        "print(asin(0))",
        "0",
    ),
    h(
        "atan",
        "(x: f64): f64",
        "The angle in radians whose tangent is x.",
        "print(atan(0))",
        "0",
    ),
    h(
        "atan2",
        "(y: f64, x: f64): f64",
        "The direction of the point (x, y) in radians. Note that y comes first.",
        "print(atan2(0, 1))",
        "0",
    ),
    h(
        "ceil",
        "(x: f64): f64",
        "Round up to a whole number.",
        "print(ceil(1.2), ceil(-1.2))",
        "2 -1",
    ),
    h(
        "clamp",
        "(x: number, low: number, high: number): number",
        "Limit an i32, i64 or f64 to a range. Fails if low is above high.",
        "print(clamp(15, 0, 10))",
        "10",
    ),
    h(
        "cos",
        "(x: f64): f64",
        "The cosine of an angle in radians.",
        "print(cos(0))",
        "1",
    ),
    h(
        "exp",
        "(x: f64): f64",
        "e to the power x.",
        "print(exp(0))",
        "1",
    ),
    h(
        "exp2",
        "(x: f64): f64",
        "2 to the power x.",
        "print(exp2(10))",
        "1024",
    ),
    h(
        "expm1",
        "(x: f64): f64",
        "exp(x) - 1, accurate for x near zero.",
        "print(expm1(0))",
        "0",
    ),
    h(
        "floor",
        "(x: f64): f64",
        "Round down to a whole number. Use i32(floor(x)) for an i32.",
        "print(floor(1.8), floor(-1.2))",
        "1 -2",
    ),
    h(
        "isEven",
        "(n: i32): bool",
        "Whether n is even. Zero is.",
        "print(isEven(4), isEven(-3))",
        "true false",
    ),
    h(
        "isFinite",
        "(x: f64): bool",
        "Whether x is neither infinite nor NaN.",
        "print(isFinite(1.5), isFinite(1.0 / 0.0))",
        "true false",
    ),
    h(
        "isInfinite",
        "(x: f64): bool",
        "Whether x is positive or negative infinity.",
        "print(isInfinite(1.0 / 0.0))",
        "true",
    ),
    h(
        "isNaN",
        "(x: f64): bool",
        "Whether x is NaN, the result of an undefined operation.",
        "print(isNaN(0.0 / 0.0))",
        "true",
    ),
    h(
        "isNegativeZero",
        "(x: f64): bool",
        "Whether x is -0.0, which prints as 0.",
        "print(isNegativeZero(-0.0), isNegativeZero(0.0))",
        "true false",
    ),
    h(
        "isNormal",
        "(x: f64): bool",
        "Whether x has full precision: not zero, subnormal, infinite or NaN.",
        "print(isNormal(1.0), isNormal(0.0))",
        "true false",
    ),
    h(
        "isOdd",
        "(n: i32): bool",
        "Whether n is odd, also for negative numbers.",
        "print(isOdd(-3))",
        "true",
    ),
    h(
        "isSubnormal",
        "(x: f64): bool",
        "Whether x is so close to zero that it has less precision.",
        "print(isSubnormal(5e-324))",
        "true",
    ),
    h(
        "ln",
        "(x: f64): f64",
        "The natural logarithm. Same as log.",
        "print(ln(1))",
        "0",
    ),
    h(
        "log",
        "(x: f64): f64",
        "The natural logarithm. NaN below zero, -Infinity at zero.",
        "print(log(1), log(0))",
        "0 -Infinity",
    ),
    h(
        "log10",
        "(x: f64): f64",
        "The logarithm to base 10.",
        "print(log10(1000))",
        "3",
    ),
    h(
        "log1p",
        "(x: f64): f64",
        "ln(1 + x), accurate for x near zero.",
        "print(log1p(0))",
        "0",
    ),
    h(
        "log2",
        "(x: f64): f64",
        "The logarithm to base 2.",
        "print(log2(1024))",
        "10",
    ),
    h(
        "max",
        "(a: number, b: number): number",
        "The larger of two integers or f64 values, in the wider type.",
        "print(max(4, 7), max(4, 7.5))",
        "7 7.5",
    ),
    h(
        "min",
        "(a: number, b: number): number",
        "The smaller of two integers or f64 values, in the wider type.",
        "print(min(4, 7), min(4, 3.5))",
        "4 3.5",
    ),
    h(
        "round",
        "(x: f64): f64",
        "Round to the nearest whole number. A half goes to the even one.",
        "print(round(2.6), round(2.5))",
        "3 2",
    ),
    h(
        "sin",
        "(x: f64): f64",
        "The sine of an angle in radians.",
        "print(sin(0))",
        "0",
    ),
    h(
        "sqrt",
        "(x: f64): f64",
        "The square root. NaN for a negative number.",
        "print(sqrt(81))",
        "9",
    ),
    h(
        "tan",
        "(x: f64): f64",
        "The tangent of an angle in radians.",
        "print(tan(0))",
        "0",
    ),
    h(
        "trunc",
        "(x: f64): f64",
        "Drop the fraction, rounding toward zero.",
        "print(trunc(1.8), trunc(-1.8))",
        "1 -1",
    ),
];

static MODBUS: &[Entry] = &[
    h(
        "decodeHoldingResponse",
        "(request: i32[], reply: i32[]): i32[]",
        "Check a Modbus TCP reply against its request and return the register values.",
        "import { readHoldingRequest } from \"std.modbus\"\nimport { registerBank, exchange } from \"std.device\"\nconst request = readHoldingRequest(42, 17, 107, 2)\nconst reply = exchange(registerBank(17, 107, [555, 0]), request)\nprint(decodeHoldingResponse(request, reply))",
        "[555, 0]",
    ),
    h(
        "readHoldingRequest",
        "(transaction: i32, unit: i32, start: i32, count: i32): i32[]",
        "The 12 bytes of a Modbus TCP request for 1 to 125 holding registers.",
        "print(readHoldingRequest(42, 17, 107, 3))",
        "[0, 42, 0, 0, 0, 6, 17, 3, 0, 107, 0, 3]",
    ),
];

static NET: &[Entry] = &[
    h(
        "closeSocket",
        "(s: socket): bool",
        "Close a socket. True only the first time.",
        "import { udpBind } from \"std.net\"\nconst s = udpBind(\"127.0.0.1\", 0)\nprint(closeSocket(s), closeSocket(s))",
        "true false",
    ),
    h(
        "httpGet",
        "(host: string, port: i32, path: string, ms: i32): object",
        "Fetch a page over plain HTTP. The result has status and body. There is no TLS.",
        "const page = httpGet(\"127.0.0.1\", 8080, \"/\", 3000)\nprint(page.status, page.body)",
        "",
    ),
    h(
        "localPort",
        "(s: socket): i32",
        "The port a socket uses, such as the one the system chose for port 0.",
        "import { udpBind } from \"std.net\"\nprint(localPort(udpBind(\"127.0.0.1\", 0)) > 0)",
        "true",
    ),
    h(
        "peerHost",
        "(s: socket): string",
        "The IP address at the other end of a TCP or WebSocket connection.",
        "import { tcpListen, tcpConnect, localPort } from \"std.net\"\nconst server = tcpListen(\"127.0.0.1\", 0)\nconst s = tcpConnect(\"127.0.0.1\", localPort(server), 1000)\nif s != null { print(peerHost(s)) }",
        "127.0.0.1",
    ),
    h(
        "peerPort",
        "(s: socket): i32",
        "The port at the other end of a TCP or WebSocket connection.",
        "import { tcpListen, tcpConnect, localPort } from \"std.net\"\nconst server = tcpListen(\"127.0.0.1\", 0)\nconst s = tcpConnect(\"127.0.0.1\", localPort(server), 1000)\nif s != null { print(peerPort(s) == localPort(server)) }",
        "true",
    ),
    h(
        "resolve",
        "(host: string): string[]",
        "The IP addresses of a host name, at most 64.",
        "print(resolve(\"127.0.0.1\"))",
        "[127.0.0.1]",
    ),
    h(
        "tcpAccept",
        "(listener: socket, ms: i32): socket | null",
        "Wait up to ms milliseconds for a connection. null means none came.",
        "import { tcpListen } from \"std.net\"\nconst server = tcpListen(\"127.0.0.1\", 0)\nprint(tcpAccept(server, 10))",
        "null",
    ),
    h(
        "tcpConnect",
        "(ip: string, port: i32, ms: i32): socket | null",
        "Connect to a numeric IP address. null means no answer within ms milliseconds.",
        "import { tcpListen, localPort } from \"std.net\"\nconst server = tcpListen(\"127.0.0.1\", 0)\nprint(tcpConnect(\"127.0.0.1\", localPort(server), 1000) != null)",
        "true",
    ),
    h(
        "tcpListen",
        "(ip: string, port: i32): socket",
        "Listen for connections. Port 0 lets the system choose; see localPort.",
        "import { localPort } from \"std.net\"\nprint(localPort(tcpListen(\"127.0.0.1\", 0)) > 0)",
        "true",
    ),
    h(
        "tcpReceive",
        "(s: socket, limit: i32, ms: i32): i32[] | null",
        "Read 1 to limit bytes. [] means the other side finished, null that time ran out.",
        "import { tcpListen, tcpConnect, tcpAccept, tcpSend, localPort } from \"std.net\"\nconst server = tcpListen(\"127.0.0.1\", 0)\nconst client = tcpConnect(\"127.0.0.1\", localPort(server), 1000)\nconst s = tcpAccept(server, 1000)\ntcpSend(client, [74, 88], 1000)\nprint(tcpReceive(s, 16, 1000))",
        "[74, 88]",
    ),
    h(
        "tcpSend",
        "(s: socket, bytes: i32[], ms: i32): i32 | null",
        "Send bytes and return how many were sent. It can be fewer: send the rest again.",
        "import { tcpListen, tcpConnect, localPort } from \"std.net\"\nconst server = tcpListen(\"127.0.0.1\", 0)\nconst s = tcpConnect(\"127.0.0.1\", localPort(server), 1000)\nprint(tcpSend(s, [74, 88], 1000))",
        "2",
    ),
    h(
        "tcpShutdownWrite",
        "(s: socket): bool",
        "Tell the other side that you have sent everything. You can still receive.",
        "import { tcpListen, tcpConnect, tcpAccept, tcpReceive, localPort } from \"std.net\"\nconst server = tcpListen(\"127.0.0.1\", 0)\nconst client = tcpConnect(\"127.0.0.1\", localPort(server), 1000)\ntcpShutdownWrite(client)\nprint(tcpReceive(tcpAccept(server, 1000), 16, 1000))",
        "[]",
    ),
    h(
        "udpBind",
        "(ip: string, port: i32): socket",
        "Open a UDP socket. Port 0 lets the system choose; see localPort.",
        "import { localPort } from \"std.net\"\nprint(localPort(udpBind(\"127.0.0.1\", 0)) > 0)",
        "true",
    ),
    h(
        "udpReceive",
        "(s: socket, limit: i32, ms: i32): object | null",
        "Wait for one packet. The result has host, port and bytes; null means none came.",
        "import { udpBind, udpSendTo, localPort } from \"std.net\"\nconst s = udpBind(\"127.0.0.1\", 0)\nudpSendTo(s, \"127.0.0.1\", localPort(s), [1, 2], 1000)\nconst packet = udpReceive(s, 16, 1000)\nif packet != null { print(packet.host, packet.bytes) }",
        "127.0.0.1 [1, 2]",
    ),
    h(
        "udpSendTo",
        "(s: socket, ip: string, port: i32, bytes: i32[], ms: i32): i32 | null",
        "Send one packet of at most 65507 bytes and return its size.",
        "import { udpBind, localPort } from \"std.net\"\nconst s = udpBind(\"127.0.0.1\", 0)\nprint(udpSendTo(s, \"127.0.0.1\", localPort(s), [1, 2], 1000))",
        "2",
    ),
    h(
        "wsClose",
        "(s: socket, ms: i32): bool",
        "Close a WebSocket and wait for the other side to confirm.",
        "import { wsConnect } from \"std.net\"\nconst s = wsConnect(\"127.0.0.1\", 8080, \"/\", 3000)\nprint(wsClose(s, 1000))",
        "",
    ),
    h(
        "wsConnect",
        "(host: string, port: i32, path: string, ms: i32): socket",
        "Open a WebSocket. There is no TLS.",
        "import { wsClose } from \"std.net\"\nconst s = wsConnect(\"127.0.0.1\", 8080, \"/\", 3000)\nwsClose(s, 1000)",
        "",
    ),
    h(
        "wsReadText",
        "(s: socket, ms: i32): string | null",
        "Wait for the next text message. null means that the other side closed.",
        "import { wsConnect } from \"std.net\"\nconst s = wsConnect(\"127.0.0.1\", 8080, \"/\", 3000)\nprint(wsReadText(s, 1000))",
        "",
    ),
    h(
        "wsSendText",
        "(s: socket, text: string, ms: i32): bool",
        "Send one text message.",
        "import { wsConnect } from \"std.net\"\nconst s = wsConnect(\"127.0.0.1\", 8080, \"/\", 3000)\nwsSendText(s, \"hello\", 1000)",
        "",
    ),
];

static NUMERIC: &[Entry] = &[
    h(
        "dot",
        "(x: f64[], y: f64[]): f64",
        "The sum of the products of matching elements. Needs equal lengths.",
        "print(dot([1, 2, 3], [4, 5, 6]))",
        "32",
    ),
    h(
        "fft",
        "(real: f64[], imag: f64[]): object",
        "The Fourier transform, unscaled, as real and imag arrays. Lengths 1 to 65536.",
        "const spectrum = fft([1, 3, 1, 3], [0, 0, 0, 0])\nprint(spectrum.real)",
        "[8, 0, -4, 0]",
    ),
    h(
        "ifft",
        "(real: f64[], imag: f64[]): object",
        "The inverse Fourier transform, divided by the length.",
        "print(ifft([8, 0, -4, 0], [0, 0, 0, 0]).real)",
        "[1, 3, 1, 3]",
    ),
    h(
        "interpolate",
        "(x: f64[], y: f64[], point: f64): f64",
        "The value at point on the line through the samples. x must increase.",
        "print(interpolate([0, 1, 3], [0, 2, 4], 2))",
        "3",
    ),
    h(
        "matmul",
        "(a: f64[], b: f64[], m: i32, k: i32, n: i32): f64[]",
        "Multiply an m by k matrix with a k by n one. Both are stored row by row.",
        "print(matmul([1, 2, 3, 4], [5, 6], 2, 2, 1))",
        "[17, 39]",
    ),
    h(
        "mean",
        "(x: f64[]): f64",
        "The average of at least one number.",
        "print(mean([1, 3, 1, 3]))",
        "2",
    ),
    h(
        "solve",
        "(a: f64[], b: f64[]): f64[]",
        "Solve a x = b for a square matrix stored row by row. Fails if it is singular.",
        "print(solve([0, 1, 1, 2], [2, 5]))",
        "[1, 2]",
    ),
    h(
        "stddev",
        "(x: f64[], ddof: i32): f64",
        "The standard deviation. ddof is 0 for a population and usually 1 for a sample.",
        "print(stddev([1, 3, 1, 3], 0))",
        "1",
    ),
    h(
        "sum",
        "(x: f64[]): f64",
        "The sum, with compensation for rounding errors. 0 for an empty array.",
        "print(sum([1e16, 1, -1e16]))",
        "1",
    ),
    h(
        "trapezoid",
        "(x: f64[], y: f64[]): f64",
        "The area under the line through the samples. x must increase.",
        "print(trapezoid([0, 1, 3], [0, 2, 4]))",
        "7",
    ),
    h(
        "variance",
        "(x: f64[], ddof: i32): f64",
        "The variance. ddof is 0 for a population and usually 1 for a sample.",
        "print(variance([1, 2, 3], 1))",
        "1",
    ),
];

static OS: &[Entry] = &[
    h(
        "currentDir",
        "(): path, err",
        "The absolute path of the working directory.",
        "const path, err = currentDir()\nif err == null { print(path) } else { print(err) }",
        "",
    ),
    h(
        "getEnv",
        "(name: string): value, err",
        "The value of an environment variable. err is NotFound when it is not set.",
        "const home, err = getEnv(\"HOME\")\nif err == null { print(home) } else { print(err) }",
        "",
    ),
    h(
        "processId",
        "(): i32",
        "The number of this process.",
        "print(processId() > 0)",
        "true",
    ),
    h(
        "runProcess",
        "(path: string, args: string[]): code, err",
        "Run a program and wait for its exit code. The path needs a /; no shell is used.",
        "const code, err = runProcess(\"/bin/echo\", [\"a b\", \"*\"])\nif err == null { print(code) } else { print(err) }",
        "a b *\n0",
    ),
];

static PATH: &[Entry] = &[h(
    "joinPath",
    "(base: string, part: string): path, err",
    "Join two paths with one slash. part must not start with a slash.",
    "const path, err = joinPath(\"src\", \"main.jx\")\nif err == null { print(path) } else { print(err) }",
    "src/main.jx",
)];

static PROCESS: &[Entry] = &[
    h(
        "arg",
        "(index: i32): text, err",
        "One argument given after -- on the command line, counted from 0.",
        "const text, err = arg(0)\nif err == null { print(text) } else { print(err) }",
        "ArgOutOfRange",
    ),
    h(
        "argCount",
        "(): i32",
        "How many arguments were given after -- on the command line.",
        "print(argCount())",
        "0",
    ),
    h(
        "setExitCode",
        "(code: i32)",
        "Set the exit code, 0 to 255, for a normal end. The program goes on running.",
        "setExitCode(0)\nprint(\"done\")",
        "done",
    ),
];

static RANDOM: &[Entry] = &[
    h(
        "RandomV1",
        "(seed: i32)",
        "Repeatable random numbers for simulations: nextI32() and nextF64(), from 0 up to 1.",
        "const a = RandomV1(42)\nconst b = RandomV1(42)\nprint(a.nextI32() == b.nextI32(), a.nextF64() < 1.0)",
        "true true",
    ),
    h(
        "secureI32",
        "(): i32",
        "An unpredictable number from the operating system.",
        "print(secureI32())",
        "",
    ),
];

static REGEX: &[Entry] = &[
    h(
        "compile",
        "(pattern: string): regex",
        "Prepare a pattern for repeated use. Write \\\\ for a backslash.",
        "import { test } from \"std.regex\"\nconst ticket = compile(\"[A-Z]+-\\\\d+\")\nprint(test(ticket, \"JX-42\"))",
        "true",
    ),
    h(
        "find",
        "(pattern: string | regex, text: string): object | null",
        "The first match, with text, start, end, groups and spans, or null.",
        "const m = find(\"([A-Z]+)-([0-9]+)\", \"seat JX-42\")\nif m != null { print(m.text, m.start, m.groups[2]) }",
        "JX-42 5 42",
    ),
    h(
        "findAll",
        "(pattern: string | regex, text: string): object[]",
        "Every match, like find, without overlaps.",
        "for m in findAll(\"[0-9]+\", \"3 and 14\") { print(m.text) }",
        "3\n14",
    ),
    h(
        "replace",
        "(pattern: string | regex, text: string, template: string): string",
        "Replace the first match. $1 stands for a group and $0 for the whole match.",
        "print(replace(\"([a-z])([0-9])\", \"a1 b2\", \"$2$1\"))",
        "1a b2",
    ),
    h(
        "replaceAll",
        "(pattern: string | regex, text: string, template: string): string",
        "Replace every match. $1 stands for a group and $0 for the whole match.",
        "print(replaceAll(\"([a-z])([0-9])\", \"a1 b2\", \"$2$1\"))",
        "1a 2b",
    ),
    h(
        "test",
        "(pattern: string | regex, text: string): bool",
        "Whether the pattern matches somewhere in the text.",
        "print(test(\"^[0-9]+$\", \"42\"), test(\"^[0-9]+$\", \"x42\"))",
        "true false",
    ),
];

static RESOURCE: &[Entry] = &[
    h(
        "borrowRead",
        "(b: buffer): lease",
        "Allow reading until release. Several readers can share a buffer.",
        "import { buffer, read } from \"std.resource\"\nconst r = borrowRead(buffer(2))\nprint(read(r, 0))",
        "0",
    ),
    h(
        "borrowWrite",
        "(b: buffer): lease",
        "Allow reading and writing until release. Fails while any other lease is active.",
        "import { buffer, write } from \"std.resource\"\nconst w = borrowWrite(buffer(2))\nprint(write(w, 0, 42))",
        "42",
    ),
    h(
        "buffer",
        "(size: i32): buffer",
        "A block of up to 1048576 i32 zeros. Borrow it to read or write.",
        "import { borrowRead, read } from \"std.resource\"\nconst b = buffer(3)\nprint(read(borrowRead(b), 2))",
        "0",
    ),
    h(
        "close",
        "(b: buffer): bool",
        "Refuse new leases and close when the last one ends. True if it is closed now.",
        "import { buffer, state } from \"std.resource\"\nconst b = buffer(1)\nprint(close(b), state(b))",
        "true closed",
    ),
    h(
        "read",
        "(l: lease, index: i32): i32",
        "Read one element through a lease.",
        "import { buffer, borrowRead } from \"std.resource\"\nprint(read(borrowRead(buffer(1)), 0))",
        "0",
    ),
    h(
        "release",
        "(l: lease): bool",
        "Give back a lease. True only the first time.",
        "import { buffer, borrowRead } from \"std.resource\"\nconst r = borrowRead(buffer(1))\nprint(release(r), release(r))",
        "true false",
    ),
    h(
        "state",
        "(b: buffer): string",
        "open, closing, closed or transferred.",
        "import { buffer } from \"std.resource\"\nprint(state(buffer(1)))",
        "open",
    ),
    h(
        "transfer",
        "(b: buffer): buffer",
        "Move the storage to a new handle. The old one stops working. Fails while leased.",
        "import { buffer, state } from \"std.resource\"\nconst old = buffer(1)\nconst next = transfer(old)\nprint(state(old), state(next))",
        "transferred open",
    ),
    h(
        "tryClose",
        "(b: buffer): bool",
        "Close now, or return false and change nothing while a lease is active.",
        "import { buffer, borrowRead } from \"std.resource\"\nconst b = buffer(1)\nconst r = borrowRead(b)\nprint(tryClose(b))",
        "false",
    ),
    h(
        "tryTransfer",
        "(b: buffer): buffer",
        "Like transfer, but returns b itself when it cannot be moved.",
        "import { buffer } from \"std.resource\"\nconst b = buffer(1)\nprint(tryTransfer(b) != b)",
        "true",
    ),
    h(
        "write",
        "(l: lease, index: i32, value: i32): i32",
        "Store one element through a lease from borrowWrite, and return it.",
        "import { buffer, borrowWrite, read } from \"std.resource\"\nconst w = borrowWrite(buffer(1))\nwrite(w, 0, 42)\nprint(read(w, 0))",
        "42",
    ),
];

static STRING: &[Entry] = &[
    h(
        "find",
        "",
        "The position of needle, counted in characters from 0, or -1.",
        "print(find(\"banana\", \"nan\"), find(\"banana\", \"x\"))",
        "2 -1",
    ),
    h(
        "replaceAll",
        "",
        "Replace every needle in the text.",
        "print(replaceAll(\"a-b-c\", \"-\", \"+\"))",
        "a+b+c",
    ),
    h(
        "split",
        "",
        "Cut the text at every separator.",
        "print(split(\"a,b,c\", \",\"))",
        "[a, b, c]",
    ),
];

static TASK: &[Entry] = &[
    h(
        "after",
        "(w: work, first: work): bool",
        "Start w only when first has ended, even if that failed.",
        "import { planReadScan, join } from \"std.task\"\nimport { buffer } from \"std.resource\"\nparallel {\n  const a = planReadScan(buffer(4))\n  const b = planReadScan(buffer(4))\n  after(b, a)\n  print(join(b))\n}",
        "completed",
    ),
    h(
        "afterBoth",
        "(w: work, a: work, b: work): bool",
        "Start w only when both a and b have ended.",
        "import { planReadScan, join } from \"std.task\"\nimport { buffer } from \"std.resource\"\nparallel {\n  const a = planReadScan(buffer(4))\n  const b = planReadScan(buffer(4))\n  const c = planReadScan(buffer(4))\n  afterBoth(c, a, b)\n  print(join(c))\n}",
        "completed",
    ),
    h(
        "afterEither",
        "(w: work, a: work, b: work): bool",
        "Start w when a or b has ended. The other one goes on.",
        "import { planReadScan, join } from \"std.task\"\nimport { buffer } from \"std.resource\"\nparallel {\n  const a = planReadScan(buffer(4))\n  const b = planReadScan(buffer(4))\n  const c = planReadScan(buffer(4))\n  afterEither(c, a, b)\n  print(join(c))\n}",
        "completed",
    ),
    h(
        "cancel",
        "(t: ticket): bool",
        "Withdraw a buffer that nobody has received yet. It is freed, not given back.",
        "import { slot, submit, status } from \"std.task\"\nimport { buffer } from \"std.resource\"\nconst q = slot()\nconst t = submit(q, buffer(1))\nprint(cancel(t), status(t))",
        "true cancelled",
    ),
    h(
        "cancelGroup",
        "(): bool",
        "Stop every task of the innermost parallel block. The block then fails, as below.",
        "import { planReadScan } from \"std.task\"\nimport { buffer } from \"std.resource\"\ntry {\n  parallel {\n    planReadScan(buffer(4))\n    cancelGroup()\n  }\n} catch (e) { print(e) }",
        "task group cancelled",
    ),
    h(
        "join",
        "(w: work): string",
        "Wait for a task: completed, cancelled or expired. Fails if the task failed.",
        "import { planReadScan } from \"std.task\"\nimport { buffer } from \"std.resource\"\nparallel { print(join(planReadScan(buffer(4)))) }",
        "completed",
    ),
    h(
        "joinFor",
        "(w: work, ms: i32): string",
        "Like join, but returns timeout after ms milliseconds. The task goes on.",
        "import { planReadScan } from \"std.task\"\nimport { buffer } from \"std.resource\"\nparallel { print(joinFor(planReadScan(buffer(4)), 5000)) }",
        "completed",
    ),
    h(
        "joined",
        "(w: work): bool",
        "Whether you have already waited for this task. It does not show progress.",
        "import { planReadScan, join } from \"std.task\"\nimport { buffer } from \"std.resource\"\nparallel {\n  const w = planReadScan(buffer(4))\n  print(joined(w))\n  join(w)\n  print(joined(w))\n}",
        "false\ntrue",
    ),
    h(
        "pending",
        "(q: slot): bool",
        "Whether a buffer is waiting in the slot.",
        "import { slot, submit } from \"std.task\"\nimport { buffer } from \"std.resource\"\nconst q = slot()\nconst t = submit(q, buffer(1))\nprint(pending(q))",
        "true",
    ),
    h(
        "planMap",
        "(q: slot, f: fn(i32): i32): work",
        "Like startMap, but waits for runPlan or join, so that you can add after rules.",
        "import { slot, submit, resultBuffer } from \"std.task\"\nimport { buffer, borrowRead, read } from \"std.resource\"\nfn next(x: i32): i32 => x + 1\nconst q = slot()\nsubmit(q, buffer(2))\nparallel { print(read(borrowRead(resultBuffer(planMap(q, next))), 0)) }",
        "1",
    ),
    h(
        "planRangeScan",
        "(b: buffer, from: i32, to: i32): work",
        "Running totals of the elements from..to. The result has its own buffer.",
        "import { join } from \"std.task\"\nimport { buffer } from \"std.resource\"\nparallel { print(join(planRangeScan(buffer(8), 2, 6))) }",
        "completed",
    ),
    h(
        "planReadScan",
        "(b: buffer): work",
        "Running totals of a buffer that stays yours. The result has its own buffer.",
        "import { resultBuffer } from \"std.task\"\nimport { buffer, borrowWrite, borrowRead, write, read } from \"std.resource\"\nconst b = buffer(2)\nwrite(borrowWrite(b), 0, 5)\nwrite(borrowWrite(b), 1, 3)\nparallel { print(read(borrowRead(resultBuffer(planReadScan(b))), 1)) }",
        "8",
    ),
    h(
        "planScan",
        "(q: slot): work",
        "Like startScan, but waits for runPlan or join, so that you can add after rules.",
        "import { slot, submit, join } from \"std.task\"\nimport { buffer } from \"std.resource\"\nconst q = slot()\nsubmit(q, buffer(4))\nparallel { print(join(planScan(q))) }",
        "completed",
    ),
    h(
        "planWriteMap",
        "(b: buffer, from: i32, to: i32, f: fn(i32): i32): work",
        "Apply f to the elements from..to and store the results in the same buffer.",
        "import { buffer, borrowRead, read } from \"std.resource\"\nfn next(x: i32): i32 => x + 1\nconst b = buffer(4)\nparallel { planWriteMap(b, 0, 2, next) }\nprint(read(borrowRead(b), 1), read(borrowRead(b), 2))",
        "1 0",
    ),
    h(
        "receive",
        "(q: slot): buffer",
        "Take the waiting buffer and own it. Fails when the slot is empty.",
        "import { slot, submit } from \"std.task\"\nimport { buffer, state } from \"std.resource\"\nconst q = slot()\nsubmit(q, buffer(1))\nprint(state(receive(q)))",
        "open",
    ),
    h(
        "requestStop",
        "(w: work): bool",
        "Ask one task to stop. Still use join to wait for its end.",
        "import { planReadScan, join } from \"std.task\"\nimport { buffer } from \"std.resource\"\nparallel {\n  const w = planReadScan(buffer(4))\n  print(requestStop(w), join(w))\n}",
        "true cancelled",
    ),
    h(
        "resultBuffer",
        "(w: work): buffer",
        "Wait for a task and take its result. Works once per task.",
        "import { planReadScan } from \"std.task\"\nimport { buffer, state } from \"std.resource\"\nparallel { print(state(resultBuffer(planReadScan(buffer(4))))) }",
        "open",
    ),
    h(
        "runPlan",
        "(): bool",
        "Start the planned tasks of the innermost parallel block. False if there are none.",
        "import { planReadScan } from \"std.task\"\nimport { buffer } from \"std.resource\"\nparallel {\n  planReadScan(buffer(4))\n  print(runPlan(), runPlan())\n}",
        "true false",
    ),
    h(
        "setDeadline",
        "(ms: i32): bool",
        "Stop the tasks of the innermost parallel block that still run after ms milliseconds.",
        "import { planReadScan, join } from \"std.task\"\nimport { buffer } from \"std.resource\"\nparallel {\n  setDeadline(5000)\n  print(join(planReadScan(buffer(4))))\n}",
        "completed",
    ),
    h(
        "shutdown",
        "(q: slot): bool",
        "Close a slot for good and drop the waiting buffer. True only the first time.",
        "import { slot } from \"std.task\"\nconst q = slot()\nprint(shutdown(q), shutdown(q))",
        "true false",
    ),
    h(
        "slot",
        "(): slot",
        "A place that hands one buffer at a time to a receiver or a task.",
        "import { pending } from \"std.task\"\nprint(pending(slot()))",
        "false",
    ),
    h(
        "startMap",
        "(q: slot, f: fn(i32): i32): work",
        "Apply a simple top-level function to every element on another thread.",
        "import { slot, submit, resultBuffer } from \"std.task\"\nimport { buffer, borrowRead, read } from \"std.resource\"\nfn next(x: i32): i32 => x + 1\nconst q = slot()\nsubmit(q, buffer(2))\nparallel { print(read(borrowRead(resultBuffer(startMap(q, next))), 0)) }",
        "1",
    ),
    h(
        "startScan",
        "(q: slot): work",
        "Turn the waiting buffer into running totals on another thread.",
        "import { slot, submit, join } from \"std.task\"\nimport { buffer } from \"std.resource\"\nconst q = slot()\nsubmit(q, buffer(4))\nparallel { print(join(startScan(q))) }",
        "completed",
    ),
    h(
        "status",
        "(t: ticket): string",
        "What became of a submit, such as queued, received, cancelled, started or full.",
        "import { slot, submit } from \"std.task\"\nimport { buffer } from \"std.resource\"\nconst q = slot()\nprint(status(submit(q, buffer(1))), status(submit(q, buffer(1))))",
        "queued full",
    ),
    h(
        "submit",
        "(q: slot, b: buffer): ticket",
        "Hand a buffer over. If the slot refuses it, you keep it; check with status.",
        "import { slot, status } from \"std.task\"\nimport { buffer } from \"std.resource\"\nconst q = slot()\nconst t = submit(q, buffer(1))\nprint(status(t))",
        "queued",
    ),
];

static TIME: &[Entry] = &[
    h(
        "formatUtc",
        "",
        "Unix milliseconds as a UTC date and time. Empty outside the years 1 to 9999.",
        "print(formatUtc(0))",
        "1970-01-01T00:00:00.000Z",
    ),
    h(
        "monotonicNanos",
        "(): i64",
        "A clock that never goes back. Subtract two readings to measure time.",
        "const start = monotonicNanos()\nprint(monotonicNanos() >= start)",
        "true",
    ),
    h(
        "unixMillis",
        "(): i64",
        "Milliseconds since 1970-01-01 UTC. Can go back when the clock is set.",
        "import { formatUtc } from \"std.time\"\nprint(formatUtc(unixMillis()))",
        "",
    ),
];

static TUI: &[Entry] = &[
    h(
        "beside",
        "(left: string, right: string, gap: i32): string",
        "Put two blocks of text side by side, gap columns apart.",
        "print(beside(\"a\\nb\", \"1\\n2\", 2))",
        "a  1\nb  2",
    ),
    h(
        "chart",
        "(samples: f64[], mode: string, width: i32, height: i32): string",
        "Draw 1 to 4096 numbers as text. mode is line or bar.",
        "print(chart([1, 4, 3, 6], \"bar\", 8, 4))",
        "",
    ),
    h(
        "closeScreen",
        "(): bool",
        "Leave the interactive screen and restore the terminal.",
        "import { openScreen } from \"std.tui\"\nif openScreen(false) { closeScreen() }",
        "",
    ),
    h(
        "drawFrame",
        "(text: string): i32",
        "Show text on the open screen, sending only what changed. Returns the bytes sent.",
        "import { openScreen, closeScreen, readEvent } from \"std.tui\"\nif openScreen(false) {\n  defer closeScreen()\n  drawFrame(\"Press a key\")\n  readEvent(5000)\n}",
        "",
    ),
    h(
        "drawStyled",
        "(text: string, colors: i32[]): i32",
        "Like drawFrame, with a color from 0 to 16 for each line. 2 is red, 3 is green.",
        "import { openScreen, closeScreen, readEvent } from \"std.tui\"\nif openScreen(false) {\n  defer closeScreen()\n  drawStyled(\"stop\\ngo\", [2, 3])\n  readEvent(5000)\n}",
        "",
    ),
    h(
        "gauge",
        "(ratio: f64, width: i32): string",
        "Draw a progress bar for a ratio from 0 to 1.",
        "print(gauge(0.5, 16))",
        "[#####----]  50%",
    ),
    h(
        "menu",
        "(items: string[], active: i32, width: i32): string",
        "Draw a list and mark the active item, counted from 0.",
        "print(menu([\"Trend\", \"Mesh\"], 0, 9))",
        "> Trend\n  Mesh",
    ),
    h(
        "openScreen",
        "(mouse: bool): bool",
        "Take over the terminal. False, and no change, when there is no terminal.",
        "import { closeScreen } from \"std.tui\"\nif openScreen(false) { closeScreen() }",
        "",
    ),
    h(
        "panel",
        "(title: string, body: string, width: i32, height: i32, focus: bool): string",
        "Draw a box around text. Its size includes the border; longer text is cut.",
        "print(panel(\"Log\", \"ready\", 11, 3, false))",
        "",
    ),
    h(
        "readEvent",
        "(ms: i32): object",
        "Wait for a key, mouse action or resize on the open screen. See kind and key.",
        "import { openScreen, closeScreen } from \"std.tui\"\nif openScreen(false) {\n  defer closeScreen()\n  print(readEvent(5000).kind)\n}",
        "",
    ),
    h(
        "terminalInfo",
        "(): object",
        "Whether the terminal is interactive, its cols and rows, and if it shows color.",
        "const t = terminalInfo()\nprint(t.interactive, t.cols, t.rows)",
        "",
    ),
    h(
        "wireframe",
        "(xyz: f64[], edges: i32[], yaw: f64, pitch: f64, width: i32, height: i32): string",
        "Draw a 3D shape. edges lists pairs of point numbers; angles are in radians.",
        "print(wireframe([-1, -1, 0, 1, -1, 0, 0, 1, 0], [0, 1, 1, 2, 2, 0], 0.4, 0.2, 20, 7))",
        "",
    ),
];

static UNICODE: &[Entry] = &[
    h(
        "isAlphabetic",
        "(text: string): bool",
        "Whether the text has only letters, of any language. Empty text does not count.",
        "print(isAlphabetic(\"é\"), isAlphabetic(\"1\"))",
        "true false",
    ),
    h(
        "isAlphanumeric",
        "(text: string): bool",
        "Whether the text has only letters and numbers, of any language, and is not empty.",
        "print(isAlphanumeric(\"1\"), isAlphanumeric(\"-\"))",
        "true false",
    ),
    h(
        "isWhitespace",
        "(text: string): bool",
        "Whether the text has only spaces, tabs, newlines and similar, and is not empty.",
        "print(isWhitespace(\" \"), isWhitespace(\"a\"))",
        "true false",
    ),
    h(
        "quoteChar",
        "(char: string): string",
        "One character in quotes, with an escape if needed, for error messages.",
        "print(quoteChar(\"a\"), quoteChar(\"\\n\"))",
        "",
    ),
    h(
        "utf8ByteAt",
        "(text: string, index: i32): i32",
        "One byte of the UTF-8 form, from 0 to 255.",
        "print(utf8ByteAt(\"é\", 0))",
        "195",
    ),
    h(
        "utf8Length",
        "(text: string): i32",
        "The size in UTF-8 bytes. text.length counts characters.",
        "print(utf8Length(\"é\"), \"é\".length)",
        "2 1",
    ),
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::value::Type;
    use std::collections::BTreeSet;

    fn matches(shown: &str, actual: &Type) -> bool {
        let expected = match actual {
            // The registry leaves the exact rule to the implementation.
            Type::Dynamic => return !shown.is_empty() && !shown.to_lowercase().contains("dynamic"),
            Type::I32 => "i32",
            Type::I64 => "i64",
            Type::Number => "f64",
            Type::Bool => "bool",
            Type::String => "string",
            Type::Buffer => "buffer",
            Type::Lease => "lease",
            Type::TaskSlot => "slot",
            Type::Ticket => "ticket",
            Type::Work => "work",
            Type::Kernel => "fn(i32): i32",
            Type::Socket => "socket",
            Type::Device => "device",
            Type::Regex => "regex",
            Type::DynArray(element) if **element == Type::String => "string[]",
            other => panic!("name the type {other:?}"),
        };
        shown == expected
    }

    #[test]
    fn every_standard_export_has_help_and_nothing_else_does() {
        // The registries are matches, so read the module names from their source.
        let registered = [include_str!("../stdlib.rs"), include_str!("industrial.rs")]
            .iter()
            .flat_map(|source| source.lines())
            .filter_map(|line| line.trim().strip_prefix("\"std."))
            .filter_map(|line| line.split_once("\" =>"))
            .map(|(name, _)| format!("std.{name}"))
            .filter(|name| name != "std.abiProbe")
            .collect::<BTreeSet<_>>();
        let described = MODULES.iter().map(|m| m.0.to_owned()).collect();
        assert_eq!(registered, described);
        assert!(MODULES.is_sorted_by_key(|m| m.0));
        let mut count = 0;
        for &(path, entries) in MODULES {
            let mut names = BTreeSet::new();
            match lookup(path).unwrap() {
                StandardModule::Collections => names.extend(
                    [
                        "HashMap", "HashSet", "Map", "Queue", "Set", "Stack", "Vector",
                    ]
                    .map(String::from),
                ),
                StandardModule::Builtins(ops) => {
                    names.extend(ops.iter().map(|op| op.name().into()))
                }
                StandardModule::Source(source, ops) => {
                    names.extend(crate::syntax::parse(source).unwrap().exports);
                    names.extend(ops.iter().map(|op| op.name().into()));
                }
            }
            let shown: Vec<_> = entries.iter().map(|e| e.name.to_owned()).collect();
            assert_eq!(shown, names.into_iter().collect::<Vec<_>>(), "{path}");
            count += shown.len();
        }
        assert_eq!(count, 188);
    }

    #[test]
    fn signatures_agree_with_the_registry() {
        // These accept more types than the registry names, or keep the type.
        const WIDER: [&str; 4] = ["min", "max", "abs", "clamp"];
        for &(path, entries) in MODULES {
            for entry in entries {
                let usage = entry.usage(path);
                let at = format!("{path}: {usage}");
                assert!(entry.text.len() <= 90 && entry.text.ends_with('.'), "{at}");
                assert!(!entry.example.is_empty(), "{at}");
                let ops = match lookup(path).unwrap() {
                    StandardModule::Builtins(ops) | StandardModule::Source(_, ops) => ops,
                    StandardModule::Collections => &[],
                };
                let Some(op) = ops.iter().find(|op| op.name() == entry.name) else {
                    // The declaration itself, or a class.
                    assert!(usage.len() > entry.name.len(), "{at}");
                    continue;
                };
                let (params, result) = op.signature();
                let ranges = parameters(&usage);
                let end = ranges
                    .last()
                    .map_or(usage.find('(').unwrap() + 1, |r| r.end);
                let shown: Vec<_> = ranges.into_iter().map(|r| &usage[r]).collect();
                assert_eq!(shown.len(), params.len(), "{at}");
                for (shown, actual) in shown.iter().zip(params) {
                    let ty = shown.split_once(": ").map_or("any", |p| p.1);
                    // An i32 is accepted wherever an f64 is.
                    let wide =
                        ty == "number" && (*actual == Type::Number || WIDER.contains(&entry.name));
                    assert!(wide || matches(ty, actual), "{at}: {shown}");
                }
                let shown = usage[end + 1..].trim_start_matches(": ");
                if op.pair().is_some() {
                    assert!(usage.starts_with("const ") && shown.is_empty(), "{at}");
                } else if entry.name == "setExitCode" {
                    assert!(shown.is_empty(), "{at}"); // It has no value to use.
                } else {
                    let wide = shown == "number" && WIDER.contains(&entry.name);
                    assert!(wide || matches(shown, &result), "{at}");
                }
            }
        }
    }
}
