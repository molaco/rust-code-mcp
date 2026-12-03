//! Rebase RELATIVE filesystem paths written in text after files move.
//!
//! A move breaks two kinds of relative paths that no reference rewriter sees:
//!
//! - **outbound** — paths written INSIDE a moved file: fixture paths joined to
//!   `env!("CARGO_MANIFEST_DIR")` (`"../../../../tools/x"`, `"/../../tools/x"` inside
//!   `concat!`), `include_str!`/`include_bytes!`/`#[path]` (relative to the file),
//!   markdown links in contracts and doc comments (`[x](../../docs/y.md)`);
//! - **inbound** — paths in OTHER files of the repo that point INTO a moved file or
//!   directory (docs, memory, READMEs, tests linking a contract).
//!
//! Both are handled by one lexical rule: a *path token* is a maximal run of
//! non-delimiter characters that starts with `../`, `./` or (Rust only) `/../`. It is
//! resolved against its base directories — the file's own directory, and for `.rs`
//! also the package manifest directory (`CARGO_MANIFEST_DIR`); a `/../` token is
//! manifest-relative only (it is the tail of a `concat!`). The resolved target is
//! accepted when its first named component exists (or lies inside a moved path),
//! then mapped through the move table and re-expressed relative to the file's NEW
//! base. A `#anchor` or a not-yet-existing tail is carried over unchanged.
//!
//! Refusals are reported, not guessed: a token whose two bases resolve to two
//! different existing targets is AMBIGUOUS; a moved file's token that resolves to
//! nothing is UNRESOLVED (often a path to a file moved earlier — pass that pair
//! too, it may be already done). The compiler and `cargo test` remain the oracle.

use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{
    Component,
    Path,
    PathBuf,
};
use std::process::{
    Command,
    Stdio,
};

use anyhow::{
    Result,
    bail,
};
use syn::spanned::Spanned;
use syn::visit::{
    self,
    Visit,
};

use super::{
    Edit,
    apply_edits,
    canonicalize_new,
    normalize,
};

/// One OLD → NEW pair, both absolute and canonical (see [`canonicalize_new`]).
/// `done` — the move already happened (OLD gone, NEW present): only the text is
/// rebased, from OLD's point of view. That is how `mod_mv` reuses this module after
/// its own `git mv`, and how a pair moved by hand is repaired afterwards.
#[derive(Clone, Debug)]
pub(crate) struct MovePair {
    pub(crate) old:  PathBuf,
    pub(crate) new:  PathBuf,
    pub(crate) done: bool,
}

impl MovePair {
    /// Validate a pair given on the command line (relative to the cwd).
    pub(crate) fn from_args(old: &Path, new: &Path) -> Result<MovePair> {
        let (o, n) = (canonicalize_new(old), canonicalize_new(new));
        match (o.exists(), n.exists()) {
            (true, false) => {
                Ok(MovePair {
                    old:  o,
                    new:  n,
                    done: false,
                })
            }
            (false, true) => {
                Ok(MovePair {
                    old:  o,
                    new:  n,
                    done: true,
                })
            }
            (true, true) => {
                bail!(
                    "both {} and {} exist — nothing to move into",
                    o.display(),
                    n.display()
                )
            }
            (false, false) => bail!("neither {} nor {} exists", o.display(), n.display()),
        }
    }
}

/// The move table: maps a path at its OLD place to its NEW place.
pub(crate) struct MoveTable {
    pairs: Vec<MovePair>,
}

impl MoveTable {
    pub(crate) fn new(pairs: Vec<MovePair>) -> MoveTable {
        MoveTable { pairs }
    }

    pub(crate) fn pairs(&self) -> &[MovePair] {
        &self.pairs
    }

    /// NEW location of `p` when `p` is (inside) a moved OLD path.
    pub(crate) fn map(&self, p: &Path) -> Option<PathBuf> {
        self.pairs
            .iter()
            .find_map(|m| p.strip_prefix(&m.old).ok().map(|rest| join_rest(&m.new, rest)))
    }

    /// Does `p` exist in the world BEFORE the moves (pending moves still at OLD, done
    /// moves virtually back at OLD)?
    fn existed_before(&self, p: &Path) -> bool {
        if self.map(p).is_some_and(|n| n.exists()) {
            return true;
        }
        // a path that sits at a NEW location of a pending move did not exist before
        p.exists() && !self.pairs.iter().any(|m| m.done && p.starts_with(&m.new))
    }

    /// Is `p` inside a moved NEW path that is already done (i.e. a moved file read at
    /// its new place)?
    fn is_moved_file(&self, p: &Path) -> bool {
        self.pairs
            .iter()
            .any(|m| p.starts_with(if m.done { &m.new } else { &m.old }))
    }
}

fn join_rest(base: &Path, rest: &Path) -> PathBuf {
    if rest.as_os_str().is_empty() {
        base.to_path_buf()
    } else {
        base.join(rest)
    }
}

/// A planned rewrite of one path token.
#[derive(Clone, Debug)]
pub(crate) struct Rebase {
    pub(crate) line:  usize,
    pub(crate) start: usize,
    pub(crate) end:   usize,
    pub(crate) old:   String,
    pub(crate) new:   String,
}

/// Why a token was left alone.
#[derive(Clone, Debug)]
pub(crate) struct Refusal {
    pub(crate) line:   usize,
    pub(crate) token:  String,
    pub(crate) reason: &'static str,
}

/// Rebase plan of one file: where its text lives now (`read_at`), where it will live
/// (`write_at`), and the edits.
pub(crate) struct FilePlan {
    pub(crate) read_at:  PathBuf,
    pub(crate) write_at: PathBuf,
    pub(crate) rebases:  Vec<Rebase>,
    pub(crate) refusals: Vec<Refusal>,
}

/// Text files whose relative paths we judge. Data files (`.json`, `.csv`, …) are out:
/// they are fixtures, not references.
pub(crate) fn is_text_kind(p: &Path) -> bool {
    matches!(
        p.extension().and_then(|e| e.to_str()),
        Some("rs" | "md" | "py" | "sh" | "toml" | "yml" | "yaml" | "txt")
    )
}

fn is_delim(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '"' | '\''
                | '`'
                | '('
                | ')'
                | '['
                | ']'
                | '<'
                | '>'
                | '{'
                | '}'
                | ','
                | ';'
                | '|'
                | '*'
                | '!'
                | '?'
                | ':'
                | '\\'
                | '='
        )
}

/// Every path token of `text`: (byte start, byte end, token).
pub(crate) fn path_tokens(text: &str, rust: bool) -> Vec<(usize, usize, &str)> {
    let mut spans = Vec::new();
    let mut start: Option<usize> = None;
    for (i, c) in text.char_indices() {
        if is_delim(c) {
            if let Some(s) = start.take() {
                spans.push((s, i));
            }
        } else if start.is_none() {
            start = Some(i);
        }
    }
    if let Some(s) = start {
        spans.push((s, text.len()));
    }
    let mut out = Vec::new();
    for (s, mut e) in spans {
        // sentence punctuation after a path in prose: `see ../x.md.`
        while e > s && text[s..e].ends_with('.') && !text[s..e].ends_with("..") {
            e -= 1;
        }
        let t = &text[s..e];
        if t.starts_with("../") || t.starts_with("./") || (rust && t.starts_with("/../")) {
            out.push((s, e, t));
        }
    }
    out
}

/// Nearest ancestor directory of `file` with a `[package]` manifest.
pub(crate) fn manifest_dir_of(file: &Path) -> Option<PathBuf> {
    file.ancestors()
        .skip(1)
        .find(|d| {
            fs::read_to_string(d.join("Cargo.toml")).is_ok_and(|t| t.lines().any(|l| l.trim() == "[package]"))
        })
        .map(Path::to_path_buf)
}

/// `to` relative to the directory `from` (both absolute, normalized).
pub(crate) fn relative(from: &Path, to: &Path) -> PathBuf {
    let f: Vec<Component> = from.components().collect();
    let t: Vec<Component> = to.components().collect();
    let common = f.iter().zip(&t).take_while(|(a, b)| a == b).count();
    let mut out = PathBuf::new();
    for _ in common..f.len() {
        out.push("..");
    }
    for c in &t[common..] {
        out.push(c.as_os_str());
    }
    out
}

/// Split `a/b.md#x` into (`a/b.md`, `#x`).
fn split_anchor(tok: &str) -> (&str, &str) {
    match tok.find('#') {
        Some(i) => (&tok[..i], &tok[i..]),
        None => (tok, ""),
    }
}

/// Resolve `path` (relative) against `base`: the shortest prefix that names something
/// (existing before the moves, or inside a moved OLD path) after the leading dot-run,
/// and the remaining tail. `None` — nothing named.
fn resolve_token(base: &Path, path: &str, table: &MoveTable) -> Option<(PathBuf, String)> {
    let comps: Vec<&str> = path.split('/').collect();
    let lead = comps
        .iter()
        .take_while(|c| **c == ".." || **c == "." || c.is_empty())
        .count();
    if lead == comps.len() {
        return None; // a bare `../` names a directory by depth only — not ours to judge
    }
    // longest existing prefix, at least one named component
    for k in (lead + 1..=comps.len()).rev() {
        let cand = normalize(&base.join(comps[..k].join("/")));
        if table.existed_before(&cand) || table.map(&cand).is_some() {
            let tail = comps[k..].join("/");
            return Some((cand, tail));
        }
    }
    None
}

/// Arrays collected into PathBuf have path components, rather than path tokens.
/// Parse Rust so examples in comments and strings cannot become edits.
fn array_paths(text: &str) -> Vec<(usize, usize, String)> {
    struct Arrays<'a> {
        text:         &'a str,
        paths:        Vec<(usize, usize, String)>,
        path_context: bool,
    }
    impl<'ast> Visit<'ast> for Arrays<'_> {
        fn visit_local(&mut self, local: &'ast syn::Local) {
            let previous = self.path_context;
            self.path_context = matches!(&local.pat, syn::Pat::Type(p)
                if matches!(p.ty.as_ref(), syn::Type::Path(t)
                    if t.path.segments.last().is_some_and(|s| s.ident == "PathBuf")));
            visit::visit_local(self, local);
            self.path_context = previous;
        }

        fn visit_expr_method_call(&mut self, call: &'ast syn::ExprMethodCall) {
            let previous = self.path_context;
            if call.method == "collect"
                && call.turbofish.as_ref().is_some_and(|args| {
                    args.args.iter().any(|arg| {
                        matches!(arg, syn::GenericArgument::Type(syn::Type::Path(t))
                    if t.path.segments.last().is_some_and(|s| s.ident == "PathBuf"))
                    })
                })
            {
                self.path_context = true;
            }
            visit::visit_expr_method_call(self, call);
            self.path_context = previous;
        }

        fn visit_expr_array(&mut self, array: &'ast syn::ExprArray) {
            if self.path_context {
                self.paths.extend(manifest_path_array(self.text, array));
            }
            visit::visit_expr_array(self, array);
        }
    }

    /// `[env!("CARGO_MANIFEST_DIR"), "a", "b"].iter().collect()` → span of the string
    /// literals after the macro and their `/`-joined path. `None` for any other array,
    /// a non-literal element, or a comment inside the literal span (we would drop it).
    fn manifest_path_array(text: &str, array: &syn::ExprArray) -> Option<(usize, usize, String)> {
        let collect: String = text[super::LineIndex::new(text).byte(array.span().end())..]
            .chars()
            .filter(|c| !c.is_whitespace())
            .take(40)
            .collect();
        let collected = [
            ".iter().collect()",
            ".into_iter().collect()",
            ".iter().collect::<",
            ".into_iter().collect::<",
        ]
        .iter()
        .any(|p| collect.starts_with(p));
        if !collected || array.elems.len() < 2 {
            return None;
        }
        let syn::Expr::Macro(expr) = array.elems.first().unwrap() else {
            return None;
        };
        let manifest = syn::parse2::<syn::LitStr>(expr.mac.tokens.clone())
            .is_ok_and(|s| s.value() == "CARGO_MANIFEST_DIR");
        if !expr.mac.path.is_ident("env") || !manifest {
            return None;
        }
        let parts: Vec<String> = array
            .elems
            .iter()
            .skip(1)
            .map(|e| {
                match e {
                    syn::Expr::Lit(syn::ExprLit {
                        lit: syn::Lit::Str(s),
                        ..
                    }) => Some(s.value()),
                    _ => None,
                }
            })
            .collect::<Option<_>>()?;
        let li = super::LineIndex::new(text);
        let start = li.byte(array.elems[1].span().start());
        let end = li.byte(array.elems.last().unwrap().span().end());
        // Keep comments rather than silently dropping them.
        if text[start..end].contains("//") || text[start..end].contains("/*") {
            return None;
        }
        Some((start, end, parts.join("/")))
    }
    let mut visitor = Arrays {
        text,
        paths: Vec::new(),
        path_context: false,
    };
    if let Ok(file) = syn::parse_file(text) {
        visitor.visit_file(&file);
    }
    visitor.paths
}

/// Plan the rebases of one file. `old_file`/`new_file` — where the file was / will be
/// (equal for a file that does not move); `done` — its move already happened, `text`
/// is read at the new place.
/// File-relative Rust constructs have a known base, including bare paths
/// that the lexical fallback intentionally does not guess.
fn rust_file_literals(text: &str) -> Vec<syn::LitStr> {
    #[derive(Default)]
    struct Literals(Vec<syn::LitStr>);
    impl<'a> Visit<'a> for Literals {
        fn visit_attribute(&mut self, attr: &'a syn::Attribute) {
            if attr.path().is_ident("path") {
                if let syn::Meta::NameValue(value) = &attr.meta {
                    if let syn::Expr::Lit(syn::ExprLit { lit:syn::Lit::Str(path), .. }) = &value.value {
                        self.0.push(path.clone());
                    }
                }
            }
            syn::visit::visit_attribute(self, attr);
        }
        fn visit_macro(&mut self, mac: &'a syn::Macro) {
            if mac.path.segments.last().is_some_and(|s| matches!(s.ident.to_string().as_str(), "include" | "include_str" | "include_bytes")) {
                if let Ok(path) = syn::parse2::<syn::LitStr>(mac.tokens.clone()) { self.0.push(path); }
            }
            syn::visit::visit_macro(self, mac);
        }
    }
    let Ok(ast) = syn::parse_file(text) else { return Vec::new(); };
    let mut literals = Literals::default();
    literals.visit_file(&ast);
    literals.0
}

pub(crate) fn plan_file(
    text: &str,
    old_file: &Path,
    new_file: &Path,
    done: bool,
    table: &MoveTable,
) -> (Vec<Rebase>, Vec<Refusal>) {
    let rust = old_file.extension().is_some_and(|e| e == "rs");
    let moved = old_file != new_file;
    let old_dir = old_file.parent().unwrap().to_path_buf();
    let new_dir = new_file.parent().unwrap().to_path_buf();
    // A moved file's manifest at OLD: its old package. At NEW: the package that will
    // hold it (the destination directory may not exist yet — walk up the NEW path).
    let old_man = if rust {
        manifest_dir_of(old_file).or_else(|| {
            // A completed whole-package move has no manifest at OLD anymore.
            let now = table.map(old_file)?;
            let manifest = manifest_dir_of(&now)?;
            table.pairs().iter().find_map(|pair| {
                manifest
                    .strip_prefix(&pair.new)
                    .ok()
                    .map(|rest| join_rest(&pair.old, rest))
            })
        })
    } else {
        None
    };
    let new_man = if rust {
        old_man
            .as_deref()
            .and_then(|m| table.map(m))
            .or_else(|| manifest_dir_of(new_file))
    } else {
        None
    };
    let line_of = |pos: usize| text[..pos].bytes().filter(|&b| b == b'\n').count() + 1;

    let mut rebases = Vec::new();
    let mut refusals = Vec::new();
    for (s, e, tok) in path_tokens(text, rust) {
        let (path, anchor) = split_anchor(tok);
        let manifest_only = tok.starts_with("/../");
        let rel = path.trim_start_matches('/');
        let mut hits: Vec<(PathBuf, String, &Path, Option<&Path>)> = Vec::new();
        if !manifest_only {
            if let Some((t, tail)) = resolve_token(&old_dir, rel, table) {
                hits.push((t, tail, &old_dir, Some(&new_dir)));
            }
        }
        if let (Some(om), true) = (&old_man, rust) {
            if let Some((t, tail)) = resolve_token(om, rel, table) {
                hits.push((t, tail, om, new_man.as_deref()));
            }
        }
        // A partial reading names an existing prefix and leaves a tail that does not
        // exist. Only a one-component tail is believable (a file a probe will write
        // into an existing directory); a deeper tail means the prefix matched
        // something unrelated (`../../../tools/x` stopping at `crates/tools`).
        hits.retain(|h| h.1.split('/').filter(|c| !c.is_empty()).count() <= 1);
        // An ALREADY-MOVED file's text may already be rebased (by hand, by `mod_mv`,
        // by an earlier run): a token that names a whole existing path from the NEW
        // place is right as it stands — re-reading it from the old place would
        // rebase it twice. (A pending file's text is old-place text by construction.)
        if done
            && [
                Some(new_dir.as_path()),
                if rust { new_man.as_deref() } else { None },
            ]
            .into_iter()
            .flatten()
            .filter(|b| !manifest_only || Some(*b) == new_man.as_deref())
            .any(|b| normalize(&b.join(rel)).exists())
        {
            continue;
        }
        if hits.len() == 2 && hits[0].0 != hits[1].0 {
            // The reading that names MORE of the token wins: from `tests/`,
            // `../../../../tools/x/y` file-relative stops at an unrelated existing
            // `crates/tools` (tail `x/y`), manifest-relative names `tools/x/y` whole.
            let depth = |tail: &str| tail.split('/').filter(|c| !c.is_empty()).count();
            let (a, b) = (depth(&hits[0].1), depth(&hits[1].1));
            if a == b {
                refusals.push(Refusal {
                    line:   line_of(s),
                    token:  tok.into(),
                    reason: "AMBIGUOUS: file- and manifest-relative readings name different paths",
                });
                continue;
            }
            if b < a {
                hits.swap(0, 1);
            }
        }
        let Some((target, tail, _old_base, new_base)) = hits.into_iter().next() else {
            if moved {
                refusals.push(Refusal {
                    line:   line_of(s),
                    token:  tok.into(),
                    reason: "UNRESOLVED: names nothing at the old place",
                });
            }
            continue;
        };
        let mapped = table.map(&target);
        if !moved && mapped.is_none() {
            continue; // inbound file, target did not move: nothing to do
        }
        let Some(new_base) = new_base else {
            refusals.push(Refusal {
                line:   line_of(s),
                token:  tok.into(),
                reason: "NO MANIFEST at the new place",
            });
            continue;
        };
        let target_now = mapped.unwrap_or(target);
        let mut out = relative(new_base, &target_now)
            .to_string_lossy()
            .replace('\\', "/");
        if !out.starts_with("..") {
            out = format!("./{out}");
        }
        if !tail.is_empty() {
            out.push('/');
            out.push_str(&tail);
        }
        if path.ends_with('/') && !out.ends_with('/') {
            out.push('/');
        }
        let lead_slash = if tok.starts_with('/') { "/" } else { "" };
        let new_tok = format!("{lead_slash}{out}{anchor}");
        if new_tok != tok {
            rebases.push(Rebase {
                line:  line_of(s),
                start: s,
                end:   e,
                old:   tok.into(),
                new:   new_tok,
            });
        }
    }
    if rust {
        let index = super::LineIndex::new(text);
        for literal in rust_file_literals(text) {
            let value = literal.value();
            if Path::new(&value).is_absolute() { continue; }
            let start = index.byte(literal.span().start());
            let end = index.byte(literal.span().end());
            let target = normalize(&old_dir.join(&value));
            let mapped = table.map(&target);
            if !moved && mapped.is_none() { continue; }
            // Replace the lexical interpretation of this literal with its
            // known file-relative meaning, including false ambiguity refusals.
            rebases.retain(|r| r.end <= start || r.start >= end);
            let line = line_of(start);
            refusals.retain(|r| r.line != line || !value.contains(&r.token));
            if done && new_dir.join(&value).exists() { continue; }
            if !table.existed_before(&target) {
                refusals.push(Refusal { line, token:value, reason:"UNRESOLVED: file-relative Rust path does not exist" });
                continue;
            }
            let target_now = mapped.unwrap_or(target);
            let mut value_now = relative(&new_dir, &target_now).to_string_lossy().replace('\\',"/");
            if value.starts_with("./") && !value_now.starts_with("..") { value_now = format!("./{value_now}"); }
            if value_now != value {
                let quoted = format!("{value_now:?}");
                let (start, end, replacement) = if text[start..end].starts_with('"') {
                    (start+1, end-1, quoted[1..quoted.len()-1].to_string())
                } else { (start, end, quoted) };
                rebases.push(Rebase { line, start, end, old:text[start..end].into(), new:replacement });
            }
        }
    }
    if rust && text.contains("CARGO_MANIFEST_DIR") {
        for (start, end, path) in array_paths(text) {
            // Reuse the manifest-only resolution, ambiguity and done-pair rules.
            let synthetic = format!("\"/{}\"", path);
            let (edits, left) = plan_file(&synthetic, old_file, new_file, done, table);
            for edit in edits {
                rebases.retain(|r| r.end <= start || r.start >= end);
                rebases.push(Rebase {
                    line: line_of(start),
                    start,
                    end,
                    old: text[start..end].into(),
                    new: format!("{:?}", edit.new.trim_start_matches('/')),
                });
            }
            for refusal in left {
                refusals.push(Refusal {
                    line:   line_of(start),
                    token:  path.clone(),
                    reason: refusal.reason,
                });
            }
        }
    }
    if old_file.extension().is_some_and(|e| e == "py") && text.contains(".parents[") {
        let mut command = Command::new("python3");
        command
            .arg("-c")
            .arg(include_str!("python_parents.py"))
            .arg(old_file)
            .arg(new_file)
            .arg(done.to_string());
        for pair in table.pairs() {
            command.arg(&pair.old).arg(&pair.new);
        }
        let result = (|| -> Result<_> {
            let mut child = command
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;
            child.stdin.take().unwrap().write_all(text.as_bytes())?;
            Ok(child.wait_with_output()?)
        })();
        match result {
            Ok(output) if output.status.success() => {
                for line in String::from_utf8_lossy(&output.stdout).lines() {
                    let fields: Vec<_> = line.split('\t').collect();
                    if let [s, e, replacement] = fields.as_slice() {
                        if let (Ok(start), Ok(end)) = (s.parse::<usize>(), e.parse::<usize>()) {
                            rebases.push(Rebase {
                                line: line_of(start),
                                start,
                                end,
                                old: text[start..end].into(),
                                new: (*replacement).into(),
                            });
                        }
                    }
                }
                if !output.stderr.is_empty() {
                    refusals.push(Refusal {
                        line:   1,
                        token:  String::from_utf8_lossy(&output.stderr).trim().into(),
                        reason: "UNRESOLVED: static pathlib analysis could not resolve this expression",
                    });
                }
            }
            _ => {
                refusals.push(Refusal {
                    line:   1,
                    token:  ".parents[...]".into(),
                    reason: "UNRESOLVED: Python pathlib helper failed",
                })
            }
        }
    }
    (rebases, refusals)
}

/// Directories a repo walk never enters.
fn skip_dir(name: &str) -> bool {
    matches!(
        name,
        "target" | ".git" | "node_modules" | "worktrees" | "__pycache__" | ".venv"
    )
}

/// Every text file under a moved path, as (read_at, old_file, new_file).
fn moved_files(m: &MovePair) -> Vec<(PathBuf, PathBuf, PathBuf)> {
    let at = if m.done { &m.new } else { &m.old };
    let mut out = Vec::new();
    for e in walkdir::WalkDir::new(at).into_iter().filter_map(|e| e.ok()) {
        let p = e.path();
        if !p.is_symlink() && (!p.is_file() || !is_text_kind(p)) {
            continue;
        }
        let rest = p.strip_prefix(at).unwrap();
        out.push((p.to_path_buf(), join_rest(&m.old, rest), join_rest(&m.new, rest)));
    }
    out
}

/// Plan every rebase: outbound in the moved files, inbound across `root`.
pub(crate) fn plan_all(table: &MoveTable, root: &Path) -> Vec<FilePlan> {
    let mut plans = Vec::new();
    for m in table.pairs() {
        for (read_at, old_file, new_file) in moved_files(m) {
            if read_at.is_symlink() {
                plans.push(FilePlan {
                    write_at: read_at.clone(),
                    read_at,
                    rebases: Vec::new(),
                    refusals: vec![Refusal {
                        line:   1,
                        token:  old_file.display().to_string(),
                        reason: "SYMLINK: target is not rewritten; review relocation manually",
                    }],
                });
                continue;
            }
            let Ok(text) = fs::read_to_string(&read_at) else {
                continue;
            };
            let (rebases, refusals) = plan_file(&text, &old_file, &new_file, m.done, table);
            let write_at = if m.done { read_at.clone() } else { old_file.clone() };
            plans.push(FilePlan {
                read_at,
                write_at,
                rebases,
                refusals,
            });
        }
    }
    let walker = walkdir::WalkDir::new(root)
        .into_iter()
        .filter_entry(|e| !(e.file_type().is_dir() && e.file_name().to_str().is_some_and(skip_dir)));
    for e in walker.filter_map(|e| e.ok()) {
        let p = e.path();
        if e.file_type().is_symlink()
            || !p.is_file()
            || !is_text_kind(p)
            || e.metadata().is_ok_and(|md| md.len() > 4 << 20)
        {
            continue;
        }
        let Ok(canon) = fs::canonicalize(p) else { continue };
        if table.is_moved_file(&canon) {
            continue;
        }
        let Ok(text) = fs::read_to_string(&canon) else {
            continue;
        };
        if !text.contains("./") && !text.contains("CARGO_MANIFEST_DIR") && !text.contains(".parents[") {
            continue;
        }
        let (rebases, _) = plan_file(&text, &canon, &canon, false, table);
        if !rebases.is_empty() {
            plans.push(FilePlan {
                read_at: canon.clone(),
                write_at: canon,
                rebases,
                refusals: Vec::new(),
            });
        }
    }
    plans
}

#[cfg(test)]
fn apply_plans(plans: &[FilePlan]) -> Result<()> {
    for plan in plans.iter().filter(|p| !p.rebases.is_empty()) {
        let text = fs::read_to_string(&plan.read_at)?;
        let mut edits: Vec<Edit> = plan.rebases.iter().map(|r| Edit {
            start: r.start, end: r.end, replacement: r.new.clone(), old_text: r.old.clone(),
        }).collect();
        fs::write(&plan.write_at, apply_edits(&text, &mut edits))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        fs::canonicalize(tempfile::Builder::new().prefix(name).tempdir().unwrap().keep()).unwrap()
    }

    fn write(p: &Path, s: &str) {
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, s).unwrap();
    }

    /// A crate at depth 4 moves to depth 3: manifest-relative fixture paths,
    /// `concat!` tails, file-relative `include_str!`, a link to a co-moved contract,
    /// and an inbound doc link — all rebased; an untouched path stays.
    #[test]
    fn crate_depth_change() {
        let root = tmp("depth");
        write(&root.join("tools/oracle/out/a.json"), "{}");
        // an unrelated `crates/tools`: the file-relative reading of the fixture path
        // from `tests/` stops there; the deeper manifest-relative reading must win
        write(&root.join("crates/tools/README.md"), "");
        write(
            &root.join("docs/x.md"),
            "see [hb](../crates/lib/calc/old/hb.md#sec) and [other](../tools/oracle/out/a.json)",
        );
        write(
            &root.join("crates/lib/calc/old/Cargo.toml"),
            "[package]\nname = \"old\"\n",
        );
        write(
            &root.join("crates/lib/calc/old/hb.md"),
            "[doc](../../../../docs/x.md)",
        );
        write(
            &root.join("crates/lib/calc/old/tests/t.rs"),
            concat!(
                "const A: &str = \"../../../../tools/oracle\";\n",
                "const B: &str = concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/../../../../tools/oracle/out/new.json\");\n",
                "const C: &str = include_str!(\"../../../../../tools/oracle/out/a.json\");\n",
                "// contract: ../hb.md\n",
            ),
        );
        write(
            &root.join("crates/lm/new/Cargo.toml"),
            "[package]\nname = \"new\"\n",
        );
        let pairs = vec![
            MovePair::from_args(
                &root.join("crates/lib/calc/old/tests/t.rs"),
                &root.join("crates/lm/new/tests/t.rs"),
            )
            .unwrap(),
            MovePair::from_args(
                &root.join("crates/lib/calc/old/hb.md"),
                &root.join("crates/lm/new/hb.md"),
            )
            .unwrap(),
        ];
        let table = MoveTable::new(pairs);
        let plans = plan_all(&table, &root);
        let got: BTreeMap<String, Vec<(String, String)>> = plans
            .iter()
            .map(|p| {
                (
                    p.write_at
                        .strip_prefix(&root)
                        .unwrap()
                        .to_string_lossy()
                        .into_owned(),
                    p.rebases.iter().map(|r| (r.old.clone(), r.new.clone())).collect(),
                )
            })
            .filter(|(_, v): &(String, Vec<_>)| !v.is_empty())
            .collect();
        let t = &got["crates/lib/calc/old/tests/t.rs"];
        assert!(
            t.contains(&("../../../../tools/oracle".into(), "../../../tools/oracle".into())),
            "{t:?}"
        );
        assert!(
            t.contains(&(
                "/../../../../tools/oracle/out/new.json".into(),
                "/../../../tools/oracle/out/new.json".into()
            )),
            "{t:?}"
        );
        assert!(
            t.contains(&(
                "../../../../../tools/oracle/out/a.json".into(),
                "../../../../tools/oracle/out/a.json".into()
            )),
            "{t:?}"
        );
        // `../hb.md` from tests/ names the co-moved contract: same relative place after the move
        assert!(!t.iter().any(|(o, _)| o == "../hb.md"), "{t:?}");
        assert_eq!(
            got["crates/lib/calc/old/hb.md"],
            vec![(
                "../../../../docs/x.md".to_string(),
                "../../../docs/x.md".to_string()
            )]
        );
        assert_eq!(
            got["docs/x.md"],
            vec![(
                "../crates/lib/calc/old/hb.md#sec".to_string(),
                "../crates/lm/new/hb.md#sec".to_string()
            )]
        );
        apply_plans(&plans).unwrap();
        // idempotence: move the files, run again on the now-done pairs — nothing to do
        for m in table.pairs() {
            fs::create_dir_all(m.new.parent().unwrap()).unwrap();
            fs::rename(&m.old, &m.new).unwrap();
        }
        let again = MoveTable::new(
            table
                .pairs()
                .iter()
                .map(|m| MovePair::from_args(&m.old, &m.new).unwrap())
                .collect(),
        );
        assert!(again.pairs().iter().all(|m| m.done));
        let rerun: Vec<_> = plan_all(&again, &root)
            .into_iter()
            .flat_map(|p| p.rebases)
            .collect();
        assert!(rerun.is_empty(), "second run rebased again: {rerun:?}");
        let _ = fs::remove_dir_all(&root);
    }

    /// `done` pairs (moved earlier by `mod_mv` or by hand) are rebased in place from
    /// their old point of view; an unresolvable token of a moved file is reported.
    #[test]
    fn done_pair_and_unresolved() {
        let root = tmp("done");
        write(&root.join("tools/oracle/a.csv"), "x");
        write(&root.join("a/b/c/old/Cargo.toml"), "[package]\nname = \"old\"\n");
        write(&root.join("lm/new/Cargo.toml"), "[package]\nname = \"new\"\n");
        write(&root.join("tools/landmark/x.csv"), "x");
        write(&root.join("a/b/tools/README.md"), "");
        // 1: to rebase; 2: names nothing; 3: already rebased by hand — its old
        // manifest reading stops at the unrelated `a/b/tools` and must not win
        write(
            &root.join("lm/new/src/m.rs"),
            "\"../../../../tools/oracle\" \"../../../../gone/x\" \"../../tools/landmark\"",
        );
        let table = MoveTable::new(vec![
            MovePair::from_args(&root.join("a/b/c/old/src/m.rs"), &root.join("lm/new/src/m.rs")).unwrap(),
        ]);
        assert!(table.pairs()[0].done);
        let plans = plan_all(&table, &root);
        let fp = plans
            .iter()
            .find(|p| p.write_at.ends_with("lm/new/src/m.rs"))
            .unwrap();
        assert_eq!(fp.rebases.len(), 1);
        assert_eq!(fp.rebases[0].new, "../../tools/oracle");
        assert_eq!(fp.refusals.len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg(unix)]
    fn symlinks_are_reported_without_rewriting_external_targets() {
        use std::os::unix::fs::symlink;
        let root = tmp("symlinks");
        let project = root.join("project");
        let old = project.join("old");
        let new = project.join("deep/new");
        write(&old.join("file.md"), "reference");
        let external = root.join("external.md");
        let text = "[reference](./project/old/file.md)";
        write(&external, text);
        symlink(&external, old.join("link.md")).unwrap();
        symlink(&external, project.join("inbound.md")).unwrap();
        symlink(&root, old.join("mounted")).unwrap();
        let table = MoveTable::new(vec![MovePair::from_args(&old, &new).unwrap()]);
        let plans = plan_all(&table, &project);
        assert_eq!(plans.iter().map(|p| p.refusals.len()).sum::<usize>(), 2);
        assert!(!plans.iter().any(|p| p.read_at == external));
        apply_plans(&plans).unwrap();
        assert_eq!(fs::read_to_string(&external).unwrap(), text);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn arrays_of_strings_are_not_filesystem_paths() {
        let text = r#"fn f() {
            let strings: Vec<_> = [env!("CARGO_MANIFEST_DIR"), "..", "docs"].iter().collect();
            // let p: PathBuf = [env!("CARGO_MANIFEST_DIR"), "..", "docs"].iter().collect();
        }"#;
        assert!(array_paths(text).is_empty());
        assert_eq!(array_paths(r#"fn f() { let p = [env!("CARGO_MANIFEST_DIR"), "..", "docs"].iter().collect::<std::path::PathBuf>(); }"#).len(), 1);
    }

    #[test]
    fn structured_paths_follow_crate_depth_and_are_idempotent() {
        let root = tmp("structured");
        write(&root.join("docs/reference.csv"), "reference");
        let old = root.join("crates/lib/old");
        let new = root.join("crates/lib/group/new");
        write(&old.join("Cargo.toml"), "[package]\nname = \"old\"\n");
        write(
            &old.join("tests/oracle.rs"),
            r#"
// Unicode é: spans must be byte offsets.
fn fixture() {
    let path: std::path::PathBuf = [env!("CARGO_MANIFEST_DIR"), "..", "..", "..", "docs", "reference.csv"].iter().collect();
}
"#,
        );
        write(
            &old.join("tests/data/analyze.py"),
            "from pathlib import Path\nDATA = Path(__file__).parent\nREFERENCE = DATA.parents[4] / 'docs/reference.csv'\n",
        );
        let table = MoveTable::new(vec![MovePair::from_args(&old, &new).unwrap()]);
        let plans = plan_all(&table, &root);
        let rust = plans.iter().find(|p| p.read_at.ends_with("oracle.rs")).unwrap();
        assert!(rust.refusals.is_empty(), "{:?}", rust.refusals);
        assert_eq!(rust.rebases.len(), 1);
        assert_eq!(rust.rebases[0].new, "\"../../../../docs/reference.csv\"");
        let python = plans.iter().find(|p| p.read_at.ends_with("analyze.py")).unwrap();
        assert!(python.refusals.is_empty(), "{:?}", python.refusals);
        assert_eq!(python.rebases.len(), 1);
        assert_eq!(python.rebases[0].new, "5");
        apply_plans(&plans).unwrap();
        fs::create_dir_all(new.parent().unwrap()).unwrap();
        fs::rename(&old, &new).unwrap();
        let done = MoveTable::new(vec![MovePair::from_args(&old, &new).unwrap()]);
        for plan in plan_all(&done, &root) {
            assert!(plan.rebases.is_empty(), "{:?}", plan.rebases);
            assert!(plan.refusals.is_empty(), "{:?}", plan.refusals);
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn python_dynamic_parent_is_reported() {
        let root = tmp("dynamic_parent");
        let old = root.join("old/script.py");
        let new = root.join("new/script.py");
        write(
            &old,
            "from pathlib import Path\np = Path(__file__).parents[depth] / 'docs'\n",
        );
        let table = MoveTable::new(vec![MovePair::from_args(&old, &new).unwrap()]);
        let plans = plan_all(&table, &root);
        assert!(plans[0].rebases.is_empty());
        assert_eq!(plans[0].refusals.len(), 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn relative_paths() {
        assert_eq!(
            relative(Path::new("/a/b/c"), Path::new("/a/x/y")),
            PathBuf::from("../../x/y")
        );
        assert_eq!(relative(Path::new("/a"), Path::new("/a/x")), PathBuf::from("x"));
    }
}
