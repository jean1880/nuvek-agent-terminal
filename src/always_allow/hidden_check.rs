use std::path::{Path, PathBuf};
use std::time::Duration;

use super::git_settings::{Proof, Unproved};
use super::{
    basename, command_tokens, git_probe, git_settings, rg_settings, Action, Context, Said,
};

/// What is known about the programs a command may start without naming them.
#[derive(Debug, Clone, Copy)]
pub enum Hidden<'a> {
    Unchecked,
    Checked(&'a Checked),
    #[cfg(test)]
    InPlace(&'a [(String, String)]),
}

/// What one check found, with the command and the folders it was made for.
#[derive(Debug)]
pub struct Checked {
    argv: Vec<String>,
    cwd: Option<String>,
    workspace: PathBuf,
    proof: Proof<()>,
}

/// A check of one git or ripgrep command that any thread can run.
#[derive(Clone)]
pub struct HiddenCheck {
    argv: Vec<String>,
    cwd: Option<String>,
    workspace: PathBuf,
    said: Said,
    env: Vec<(String, String)>,
    own: Vec<(String, String)>,
}

impl HiddenCheck {
    pub const WAIT: Duration = Duration::from_millis(1500);

    /// Returns the check `action` needs before a kept approval may cover it, if it needs one.
    pub fn needed(
        action: &Action,
        workspace: &Path,
        cwd: Option<&str>,
        variables: impl FnOnce() -> [Vec<(String, String)>; 2],
    ) -> Option<Self> {
        let Action::Shell { command } = action else {
            return None;
        };
        let argv = command_tokens(command)?;
        if !matches!(basename(argv.first()?), "git" | "rg") {
            return None;
        }
        let [env, own] = variables();
        Some(Self {
            argv,
            cwd: cwd.map(str::to_owned),
            workspace: workspace.to_owned(),
            said: Said::default(),
            env,
            own,
        })
    }

    /// Notes how the folder of the command is known.
    pub fn said(mut self, said: Said) -> Self {
        self.said = said;
        self
    }

    /// The folder a slow check is remembered for.
    fn folder(&self) -> &Path {
        Path::new(self.cwd.as_deref().unwrap_or_default())
    }

    /// Reads the disk and asks git, so it is for a worker thread.
    pub(super) fn run(self) -> Checked {
        let cwd = self.cwd.as_deref();
        let word = self.argv.first().map_or("", String::as_str);
        let proof = if git_probe::was_slow(self.folder()) {
            Err(git_probe::SLOW_REPOSITORY)
        } else if let Err(unknown) = self.folder_known() {
            Err(unknown)
        } else if basename(word) == "rg" {
            git_settings::prove_program(word, cwd, &self.workspace, &self.env)
                .and_then(|()| rg_settings::prove(cwd, &self.env))
        } else {
            git_settings::prove(&self.argv, cwd, &self.workspace, &self.env, &self.own)
        };
        self.found(proof)
    }

    /// Proves that the command runs in the folder it is judged in.
    fn folder_known(&self) -> Proof<()> {
        match &self.said {
            Said::Nowhere => Err(Unproved("a folder the agent did not say")),
            Said::InRequest => Ok(()),
            Said::ByClaude(settings) => {
                settings.prove(self.cwd.as_deref(), &self.workspace, &self.env)
            }
        }
    }

    /// Runs the check on a worker thread; without a result after `wait` the command asks.
    pub async fn in_background(self, wait: Duration) -> Checked {
        let late = self.clone();
        let work = gtk4::gio::spawn_blocking(move || self.run());
        match gtk4::glib::future_with_timeout(wait, work).await {
            Ok(Ok(checked)) => checked,
            _ => {
                git_probe::note_slow(late.folder());
                late.found(Err(git_probe::SLOW_REPOSITORY))
            }
        }
    }

    /// Ends the check without a proof and without reading the disk.
    #[cfg(test)]
    pub fn unproved(self) -> Checked {
        self.found(Err(Unproved("a check that was simulated")))
    }

    fn found(self, proof: Proof<()>) -> Checked {
        Checked {
            argv: self.argv,
            cwd: self.cwd,
            workspace: self.workspace,
            proof,
        }
    }
}

impl Hidden<'_> {
    /// Returns what the check found, if it was made for `argv` in the same place.
    pub(super) fn proof(self, argv: &[String], ctx: &Context) -> Proof<()> {
        match self {
            Self::Checked(made)
                if made.argv == argv
                    && made.cwd.as_deref() == ctx.cwd
                    && made.workspace == ctx.workspace =>
            {
                made.proof
            }
            Self::Unchecked | Self::Checked(_) => Err(Unproved("a command that was not checked")),
            #[cfg(test)]
            Self::InPlace(env) => {
                let check = HiddenCheck {
                    argv: argv.to_owned(),
                    cwd: ctx.cwd.map(str::to_owned),
                    workspace: ctx.workspace.to_owned(),
                    said: Said::default(),
                    env: env.to_owned(),
                    own: env.to_owned(),
                };
                check.run().proof
            }
        }
    }
}
