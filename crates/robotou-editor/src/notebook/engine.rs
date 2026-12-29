use super::*;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Engine {
    Python,
    Jx,
    Node,
}

impl Engine {
    pub(super) const ALL: [Self; 3] = [Self::Python, Self::Jx, Self::Node];

    pub(super) fn detect(meta: &Value) -> Option<Self> {
        // Notebook metadata selects a known adapter, never an executable or argv.
        let name = meta["kernelspec"]["language"]
            .as_str()
            .or(meta["language_info"]["name"].as_str())
            .or(meta["kernelspec"]["name"].as_str())
            .unwrap_or("python");
        match name.trim().to_ascii_lowercase().as_str() {
            "python" | "python3" | "ipython" => Some(Self::Python),
            "jx" => Some(Self::Jx),
            "javascript" | "js" | "node" | "nodejs" | "node.js" | "ijavascript" => Some(Self::Node),
            _ => None,
        }
    }
    pub(super) fn title(self) -> &'static str {
        match self {
            Self::Python => "Python 3",
            Self::Jx => "JX",
            Self::Node => "Node.js",
        }
    }
    pub(super) fn syntax(self) -> Language {
        match self {
            Self::Python => Language::Python,
            Self::Node => Language::JavaScript,
            Self::Jx => Language::Jx,
        }
    }
    pub(super) fn choice(self) -> &'static str {
        match self {
            Self::Python => "notebook.python",
            Self::Jx => "notebook.jx",
            Self::Node => "notebook.node",
        }
    }
    pub(super) fn apply(self, doc: &mut Value) {
        let (name, language, extension) = match self {
            Self::Python => ("python3", "python", ".py"),
            Self::Jx => ("jx", "jx", ".jx"),
            Self::Node => ("javascript", "javascript", ".js"),
        };
        let meta = &mut doc["metadata"];
        meta["kernelspec"] = json!({"name":name,"language":language,"display_name":self.title()});
        meta["language_info"] = json!({"name":language,"file_extension":extension});
    }
}
