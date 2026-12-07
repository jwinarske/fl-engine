// Derived in part from Flutter's impeller/compiler/includer.cc (the search
// order and the names a depfile gives includes), Copyright 2013 The Flutter
// Authors. Used under the BSD-3-Clause license in
// LICENSES/LICENSE-flutter.

//! `#include`, resolved as impellerc's Includer resolves it: the working
//! directory first, then each `--include` directory in order. glslang
//! includes a file each time it is named, so include guards work as written.
//!
//! glslang reaches an include through its preprocessor, so one in a branch
//! not taken, or in a block comment, is not looked for. naga's preprocessor
//! has no `#include`, so each is replaced by a marker, an identifier on its
//! own line, and the source is preprocessed as it will be compiled, with
//! the same macros, as far as the first marker it passes on: that include
//! is the next one taken. Its file goes in the marker's place, and the
//! search starts again, since what the file defines may decide the
//! includes after it. A marker never passed on is in a branch not taken.

use std::path::{Path, PathBuf};

use crate::Error;

/// glslang's limit on how deep includes nest.
const MAX_DEPTH: usize = 32;

/// What a marker for include `n` is written as: an identifier no shader has.
pub(crate) const MARKER: &str = "__fl_shader_include_";

fn marker(n: usize) -> String {
    format!("{MARKER}{n}__")
}

/// The include a marker names, from the identifier.
pub(crate) fn marker_index(ident: &str) -> Option<usize> {
    ident.strip_prefix(MARKER)?.strip_suffix("__")?.parse().ok()
}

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

/// One line of the source as it is put together.
struct Line {
    text: String,
    file: usize,
    at: u32,
    /// The include this line stands for, where it is an include's marker.
    marker: Option<usize>,
    /// What followed the include's name, a comment, which stays where the
    /// file goes: a block comment it opens goes on after it.
    tail: String,
}

/// An `#include` not yet looked for: the name it asks for, `None` where it
/// names none the way glslang reads one, and how deep it is.
struct Pending {
    requested: Option<String>,
    depth: usize,
}

/// The source at `input` with each include it takes in place.
/// `first_taken` preprocesses a source as it will be compiled and says on
/// which line, counted from 0, it first passes on a marker that `is_marker`
/// says is one: given the line and the include the identifier names, so a
/// shader's own identifier spelled as a marker is not taken for one.
pub(crate) fn resolve(
    input: &Path,
    includes: &[PathBuf],
    first_taken: impl Fn(&str, &dyn Fn(usize, usize) -> bool) -> Option<usize>,
) -> Result<Resolved, Error> {
    // impellerc's words, which name no file: it is the one given.
    let text = std::fs::read_to_string(input)
        .map_err(|_| Error(crate::diagnostic::OPEN_FAILED.to_owned()))?;
    let mut files = vec![input.to_path_buf()];
    let mut included = Vec::new();
    let mut pending: Vec<Pending> = Vec::new();
    let mut lines = read(0, &text, 0, &mut pending);
    loop {
        let source: String = lines.iter().flat_map(|l| [l.text.as_str(), "\n"]).collect();
        let is_marker = |i: usize, n: usize| lines.get(i).is_some_and(|l| l.marker == Some(n));
        let Some(at) = first_taken(&source, &is_marker) else {
            break;
        };
        let Some(n) = lines[at].marker else {
            break;
        };
        let (file, line) = (lines[at].file, lines[at].at);
        let Pending { requested, depth } = &pending[n];
        let (requested, depth) = (requested.clone(), *depth);
        let requested = requested.ok_or_else(|| {
            Error(format!(
                "{}:{line}: error: '#include' : must be followed by a header name",
                files[file].display()
            ))
        })?;
        if depth >= MAX_DEPTH {
            return Err(Error(format!(
                "{}:{line}: error: includes nest deeper than {MAX_DEPTH}",
                files[file].display()
            )));
        }
        let (path, name) = find(&requested, includes).ok_or_else(|| {
            Error(format!(
                "{}:{line}: error: {}",
                files[file].display(),
                crate::diagnostic::include_not_found(&requested)
            ))
        })?;
        let body = std::fs::read_to_string(&path)
            .map_err(|e| Error(format!("{}: could not read it: {e}", path.display())))?;
        included.push(name);
        files.push(path);
        let index = files.len() - 1;
        let mut spliced = read(index, &body, depth + 1, &mut pending);
        let tail = std::mem::take(&mut lines[at].tail);
        if !tail.is_empty() {
            spliced.push(Line {
                text: tail,
                file,
                at: line,
                marker: None,
                tail: String::new(),
            });
        }
        lines.splice(at..=at, spliced);
    }
    let mut out = Resolved {
        text: String::new(),
        origins: Vec::with_capacity(lines.len()),
        files,
        included,
    };
    for l in lines {
        out.text.push_str(&l.text);
        out.text.push('\n');
        out.origins.push((l.file, l.at));
    }
    Ok(out)
}

/// The lines of `text`, from `files[file]`, each `#include` in it a marker
/// for an include added to `pending` at `depth`. A malformed one is told
/// only if it is taken, as glslang tells it.
fn read(file: usize, text: &str, depth: usize, pending: &mut Vec<Pending>) -> Vec<Line> {
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let at = i as u32 + 1;
        let trimmed = line.trim_start();
        let mut text = line.to_owned();
        let mut marked = None;
        let mut tail = String::new();
        if let Some(rest) = trimmed.strip_prefix('#') {
            let rest = rest.trim_start();
            if let Some(name) = rest.strip_prefix("include") {
                pending.push(Pending {
                    requested: requested(name).map(str::to_owned),
                    depth,
                });
                let n = pending.len() - 1;
                // What follows the name stays on the line, so a comment it
                // opens or closes still does, its quotes blanked as an
                // `#error`'s are.
                tail = after_name(name).replace(['"', '\''], " ");
                text = format!("{} {tail}", marker(n));
                marked = Some(n);
            } else if rest.starts_with("error") {
                // naga's preprocessor lexes a directive's text even in a
                // branch that is not taken, and a quote or an apostrophe is
                // no GLSL token.
                text = line.replace(['"', '\''], " ");
            }
        }
        out.push(Line {
            text,
            file,
            at,
            marker: marked,
            tail,
        });
    }
    out
}

/// The name an `#include` asks for, from what follows `include`: `<name>`
/// or `"name"`. A comment may follow the name, as glslang's preprocessor
/// reads the line: `#include <texture.glsl>  // why`. It starts after the
/// name's closing delimiter, so a `//` in a quoted path is the path's.
fn requested(name: &str) -> Option<&str> {
    let name = name.trim();
    let name = match close_of(name) {
        Some(c) => {
            if is_comment(name[c + 1..].trim_start()) {
                &name[..=c]
            } else {
                name
            }
        }
        None => name,
    };
    name.strip_prefix('<')
        .and_then(|n| n.strip_suffix('>'))
        .or_else(|| name.strip_prefix('"').and_then(|n| n.strip_suffix('"')))
}

/// Where the name of `#include <name>` or `"name"` closes, in `name`
/// trimmed.
fn close_of(name: &str) -> Option<usize> {
    match name.as_bytes().first() {
        Some(b'<') => name.find('>'),
        Some(b'"') => name[1..].find('"').map(|i| i + 1),
        _ => None,
    }
}

/// Whether `rest`, after an include's name, is a comment or nothing, as
/// glslang takes it there: a line comment, or a block comment that ends
/// the line or goes on past it.
fn is_comment(rest: &str) -> bool {
    if rest.is_empty() || rest.starts_with("//") {
        return true;
    }
    let Some(body) = rest.strip_prefix("/*") else {
        return false;
    };
    match body.find("*/") {
        None => true,
        Some(end) => is_comment(body[end + 2..].trim_start()),
    }
}

/// What follows an include's name on its line; all of it where there is no
/// name.
fn after_name(name: &str) -> &str {
    let trimmed = name.trim_start();
    match close_of(trimmed) {
        Some(c) => &trimmed[c + 1..],
        None => trimmed,
    }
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
