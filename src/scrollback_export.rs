//! Private scrollback documents opened in an independent terminal window.

use std::io::{self, Write};
use std::path::Path;

use crate::config::ui_config::Program;

pub(crate) fn write(text: &str) -> io::Result<tempfile::TempPath> {
    let mut builder = tempfile::Builder::new();
    builder.prefix("vivido-scrollback-").suffix(".txt");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o600));
    }
    let mut file = builder.tempfile()?;
    file.write_all(text.as_bytes())?;
    file.flush()?;
    Ok(file.into_temp_path())
}

pub(crate) fn editor(path: &Path) -> io::Result<Program> {
    let visual = std::env::var("VISUAL").ok();
    let editor = std::env::var("EDITOR").ok();
    let fallback = if cfg!(windows) { "notepad" } else { "vi" };
    editor_command(path, visual.as_deref(), editor.as_deref(), fallback)
}

fn editor_command(
    path: &Path,
    visual: Option<&str>,
    editor: Option<&str>,
    fallback: &str,
) -> io::Result<Program> {
    let command = [visual, editor]
        .into_iter()
        .flatten()
        .find(|value| !value.trim().is_empty())
        .unwrap_or(fallback);
    let mut words = command.split_whitespace();
    let program = words.next().unwrap_or(fallback).to_owned();
    let path = path.to_str().ok_or_else(|| {
        io::Error::new(io::ErrorKind::InvalidData, "the temporary path is not UTF-8")
    })?;
    let args = words.chain(std::iter::once(path)).map(str::to_owned).collect();
    Ok(Program::WithArgs { program, args })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_editor_in_order_and_passes_literal_arguments() {
        let path = Path::new("private directory/export.txt");
        for (visual, editor, program, args) in [
            (
                Some("visual -w $HOME"),
                Some("editor"),
                "visual",
                vec!["-w", "$HOME", "private directory/export.txt"],
            ),
            (
                Some("  "),
                Some(" editor  -f "),
                "editor",
                vec!["-f", "private directory/export.txt"],
            ),
            (None, Some(" "), "fallback", vec!["private directory/export.txt"]),
        ] {
            let cmd = editor_command(path, visual, editor, "fallback").unwrap();
            assert_eq!(cmd.program(), program);
            assert_eq!(cmd.args(), args);
        }
    }
}
