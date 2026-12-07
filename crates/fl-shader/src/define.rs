// Derived in part from Flutter's impeller/compiler/switches.cc and
// compiler.cc (each `--define` handed to shaderc as a macro definition),
// Copyright 2013 The Flutter Authors. Used under the BSD-3-Clause license in
// LICENSES/LICENSE-flutter.

//! `--define`, as impellerc takes it. Each value goes to shaderc whole, as
//! a macro's name with no value, and shaderc writes it after `#define` on a
//! line before the source. So `--define=NAME` defines `NAME` empty, and
//! `--define=NAME VALUE` (a space, not `=`) defines it as `VALUE`. The
//! values are not split: `--define=A,B` is one malformed define.

use crate::Error;

/// The macros `--define` names, in the order given, each once.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Defines(Vec<(String, String)>);

impl Defines {
    /// Each of `values`, a `--define`'s, read as glslang reads the text of
    /// a `#define` line: a name, then what it stands for after a space.
    ///
    /// # Errors
    ///
    /// Where glslang refuses the line, so does this: a value that starts
    /// with no name (`--define=`, as `--define NAME` gives too), and a name
    /// given twice that stands for two things. And two that impellerc
    /// takes and this does not:
    ///
    /// - `NAME=VALUE`, which glslang reads as `#define NAME=VALUE`, warns
    ///   of only if the shader then fails, and defines nothing: the shader
    ///   is compiled as if it had not been given.
    /// - A macro with parameters, `NAME(x) ...`, which fl-shader's
    ///   preprocessor takes only from the shader's source.
    pub fn parse(values: &[String]) -> Result<Defines, Error> {
        let mut out: Vec<(String, String)> = Vec::new();
        for value in values {
            let (name, body) = one(value)?;
            match out.iter().find(|(n, _)| *n == name) {
                Some((_, before)) if same(before, &body) => {}
                Some(_) => {
                    return Err(Error(format!(
                        "--define={value}: '#define' : Macro redefined; different \
                         substitutions: {name}"
                    )))
                }
                None => out.push((name, body)),
            }
        }
        Ok(Defines(out))
    }

    /// Each macro's name and what it stands for.
    pub(crate) fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(n, b)| (n.as_str(), b.as_str()))
    }
}

/// One `--define`'s name and what it stands for.
fn one(value: &str) -> Result<(String, String), Error> {
    // A value is one line, as shaderc writes it after `#define`: a line
    // break in it would end the definition and start another line.
    if value.contains(['\n', '\r']) {
        return Err(Error(format!(
            "--define={value:?}: a definition is one line"
        )));
    }
    let text = value.trim_start_matches(SPACE);
    let end = text
        .char_indices()
        .find(|&(i, c)| !(c == '_' || c.is_ascii_alphabetic() || (i > 0 && c.is_ascii_digit())))
        .map_or(text.len(), |(i, _)| i);
    let (name, rest) = text.split_at(end);
    if name.is_empty() {
        return Err(Error(format!(
            "--define={value}: '#define' : must be followed by macro name"
        )));
    }
    match rest.chars().next() {
        None => Ok((name.to_owned(), String::new())),
        Some(c) if SPACE.contains(&c) => Ok((name.to_owned(), rest.trim_matches(SPACE).to_owned())),
        Some('(') => Err(Error(format!(
            "--define={value}: a macro with parameters is not supported; define {name} in \
             the shader"
        ))),
        Some('=') => Err(Error(format!(
            "--define={value}: impellerc reads this as `#define {text}`, which defines \
             nothing; write --define={name} {} to define {name}",
            &rest[1..]
        ))),
        Some(_) => Err(Error(format!(
            "--define={value}: impellerc reads this as `#define {text}`, which defines \
             nothing: a space must follow a macro's name"
        ))),
    }
}

/// What glslang's preprocessor takes for a space between tokens: not any
/// space Unicode has.
const SPACE: [char; 2] = [' ', '\t'];

/// Whether two substitutions are the same, as glslang compares them: token
/// for token, however they are spaced.
fn same(a: &str, b: &str) -> bool {
    let words = |s: &str| {
        s.split(SPACE)
            .filter(|w| !w.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    words(a) == words(b)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;

    fn parsed(values: &[&str]) -> Result<Vec<(String, String)>, String> {
        let values: Vec<String> = values.iter().map(|v| (*v).to_owned()).collect();
        Defines::parse(&values)
            .map(|d| {
                d.iter()
                    .map(|(n, b)| (n.to_owned(), b.to_owned()))
                    .collect()
            })
            .map_err(|e| e.0)
    }

    fn pair(n: &str, b: &str) -> (String, String) {
        (n.to_owned(), b.to_owned())
    }

    #[test]
    fn a_name_alone_is_defined_empty_and_a_name_and_value_as_the_value() {
        assert_eq!(parsed(&["FOO"]).unwrap(), [pair("FOO", "")]);
        assert_eq!(parsed(&["FOO 2"]).unwrap(), [pair("FOO", "2")]);
        assert_eq!(parsed(&["FOO\t2"]).unwrap(), [pair("FOO", "2")]);
        assert_eq!(parsed(&[" FOO  1 + 2 "]).unwrap(), [pair("FOO", "1 + 2")]);
        assert_eq!(parsed(&["_A1"]).unwrap(), [pair("_A1", "")]);
        assert_eq!(
            parsed(&["A", "B 1"]).unwrap(),
            [pair("A", ""), pair("B", "1")]
        );
        assert_eq!(parsed(&[]).unwrap(), []);
    }

    #[test]
    fn a_name_given_twice_must_stand_for_the_same() {
        assert_eq!(parsed(&["FOO 2", "FOO  2"]).unwrap(), [pair("FOO", "2")]);
        let e = parsed(&["FOO 2", "FOO 3"]).unwrap_err();
        assert!(e.contains("Macro redefined") && e.contains("FOO"), "{e}");
        assert!(parsed(&["FOO", "FOO 1"]).is_err());
    }

    #[test]
    fn what_defines_nothing_is_refused() {
        for v in ["", " ", "1FOO", "=1", "A,B", "FOO\u{a0}1"] {
            let e = parsed(&[v]).unwrap_err();
            assert!(e.starts_with(&format!("--define={v}:")), "{v}: {e}");
        }
        assert!(parsed(&[""])
            .unwrap_err()
            .contains("must be followed by macro name"));
        let e = parsed(&["FOO=1"]).unwrap_err();
        assert!(e.contains("--define=FOO 1"), "{e}");
        let e = parsed(&["F(x) x"]).unwrap_err();
        assert!(e.contains("parameters"), "{e}");
        for v in ["FOO 1\n#define BAR 2", "FOO 1\r\n"] {
            let e = parsed(&[v]).unwrap_err();
            assert!(e.contains("one line"), "{v:?}: {e}");
        }
    }
}
