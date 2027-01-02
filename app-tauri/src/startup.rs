use std::path::{Path, PathBuf};

use crate::thread::Source;

pub const USAGE: &str = "usage: agent-terminal-app [--replay RECORDING | FOLDER]";

/// Reads what to open from the command line.
pub fn source(
    mut args: impl Iterator<Item = String>,
    here: Option<PathBuf>,
) -> Result<Source, String> {
    let first = args.next();
    let second = args.next();
    if args.next().is_some() {
        return Err(USAGE.to_owned());
    }
    match (first.as_deref(), second) {
        (Some("--replay"), Some(file)) => {
            let text = std::fs::read_to_string(&file).map_err(|e| format!("{file}: {e}"))?;
            Ok(Source::Recording { text })
        }
        (Some(flag), _) if flag.starts_with('-') => Err(USAGE.to_owned()),
        (_, Some(_)) => Err(USAGE.to_owned()),
        (Some(folder), None) => claude_in(Path::new(folder)),
        (None, None) => claude_in(&here.ok_or("the current folder is gone")?),
    }
}

/// Opens Claude in `folder`.
fn claude_in(folder: &Path) -> Result<Source, String> {
    let real = folder
        .canonicalize()
        .map_err(|e| format!("{}: {e}", folder.display()))?;
    if !real.is_dir() {
        return Err(format!("{} is not a folder", folder.display()));
    }
    Ok(Source::Claude {
        program: "claude".to_owned(),
        folder: real.to_string_lossy().into_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(args: &[&str]) -> Result<Source, String> {
        source(args.iter().map(|a| (*a).to_owned()), Some("/".into()))
    }

    #[test]
    fn a_folder_or_a_recording_is_opened_and_nothing_else() {
        let claude = |folder: &str| Source::Claude {
            program: "claude".to_owned(),
            folder: folder.to_owned(),
        };
        assert_eq!(read(&[]), Ok(claude("/")));
        assert_eq!(read(&["/"]), Ok(claude("/")));
        assert!(read(&["/nonexistent"]).is_err());
        assert!(read(&["--replay"]).is_err());
        assert!(read(&["--replay", "/nonexistent"]).is_err());
        assert!(read(&["--other"]).is_err());
        assert!(read(&["/", "/"]).is_err());
    }
}
