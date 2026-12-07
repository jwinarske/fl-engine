// Derived in part from Flutter's impeller/compiler/includer.cc (the search
// order and the names a depfile gives includes), Copyright 2013 The Flutter
// Authors. Used under the BSD-3-Clause license in
// LICENSES/LICENSE-flutter.

//! `#include`, resolved as impellerc's Includer resolves it: the working
//! directory first, then each `--include` directory in order. glslang
//! includes a file each time it is named, so include guards work as written.

use std::path::{Path, PathBuf};

use crate::Error;

/// glslang's limit on how deep includes nest.
const MAX_DEPTH: usize = 32;

/// The source with every include in place, and where each line came from.
pub(crate) struct Resolved {
    pub(crate) text: String,
    /// For each line of `text`: the index into `files` and the line there,
    /// counted from one.
    pub(crate) origins: Vec<(usize, u32)>,
    /// The input first, then each file included, as named on the command
    /// line or found.
    pub(crate) files: Vec<PathBuf>,
    /// What a depfile lists: each include as `<directory>/<name>`, as
    /// impellerc records them.
    pub(crate) included: Vec<String>,
}

impl Resolved {
    /// `file:line` for a line of `text`, counted from one.
    pub(crate) fn locate(&self, line: usize) -> String {
        match line.checked_sub(1).and_then(|i| self.origins.get(i)) {
            Some(&(file, at)) => format!("{}:{at}", self.files[file].display()),
            None => self.files[0].display().to_string(),
        }
    }

    /// `file:line` for the end of the input, where glslang reports a source
    /// that ends too soon: the line after its last.
    pub(crate) fn end(&self) -> String {
        let last = self
            .origins
            .iter()
            .rev()
            .find(|(file, _)| *file == 0)
            .map_or(0, |&(_, at)| at);
        format!("{}:{}", self.files[0].display(), last + 1)
    }
}

pub(crate) fn resolve(input: &Path, includes: &[PathBuf]) -> Result<Resolved, Error> {
    // impellerc's words, which name no file: it is the one given.
    let text = std::fs::read_to_string(input)
        .map_err(|_| Error(crate::diagnostic::OPEN_FAILED.to_owned()))?;
    let mut out = Resolved {
        text: String::new(),
        origins: Vec::new(),
        files: vec![input.to_path_buf()],
        included: Vec::new(),
    };
    append(&mut out, 0, &text, includes, 0)?;
    Ok(out)
}

fn append(
    out: &mut Resolved,
    file: usize,
    text: &str,
    includes: &[PathBuf],
    depth: usize,
) -> Result<(), Error> {
    for (i, line) in text.lines().enumerate() {
        let at = i as u32 + 1;
        let trimmed = line.trim_start();
        if let Some(rest) = trimmed.strip_prefix('#') {
            let rest = rest.trim_start();
            if let Some(name) = rest.strip_prefix("include") {
                // A comment may follow the name, as glslang's preprocessor
                // reads the line: `#include <texture.glsl>  // why`. It
                // starts after the name's closing delimiter, so a `//` in
                // a quoted path is the path's.
                let name = name.trim();
                let close = match name.as_bytes().first() {
                    Some(b'<') => name.find('>'),
                    Some(b'"') => name[1..].find('"').map(|i| i + 1),
                    _ => None,
                };
                let name = match close {
                    Some(c) => {
                        let rest = name[c + 1..].trim_start();
                        let comment = rest.is_empty()
                            || rest.starts_with("//")
                            || (rest.starts_with("/*") && rest.trim_end().ends_with("*/"));
                        if comment {
                            &name[..=c]
                        } else {
                            name
                        }
                    }
                    None => name,
                };
                let requested = name
                    .strip_prefix('<')
                    .and_then(|n| n.strip_suffix('>'))
                    .or_else(|| name.strip_prefix('"').and_then(|n| n.strip_suffix('"')))
                    .ok_or_else(|| {
                        Error(format!(
                            "{}:{at}: error: #include takes \"file\" or <file>",
                            out.files[file].display()
                        ))
                    })?;
                if depth >= MAX_DEPTH {
                    return Err(Error(format!(
                        "{}:{at}: error: includes nest deeper than {MAX_DEPTH}",
                        out.files[file].display()
                    )));
                }
                let (path, name) = find(requested, includes).ok_or_else(|| {
                    Error(format!(
                        "{}:{at}: error: {}",
                        out.files[file].display(),
                        crate::diagnostic::include_not_found(requested)
                    ))
                })?;
                let body = std::fs::read_to_string(&path)
                    .map_err(|e| Error(format!("{}: could not read it: {e}", path.display())))?;
                out.included.push(name);
                out.files.push(path);
                let index = out.files.len() - 1;
                append(out, index, &body, includes, depth + 1)?;
                continue;
            }
            if rest.starts_with("error") {
                // naga's preprocessor lexes a directive's text even in a
                // branch that is not taken, and a quote or an apostrophe is
                // no GLSL token.
                out.text.push_str(&line.replace(['"', '\''], " "));
                out.text.push('\n');
                out.origins.push((file, at));
                continue;
            }
        }
        out.text.push_str(line);
        out.text.push('\n');
        out.origins.push((file, at));
    }
    Ok(())
}

/// The first of the working directory and `includes` that holds `requested`:
/// its path, and the name a depfile gives it.
fn find(requested: &str, includes: &[PathBuf]) -> Option<(PathBuf, String)> {
    if requested.is_empty() {
        return None;
    }
    let dirs = std::iter::once(PathBuf::from(".")).chain(includes.iter().cloned());
    for dir in dirs {
        let path = dir.join(requested);
        if path.is_file() {
            let name = format!("{}/{requested}", dir.display());
            return Some((path, name));
        }
    }
    None
}
