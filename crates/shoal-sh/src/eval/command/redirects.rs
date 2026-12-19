//! Single-evaluation redirect preparation.
//!
//! Redirect targets are executable command arguments. Preparing them before
//! dispatch prevents a command from mutating state or spawning and only then
//! discovering that its target is invalid. The prepared paths are reused by
//! stdin setup and output commit, so dynamic targets execute exactly once.

use super::*;
use crate::exec::OpenedStdin;
#[cfg(unix)]
use crate::value::methods::sink_error;

#[derive(Debug)]
pub(crate) struct PreparedOutputRedirect {
    pub(crate) kind: RedirectKind,
    pub(crate) path: PathBuf,
}

#[derive(Debug, Default)]
pub(crate) struct PreparedRedirects {
    input: Option<PathBuf>,
    /// The input already opened under the leash guard.
    opened: Option<OpenedStdin>,
    output: Option<PreparedOutputRedirect>,
}

impl PreparedRedirects {
    pub(crate) fn stdin_spec(&self) -> StdinSpec {
        match (&self.opened, &self.input) {
            (Some(file), _) => StdinSpec::Opened(file.clone()),
            (None, Some(path)) => StdinSpec::File(path.clone()),
            (None, None) => StdinSpec::Null,
        }
    }

    pub(crate) fn has_output(&self) -> bool {
        self.output.is_some()
    }

    pub(crate) fn output(&self) -> Option<&PreparedOutputRedirect> {
        self.output.as_ref()
    }
}

impl Evaluator {
    pub(crate) fn prepare_redirects(
        &mut self,
        call: &CmdCall,
        allow_input: bool,
    ) -> VResult<PreparedRedirects> {
        if !allow_input
            && let Some(redirect) = call
                .redirects
                .iter()
                .find(|redirect| redirect.kind == RedirectKind::In)
        {
            return Err(ErrorVal::new(
                "arg_error",
                format!("builtin `{}` does not consume redirected stdin", call.head),
            )
            .with_hint("use `.feed(command)` with a process command, or pass an explicit path")
            .with_span(redirect.span));
        }

        let mut prepared = PreparedRedirects::default();
        for redirect in &call.redirects {
            let path = self.arg_path(&redirect.target)?;
            match redirect.kind {
                RedirectKind::In => prepared.input = Some(path),
                RedirectKind::Out | RedirectKind::Append => {
                    prepared.output = Some(PreparedOutputRedirect {
                        kind: redirect.kind,
                        path,
                    });
                }
            }
        }
        self.guard_redirects(&mut prepared)?;
        Ok(prepared)
    }

    /// Refuse ungranted redirects before the command runs, and open the input
    /// here so the process is never handed a path to follow.
    fn guard_redirects(&self, prepared: &mut PreparedRedirects) -> VResult<()> {
        #[cfg(unix)]
        {
            if let (Some(guard), Some(path)) = (self.read_guard(), &prepared.input) {
                let file = guard
                    .open_input(path)
                    .map_err(|error| sink_error(path, error))?;
                prepared.opened = Some(Arc::new(file));
            }
            if let (Some(guard), Some(output)) = (self.write_guard(), &prepared.output) {
                guard
                    .check(crate::leash::FsAccess::Write, &output.path)
                    .map_err(|error| sink_error(&output.path, error))?;
            }
        }
        Ok(())
    }
}
