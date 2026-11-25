//! robotou: a terminal workspace for coding, agents, SQL and office work.

/// Text shown by `robotou --version`.
fn version_line() -> String {
    format!("robotou {}", env!("CARGO_PKG_VERSION"))
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("{}", version_line());
        return;
    }
    println!("{} (workspace shell coming in milestone 1)", version_line());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_line_has_name_and_version() {
        let line = version_line();
        assert!(line.starts_with("robotou "));
        assert!(line.ends_with(env!("CARGO_PKG_VERSION")));
    }
}
