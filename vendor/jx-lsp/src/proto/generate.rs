use super::{Field, Message, Scalar};
use std::fmt::Write;

impl Scalar {
    fn wire(self) -> u32 {
        match self {
            Self::Sfixed64 => 1,
            Self::String | Self::Bytes => 2,
            Self::Fixed32 | Self::Sfixed32 => 5,
            _ => 0,
        }
    }

    fn layout(self) -> (&'static str, &'static str) {
        match self {
            Self::Bool => ("bool", "false"),
            Self::String => ("string", "\"\""),
            Self::Bytes => ("i32[]", "[]"),
            Self::Int32 | Self::Sint32 | Self::Sfixed32 => ("i32", "0"),
            _ => ("i64", "0"),
        }
    }

    fn read(self) -> &'static str {
        match self {
            Self::Int32 => "$signed32(r.varint())",
            Self::Int64 => "r.varint()",
            Self::Uint32 => "r.varint() & 4294967295",
            Self::Sint32 => "i32($unzig(r.varint() & 4294967295))",
            Self::Sint64 => "$unzig(r.varint())",
            Self::Bool => "r.varint() != 0",
            Self::Fixed32 => "r.fixed(4)",
            Self::Sfixed32 => "$signed32(r.fixed(4))",
            Self::Sfixed64 => "r.fixed(8)",
            Self::String => "$readText(r)",
            Self::Bytes => "r.block()",
        }
    }

    fn write(self, out: &mut String, sink: &str, value: &str) {
        if matches!(self, Self::Uint32 | Self::Fixed32) {
            writeln!(
                out,
                "if {value} < 0 {{ return $Encoded(false, []) }}
if {value} > 4294967295 {{ return $Encoded(false, []) }}"
            )
            .unwrap();
        }
        let call = match self {
            Self::Sint32 | Self::Sint64 => format!("{sink}.varint($zig({value}))"),
            Self::Bool => format!("{sink}.varint({value} ? 1 : 0)"),
            Self::Fixed32 | Self::Sfixed32 => format!("{sink}.fixed({value}, 4)"),
            Self::Sfixed64 => format!("{sink}.fixed({value}, 8)"),
            Self::String => format!("$writeText({sink}, {value})"),
            Self::Bytes => format!("{sink}.block({value})"),
            _ => format!("{sink}.varint({value})"),
        };
        writeln!(out, "{call}").unwrap();
    }
}

impl Field {
    fn encode(&self, out: &mut String) {
        let value = format!("m.{}", self.name);
        let wire = self.scalar.wire();
        let tag = self.number * 8 + wire;
        if self.repeated {
            writeln!(out, "if {value}.length > 0 {{").unwrap();
            if wire != 2 {
                writeln!(
                    out,
                    "w.varint({})\nconst packed = $Writer()",
                    self.number * 8 + 2
                )
                .unwrap();
            }
            writeln!(out, "for item in {value} {{").unwrap();
            if wire == 2 {
                writeln!(out, "w.varint({tag})").unwrap();
                self.scalar.write(out, "w", "item");
                out.push_str("if !w.ok { return $Encoded(false, []) }\n}\n");
            } else {
                self.scalar.write(out, "packed", "item");
                out.push_str(
                    "if !packed.ok { return $Encoded(false, []) }\n}\nw.block(packed.data)\n",
                );
            }
        } else {
            let test = if wire == 2 {
                format!("{value}.length != 0")
            } else {
                format!("{value} != {}", self.scalar.layout().1)
            };
            writeln!(out, "if {test} {{\nw.varint({tag})").unwrap();
            self.scalar.write(out, "w", &value);
        }
        out.push_str("}\n");
    }

    fn decode(&self, out: &mut String) {
        let field = &self.name;
        let read = self.scalar.read();
        let wire = self.scalar.wire();
        writeln!(out, "if tag == {} {{", self.number * 8 + wire).unwrap();
        if self.repeated {
            writeln!(out, "m.{field}.push({read})").unwrap();
        } else {
            writeln!(out, "m.{field} = {read}").unwrap();
        }
        out.push_str("continue\n}\n");
        if self.repeated && wire != 2 {
            // Constrain each packed read to its own payload, even if the
            // following field starts with a valid continuation byte.
            writeln!(
                out,
                "if tag == {} {{
const stop = r.end()
r.limit = stop
while r.pos < stop {{
m.{field}.push({read})
if !r.ok {{ break }}
}}
r.limit = input.length
continue
}}",
                self.number * 8 + 2
            )
            .unwrap();
        }
    }
}

impl Message {
    pub(super) fn emit(&self, out: &mut String) {
        let name = &self.name;
        write!(out, "export class {name}(").unwrap();
        for field in &self.fields {
            let (ty, initial) = field.scalar.layout();
            if field.repeated {
                write!(out, "{}: {ty}[] = [], ", field.name).unwrap();
            } else {
                write!(out, "{}: {ty} = {initial}, ", field.name).unwrap();
            }
        }
        writeln!(
            out,
            "unknownFields: i32[] = []) {{}}
class $Decoded{name}(ok: bool, value: {name}, offset: i32) {{}}
fn $empty{name}(): {name} => {name}()
export fn encode{name}(m: {name}): $Encoded {{
const w = $Writer()"
        )
        .unwrap();
        for field in &self.fields {
            field.encode(out);
        }
        writeln!(
            out,
            "return $finish(w, m.unknownFields)
}}
export fn decode{name}(input: i32[]): $Decoded{name} {{
if !$octets(input) {{ return $Decoded{name}(false, $empty{name}(), 0) }}
const m = $empty{name}()
const r = $Reader(input, input.length)
let start = 0
while r.pos < r.limit {{
if !r.ok {{ break }}
start = r.pos
const tag = r.tag()
if !r.ok {{ break }}"
        )
        .unwrap();
        for field in &self.fields {
            field.decode(out);
        }
        writeln!(
            out,
            "r.skip(tag)
if !r.ok {{ break }}
for i in start..r.pos {{ m.unknownFields.push(input[i]) }}
}}
if !r.ok {{ return $Decoded{name}(false, $empty{name}(), start) }}
return $Decoded{name}(true, m, r.pos)
}}"
        )
        .unwrap();
    }
}
