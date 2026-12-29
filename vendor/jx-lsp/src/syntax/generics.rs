//! A local class template is checked by the class parser at its declaration.
//! Replay those same tokens once per requested scalar type, with a binding
//! consulted only in type positions. This retains source locations and lets
//! the regular class linker handle methods, constructors and nominal identity.
use super::{
    CallArgs, Expr, Expression, Kind, Parser, Pos, Program, Result, Statement, Stmt, Token, Type,
    Value, bind_named,
};
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub(super) struct Generics<'a> {
    pub(super) templates: HashMap<String, Template<'a>>,
    pub(super) binding: Option<Binding>,
    pub(super) collections: HashMap<String, super::collections::Family>,
    pub(super) instances: HashMap<String, super::Collection>,
    pub(super) collection_imports: Vec<super::ImportDecl>,
    seen: HashSet<String>,
    pending: Vec<(&'a [Token], Type)>,
}

pub(super) struct Binding {
    class: String,
    parameter: String,
    ty: Type,
}

pub(super) struct Template<'a> {
    tokens: &'a [Token],
    parameter: String,
    fields: Vec<String>,
    types: Vec<Type>,
    required: usize,
}

pub(super) fn scalar_name(ty: &Type) -> &'static str {
    match ty {
        Type::I32 => "i32",
        Type::I64 => "i64",
        Type::Number => "f64",
        Type::Bool => "bool",
        Type::String => "string",
        _ => unreachable!("only scalar specializations"),
    }
}

fn instance_name(name: &str, ty: &Type) -> String {
    format!("{name}<{}>", scalar_name(ty))
}

impl Template<'_> {
    fn infer(&self, name: &str, mut ty: Option<Type>, args: &CallArgs, pos: Pos) -> Result<Type> {
        let slots = bind_named(
            name,
            &self.fields,
            self.required,
            args.values.len(),
            &args.named,
            pos,
        )?;
        let explicit = ty.is_some();
        let mut constrain = |expr: &Expr| {
            // Calls, including conversions, can be shadowed. Do not guess
            // their return type or evaluate user expressions during parsing.
            let found = match &expr.kind {
                Expression::Literal(Value::Int(_)) => Type::I32,
                Expression::Literal(Value::Long(_)) => Type::I64,
                Expression::Literal(Value::Number(_)) => Type::Number,
                Expression::Literal(Value::Bool(_)) => Type::Bool,
                Expression::Literal(Value::Text(_)) | Expression::Template(_) => Type::String,
                _ => return Ok(()),
            };
            if let Some(expected) = &ty {
                // Explicit scalar arguments inherit ordinary widening at a
                // typed boundary. Inference never picks a width by order.
                let widens =
                    explicit && found == Type::I32 && matches!(expected, Type::I64 | Type::Number);
                if *expected != found && !widens {
                    return Err(expr.pos.error(format!(
                        "conflicting types for '{}' in '{name}': expected {}, got {}",
                        self.parameter,
                        scalar_name(expected),
                        scalar_name(&found)
                    )));
                }
            } else {
                ty = Some(found);
            }
            Ok(())
        };
        for (slot, arg) in slots.into_iter().zip(&args.values) {
            match (&self.types[slot], &arg.kind) {
                (Type::Named(t), _) if t == &self.parameter => constrain(arg)?,
                (Type::DynArray(elem), Expression::Array(items)) if matches!(&**elem, Type::Named(t) if t == &self.parameter) => {
                    for item in items {
                        constrain(item)?;
                    }
                }
                _ => {}
            }
        }
        ty.ok_or_else(|| {
            pos.error(format!(
                "cannot infer type parameter '{}' for '{name}'; specify a type argument",
                self.parameter
            ))
        })
    }
}

impl<'a> Parser<'a> {
    pub(super) fn is_generic_class(&self, name: &str) -> bool {
        self.generics.templates.contains_key(name) || self.generics.collections.contains_key(name)
    }

    fn angle_name(&mut self, class: &str, declaration: bool) -> Result<(String, Pos)> {
        let open = self.bump().pos;
        let arity = || {
            open.error(format!(
                "'{class}' expects exactly one type {}",
                if declaration { "parameter" } else { "argument" }
            ))
        };
        if self.peek().kind == Kind::Symbol(">") {
            return Err(arity());
        }
        let pos = self.peek().pos;
        let name = self.name()?;
        match self.peek().kind {
            Kind::Symbol(",") => return Err(arity()),
            Kind::Symbol(">=") => return Err(self.error("separate '>' and '=' with a space")),
            Kind::Symbol("<" | "[") => {
                return Err(self.error("generic type arguments must be scalar types"));
            }
            _ => self.expect(">")?,
        }
        if let Some(marks) = &mut self.marks {
            marks.generic_angles.extend([open, self.last.pos]);
        }
        Ok((name, pos))
    }

    pub(super) fn class_name(
        &mut self,
        name: String,
        specialization: Option<Type>,
    ) -> Result<String> {
        if self.peek().kind != Kind::Symbol("<") {
            return Ok(name);
        }
        let (parameter, pos) = self.angle_name(&name, true)?;
        if parameter == name || Self::primitive_type(&parameter).is_some() {
            return Err(pos.error(format!("invalid type parameter '{parameter}'")));
        }
        let concrete = specialization
            .as_ref()
            .map_or_else(|| name.clone(), |ty| instance_name(&name, ty));
        self.generics.binding = Some(Binding {
            class: name,
            ty: specialization.unwrap_or_else(|| Type::Named(parameter.clone())),
            parameter,
        });
        Ok(concrete)
    }

    pub(super) fn register_template(&mut self, tokens: &'a [Token], generated: &[Stmt]) {
        let binding = self.generics.binding.take().unwrap();
        let Statement::Function(_, params, ..) = &generated[0].kind else {
            unreachable!("the class constructor precedes its methods")
        };
        let template = Template {
            tokens,
            parameter: binding.parameter,
            fields: params.iter().map(|p| p.name.clone()).collect(),
            types: params.iter().map(|p| p.ty.clone()).collect(),
            required: super::Param::required_count(params),
        };
        self.generics.templates.insert(binding.class, template);
    }

    fn argument_type(&mut self, class: &str) -> Result<Type> {
        let (name, pos) = self.angle_name(class, false)?;
        Self::primitive_type(&name).ok_or_else(|| pos.error(format!(
            "unsupported type argument '{name}' for '{class}'; expected i32, i64, f64, bool or string"
        )))
    }

    fn schedule(&mut self, name: &str, ty: Type) -> String {
        let instance = instance_name(name, &ty);
        if self.generics.seen.insert(instance.clone()) {
            self.generics
                .pending
                .push((self.generics.templates[name].tokens, ty));
        }
        instance
    }

    pub(super) fn named_type(&mut self, name: String, pos: Pos) -> Result<Type> {
        if let Some(binding) = &self.generics.binding {
            if name == binding.parameter {
                return Ok(binding.ty.clone());
            }
            if name == binding.class || self.is_generic_class(&name) {
                return Err(pos.error("nested generic classes are not supported"));
            }
        }
        if self.generics.collections.contains_key(&name) {
            return self.collection_type(&name, pos).map(Type::Named);
        }
        if self.is_generic_class(&name) {
            if self.peek().kind != Kind::Symbol("<") {
                return Err(pos.error(format!("'{name}' expects exactly one type argument")));
            }
            let ty = self.argument_type(&name)?;
            return Ok(Type::Named(self.schedule(&name, ty)));
        }
        Ok(Self::primitive_type(&name).unwrap_or(Type::Named(name)))
    }

    pub(super) fn constructor_type(&mut self, name: &str, pos: Pos) -> Result<Option<Type>> {
        if let Some(binding) = &self.generics.binding
            && (name == binding.class || self.is_generic_class(name))
            && matches!(self.peek().kind, Kind::Symbol("(" | "<"))
        {
            return Err(pos.error("nested generic classes are not supported"));
        }
        // Only an already declared template can introduce type arguments.
        // In particular, a < b > (c) remains a pair of comparisons.
        if !self.is_generic_class(name) || self.peek().kind != Kind::Symbol("<") {
            return Ok(None);
        }
        let ty = self.argument_type(name)?;
        if self.peek().kind != Kind::Symbol("(") {
            return Err(self.error("expected '(' after generic constructor type argument"));
        }
        Ok(Some(ty))
    }

    pub(super) fn constructor_name(
        &mut self,
        name: String,
        explicit: Option<Type>,
        args: &CallArgs,
        pos: Pos,
    ) -> Result<String> {
        if self.generics.instances.contains_key(&name) && !args.values.is_empty() {
            return Err(pos.error(format!("'{name}' expects no constructor arguments")));
        }
        let Some(template) = self.generics.templates.get(&name) else {
            return Ok(name);
        };
        let ty = template.infer(&name, explicit, args, pos)?;
        Ok(self.schedule(&name, ty))
    }

    pub(super) fn check_generic_initializer(&self, ty: &Type, value: &Expr) -> Result<()> {
        // Only direct constructor calls have a known result here. Different
        // import names can refer to the same standard collection type.
        let (Type::Named(expected), Expression::Call(actual, _)) = (ty, &value.kind) else {
            return Ok(());
        };
        let instances = &self.generics.instances;
        let known = |name: &str| self.generics.seen.contains(name) || instances.contains_key(name);
        let same = expected == actual
            || instances
                .get(expected)
                .is_some_and(|id| Some(id) == instances.get(actual));
        if !same && known(expected) && known(actual) {
            return Err(value.pos.error(format!(
                "expected matching struct type '{expected}', got '{actual}'"
            )));
        }
        Ok(())
    }

    pub(super) fn instantiate_classes(&mut self, program: &mut Program) -> Result<()> {
        // Defer expansion until outside the recursive expression parser.
        // Each template has at most five distinct, non-recursive instances.
        for (tokens, ty) in self.generics.pending.drain(..) {
            let mut parser = Parser::new(tokens);
            let (decl, generated) =
                parser.class(&mut program.parents, &mut program.components, Some(ty))?;
            program.body.push(decl);
            program.body.extend(generated);
        }
        Ok(())
    }
}
