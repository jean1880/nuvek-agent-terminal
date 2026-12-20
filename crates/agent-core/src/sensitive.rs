pub const SENSITIVE_NAMES: &[&str] = &[
    ".git",
    ".envrc",
    ".direnv",
    ".vscode",
    ".idea",
    ".devcontainer",
    ".husky",
    ".pre-commit-config.yaml",
    ".cargo",
    ".gitlab-ci.yml",
    ".circleci",
    ".claude",
    ".gemini",
    ".agents",
    ".mcp.json",
    ".codex",
    ".hg",
    ".zed",
    ".exrc",
    ".nvim.lua",
    "mise.toml",
    "agents.md",
    "agents.override.md",
    "claude.md",
    "gemini.md",
];

/// Whether a path, given as its lowercased component names, is sensitive: any component in
/// [`SENSITIVE_NAMES`], or `.github/workflows` anywhere in it.
pub fn names_sensitive<S: AsRef<str>>(names: &[S]) -> bool {
    names.iter().any(|p| SENSITIVE_NAMES.contains(&p.as_ref()))
        || names
            .windows(2)
            .any(|w| w[0].as_ref() == ".github" && w[1].as_ref() == "workflows")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_listed_name_or_a_workflow_anywhere_is_sensitive() {
        assert!(names_sensitive(&["src", ".git", "config"]));
        assert!(names_sensitive(&["agents.md"]));
        assert!(names_sensitive(&["a", ".github", "workflows", "ci.yml"]));
        assert!(!names_sensitive(&[".github", "issue_template.md"]));
        assert!(!names_sensitive(&["src", "main.rs"]));
        assert!(!names_sensitive::<&str>(&[]));
    }
}
