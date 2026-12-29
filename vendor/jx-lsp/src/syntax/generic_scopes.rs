use super::{Parser, Pos, Program, Result, Statement, Stmt};

impl Parser<'_> {
    // Specialization changes the constructor name before ordinary name
    // resolution. Reserve the original template name in value scopes so
    // that this rewrite cannot silently jump over a local or a member.
    pub(super) fn check_generic_scopes(&self, program: &Program) -> Result<()> {
        for composition in program.components.values() {
            for component in &composition.items {
                self.check_binding(component.binding(), component.pos)?;
            }
        }
        self.check_block_bindings(&program.body)
    }

    fn check_binding(&self, name: &str, pos: Pos) -> Result<()> {
        if self.is_generic_class(name) {
            return Err(pos.error(format!("binding shadows generic class '{name}'")));
        }
        Ok(())
    }

    fn check_block_bindings(&self, body: &[Stmt]) -> Result<()> {
        use Statement::*;
        for stmt in body {
            for name in stmt.kind.declared_names() {
                self.check_binding(name, stmt.pos)?;
            }
            match &stmt.kind {
                Function(name, params, _, body) => {
                    // The parser stores methods as #Class.method and
                    // constructor fields as ordinary constructor parameters.
                    // A generated callback method introduces no lexical name.
                    if let Some((class, method)) = name.split_once('.')
                        && !class.starts_with("#Closure@")
                    {
                        self.check_binding(method, stmt.pos)?;
                    }
                    for (name, pos) in params.iter().flat_map(|p| p.bound_names()) {
                        self.check_binding(name, pos)?;
                    }
                    self.check_block_bindings(body)?;
                }
                If(_, yes, no) | Try(yes, no) => {
                    self.check_block_bindings(yes)?;
                    self.check_block_bindings(no)?;
                }
                For { init, body, .. } => {
                    if let Some(init) = init {
                        self.check_block_bindings(std::slice::from_ref(init))?;
                    }
                    self.check_block_bindings(body)?;
                }
                Block(body) | While(_, body) | DoWhile(_, body) | ForIn { body, .. } => {
                    self.check_block_bindings(body)?;
                }
                Switch(_, arms) => {
                    for arm in arms {
                        self.check_block_bindings(&arm.body)?;
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}
