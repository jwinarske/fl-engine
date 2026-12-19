//! Repository tooling: `cargo xtask <command>`.
//!
//! - `bindgen` regenerates `fl-dart-sys`'s checked-in bindings from the headers
//!   under `third_party/dart-prebuilt/<version>/include`. Needs the `bindgen`
//!   CLI (`cargo install bindgen-cli --version 0.72.1 --locked`) and libclang.
//! - `fetch-prebuilt` downloads and unpacks the pinned VM artifacts.
//! - `bundle-macos` makes a macOS app bundle of a built app and fl-dart.

mod bundle;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output, Stdio};

/// Must agree with `fl-dart-sys`. Read from there rather than repeated would be
/// better, and is not worth a dependency on the crate this regenerates.
const PINNED_VERSION: &str = "3.14.2";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let result = match args.first().map(String::as_str) {
        Some("bindgen") => bindgen(),
        Some("fetch-prebuilt") => fetch_prebuilt(&args[1..]),
        Some("bundle-macos") => bundle::run(&args[1..], &root()),
        _ => Err(format!("usage: cargo xtask bindgen\n       cargo xtask fetch-prebuilt [--target <triple>] [--mode jit|aot|aot-nossl|jit-asan|jit-tsan]\n       {}", bundle::USAGE)),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("xtask: {e}");
            ExitCode::FAILURE
        }
    }
}

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn bindgen() -> Result<(), String> {
    let root = root();
    let include = root
        .join("third_party/dart-prebuilt")
        .join(PINNED_VERSION)
        .join("include");
    let out = root.join("crates/fl-dart-sys/src/bindings");

    // A C enum is `int` under MSVC but `unsigned int` under the Itanium/System V
    // ABI the Linux builds use, so the two need their own bindings. macOS shares
    // Linux's ABI but not its headers' text: `dart_api.h` names the snapshot
    // symbols for `dlsym` without their leading underscore on Darwin, whose
    // `dlsym` adds it, so macOS has a third flavor. bindgen reads the host
    // target's ABI and predefines, so the host this runs on picks which flavor
    // it writes: run it once on each of Linux, macOS and Windows to regenerate
    // all three. Any other host would write one flavor's file with another
    // target's layout, so refuse it here -- the same three-target rule
    // fl-dart-sys's lib.rs enforces.
    let (api_rs, tools_rs) = if cfg!(all(target_os = "linux", target_pointer_width = "64")) {
        ("dart_api.rs", "dart_tools_api.rs")
    } else if cfg!(all(target_os = "macos", target_pointer_width = "64")) {
        ("dart_api_darwin.rs", "dart_tools_api_darwin.rs")
    } else if cfg!(all(
        target_os = "windows",
        target_env = "msvc",
        target_pointer_width = "64"
    )) {
        ("dart_api_msvc.rs", "dart_tools_api_msvc.rs")
    } else {
        return Err(
            "cargo xtask bindgen must run on 64-bit Linux, 64-bit macOS or 64-bit Windows \
                    MSVC: bindgen reads the host ABI, and fl-dart-sys has bindings only for those three"
                .to_owned(),
        );
    };

    // C enums become newtypes over their integer, not Rust enums: the VM is
    // free to hand back a value a newer header added, and a Rust enum holding a
    // discriminant it does not declare is undefined behavior.
    let common = [
        "--use-core",
        "--default-enum-style",
        "newtype",
        "--no-prepend-enum-name",
        "--merge-extern-blocks",
        "--sort-semantically",
    ];
    run_bindgen(
        &include.join("dart_native_api.h"),
        &out.join(api_rs),
        &common,
        &["--allowlist-file", ".*[/\\\\]dart_(api|native_api)\\.h"],
        &include,
    )?;
    // The tools header is bound on its own and leans on the types above, so it
    // is generated without following references back into dart_api.h.
    run_bindgen(
        &include.join("dart_tools_api.h"),
        &out.join(tools_rs),
        &common,
        &[
            "--allowlist-file",
            ".*[/\\\\]dart_tools_api\\.h",
            "--no-recursive-allowlist",
        ],
        &include,
    )
}

/// What the bindings carry over from the headers: their doc comments are
/// the Dart SDK's text.
const NOTICE: &str = "// Generated from the Dart SDK's embedding headers, Copyright 2012, the Dart
// project authors. Used under the BSD-3-Clause license in
// LICENSES/LICENSE-dart.";

fn run_bindgen(
    header: &Path,
    out: &Path,
    common: &[&str],
    extra: &[&str],
    include: &Path,
) -> Result<(), String> {
    let status = Command::new("bindgen")
        .arg(header)
        .arg("-o")
        .arg(out)
        .args(["--raw-line", NOTICE])
        .args(common)
        .args(extra)
        .arg("--")
        .arg(format!("-I{}", include.display()))
        .status()
        .map_err(|e| format!("cannot run `bindgen` (is bindgen-cli installed?): {e}"))?;
    if status.success() {
        // bindgen writes the host's line endings; a Windows host produces CRLF.
        // The checked-in bindings are LF on every platform, so normalize before
        // they land in the tree.
        let text = std::fs::read_to_string(out)
            .map_err(|e| format!("rereading {}: {e}", out.display()))?;
        let lf = text.replace("\r\n", "\n").replace('\r', "\n");
        if lf != text {
            std::fs::write(out, lf)
                .map_err(|e| format!("rewriting {} with LF endings: {e}", out.display()))?;
        }
        println!("wrote {}", out.display());
        Ok(())
    } else {
        Err(format!("bindgen failed on {}: {status}", header.display()))
    }
}

/// `fetch-prebuilt [--target <triple>] [--mode jit|aot|aot-nossl|jit-asan|jit-tsan]`: downloads one
/// artifact tarball, checks it against the checked-in `SHA256SUMS`, and
/// unpacks it over `third_party/dart-prebuilt/`.
///
/// The checksum file is the trust root: it is reviewed into the repository
/// when a release is published, so a tarball that changed after review does
/// not unpack. Without it there is nothing to fetch, and this says so rather
/// than downloading something unverified.
fn fetch_prebuilt(args: &[String]) -> Result<(), String> {
    let mut target = host_target().to_owned();
    let mut mode = "aot".to_owned();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let v = it.next().ok_or_else(|| format!("{a} needs a value"))?;
        match a.as_str() {
            "--target" => target = v.clone(),
            "--mode" => mode = v.clone(),
            _ => return Err(format!("unknown argument {a}")),
        }
    }
    let dir = root().join("third_party/dart-prebuilt");
    let sums_path = dir.join(PINNED_VERSION).join("SHA256SUMS");
    let sums = std::fs::read_to_string(&sums_path).map_err(|e| {
        format!(
            "{}: {e}\nno artifacts for Dart {PINNED_VERSION} have been published and \
             reviewed yet: run the dart-prebuilt workflow with publish=true, then check in \
             its SHA256SUMS",
            sums_path.display()
        )
    })?;
    let name = format!("fl-dart-prebuilt-{PINNED_VERSION}-{target}-{mode}.tar.xz");
    let want = sums
        .lines()
        .filter_map(|l| l.split_once(char::is_whitespace))
        .find(|(_, f)| f.trim().trim_start_matches('*') == name)
        .map(|(h, _)| h.to_owned())
        .ok_or_else(|| format!("{} has no entry for {name}", sums_path.display()))?;

    let tmp = std::env::temp_dir().join(&name);
    // The fetch goes through the API asset endpoint, whose octet-stream form
    // redirects to a signed blob URL. The repository is public, so that works
    // anonymously; a token, when one is set, is sent as well, which lifts the
    // API's per-address rate limit that shared CI runners can hit. It rides a
    // curl config handed over on stdin: not argv, so a failed command echoed
    // by run() cannot leak it, and not a file, so no early return can leave
    // it behind on disk.
    let config = curl_config(token_from(|k| std::env::var(k).ok()).as_deref())?;
    let api = format!(
        "https://api.github.com/repos/jwinarske/fl-engine/releases/tags/dart-prebuilt-{PINNED_VERSION}"
    );
    let release = with_config(
        Command::new("curl")
            .args(["-fsSL", "--retry", "3", "-K", "-"])
            .args(["-H", "Accept: application/vnd.github+json", &api])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped()),
        &config,
    )?;
    if !release.status.success() {
        return Err(format!(
            "listing release dart-prebuilt-{PINNED_VERSION} failed: {}",
            String::from_utf8_lossy(&release.stderr)
        ));
    }
    // One asset's id, from JSON scanned rather than deserialized: the id is
    // the first "id" key after the "name" whose value is ours, per the
    // response's field order is not promised -- so scan the other way, each
    // asset object's id precedes its name in the payload GitHub serves, and
    // the pairing below tolerates either order by tracking the latest id.
    let body = String::from_utf8_lossy(&release.stdout);
    let asset_id = asset_id_for(&body, &name).ok_or_else(|| {
        let seen: Vec<&str> = body
            .match_indices("\"name\":")
            .map(|(i, _)| body[i..].split('"').nth(3).unwrap_or(""))
            .collect();
        format!(
            "release has no asset named {name}; body is {} bytes and names {seen:?}",
            body.len()
        )
    })?;
    let asset_url =
        format!("https://api.github.com/repos/jwinarske/fl-engine/releases/assets/{asset_id}");
    let mut curl = Command::new("curl");
    curl.args(["-fL", "--retry", "3", "-K", "-"])
        .args(["-H", "Accept: application/octet-stream", "-o"])
        .arg(&tmp)
        .arg(&asset_url);
    let fetched = with_config(&mut curl, &config)?;
    if !fetched.status.success() {
        return Err(format!("{curl:?} failed: {}", fetched.status));
    }

    // From stdin, not by name: given a name with a backslash (any Windows
    // path), sha256sum escapes it and starts its line with `\`, which is
    // then read as part of the hash.
    let file = std::fs::File::open(&tmp).map_err(|e| format!("{}: {e}", tmp.display()))?;
    let out = Command::new("sha256sum")
        .stdin(file)
        .output()
        .map_err(|e| format!("cannot run sha256sum: {e}"))?;
    let got = String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_owned();
    if got != want {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "{name}: sha256 is {got}, SHA256SUMS says {want}; not unpacked"
        ));
    }
    let unpacked = unpack(&tmp, &dir);
    let _ = std::fs::remove_file(&tmp);
    unpacked?;
    println!("unpacked {name} into {}", dir.display());
    Ok(())
}

/// The token to send, if any: `GITHUB_TOKEN`, else `GH_TOKEN`. An empty value
/// counts as unset, since GitHub answers an empty bearer token with 401 where
/// it would serve the same request anonymously.
fn token_from(var: impl Fn(&str) -> Option<String>) -> Option<String> {
    ["GITHUB_TOKEN", "GH_TOKEN"]
        .into_iter()
        .filter_map(var)
        .find(|t| !t.is_empty())
}

/// A curl config (`-K`) that sends `token` as a bearer header, or an empty one
/// for an anonymous request. The token goes into a quoted value unescaped, so
/// one carrying `"`, `\` or a line break could add config lines of its own;
/// no real token does, and such a value is refused.
fn curl_config(token: Option<&str>) -> Result<String, String> {
    let Some(t) = token else {
        return Ok(String::new());
    };
    if t.contains(['"', '\\', '\r', '\n']) {
        // The value itself stays out of the message: it is still a secret.
        return Err(
            "GITHUB_TOKEN (or GH_TOKEN) contains a quote, backslash or line break, \
             which no GitHub token does"
                .to_owned(),
        );
    }
    Ok(format!("header = \"Authorization: Bearer {t}\"\n"))
}

/// Runs `cmd` with `config` written to its stdin, which is where `curl -K -`
/// reads its config from, and waits for it.
fn with_config(cmd: &mut Command, config: &str) -> Result<Output, String> {
    let mut child = cmd
        .stdin(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run {cmd:?}: {e}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        // A failed write means the child exited without reading its config;
        // its status says why, so the error here adds nothing.
        let _ = stdin.write_all(config.as_bytes());
    }
    child
        .wait_with_output()
        .map_err(|e| format!("cannot run {cmd:?}: {e}"))
}

/// Unpacks the `.tar.xz` at `archive` into `dir`.
///
/// On Windows the `tar` a program finds first is System32's bsdtar, which on
/// Windows Server 2022 reads no xz, and Git's GNU tar takes the `C:` of a
/// `-f` path for a remote host. So there Git for Windows' `xz` decompresses
/// into bsdtar's stdin, with `xz` found on the PATH Git Bash sets.
fn unpack(archive: &Path, dir: &Path) -> Result<(), String> {
    if !cfg!(windows) {
        return run(Command::new("tar")
            .arg("-xJf")
            .arg(archive)
            .arg("-C")
            .arg(dir));
    }
    let mut xz = Command::new("xz")
        .arg("-dc")
        .arg(archive)
        .stdout(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run xz (Git for Windows' usr/bin on PATH?): {e}"))?;
    let tar_in = xz.stdout.take().ok_or("xz has no stdout")?;
    // The command is a temporary, so the pipe's read end it holds is closed
    // when tar has exited: were it kept, xz writing to a tar that stopped
    // early would block on a full pipe, and the wait below with it.
    let tar = Command::new("tar")
        .args(["-xf", "-", "-C"])
        .arg(dir)
        .stdin(tar_in)
        .status();
    if tar.is_err() {
        // Nothing reads xz's output: stop it rather than wait on it.
        let _ = xz.kill();
    }
    let xz_status = xz.wait().map_err(|e| format!("xz: {e}"))?;
    let tar = tar.map_err(|e| format!("cannot run tar: {e}"))?;
    // xz first: a tar that failed because its input ended early is the
    // symptom, xz's failure the cause.
    if !xz_status.success() {
        return Err(format!("xz -dc {} failed: {xz_status}", archive.display()));
    }
    if tar.success() {
        Ok(())
    } else {
        Err(format!("tar -xf - -C {} failed: {tar}", dir.display()))
    }
}

fn host_target() -> &'static str {
    target_of(std::env::consts::OS, std::env::consts::ARCH)
}

/// The target whose archives a host of `os` and `arch` takes. An Intel Mac's
/// is named though none is built for it, so that the fetch says there is no
/// entry for it rather than unpacking Linux's.
fn target_of(os: &str, arch: &str) -> &'static str {
    match (os, arch) {
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("macos", _) => "x86_64-apple-darwin",
        ("windows", "aarch64") => "aarch64-pc-windows-msvc",
        ("windows", _) => "x86_64-pc-windows-msvc",
        (_, "aarch64") => "aarch64-unknown-linux-gnu",
        (_, "riscv64") => "riscv64gc-unknown-linux-gnu",
        _ => "x86_64-unknown-linux-gnu",
    }
}

fn run(cmd: &mut Command) -> Result<(), String> {
    let status = cmd
        .status()
        .map_err(|e| format!("cannot run {cmd:?}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{cmd:?} failed: {status}"))
    }
}

/// Finds the asset id whose `"name"` equals `name` in a release JSON payload,
/// pairing each asset's most recent `"id"` with the next `"name"` seen, which
/// holds for either field order within an object.
fn asset_id_for(body: &str, name: &str) -> Option<u64> {
    // Scanned, not deserialized (this crate has no dependencies), and
    // tolerant of whitespace after every colon: GitHub serves this endpoint
    // pretty-printed to a plain client, while `gh api` hands back a compact
    // re-serialization. A needle written for one shape misses the other, and
    // the id parse below would then keep a stale id rather than fail. Both
    // shapes are fixtures in the test.
    let mut last_id: Option<u64> = None;
    let mut rest = body;
    loop {
        let id_at = value_after(rest, "\"id\"");
        let name_at = value_after(rest, "\"name\"");
        match (id_at, name_at) {
            (Some((i, v)), Some((n, _))) if i < n => {
                let digits: String = rest[v..]
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect();
                last_id = digits.parse().ok();
                rest = &rest[v..];
            }
            (_, Some((_, v))) => {
                let quoted = format!("\"{name}\"");
                if rest[v..].starts_with(&quoted) {
                    return last_id;
                }
                rest = &rest[v..];
            }
            _ => return None,
        }
    }
}

/// The first `key` in `rest`, as (index of the key, index of its value):
/// after the key, optional whitespace, a colon, optional whitespace.
fn value_after(rest: &str, key: &str) -> Option<(usize, usize)> {
    let mut from = 0;
    loop {
        let k = from + rest[from..].find(key)?;
        let after = &rest[k + key.len()..];
        let trimmed = after.trim_start();
        if let Some(t) = trimmed.strip_prefix(':') {
            let v = rest.len() - t.trim_start().len();
            return Some((k, v));
        }
        from = k + key.len();
    }
}

#[cfg(test)]
mod tests {
    /// Each host the archives are built for finds its own in SHA256SUMS,
    /// and an Intel Mac, which has none, is not given another's.
    #[test]
    fn a_host_takes_its_own_archives() {
        let version = super::PINNED_VERSION;
        let path = super::root()
            .join("third_party/dart-prebuilt")
            .join(version)
            .join("SHA256SUMS");
        let sums = std::fs::read_to_string(path).unwrap();
        let listed = |target: &str, mode: &str| {
            let name = format!("  fl-dart-prebuilt-{version}-{target}-{mode}.tar.xz");
            sums.lines().any(|l| l.ends_with(&name))
        };
        for (os, arch, target) in [
            ("macos", "aarch64", "aarch64-apple-darwin"),
            ("windows", "aarch64", "aarch64-pc-windows-msvc"),
            ("windows", "x86_64", "x86_64-pc-windows-msvc"),
            ("linux", "aarch64", "aarch64-unknown-linux-gnu"),
            ("linux", "riscv64", "riscv64gc-unknown-linux-gnu"),
            ("linux", "x86_64", "x86_64-unknown-linux-gnu"),
        ] {
            assert_eq!(super::target_of(os, arch), target);
            assert!(listed(target, "aot"), "{target} aot");
            assert!(listed(target, "aot-nossl"), "{target} aot-nossl");
        }
        let intel = super::target_of("macos", "x86_64");
        assert_eq!(intel, "x86_64-apple-darwin");
        assert!(!listed(intel, "aot"));
    }

    /// The shape GitHub actually serves: each asset's `id` precedes its
    /// `name`, other `id` keys (uploader, release) surround them.
    #[test]
    fn asset_id_is_the_one_paired_with_the_name() {
        let body = r#"{"id":1111,"assets":[
            {"id":681784949,"name":"fl-dart-prebuilt-3.14.2-x86_64-unknown-linux-gnu-jit.tar.xz","uploader":{"id":22}},
            {"id":681784951,"name":"fl-dart-prebuilt-3.14.2-x86_64-unknown-linux-gnu-aot.tar.xz","uploader":{"id":22}},
            {"id":681784959,"name":"SHA256SUMS","uploader":{"id":22}}]}"#;
        assert_eq!(
            super::asset_id_for(
                body,
                "fl-dart-prebuilt-3.14.2-x86_64-unknown-linux-gnu-aot.tar.xz"
            ),
            Some(681784951)
        );
        assert_eq!(super::asset_id_for(body, "SHA256SUMS"), Some(681784959));
        assert_eq!(super::asset_id_for(body, "absent.tar.xz"), None);
    }

    /// The same release as a plain `curl` receives it: pretty-printed, a
    /// space after every colon. Taken from the live endpoint on 2026-10-27;
    /// the compact fixture above is what `gh api` shows for the same bytes.
    #[test]
    fn pretty_printed_body_pairs_the_same_ids() {
        let body = r#"{
  "url": "https://api.github.com/repos/jwinarske/fl-engine/releases/425445027",
  "id": 425445027,
  "author": {
    "login": "github-actions[bot]",
    "id": 41898282,
    "node_id": "MDM6Qm90NDE4OTgyODI="
  },
  "assets": [
    {
      "url": "https://api.github.com/repos/jwinarske/fl-engine/releases/assets/681784951",
      "id": 681784951,
      "node_id": "RA_kwDOVZIxaM4oozZ3",
      "name": "fl-dart-prebuilt-3.14.2-x86_64-unknown-linux-gnu-aot.tar.xz",
      "label": "",
      "uploader": {
        "login": "github-actions[bot]",
        "id": 41898282
      },
      "browser_download_url": "https://github.com/jwinarske/fl-engine/releases/download/dart-prebuilt-3.14.2/fl-dart-prebuilt-3.14.2-x86_64-unknown-linux-gnu-aot.tar.xz"
    },
    {
      "id": 681784959,
      "name": "SHA256SUMS",
      "uploader": {
        "id": 41898282
      }
    }
  ]
}"#;
        assert_eq!(
            super::asset_id_for(
                body,
                "fl-dart-prebuilt-3.14.2-x86_64-unknown-linux-gnu-aot.tar.xz"
            ),
            Some(681784951)
        );
        assert_eq!(super::asset_id_for(body, "SHA256SUMS"), Some(681784959));
        assert_eq!(super::asset_id_for(body, "absent.tar.xz"), None);
    }

    /// The repository is public, so no token is needed: none set means an
    /// anonymous fetch, not an error, and an empty one is the same as none.
    #[test]
    fn token_is_optional() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| {
                pairs
                    .iter()
                    .find(|(name, _)| *name == k)
                    .map(|(_, v)| (*v).to_owned())
            }
        };
        assert_eq!(super::token_from(env(&[])), None);
        assert_eq!(super::token_from(env(&[("GITHUB_TOKEN", "")])), None);
        assert_eq!(
            super::token_from(env(&[("GH_TOKEN", "b")])).as_deref(),
            Some("b")
        );
        assert_eq!(
            super::token_from(env(&[("GITHUB_TOKEN", "a"), ("GH_TOKEN", "b")])).as_deref(),
            Some("a")
        );
        assert_eq!(
            super::token_from(env(&[("GITHUB_TOKEN", ""), ("GH_TOKEN", "b")])).as_deref(),
            Some("b")
        );
        assert_eq!(super::curl_config(None).as_deref(), Ok(""));
        assert_eq!(
            super::curl_config(Some("t0k")).as_deref(),
            Ok("header = \"Authorization: Bearer t0k\"\n")
        );
    }

    /// The token is not escaped in the config, so one that could close the
    /// quoted value or start a line of its own is refused rather than sent.
    #[test]
    fn token_cannot_inject_config() {
        for t in [
            "t0k\"",
            "t0k\\",
            "t0k\nurl = \"https://example.com\"",
            "t0k\r",
        ] {
            assert!(super::curl_config(Some(t)).is_err(), "{t:?} accepted");
        }
    }

    /// The config, token and all, reaches the child on stdin, so it never
    /// needs a file that an early return could leave behind.
    #[test]
    fn config_is_handed_over_on_stdin() {
        let config = super::curl_config(Some("t0k")).unwrap();
        let out = super::with_config(
            std::process::Command::new("cat").stdout(std::process::Stdio::piped()),
            &config,
        )
        .unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout), config);
    }
}
