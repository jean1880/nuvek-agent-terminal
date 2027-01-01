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

/// Returns whether a path, given as lowercased component names, is sensitive.
pub fn names_sensitive<S: AsRef<str>>(names: &[S]) -> bool {
    names.iter().any(|p| SENSITIVE_NAMES.contains(&p.as_ref()))
        || names
            .windows(2)
            .any(|w| w[0].as_ref() == ".github" && w[1].as_ref() == "workflows")
}

pub const CREDENTIAL_PATHS: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".pki",
    ".password-store",
    ".local/share/keyrings",
    ".local/share/kwalletd",
    ".config/goa-1.0",
    ".1password",
    ".config/1Password",
    ".config/op",
    ".config/Bitwarden",
    ".config/Bitwarden CLI",
    ".config/keepassxc",
    ".aws",
    ".azure",
    ".kube",
    ".docker",
    ".oci",
    ".config/gcloud",
    ".config/containers",
    ".config/doctl",
    ".config/hcloud",
    ".config/rclone",
    ".config/sops",
    ".terraform.d",
    ".terraformrc",
    ".vault-token",
    ".netrc",
    ".git-credentials",
    ".config/git/credentials",
    ".config/gh",
    ".config/hub",
    ".config/glab-cli",
    ".npmrc",
    ".yarnrc.yml",
    ".pypirc",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".gem/credentials",
    ".bundle/config",
    ".m2/settings.xml",
    ".m2/settings-security.xml",
    ".gradle/gradle.properties",
    ".nuget/NuGet",
    ".config/NuGet",
    ".composer/auth.json",
    ".config/composer/auth.json",
    ".config/configstore",
    ".mozilla",
    ".config/mozilla",
    ".librewolf",
    ".waterfox",
    ".zen",
    ".thunderbird",
    ".config/google-chrome",
    ".config/google-chrome-beta",
    ".config/google-chrome-unstable",
    ".config/chromium",
    ".config/BraveSoftware",
    ".config/microsoft-edge",
    ".config/vivaldi",
    ".config/opera",
    ".config/epiphany",
    ".local/share/epiphany",
    ".cache/mozilla",
    ".cache/google-chrome",
    ".cache/chromium",
    ".cache/BraveSoftware",
    ".cache/microsoft-edge",
    ".cache/vivaldi",
    ".var/app",
    "snap",
    ".config/evolution",
    ".local/share/evolution",
    ".config/Signal",
    ".config/Slack",
    ".config/discord",
    ".config/Element",
    ".local/share/TelegramDesktop",
    ".bitcoin",
    ".electrum",
    ".ethereum",
    ".bash_history",
    ".zsh_history",
    ".local/share/fish/fish_history",
    ".python_history",
    ".node_repl_history",
    ".psql_history",
    ".mysql_history",
    ".sqlite_history",
    ".claude",
    ".claude.json",
    ".codex",
    ".gemini",
    ".antigravity",
    ".copilot",
    ".config/github-copilot",
    ".cursor",
    ".config/Cursor",
    ".config/opencode",
    ".local/share/opencode",
    ".config/Claude",
    ".config/goose",
    ".local/share/goose",
    ".config/agent-terminal",
    ".local/state/agent-terminal",
    ".local/share/agent-terminal",
];

/// Returns whether a folder in a home folder is named as one that holds credentials.
pub fn names_credentials_folder(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    let bare = name.trim_start_matches('.');
    let hidden = bare.len() < name.len();
    let words = ["secret", "credential", "passw", "token"];
    (hidden && words.iter().any(|word| bare.contains(word)))
        || ["secrets", "credentials", "passwords", "tokens", "vault"].contains(&bare)
}

/// Returns whether a hidden file in a home folder is named as one that holds credentials.
pub fn names_credentials(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.starts_with('.')
        && (name.ends_with("env")
            || [
                "secret",
                "token",
                "credential",
                "passw",
                "apikey",
                "api_key",
            ]
            .iter()
            .any(|word| name.contains(word)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_credential_folder_is_known_by_its_name_and_a_toolchain_is_not_one() {
        for name in [".secrets", "Secrets", ".my-tokens", ".vault", "credentials"] {
            assert!(names_credentials_folder(name), "{name}");
        }
        for name in [".pyenv", ".venv", ".cargo", "tokenizer", "git"] {
            assert!(!names_credentials_folder(name), "{name}");
        }
    }

    #[test]
    fn a_listed_name_or_a_workflow_anywhere_is_sensitive() {
        assert!(names_sensitive(&["src", ".git", "config"]));
        assert!(names_sensitive(&["agents.md"]));
        assert!(names_sensitive(&["a", ".github", "workflows", "ci.yml"]));
        assert!(!names_sensitive(&[".github", "issue_template.md"]));
        assert!(!names_sensitive(&["src", "main.rs"]));
        assert!(!names_sensitive::<&str>(&[]));
    }

    #[test]
    fn a_credential_file_is_known_by_its_name() {
        for name in [
            ".env",
            ".work_env",
            ".github-token",
            ".Secrets",
            ".my_api_key",
        ] {
            assert!(names_credentials(name), "{name}");
        }
        for name in [".bashrc", ".gitconfig", "env", ".profile", "tokens.md"] {
            assert!(!names_credentials(name), "{name}");
        }
    }
}
