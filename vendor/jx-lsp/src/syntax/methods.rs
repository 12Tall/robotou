use super::{
    Composition, Expr, Expression, FieldDecl, InterfaceMethod, Kind, Param, Parent, Parser, Pos,
    Result, Statement, Stmt, Type,
};
use std::{
    collections::{HashMap, HashSet},
    mem,
};

const RECEIVER: &str = "#this";

/// Resolve a class's own hidden methods once all its members are known.
pub fn lower_derived(
    methods: &mut [Stmt],
    fields: &[FieldDecl],
    method_names: &HashSet<String>,
    parent: Option<&Parent>,
    composition: Option<&Composition>,
) -> Result<()> {
    let components = composition
        .into_iter()
        .flat_map(|c| {
            c.items
                .iter()
                .map(|item| (item.binding(), item.field(c.layer)))
        })
        .collect();
    let updates = parent
        .map(|p| &p.updates)
        .or_else(|| composition.map(|c| &c.updates));
    Members {
        fields: fields.iter().map(|f| f.name.as_str()).collect(),
        components,
        methods: method_names,
        updates,
        derived: parent.is_some(),
    }
    .lower_methods(methods)
}

impl Parser<'_> {
    pub(super) fn interface_methods(&mut self) -> Result<Vec<InterfaceMethod>> {
        let mut methods = Vec::new();
        let mut names = HashSet::new();
        while !self.take("}") {
            if self.skip_empty() {
                continue;
            }
            if self.peek().kind == Kind::End {
                return Err(self.error("expected '}'"));
            }
            let pos = self.peek().pos;
            let name = self.name()?;
            if !names.insert(name.clone()) {
                return Err(pos.error(format!("duplicate method '{name}'")));
            }
            let params = self.interface_params()?;
            let result = self.required_annotation()?;
            if matches!(self.peek().kind, Kind::Symbol("{" | "=>")) {
                return Err(self.error("interface methods cannot have implementations"));
            }
            self.end_statement()?;
            methods.push(InterfaceMethod {
                name,
                params,
                result,
                pos,
            });
        }
        Ok(methods)
    }

    fn interface_params(&mut self) -> Result<Vec<Param>> {
        self.expect("(")?;
        let mut params = Vec::new();
        let mut names = HashSet::new();
        if self.take(")") {
            return Ok(params);
        }
        loop {
            if matches!(self.peek().kind, Kind::Symbol("[" | "{")) {
                return Err(self.error("interface parameters cannot be destructured"));
            }
            let param = self.param(true)?;
            if param.name == "this" {
                return Err(param
                    .pos
                    .error("cannot declare 'this' in an interface method"));
            }
            if !names.insert(param.name.clone()) {
                return Err(param
                    .pos
                    .error(format!("duplicate parameter '{}'", param.name)));
            }
            if self.peek().kind == Kind::Symbol("=") {
                return Err(self.error("interface parameters cannot have defaults"));
            }
            params.push(param);
            if self.take(")") {
                return Ok(params);
            }
            self.expect(",")?;
        }
    }

    pub(super) fn class_methods(
        &mut self,
        class: &str,
        fields: &[Param],
        mut parent: Option<&mut Parent>,
        composition: Option<&mut Composition>,
    ) -> Result<Vec<Stmt>> {
        let fields = fields.iter().map(|p| p.name.as_str()).collect();
        let mut method_names = HashSet::new();
        self.method_updates = Some(HashSet::new());
        // The class bypasses statement(); charge the same depth as a top-level
        // function so its body cannot declare nested functions or structs.
        self.stmt_depth += 1;
        let methods = self.method_declarations(
            class,
            &fields,
            &mut method_names,
            parent.as_mut().map(|p| &mut p.overrides),
        );
        self.stmt_depth -= 1;
        let updates = self.method_updates.take().unwrap();
        let mut methods = methods?;

        // Inherited and forwarded members aren't known until linking.
        if let Some(parent) = parent {
            parent.updates = updates;
        } else if let Some(composition) = composition {
            composition.updates = updates;
        } else {
            Members {
                fields,
                components: HashMap::new(),
                methods: &method_names,
                updates: Some(&updates),
                derived: false,
            }
            .lower_methods(&mut methods)?;
        }
        Ok(methods)
    }

    fn method_declarations(
        &mut self,
        class: &str,
        fields: &HashSet<&str>,
        method_names: &mut HashSet<String>,
        mut overrides: Option<&mut HashMap<String, Pos>>,
    ) -> Result<Vec<Stmt>> {
        let mut methods = Vec::new();
        while !self.take("}") {
            if self.skip_empty() {
                continue;
            }
            let (from, closures) = (self.tokens.len(), self.closures.len());
            let modifier = if self.starts_declaration("override") {
                let pos = self.bump().pos;
                if overrides.is_none() {
                    return Err(pos.error("'override' requires a parent class"));
                }
                Some(pos)
            } else {
                None
            };
            let mut pos = self.peek().pos;
            let mut name = self.name()?;
            let operator = name == "operator" && self.peek().kind != Kind::Symbol("(");
            if operator {
                let Kind::Symbol(symbol) = self.peek().kind else {
                    return Err(self.error("expected one of + - * / % after 'operator'"));
                };
                name = super::operator_method(symbol)
                    .ok_or_else(|| {
                        self.error(format!("cannot overload '{symbol}'; expected + - * / %"))
                    })?
                    .into();
                pos = self.bump().pos;
                if let Some(marks) = &mut self.marks {
                    marks.unary.insert(pos); // keep the parameter list tight: +(rhs)
                }
            }
            if fields.contains(name.as_str()) {
                return Err(pos.error(format!("method '{name}' conflicts with a field")));
            }
            let hidden = format!("#{class}.{name}");
            if !method_names.insert(name.clone()) {
                return Err(pos.error(format!("duplicate method '{name}'")));
            }
            if let (Some(overrides), Some(modifier)) = (&mut overrides, modifier) {
                overrides.insert(name, modifier);
            }
            let (mut params, result, body) = self.function_tail(pos)?;
            if params.last().is_some_and(|p| p.rest) {
                return Err(pos.error("rest parameters require a free function"));
            }
            if operator {
                if params.len() != 1 || params[0].default.is_some() {
                    return Err(pos.error("operator requires exactly one required parameter"));
                }
                let mut empty = false;
                super::visit_returns(&body, &mut |e| {
                    empty |= matches!(e.kind, Expression::Literal(super::Value::Null));
                });
                if empty || !super::returns_on_all_paths(&body) {
                    return Err(pos.error("operator must return a value on every path"));
                }
            }
            params.insert(
                0,
                Param {
                    rest: false,
                    name: RECEIVER.into(),
                    ty: Type::Named(class.into()),
                    pos,
                    default: None,
                    default_source: None,
                    pattern: None,
                },
            );
            // A method with closures or of a generic class stays part of
            // its class item: other declarations come from its tokens.
            if self.shape.is_some()
                && self.closures.len() == closures
                && self.generics.binding.is_none()
            {
                self.methods.push((hidden.clone(), from, self.tokens.len()));
            }
            methods.push(Stmt {
                pos,
                kind: Statement::Function(hidden, params, result, body),
            });
        }
        Ok(methods)
    }
}

struct Scope<'a> {
    parent: Option<&'a Scope<'a>>,
    // Own just the names, so the AST can be rewritten in place.
    names: HashSet<String>,
}

impl Scope<'_> {
    fn child<'a>(&'a self, body: &[Stmt]) -> Scope<'a> {
        Scope {
            parent: Some(self),
            // A lexical declaration shadows members for the whole scope (TDZ).
            names: body
                .iter()
                .flat_map(|stmt| stmt.kind.declared_names())
                .map(str::to_owned)
                .collect(),
        }
    }

    fn contains(&self, name: &str) -> bool {
        let mut scope = Some(self);
        while let Some(current) = scope {
            if current.names.contains(name) {
                return true;
            }
            scope = current.parent;
        }
        false
    }
}

struct Members<'a> {
    fields: HashSet<&'a str>,
    components: HashMap<&'a str, String>,
    methods: &'a HashSet<String>,
    updates: Option<&'a HashSet<Pos>>,
    derived: bool,
}

impl Members<'_> {
    fn lower_methods(&self, methods: &mut [Stmt]) -> Result<()> {
        for stmt in methods {
            let Statement::Function(_, params, _, body) = &mut stmt.kind else {
                unreachable!("expected a hidden method");
            };
            debug_assert_eq!(params.first().map(|p| p.name.as_str()), Some(RECEIVER));
            self.lower(&mut params[1..], body)?;
        }
        Ok(())
    }

    fn lower(&self, params: &mut [Param], body: &mut [Stmt]) -> Result<()> {
        let mut scope = Scope {
            parent: None,
            names: HashSet::new(),
        };
        // All parameters are reserved for defaults, including later parameters
        // and destructured bindings. Body declarations are not in this scope.
        for (name, pos) in params.iter().flat_map(Param::bound_names) {
            Self::check_binding(name, pos)?;
            scope.names.insert(name.to_owned());
        }
        for param in params {
            if let Some(pattern) = &mut param.pattern {
                self.pattern_defaults(&scope, pattern)?;
            }
            if let Some(default) = &mut param.default {
                self.expr(&scope, default, 1)?;
            }
        }
        self.block(&scope, body)
    }

    fn pattern_defaults(&self, scope: &Scope<'_>, pattern: &mut super::Pattern) -> Result<()> {
        for default in pattern.defaults_mut() {
            self.expr(scope, default, 1)?;
        }
        Ok(())
    }

    fn check_binding(name: &str, pos: Pos) -> Result<()> {
        if name == "this" {
            return Err(pos.error("cannot declare 'this' in an instance method"));
        }
        Ok(())
    }

    fn receiver(pos: Pos) -> Expr {
        Expr {
            pos,
            kind: Expression::Name(RECEIVER.into()),
        }
    }

    fn field(&self, scope: &Scope<'_>, name: &str) -> bool {
        self.fields.contains(name) && !scope.contains(name)
    }

    fn method(&self, scope: &Scope<'_>, name: &str) -> bool {
        self.methods.contains(name) && !scope.contains(name)
    }

    fn component(&self, scope: &Scope<'_>, name: &str) -> Option<&String> {
        self.components.get(name).filter(|_| !scope.contains(name))
    }

    // 'super' is contextual: lexical bindings and fields can still be used as
    // ordinary receivers, and outside a derived method bare names stay ordinary.
    fn super_receiver(&self, scope: &Scope<'_>, name: &str) -> bool {
        name == "super"
            && !scope.contains(name)
            && !self.fields.contains(name)
            && !self.components.contains_key(name)
    }

    fn check_assignment(&self, scope: &Scope<'_>, name: &str, pos: Pos) -> Result<()> {
        if name == "this" || (self.derived && self.super_receiver(scope, name)) {
            return Err(pos.error(format!("cannot rebind '{name}'")));
        }
        if self.component(scope, name).is_some() {
            return Err(Self::component_assignment_error(name, pos));
        }
        Ok(())
    }

    fn component_assignment_error(name: &str, pos: Pos) -> crate::lexer::Error {
        pos.error(format!("cannot assign to component binding '{name}'"))
    }

    fn super_use_error(pos: Pos) -> crate::lexer::Error {
        pos.error("'super' can only be used to call a parent method (super.method())")
    }

    fn block(&self, scope: &Scope<'_>, body: &mut [Stmt]) -> Result<()> {
        let scope = scope.child(body);
        // A destructuring assignment is already a synthetic block of reads
        // followed by writes. Keep that ordering and the destination metadata
        // for contextual typing of literal RHS elements.
        if let [
            Stmt {
                kind: Statement::DefinePattern(pattern, ..),
                ..
            },
            writes @ ..,
        ] = body
        {
            for (binding, write) in pattern.bindings.iter_mut().zip(writes) {
                if let Some(name) = &mut binding.assignment_target {
                    self.check_assignment(&scope, name, binding.name_pos)?;
                    if self.field(&scope, name) {
                        // Encode the property destination, not a lexical name
                        // that could accidentally resolve to a module binding.
                        *name = format!("{RECEIVER}.{name}");
                        write.pos = binding.name_pos;
                    }
                }
            }
        }
        for stmt in body {
            self.statement(&scope, stmt)?;
        }
        Ok(())
    }

    fn statement(&self, scope: &Scope<'_>, stmt: &mut Stmt) -> Result<()> {
        use Statement::*;
        let pos = stmt.pos;
        if let Assign(name, _) = &stmt.kind {
            self.check_assignment(scope, name, pos)?;
            // An invalid use of a member must not silently mutate a global.
            if self.method(scope, name) {
                return Err(pos.error(format!("cannot assign to method '{name}'")));
            }
            if self.field(scope, name) {
                let Assign(name, rhs) = mem::replace(&mut stmt.kind, Break) else {
                    unreachable!();
                };
                // A plain 'x = x + y' is not an update. Only unwrap the
                // synthetic binary expression produced for 'x += y' or 'x++'.
                let (rhs, update, access_pos) =
                    if self.updates.is_some_and(|u| u.contains(&rhs.pos)) {
                        let Expression::Binary(op, lhs, rhs_expr) = rhs.kind else {
                            unreachable!("bare-name update contains a synthetic binary expression");
                        };
                        (*rhs_expr, Some((op, rhs.pos)), lhs.pos)
                    } else {
                        (rhs, None, pos)
                    };
                stmt.kind = AssignProperty {
                    target: Box::new(Self::receiver(access_pos)),
                    name,
                    access_pos,
                    rhs,
                    update,
                };
            }
        }
        match &mut stmt.kind {
            Define(param, _, rhs) => {
                Self::check_binding(&param.name, param.pos)?;
                self.expr(scope, rhs, 1)?;
            }
            DefinePattern(pattern, _, rhs) => {
                self.pattern_defaults(scope, pattern)?;
                for binding in &pattern.bindings {
                    Self::check_binding(&binding.name, binding.name_pos)?;
                }
                self.expr(scope, rhs, 1)?;
            }
            Assign(_, expr) | Return(expr) | Throw(expr) | Evaluate(expr) => {
                self.expr(scope, expr, 1)?
            }
            AssignIndex {
                target, index, rhs, ..
            } => {
                self.expr(scope, target, 1)?;
                self.expr(scope, index, 1)?;
                self.expr(scope, rhs, 1)?;
            }
            AssignProperty {
                target,
                name,
                access_pos,
                rhs,
                ..
            } => {
                if matches!(&target.kind, Expression::Name(receiver) if receiver == "this")
                    && self.components.contains_key(name.as_str())
                {
                    return Err(Self::component_assignment_error(name, *access_pos));
                }
                self.expr(scope, target, 1)?;
                self.expr(scope, rhs, 1)?;
            }
            Defer { call, .. } => {
                self.expr(scope, call, 1)?;
                if !matches!(call.kind, Expression::Call(..)) {
                    return Err(call.pos.error("defer requires a direct function call"));
                }
            }
            Print(args) => self.exprs(scope, args, 1)?,
            Block(body) => self.block(scope, body)?,
            Try(a, b) => {
                self.block(scope, a)?;
                self.block(scope, b)?;
            }
            If(test, yes, no) => {
                self.expr(scope, test, 1)?;
                self.block(scope, yes)?;
                self.block(scope, no)?;
            }
            While(test, body) | DoWhile(test, body) => {
                self.expr(scope, test, 1)?;
                self.block(scope, body)?;
            }
            Switch(value, arms) => {
                self.expr(scope, value, 1)?;
                for arm in arms {
                    if let Some(test) = &mut arm.test {
                        self.expr(scope, test, 1)?;
                    }
                    self.block(scope, &mut arm.body)?;
                }
            }
            For {
                init,
                test,
                step,
                body,
            } => {
                let header = scope.child(init.as_deref().map(std::slice::from_ref).unwrap_or(&[]));
                if let Some(init) = init {
                    self.statement(&header, init)?;
                }
                self.expr(&header, test, 1)?;
                if let Some(step) = step {
                    self.statement(&header, step)?;
                }
                self.block(&header, body)?;
            }
            ForIn {
                source, end, body, ..
            } => {
                // Only the body sees the parser-generated element/index bindings.
                self.expr(scope, source, 1)?;
                if let Some(end) = end {
                    self.expr(scope, end, 1)?;
                }
                self.block(scope, body)?;
            }
            Break | Continue => {}
            Function(..) | StructDecl(..) => unreachable!("declaration inside a method"),
        }
        Ok(())
    }

    fn expr(&self, scope: &Scope<'_>, expr: &mut Expr, depth: usize) -> Result<()> {
        use Expression::*;
        let pos = expr.pos;
        match &mut expr.kind {
            Name(name) => {
                if name == "this" {
                    *name = RECEIVER.into();
                } else if let Some(field) = self.component(scope, name) {
                    Parser::nest_expr(pos, depth)?;
                    expr.kind = Property(Box::new(Self::receiver(pos)), field.clone());
                } else if self.field(scope, name) {
                    Parser::nest_expr(pos, depth)?;
                    expr.kind = Property(Box::new(Self::receiver(pos)), mem::take(name));
                } else if self.method(scope, name) {
                    return Err(pos.error(format!("method '{name}' must be called")));
                } else if self.derived && self.super_receiver(scope, name) {
                    return Err(Self::super_use_error(pos));
                }
            }
            Literal(_) => {}
            Property(target, name) => {
                if matches!(&target.kind, Name(receiver) if receiver == "this")
                    && let Some(field) = self.components.get(name.as_str())
                {
                    name.clone_from(field);
                }
                self.expr(scope, target, depth + 1)?;
            }
            Unary(_, child) => self.expr(scope, child, depth + 1)?,
            Arithmetic(_, args) => self.exprs(scope, &mut args.values, depth + 1)?,
            ShortCircuit(_, left, right) | Binary(_, left, right) | Index(left, right) => {
                self.expr(scope, left, depth + 1)?;
                self.expr(scope, right, depth + 1)?;
            }
            Choose(test, yes, no) => {
                self.expr(scope, test, depth + 1)?;
                self.expr(scope, yes, depth + 1)?;
                self.expr(scope, no, depth + 1)?;
            }
            Call(name, args) => {
                // Imported bases and components expose their members only at
                // link time. Check the source name before resolving Box<i32>.
                if let Some((template, _)) = name.split_once('<')
                    && (self.component(scope, template).is_some()
                        || self.field(scope, template)
                        || self.method(scope, template)
                        || template == "this"
                        || (self.derived && self.super_receiver(scope, template)))
                {
                    return Err(pos.error(format!("member shadows generic class '{template}'")));
                }
                if name == "this" {
                    return Err(pos.error("'this' is not callable"));
                }
                if self.component(scope, name).is_some() || self.field(scope, name) {
                    return Err(pos.error(format!("field '{name}' is not callable")));
                }
                let is_method = self.method(scope, name);
                if self.derived && !is_method && self.super_receiver(scope, name) {
                    return Err(Self::super_use_error(pos));
                }
                self.exprs(scope, &mut args.values, depth + 1)?;
                if is_method {
                    Parser::nest_expr(pos, depth)?;
                    let Call(method, mut args) = mem::replace(&mut expr.kind, Name(String::new()))
                    else {
                        unreachable!();
                    };
                    args.values.insert(0, Self::receiver(pos));
                    expr.kind = MethodCall { method, args };
                }
            }
            MethodCall { method, args } => {
                if let Some(receiver) = args.values.first_mut()
                    && matches!(&receiver.kind, Name(name) if self.super_receiver(scope, name))
                {
                    if !self.derived {
                        return Err(receiver.pos.error("'super' requires a parent class"));
                    }
                    let target = format!("#super.{method}");
                    if !self.methods.contains(&target) {
                        return Err(pos.error(format!("unknown parent method '{method}'")));
                    }
                    receiver.kind = Name(RECEIVER.into());
                    *method = target;
                }
                self.exprs(scope, &mut args.values, depth + 1)?;
            }
            Template(items) | Array(items) | Spread(_, items) => {
                self.exprs(scope, items, depth + 1)?
            }
            Record(_, fields) => {
                for field in fields {
                    self.expr(scope, &mut field.value, depth + 1)?;
                }
            }
        }
        Ok(())
    }

    fn exprs(&self, scope: &Scope<'_>, exprs: &mut [Expr], depth: usize) -> Result<()> {
        for expr in exprs {
            self.expr(scope, expr, depth)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::*;

    fn function<'a>(stmt: &'a Stmt, name: &str) -> (&'a [Param], &'a TypeRef, &'a [Stmt]) {
        let Statement::Function(actual, params, result, body) = &stmt.kind else {
            panic!("expected function {name}");
        };
        assert_eq!(actual, name);
        (params, result, body)
    }

    fn name(expr: &Expr, expected: &str) {
        assert!(matches!(&expr.kind, Expression::Name(actual) if actual == expected));
    }

    fn field(expr: &Expr, expected: &str) {
        let Expression::Property(target, actual) = &expr.kind else {
            panic!("expected property {expected}");
        };
        assert_eq!(actual, expected);
        name(target, "#this");
    }

    #[test]
    fn derived_headers_keep_parent_arguments_separate_from_constructor_ast() {
        let program = parse(concat!(
            "class Animal(name:string, age:i32 = 1)\n",
            "export class Dog(breed:string):Animal\n",
            "class Puppy(name:string):Animal(\n",
            "    name, age: 0) { get() => name }\n",
            "class Empty : Animal()\n",
            "{ let class = 1; class }"
        ))
        .unwrap();
        assert_eq!(program.parents.len(), 3);
        assert!(program.parents["Dog"].args.is_none());
        assert!(
            program.parents["Empty"]
                .args
                .as_ref()
                .unwrap()
                .values
                .is_empty()
        );
        assert!(program.exports.contains("Dog"));
        let puppy = &program.parents["Puppy"];
        assert_eq!(puppy.name, "Animal");
        assert_eq!(puppy.pos, Pos { line: 3, col: 26 });
        let args = puppy.args.as_ref().unwrap();
        assert_eq!(args.named, [("age".into(), Pos { line: 4, col: 11 })]);
        name(&args.values[0], "name");
        assert!(matches!(
            args.values[1].kind,
            Expression::Literal(Value::Int(0))
        ));
        assert!(
            matches!(&program.body[2].kind, Statement::StructDecl(n, fields, RecordDecl::Class)
            if n == "Dog" && fields.len() == 1 && fields[0].name == "breed")
        );
        let (params, _, body) = function(&program.body[3], "Dog");
        assert_eq!(params.len(), 1);
        assert_eq!(params[0].name, "breed");
        assert!(matches!(&body[0].kind, Statement::Return(Expr {
            kind: Expression::Record(RecordKind::Named(n), fields), ..
        }) if n == "Dog" && fields.len() == 1 && fields[0].name == "breed"));
        function(&program.body[6], "#Puppy.get");
        assert!(matches!(program.body[9].kind, Statement::Block(_)));
    }

    #[test]
    fn base_lists_preserve_names_arguments_and_delayed_lowering() {
        let mut program = parse(concat!(
            "class C(x) : Base(x),\n",
            "    I, J\n",
            "class D(y) : I, J { read() => y }\n",
            "class E"
        ))
        .unwrap();
        let c = &program.parents["C"];
        assert_eq!(c.name, "Base");
        assert_eq!(c.pos, Pos { line: 1, col: 14 });
        name(&c.args.as_ref().unwrap().values[0], "x");
        assert_eq!(
            c.others,
            [
                ("I".into(), Pos { line: 2, col: 5 }),
                ("J".into(), Pos { line: 2, col: 8 })
            ]
        );
        let d = &program.parents["D"];
        assert_eq!(d.name, "I");
        assert!(d.args.is_none());
        assert_eq!(d.others, [("J".into(), Pos { line: 3, col: 17 })]);
        assert!(!program.parents.contains_key("E"));

        let (_, _, body) = function(&program.body[4], "#D.read");
        let Statement::Return(value) = &body[0].kind else {
            panic!("expected a return");
        };
        name(value, "y");
        let Statement::StructDecl(_, fields, _) = &program.body[2].kind else {
            panic!("expected class declaration");
        };
        let fields = fields.clone();
        lower_derived(
            &mut program.body[4..5],
            &fields,
            &HashSet::new(),
            Some(d),
            None,
        )
        .unwrap();
        let (_, _, body) = function(&program.body[4], "#D.read");
        let Statement::Return(value) = &body[0].kind else {
            panic!("expected a return");
        };
        field(value, "y");

        let error = parse("class C : Base(), I()").err().unwrap();
        assert!(error.message.contains("only the first base"), "{error:?}");
        assert!(!error.incomplete);
        assert!(parse("class C : I,").err().unwrap().incomplete);
    }

    #[test]
    fn derived_lowering_resolves_inherited_members_after_parsing() {
        let mut program = parse(concat!(
            "class Dog(breed):Animal {\n",
            "    override speak(prefix = super.speak(style: breed), fallback = age) {\n",
            "        age += breed; age = age + 1;\n",
            "        { let age = age; age++; }\n",
            "        return helper(prefix)\n",
            "    }\n",
            "    override() => this\n",
            "}"
        ))
        .unwrap();
        let parent = &program.parents["Dog"];
        assert_eq!(
            parent.overrides,
            [("speak".into(), Pos { line: 2, col: 5 })].into()
        );
        assert_eq!(
            parent.updates,
            [Pos { line: 3, col: 13 }, Pos { line: 4, col: 29 }].into()
        );
        let (params, _, body) = function(&program.body[2], "#Dog.speak");
        assert_eq!(params[0].name, "#this");
        assert_eq!(params[0].ty, Type::Named("Dog".into()));
        let Expression::MethodCall { method, args } = &params[1].default.as_ref().unwrap().kind
        else {
            panic!("expected an unlowered super call");
        };
        assert_eq!(method, "speak");
        name(&args.values[0], "super");
        name(&args.values[1], "breed");
        assert!(matches!(&body[0].kind, Statement::Assign(n, _) if n == "age"));

        let Statement::StructDecl(_, fields, _) = &program.body[0].kind else {
            panic!();
        };
        let mut fields = fields.clone();
        fields.push(FieldDecl {
            name: "age".into(),
            ty: Type::I32,
            pos: parent.pos,
        });
        let method_names = ["speak", "helper", "override", "#super.speak"]
            .map(String::from)
            .into();
        lower_derived(
            &mut program.body[2..],
            &fields,
            &method_names,
            Some(parent),
            None,
        )
        .unwrap();
        let (params, _, body) = function(&program.body[2], "#Dog.speak");
        let Expression::MethodCall { method, args } = &params[1].default.as_ref().unwrap().kind
        else {
            panic!("expected a lowered super call");
        };
        assert_eq!(method, "#super.speak");
        assert_eq!(args.named[0].0, "style");
        name(&args.values[0], "#this");
        field(&args.values[1], "breed");
        field(params[2].default.as_ref().unwrap(), "age");
        let Statement::AssignProperty {
            target,
            name: member,
            access_pos,
            rhs,
            update,
        } = &body[0].kind
        else {
            panic!();
        };
        name(target, "#this");
        assert_eq!(member, "age");
        assert_eq!(*access_pos, Pos { line: 3, col: 9 });
        assert_eq!(*update, Some(("+", Pos { line: 3, col: 13 })));
        field(rhs, "breed");
        assert!(matches!(
            &body[1].kind,
            Statement::AssignProperty { update: None, .. }
        ));
        let Statement::Block(inner) = &body[2].kind else {
            panic!();
        };
        assert!(matches!(&inner[1].kind, Statement::Assign(n, _) if n == "age"));
        let Statement::Return(Expr {
            kind: Expression::MethodCall { method, args },
            ..
        }) = &body[3].kind
        else {
            panic!();
        };
        assert_eq!(method, "helper");
        name(&args.values[0], "#this");
        name(&args.values[1], "prefix");
        function(&program.body[3], "#Dog.override");
    }

    #[test]
    fn inheritance_syntax_is_contextual_and_reports_invalid_uses() {
        for (source, message, col) in [
            (
                "class C { override f() {} }",
                "'override' requires a parent",
                11,
            ),
            (
                "class C { f() => super.f() }",
                "'super' requires a parent",
                18,
            ),
            (
                "class C : P { f() {} override f() {} }",
                "duplicate method 'f'",
                31,
            ),
            (
                "class C(f) : P { override f() {} }",
                "conflicts with a field",
                27,
            ),
        ] {
            let error = parse(source).err().unwrap();
            assert!(error.message.contains(message), "{source}: {error:?}");
            assert_eq!(error.pos, Pos { line: 1, col }, "{source}");
            assert!(!error.incomplete);
        }
        for source in [
            "class D:",
            "class D : P(age:",
            "class D : P(age: 0, x",
            "class D : P { override",
            "class D : P { override f() => super.",
        ] {
            assert!(parse(source).err().unwrap().incomplete, "{source}");
        }
        for (body, col) in [
            ("super", 21),
            ("super.field", 21),
            ("super.field = 1", 21),
            ("super[0]++", 21),
            ("super()", 21),
            ("super += 1", 21),
            ("({x: super} = o)", 26),
        ] {
            let source = format!("class C : P {{ f() {{ {body} }} }}");
            let mut program = parse(&source).unwrap();
            let error = lower_derived(
                &mut program.body[2..],
                &[],
                &HashSet::new(),
                Some(&program.parents["C"]),
                None,
            )
            .unwrap_err();
            assert!(error.message.contains("'super'"), "{source}: {error:?}");
            assert_eq!(error.pos, Pos { line: 1, col }, "{source}");
        }

        parse("fn f(super) => super.f()\nclass C { override(super) => super.f() }").unwrap();
        let mut program = parse("class C : P { f(super) => super.f() }").unwrap();
        lower_derived(
            &mut program.body[2..],
            &[],
            &HashSet::new(),
            Some(&program.parents["C"]),
            None,
        )
        .unwrap();
        let (_, _, body) = function(&program.body[2], "#C.f");
        let Statement::Return(Expr {
            kind: Expression::MethodCall { method, args },
            ..
        }) = &body[0].kind
        else {
            panic!();
        };
        assert_eq!(method, "f");
        name(&args.values[0], "super");
    }

    #[test]
    fn component_entries_are_separate_from_constructor_params_and_fields() {
        let program = parse(concat!(
            "export class C(...Engine, power:i32, ...Engine(power) as front, ",
            "label = 'x', ...Engine as rear, ...GPS(level: 2)) : Base(), I\n",
            "class Plain(x)"
        ))
        .unwrap();
        assert_eq!(program.components.len(), 1);
        let [engine, front, rear, gps] = program.components["C"].items.as_slice() else {
            panic!("expected four components");
        };
        assert_eq!(
            [
                engine.preceding,
                front.preceding,
                rear.preceding,
                gps.preceding
            ],
            [0, 1, 2, 2]
        );
        assert_eq!(engine.pos, Pos { line: 1, col: 16 });
        assert_eq!(engine.name, "Engine");
        assert_eq!(engine.alias, None);
        assert!(engine.args.values.is_empty() && engine.args.named.is_empty());
        assert_eq!(front.name, "Engine");
        assert_eq!(front.alias.as_deref(), Some("front"));
        name(&front.args.values[0], "power");
        assert_eq!(rear.alias.as_deref(), Some("rear"));
        assert!(rear.args.values.is_empty());
        assert_eq!(gps.name, "GPS");
        assert_eq!(gps.args.named[0].0, "level");
        assert_eq!(program.parents["C"].others[0].0, "I");
        let Statement::StructDecl(_, fields, _) = &program.body[0].kind else {
            panic!("expected class fields");
        };
        let (params, _, body) = function(&program.body[1], "C");
        assert_eq!(
            fields.iter().map(|f| f.name.as_str()).collect::<Vec<_>>(),
            ["power", "label"]
        );
        assert_eq!(
            params.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
            ["power", "label"]
        );
        assert!(matches!(&body[0].kind, Statement::Return(Expr {
            kind: Expression::Record(_, inits), ..
        }) if inits.len() == 2));

        let program = parse("fn f(...Engine) {}").unwrap();
        let (params, _, _) = function(&program.body[0], "f");
        assert!(params[0].rest);
        assert_eq!(params[0].name, "Engine");

        for source in ["class C(...", "class C(...Engine(", "class C(...Engine as"] {
            assert!(parse(source).err().unwrap().incomplete, "{source}");
        }
        for (source, message) in [
            (
                "class C(x = 0, ...Engine, y)",
                "required parameter cannot follow",
            ),
            (
                "class C(...Engine) { override f() {} }",
                "'override' requires a parent",
            ),
            ("fn f(...Engine as front) {}", "rest parameter must be last"),
            ("fn f(...xs, y) {}", "rest parameter must be last"),
            ("fn f(...xs = []) {}", "cannot have a default"),
            (
                "fn f(...xs: i32) {}",
                "rest parameter requires an array type",
            ),
            (
                "fn f() {g(...xs, value:1)}",
                "cannot mix spread and named arguments",
            ),
        ] {
            let error = parse(source).err().unwrap();
            assert!(error.message.contains(message), "{source}: {error:?}");
        }
    }

    #[test]
    fn component_lowering_handles_defaults_shadowing_and_field_updates() {
        let mut program = parse(concat!(
            "class C(total = 0, ...Engine as front, ...GPS) {\n",
            "    f(a = front, b = this.front, c = GPS) {\n",
            "        total++; front.power += 1; this.front.power++;\n",
            "        { let front = 0; front++; }\n",
            "        return [front.start(), this.front, other.front]\n",
            "    }\n",
            "    shadow(front, x = front) => this.front\n",
            "}"
        ))
        .unwrap();
        let composition = &program.components["C"];
        assert_eq!(composition.updates.len(), 2);
        let (params, _, body) = function(&program.body[2], "#C.f");
        name(params[1].default.as_ref().unwrap(), "front");
        assert!(matches!(&body[0].kind, Statement::Assign(n, _) if n == "total"));
        let Statement::StructDecl(_, fields, _) = &program.body[0].kind else {
            panic!();
        };
        let mut fields = fields.clone();
        fields.extend(composition.items.iter().map(|item| FieldDecl {
            name: item.field(composition.layer),
            ty: Type::Named(item.name.clone()),
            pos: item.pos,
        }));
        lower_derived(
            &mut program.body[2..],
            &fields,
            &HashSet::new(),
            None,
            Some(composition),
        )
        .unwrap();
        let (params, _, body) = function(&program.body[2], "#C.f");
        for (param, expected) in params[1..].iter().zip([
            "#component:0:front",
            "#component:0:front",
            "#component:0:GPS",
        ]) {
            field(param.default.as_ref().unwrap(), expected);
        }
        assert!(
            matches!(&body[0].kind, Statement::AssignProperty { name, update: Some(("-", _)), .. } if name == "total")
        );
        for stmt in &body[1..=2] {
            let Statement::AssignProperty {
                target,
                name,
                update: Some(_),
                ..
            } = &stmt.kind
            else {
                panic!("expected component field update");
            };
            assert_eq!(name, "power");
            field(target, "#component:0:front");
        }
        let Statement::Block(inner) = &body[3].kind else {
            panic!()
        };
        assert!(matches!(&inner[1].kind, Statement::Assign(n, _) if n == "front"));
        let Statement::Return(Expr {
            kind: Expression::Array(items),
            ..
        }) = &body[4].kind
        else {
            panic!("expected returned array");
        };
        let Expression::MethodCall { method, args } = &items[0].kind else {
            panic!()
        };
        assert_eq!(method, "start");
        field(&args.values[0], "#component:0:front");
        field(&items[1], "#component:0:front");
        assert!(matches!(&items[2].kind, Expression::Property(_, n) if n == "front"));
        let (params, _, _) = function(&program.body[3], "#C.shadow");
        name(params[2].default.as_ref().unwrap(), "front");
    }

    #[test]
    fn component_bindings_cannot_be_reassigned() {
        for body in [
            "front = 0",
            "front++",
            "[front] = xs",
            "this.front = 0",
            "this.front += 1",
        ] {
            let mut program = parse(&format!(
                "class C(...Engine as front) {{ f() {{ {body}; }} }}"
            ))
            .unwrap();
            let error = lower_derived(
                &mut program.body[2..],
                &[],
                &HashSet::new(),
                None,
                Some(&program.components["C"]),
            )
            .unwrap_err();
            assert!(
                error
                    .message
                    .contains("cannot assign to component binding 'front'"),
                "{body}: {error:?}"
            );
        }
    }

    #[test]
    fn composition_respects_contextual_super() {
        let mut program = parse(concat!(
            "class C(...Engine as motor) : Base {\n",
            "    f() => super.start();\n",
            "    g(super) => super.start();\n",
            "    h() => motor.start()\n",
            "}"
        ))
        .unwrap();
        lower_derived(
            &mut program.body[2..],
            &[],
            &HashSet::from(["#super.start".into()]),
            Some(&program.parents["C"]),
            Some(&program.components["C"]),
        )
        .unwrap();
        for (i, (function_name, expected_method)) in [
            ("#C.f", "#super.start"),
            ("#C.g", "start"),
            ("#C.h", "start"),
        ]
        .into_iter()
        .enumerate()
        {
            let (_, _, body) = function(&program.body[i + 2], function_name);
            let Statement::Return(Expr {
                kind: Expression::MethodCall { method, args },
                ..
            }) = &body[0].kind
            else {
                panic!()
            };
            assert_eq!(method, expected_method);
            match i {
                0 => name(&args.values[0], "#this"),
                1 => name(&args.values[0], "super"),
                _ => field(&args.values[0], "#component:0:motor"),
            }
        }
        for (component, expected_error) in [("...Engine", true), ("...Engine as super", false)] {
            let mut program =
                parse(&format!("class C({component}) {{ f() => super.start() }}")).unwrap();
            let result = lower_derived(
                &mut program.body[2..],
                &[],
                &HashSet::new(),
                None,
                Some(&program.components["C"]),
            );
            if expected_error {
                assert!(
                    result
                        .unwrap_err()
                        .message
                        .contains("'super' requires a parent")
                );
            } else {
                result.unwrap();
                let (_, _, body) = function(&program.body[2], "#C.f");
                let Statement::Return(Expr {
                    kind: Expression::MethodCall { args, .. },
                    ..
                }) = &body[0].kind
                else {
                    panic!()
                };
                field(&args.values[0], "#component:0:super");
            }
        }
    }

    #[test]
    fn methods_are_hidden_adjacent_functions_and_calls_have_receivers() {
        let program = parse(concat!(
            "export class C(x:i32=0) { get():i32 => x; set(x): C { this.x=x; return this } }\n",
            "class Empty { value() => 1 }\n",
            "C().set(x: 4).get()"
        ))
        .unwrap();
        assert_eq!(program.exports, ["C".to_owned()].into());
        let [decl, ctor, get, set, empty, empty_ctor, value, call] = program.body.as_slice() else {
            panic!("expected declarations, methods and a call");
        };
        assert!(
            matches!(&decl.kind, Statement::StructDecl(n, f, RecordDecl::Class)
            if n == "C" && f[0].name == "x")
        );
        let (params, _, _) = function(ctor, "C");
        assert_eq!(params.len(), 1);
        assert!(params[0].default.is_some());
        let (params, result, body) = function(get, "#C.get");
        assert_eq!(*result, Type::I32);
        assert_eq!(params.len(), 1);
        assert_eq!(params[0].name, "#this");
        assert_eq!(params[0].ty, Type::Named("C".into()));
        assert!(params[0].default.is_none() && params[0].pattern.is_none());
        let Statement::Return(value_expr) = &body[0].kind else {
            panic!()
        };
        field(value_expr, "x");
        let (params, result, body) = function(set, "#C.set");
        assert_eq!(*result, Type::Named("C".into()));
        assert_eq!(params[1].name, "x");
        let Statement::AssignProperty {
            target,
            name: member,
            rhs,
            update: None,
            ..
        } = &body[0].kind
        else {
            panic!()
        };
        assert_eq!(member, "x");
        name(target, "#this");
        name(rhs, "x");
        let Statement::Return(result) = &body[1].kind else {
            panic!()
        };
        name(result, "#this");
        assert!(
            matches!(&empty.kind, Statement::StructDecl(n, f, RecordDecl::Class)
            if n == "Empty" && f.is_empty())
        );
        assert!(function(empty_ctor, "Empty").0.is_empty());
        function(value, "#Empty.value");
        let Statement::Evaluate(Expr {
            kind: Expression::MethodCall { method, args },
            ..
        }) = &call.kind
        else {
            panic!()
        };
        assert_eq!(method, "get");
        assert!(args.named.is_empty());
        let [
            Expr {
                kind: Expression::MethodCall { method, args },
                ..
            },
        ] = args.values.as_slice()
        else {
            panic!()
        };
        assert_eq!(method, "set");
        assert_eq!(args.named, [("x".into(), Pos { line: 3, col: 9 })]);
        assert!(matches!(&args.values[0].kind, Expression::Call(n, _) if n == "C"));
        assert!(matches!(
            args.values[1].kind,
            Expression::Literal(Value::Int(4))
        ));
    }

    #[test]
    fn defaults_and_bodies_resolve_members_in_lexical_scopes() {
        let program = parse(
            r#"class C(x, later) {
            first({slot: a}, b = next(label: x), c = later, later = a) {
                print(x, next(), this.next());
                let x = x;
                let next = 0;
                return b;
            }
            next(label = x) => label ? first({slot: label}) : next(label: false)
        }"#,
        )
        .unwrap();
        let (params, _, body) = function(&program.body[2], "#C.first");
        assert_eq!(params[1].name, "#param0");
        let pattern = params[1].pattern.as_ref().unwrap();
        assert_eq!(pattern.bindings[0].name, "a");
        let Expression::MethodCall { method, args } = &params[2].default.as_ref().unwrap().kind
        else {
            panic!()
        };
        assert_eq!(method, "next");
        assert_eq!(args.named[0].0, "label");
        name(&args.values[0], "#this");
        field(&args.values[1], "x");
        name(params[3].default.as_ref().unwrap(), "later"); // parameter TDZ
        name(params[4].default.as_ref().unwrap(), "a");
        let Statement::Print(args) = &body[0].kind else {
            panic!()
        };
        name(&args[0], "x"); // body TDZ
        assert!(matches!(&args[1].kind, Expression::Call(n, _) if n == "next"));
        assert!(
            matches!(&args[2].kind, Expression::MethodCall { method, args }
            if method == "next" && matches!(&args.values[0].kind, Expression::Name(n) if n == "#this"))
        );
        let Statement::Define(_, _, rhs) = &body[1].kind else {
            panic!()
        };
        name(rhs, "x");
        let (_, _, body) = function(&program.body[3], "#C.next");
        let Statement::Return(Expr {
            kind: Expression::Choose(_, yes, no),
            ..
        }) = &body[0].kind
        else {
            panic!()
        };
        for (expr, callee) in [(yes, "first"), (no, "next")] {
            let Expression::MethodCall { method, args } = &expr.kind else {
                panic!()
            };
            assert_eq!(method, callee);
            name(&args.values[0], "#this");
        }
    }

    #[test]
    fn assignment_lowering_keeps_updates_and_destructuring_reads_distinct() {
        let program = parse(concat!(
            "class C(x, y) { m() {\n",
            "x = x + y; x += y; x++; this.x--;\n",
            "{ let y = 0; ({ old: x, new: y } = this) }\n",
            "[x, y] = [y, x];\n",
            "x[0] += y; x.inner = y\n",
            "} }"
        ))
        .unwrap();
        let (_, _, body) = function(&program.body[2], "#C.m");
        for (i, (op, col)) in [
            (None, 1),
            (Some(("+", 14)), 12),
            (Some(("-", 21)), 20),
            (Some(("-", 31)), 30),
        ]
        .into_iter()
        .enumerate()
        {
            let Statement::AssignProperty {
                target,
                name: member,
                access_pos,
                rhs,
                update,
            } = &body[i].kind
            else {
                panic!()
            };
            name(target, "#this");
            assert_eq!(member, "x");
            assert_eq!(*access_pos, Pos { line: 2, col });
            assert_eq!(*update, op.map(|(op, col)| (op, Pos { line: 2, col })));
            match i {
                0 => {
                    assert!(matches!(rhs.kind, Expression::Arithmetic("+", _)));
                    let (left, right) = rhs.kind.operands();
                    field(left, "x");
                    field(right, "y");
                }
                1 => field(rhs, "y"),
                2 => assert!(matches!(rhs.kind, Expression::Literal(Value::Int(-1)))),
                3 => assert!(matches!(rhs.kind, Expression::Literal(Value::Int(1)))),
                _ => unreachable!(),
            }
        }
        let Statement::Block(inner) = &body[4].kind else {
            panic!()
        };
        let Statement::Block(writes) = &inner[1].kind else {
            panic!()
        };
        let Statement::DefinePattern(pattern, false, rhs) = &writes[0].kind else {
            panic!()
        };
        name(rhs, "#this");
        assert_eq!(pattern.reads[0].field.as_deref(), Some("old"));
        assert_eq!(
            pattern.bindings[0].assignment_target.as_deref(),
            Some("#this.x")
        );
        assert_eq!(pattern.bindings[1].assignment_target.as_deref(), Some("y"));
        let Statement::AssignProperty {
            target,
            name: member,
            access_pos,
            rhs,
            update: None,
        } = &writes[1].kind
        else {
            panic!()
        };
        assert_eq!(member, "x");
        assert_eq!(*access_pos, pattern.bindings[0].name_pos);
        name(target, "#this");
        name(rhs, "#destructure0");
        assert!(matches!(&writes[2].kind, Statement::Assign(n, _) if n == "y"));
        let Statement::Block(writes) = &body[5].kind else {
            panic!()
        };
        assert!(matches!(&writes[1].kind, Statement::AssignProperty { name, .. } if name == "x"));
        assert!(matches!(&writes[2].kind, Statement::AssignProperty { name, .. } if name == "y"));
        let Statement::AssignIndex { target, rhs, .. } = &body[6].kind else {
            panic!()
        };
        field(target, "x");
        field(rhs, "y");
        let Statement::AssignProperty { target, rhs, .. } = &body[7].kind else {
            panic!()
        };
        field(target, "x");
        field(rhs, "y");
    }

    #[test]
    fn loop_headers_and_switch_labels_do_not_see_body_bindings() {
        let program = parse(
            r#"class C(x, y) { m() {
            for (let x = x; x < y; x++) { print(x, y); let y = 0; }
            for x, y in x..y { print(x, y); }
            do { let x = y; } while (x);
            switch (x) {
                case x: print(x); let x = 0;
                case y: print(x);
                default: print(y);
            }
        } }"#,
        )
        .unwrap();
        let (_, _, body) = function(&program.body[2], "#C.m");
        let Statement::For {
            init: Some(init),
            test,
            step: Some(step),
            body: loop_body,
        } = &body[0].kind
        else {
            panic!()
        };
        let Statement::Define(_, _, rhs) = &init.kind else {
            panic!()
        };
        name(rhs, "x"); // header TDZ
        assert!(matches!(test.kind, Expression::Arithmetic("<", _)));
        let (left, right) = test.kind.operands();
        name(left, "x");
        field(right, "y");
        assert!(matches!(&step.kind, Statement::Assign(n, _) if n == "x"));
        let Statement::Print(args) = &loop_body[0].kind else {
            panic!()
        };
        name(&args[0], "x");
        name(&args[1], "y"); // body TDZ, not visible in header
        let Statement::ForIn {
            source,
            end: Some(end),
            body: loop_body,
            ..
        } = &body[1].kind
        else {
            panic!()
        };
        field(source, "x");
        field(end, "y");
        let Statement::Print(args) = &loop_body[2].kind else {
            panic!()
        };
        name(&args[0], "x");
        name(&args[1], "y");
        let Statement::DoWhile(test, _) = &body[2].kind else {
            panic!()
        };
        field(test, "x");
        let Statement::Switch(value, arms) = &body[3].kind else {
            panic!()
        };
        field(value, "x");
        field(arms[0].test.as_ref().unwrap(), "x");
        field(arms[1].test.as_ref().unwrap(), "y");
        let Statement::Print(args) = &arms[0].body[0].kind else {
            panic!()
        };
        name(&args[0], "x");
        let Statement::Print(args) = &arms[1].body[0].kind else {
            panic!()
        };
        field(&args[0], "x");
    }

    #[test]
    fn method_errors_point_to_source_and_this_stays_contextual() {
        for (source, message, col) in [
            ("class C(x) { x() {} }", "conflicts with a field", 14),
            ("class C { m() {} m() {} }", "duplicate method", 18),
            ("class C { m(this) {} }", "cannot declare 'this'", 13),
            ("class C { m({key: this}) {} }", "cannot declare 'this'", 19),
            (
                "class C { m() { let [this] = []; } }",
                "cannot declare 'this'",
                22,
            ),
            (
                "class C { m() { for x, this in [] {} } }",
                "cannot declare 'this'",
                24,
            ),
            ("class C { m() { this += 1 } }", "cannot rebind 'this'", 17),
            ("class C { m() { this++ } }", "cannot rebind 'this'", 17),
            (
                "class C { m() { ({key: this} = o) } }",
                "cannot rebind 'this'",
                24,
            ),
            ("class C { m() => this() }", "not callable", 18),
            ("class C { m():i32 {} }", "return on all paths", 11),
            ("class C { m() { fn f() {} } }", "top level", 17),
        ] {
            let error = parse(source).err().unwrap();
            assert!(error.message.contains(message), "{source}: {error:?}");
            assert_eq!(error.pos, Pos { line: 1, col }, "{source}");
            assert!(!error.incomplete);
        }
        let program =
            parse("class C()\n{ let this = 0; this++; }\nclass Empty\nlet this = Empty(); this")
                .unwrap();
        assert!(matches!(program.body[2].kind, Statement::Block(_)));
        let Statement::Evaluate(expr) = &program.body[6].kind else {
            panic!()
        };
        name(expr, "this");
        parse("class C(this) { get({this: other}) => {this: this.this, other} }").unwrap();
        parse("fn f(this) { this++; return this }\nlet o = {this: 1}; o.this").unwrap();
    }

    #[test]
    fn method_calls_continue_in_repl_and_lowering_bounds_ast_height() {
        for source in [
            "class Empty {",
            "class Empty { f(",
            "class Empty { f() =>",
            "class Empty { f() {",
            "class Empty { f() => this.next(",
            "obj.method(x: 1, y",
            "obj.method(x:",
        ] {
            assert!(parse(source).err().unwrap().incomplete, "{source}");
        }
        parse("obj.method(x: 1, y\n: 2).trim()").unwrap();
        let error = parse("a.push(x: 1,\n x: 2)").err().unwrap();
        assert_eq!(error.message, "duplicate argument 'x' for 'push'");
        assert_eq!(error.pos, Pos { line: 2, col: 2 });
        let error = parse("a.push(x: 1,\n 2)").err().unwrap();
        assert_eq!(
            error.message,
            "positional argument cannot follow a named argument"
        );
        assert_eq!(error.pos, Pos { line: 2, col: 2 });
        for leaf in ["x", "next()"] {
            let source = |depth| {
                format!(
                    "class C(x) {{ f() => {leaf}{}; next() => 0 }}",
                    ".p".repeat(depth)
                )
            };
            parse(&source(NESTING_LIMIT - 2)).unwrap();
            let err = parse(&source(NESTING_LIMIT - 1)).err().unwrap();
            assert_eq!(err.message, "expression nesting limit exceeded");
            assert!(!err.incomplete);
        }
    }
}
