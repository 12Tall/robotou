//! A collection specialization is a real standard module shared across the
//! import graph. Only the parser can construct the closed set of type arguments.
use super::{generics::scalar_name, *};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Family {
    Map,
    Set,
    Queue,
    Stack,
    Vector,
}

impl Family {
    fn name(self) -> &'static str {
        match self {
            Self::Map => "Map",
            Self::Set => "Set",
            Self::Queue => "Queue",
            Self::Stack => "Stack",
            Self::Vector => "Vector",
        }
    }

    fn exported(name: &str) -> Option<Self> {
        Some(match name {
            "Map" | "HashMap" => Self::Map,
            "Set" | "HashSet" => Self::Set,
            "Queue" => Self::Queue,
            "Stack" => Self::Stack,
            "Vector" => Self::Vector,
            _ => return None,
        })
    }

    fn template(self) -> &'static str {
        match self {
            Self::Map => include_str!("../stdlib/collections/map.jx"),
            Self::Set => include_str!("../stdlib/collections/set.jx"),
            Self::Queue => include_str!("../stdlib/collections/queue.jx"),
            Self::Stack => include_str!("../stdlib/collections/stack.jx"),
            Self::Vector => include_str!("../stdlib/collections/vector.jx"),
        }
    }
}

/// The JX source of an exported collection. K and V, or T, stand for its type
/// arguments.
pub(crate) fn template(name: &str) -> Option<&'static str> {
    Family::exported(name).map(Family::template)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Collection {
    family: Family,
    first: &'static str,
    second: Option<&'static str>,
}

impl Collection {
    pub(crate) fn name(self) -> String {
        self.local_name(self.family.name())
    }

    fn local_name(self, name: &str) -> String {
        match self.second {
            Some(value) => format!("{name}<{},{}>", self.first, value),
            None => format!("{name}<{}>", self.first),
        }
    }

    pub(crate) fn uses_string_hash(self) -> bool {
        matches!(self.family, Family::Map | Family::Set) && self.first == "string"
    }

    pub(crate) fn program(self) -> Result<Program> {
        let mut source = String::new();
        if matches!(self.family, Family::Map | Family::Set) {
            source.push_str(match self.first {
                "bool" => "fn hashKey(key: bool): i32 => key ? 1 : 0\n",
                "i32" => "fn hashKey(key: i32): i32 => key ^ (key >>> 16)\n",
                "i64" => "fn hashKey(key: i64): i32 { const x = key ^ (key >>> 32); return i32((x ^ (x >>> 16)) & 2147483647) }\n",
                "string" => "", // A private builtin hashes UTF-8 bytes in one pass.
                _ => unreachable!("only hashable keys"),
            });
        }
        if self.family == Family::Set {
            source.push_str(Family::Map.template());
        }
        source.push_str(self.family.template());
        let mut tokens = lex(&source)?;
        let value_type = self.second.unwrap_or("bool");
        // Substitute only complete identifiers in trusted, embedded templates.
        // Private storage and helpers cannot be spelled in user source.
        for token in &mut tokens {
            let Kind::Word(word) = &mut token.kind else {
                continue;
            };
            match word.as_str() {
                "T" | "K" => *word = self.first.into(),
                "V" => *word = value_type.into(),
                // Deleted rows and spare slots must not retain removed strings.
                "EMPTY_SLOT" | "EMPTY_VALUE" => {
                    let ty = if word == "EMPTY_VALUE" {
                        value_type
                    } else {
                        self.first
                    };
                    token.kind = match ty {
                        "string" => Kind::Text(String::new()),
                        "bool" => Kind::Word("false".into()),
                        "f64" => Kind::Number("0.0".into()),
                        _ => Kind::Number("0".into()),
                    };
                }
                name if name == self.family.name() => *word = self.name(),
                name if name.starts_with('_') => word.insert_str(0, "#collection@"),
                _ => {}
            }
        }
        let mut program = Parser::new(&tokens).program()?;
        if self.family == Family::Set {
            program.exports.remove("Map");
        }
        Ok(program)
    }
}

impl Parser<'_> {
    pub(super) fn register_collections(
        &mut self,
        decl: &mut ImportDecl,
        program: &mut Program,
    ) -> Result<()> {
        for item in decl.names.drain(..) {
            let Some(family) = Family::exported(&item.exported) else {
                return Err(item.pos.error(format!(
                    "module 'std.collections' does not export '{}'",
                    item.exported
                )));
            };
            item.check_struct_name()?;
            program
                .collection_aliases
                .push((item.name.clone(), family, item.pos));
            self.generics.collections.insert(item.name, family);
        }
        Ok(())
    }

    fn collection_scalar(&mut self) -> Result<&'static str> {
        let pos = self.peek().pos;
        let name = self.name()?;
        let Some(ty) = Self::primitive_type(&name) else {
            return Err(pos.error(format!(
                "unsupported collection type argument '{name}'; expected i32, i64, f64, bool or string"
            )));
        };
        Ok(scalar_name(&ty))
    }

    pub(super) fn collection_type(&mut self, name: &str, pos: Pos) -> Result<String> {
        if self.generics.binding.is_some() {
            return Err(pos.error("nested generic classes are not supported"));
        }
        let family = self.generics.collections[name];
        let arity = || {
            pos.error(format!(
                "'{name}' expects {}",
                if family == Family::Map {
                    "two type arguments"
                } else {
                    "one type argument"
                }
            ))
        };
        let open = self.peek().pos;
        if !self.take("<") || self.peek().kind == Kind::Symbol(">") {
            return Err(arity());
        }
        let key_pos = self.peek().pos;
        let first = self.collection_scalar()?;
        if matches!(family, Family::Map | Family::Set) && first == "f64" {
            return Err(key_pos.error("collection keys must be i32, i64, bool or string"));
        }
        let second = if family == Family::Map {
            if !self.take(",") || self.peek().kind == Kind::Symbol(">") {
                return Err(arity());
            }
            Some(self.collection_scalar()?)
        } else {
            None
        };
        if self.peek().kind == Kind::Symbol(",") {
            return Err(arity());
        }
        if self.peek().kind == Kind::Symbol(">=") {
            return Err(self.error("separate '>' and '=' with a space"));
        }
        self.expect(">")?;
        if let Some(marks) = &mut self.marks {
            marks.generic_angles.extend([open, self.last.pos]);
        }
        let spec = Collection {
            family,
            first,
            second,
        };
        let local = spec.local_name(name);
        if self
            .generics
            .instances
            .insert(local.clone(), spec)
            .is_none()
        {
            self.generics.collection_imports.push(ImportDecl {
                pos,
                path: "std.collections".into(),
                names: vec![ImportName {
                    pos,
                    exported: spec.name(),
                    name: local.clone(),
                }],
                collection: Some(spec),
            });
        }
        Ok(local)
    }
}
