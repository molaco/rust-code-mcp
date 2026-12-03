//! Shared core for the module/item movers (`mod_mv`, `item_mv`).
//!
//! The heart is a segment-precise **reference rewriter**: parse every `.rs` with
//! `syn`, resolve `crate::`/`super::`/`self::` (inside the subject crate) and
//! `<extern>::` (everywhere) to an ABSOLUTE path, match by SEGMENTS (not substring
//! — so `notes` never eats `notes_md`), and splice the text at the parsed span.
//! Grouped `use a::{m, n}` where the moved item straddles the `{` is split into
//! standalone imports. `super::` inside the moved file is re-anchored to `crate::`.
//!
//! `mod_mv` drives this to move a whole module FILE under a new parent (rewriting
//! `old_segs = [a, m]` → `new_segs = [b, m]`); `item_mv` drives the same core to
//! move a single ITEM between files (`old_segs = [a, foo]` → `new_segs = [b, foo]`).
//! The compiler is the backstop: run `cargo check` after `--apply`.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{bail, Result};

/// Relative filesystem paths in text (fixture paths, `include_str!`, markdown links)
/// rebased after a move — shared by `mod_mv` (cross-crate) and `file_mv`.
pub(crate) mod path_rebase;
use proc_macro2::LineColumn;
use syn::spanned::Spanned;
use syn::visit::Visit;

// ------------------------------------------------------------------ line index

/// Maps a `proc-macro2` (line, char-column) location to a byte offset.
/// char-column, so it stays correct across the codebase's Cyrillic comments.
pub(crate) struct LineIndex<'a> {
    text: &'a str,
    line_starts: Vec<usize>, // byte offset of the start of each 1-based line
}

impl<'a> LineIndex<'a> {
    pub(crate) fn new(text: &'a str) -> Self {
        let mut line_starts = vec![0usize];
        for (i, b) in text.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push(i + 1);
            }
        }
        LineIndex { text, line_starts }
    }

    pub(crate) fn byte(&self, lc: LineColumn) -> usize {
        let start = self.line_starts[lc.line - 1];
        start + self.text[start..].chars().take(lc.column).map(char::len_utf8).sum::<usize>()
    }
}

// ------------------------------------------------------------------ core model

#[derive(Clone)]
pub(crate) struct MoveSpec {
    /// Absolute module path of the file BEFORE the move, e.g. ["state_share"].
    pub(crate) old_segs: Vec<String>,
    /// Absolute module path AFTER the move, e.g. ["state", "state_share"]. In a
    /// cross-crate move it is relative to the DESTINATION crate's root.
    pub(crate) new_segs: Vec<String>,
    /// extern name of the subject (= source) crate ("entity"), used to match external refs.
    pub(crate) extern_name: String,
    pub(crate) crate_src: PathBuf, // <crate_root>/src, absolute canonical
    pub(crate) old_file: PathBuf,  // absolute canonical
    pub(crate) new_file: PathBuf,  // absolute (may not yet exist)
    /// extern name of the destination crate; equals `extern_name` for an intra-crate move.
    pub(crate) new_extern_name: String,
    /// `<dest crate>/src`, absolute canonical; equals `crate_src` for an intra-crate move.
    pub(crate) new_crate_src: PathBuf,
    /// The moved thing has no path children (an `item_mv` of a fn/const/static): only a
    /// path ENDING at it names it. A longer one (`crate::a::foo::X`) goes through a
    /// same-named MODULE `a::foo` (other namespace) and must stay as is — moving
    /// `fn report` next to `mod report` otherwise turned every `crate::report::X`
    /// into `crate::report::report::X`.
    pub(crate) leaf_only: bool,
}

impl MoveSpec {
    /// Does the resolved absolute path name the moved thing (or, unless `leaf_only`,
    /// something inside it)?
    pub(crate) fn hits(&self, abs: &[String]) -> bool {
        abs.starts_with(&self.old_segs) && (!self.leaf_only || abs.len() == self.old_segs.len())
    }
}

impl MoveSpec {
    /// Does the module leave its crate? Then every reference changes its ANCHOR too
    /// (`crate::a::m` → `dest::m`), not only the module segments, and the moved code's
    /// own references to what stays behind become `<source extern>::…`.
    pub(crate) fn cross_crate(&self) -> bool {
        self.crate_src != self.new_crate_src
    }
}

/// Per-scanned-file resolution context.
pub(crate) struct FileCtx {
    pub(crate) internal: bool,       // is this file inside the subject crate's src?
    pub(crate) modpath: Vec<String>, // this file's own module path (if internal)
    /// `item_mv` only: the SRC file whose item body is being re-anchored. `mod_mv`
    /// describes its moved files with [`Self::subtree_depth`] instead.
    pub(crate) is_moved_file: bool,
    /// `mod_mv`: the file belongs to the moved module's SUBTREE (`a/m.rs` = 0, `a/m/x.rs`
    /// = 1, …) and travels with it. Relative paths that stay inside the subtree keep
    /// working after the move; only those escaping it are rewritten ([`subtree_path`]).
    pub(crate) subtree_depth: Option<usize>,
    /// Will this file belong to the DESTINATION crate after the move? Then a reference to
    /// the moved module is spelled `crate::…`, otherwise by the destination's extern name.
    /// For an intra-crate move this is just `internal`.
    pub(crate) in_new_crate: bool,
}

/// Anchor a reference to the moved module must be written with from `ctx`'s file.
/// (Files of the moved subtree never get here: [`subtree_path`] anchors them itself.)
pub(crate) fn dest_anchor<'s>(ctx: &FileCtx, spec: &'s MoveSpec) -> &'s str {
    if ctx.in_new_crate {
        "crate"
    } else {
        &spec.new_extern_name
    }
}

/// `anchor::a::b`, or the bare anchor for an empty path (the crate root itself).
fn anchored(anchor: &str, segs: &[String]) -> String {
    if segs.is_empty() {
        anchor.to_string()
    } else {
        format!("{anchor}::{}", segs.join("::"))
    }
}

/// Rewrite of a path written INSIDE the moved subtree, or `None` to leave it as written.
///
/// `ctx` is the context AT the use site ([`Collector::here`]): inside `mod tests { … }`
/// the module path is one longer and the depth one deeper, so `use super::*;` there
/// climbs out of the inline module only. A relative path that stays inside the subtree
/// is still valid after the move — the whole subtree travels together — so only these
/// change:
/// - `super::` climbing ABOVE the subtree root → absolute;
/// - `crate::…` / own extern name → into the subtree: `crate::<new>…`; elsewhere: the
///   same item, spelled `<source extern>::…` when the subtree leaves the crate.
pub(crate) fn subtree_path(idents: &[String], ctx: &FileCtx, spec: &MoveSpec) -> Option<String> {
    let depth = ctx.subtree_depth?;
    let first = idents.first()?;
    match first.as_str() {
        "self" => return None,
        "super" => {
            let k = idents.iter().take_while(|s| *s == "super").count();
            if k <= depth {
                return None;
            }
        }
        // a lone `crate` (`pub(crate)`, `crate` as a use leaf) is not a path into anything
        "crate" if idents.len() >= 2 => {}
        s if s == spec.extern_name && idents.len() >= 2 => {}
        // The subtree already spells the DESTINATION crate by name (an earlier move
        // took a leaf there): once the subtree lands in it, that is `crate::`.
        s if spec.cross_crate() && s == spec.new_extern_name && idents.len() >= 2 => {
            return Some(anchored("crate", &idents[1..]));
        }
        _ => return None,
    }
    let abs = resolve(idents, ctx, &spec.extern_name)?;
    Some(if spec.hits(&abs) {
        let mut v = spec.new_segs.clone();
        v.extend_from_slice(&abs[spec.old_segs.len()..]);
        anchored("crate", &v)
    } else if spec.cross_crate() {
        anchored(&spec.extern_name, &abs)
    } else {
        anchored("crate", &abs)
    })
}

/// A byte-range replacement within a single file.
#[derive(Debug)]
pub(crate) struct Edit {
    pub(crate) start: usize,
    pub(crate) end: usize,
    pub(crate) replacement: String,
    // for pretty dry-run output
    pub(crate) old_text: String,
}

/// One member of a grouped `use` that imports through the moved module `m` and so
/// must be pulled OUT into its own `use` statement — an in-place segment splice
/// would straddle the group's `{` (e.g. `use crate::a::{m, n}`: rewriting `a::{m`
/// to `b::m` eats the brace). Ported from the RA port's `rewrite_use_group_for_move`.
struct UseMemberHit {
    group_id: usize,     // index into the per-`use` `Vec<UseGroupInfo>`
    member_index: usize, // this member's position within that group's item list
    /// The standalone `<vis>use <new_abs><tail>;` statement to emit for this member,
    /// where `<tail>` (`::X` / `::{…}` / `::*` / ` as mm`) is copied verbatim.
    standalone: String,
}

/// The immediate item list of one `{ … }` inside a `use`, captured on descent so
/// the whole group can be rewritten in one pass (empties → wholesale replace;
/// survives → run-delete of moved members).
struct UseGroupInfo {
    /// Is this the `use` item's TOP-LEVEL list? Only a top-level list emptying is
    /// rewritten wholesale; a nested list collapsing to `{}` is left to the compiler.
    is_top: bool,
    /// Byte spans of this list's items, in source order.
    members: Vec<(usize, usize)>,
}

// ---------------------------------------------------------- path arithmetic

/// Module path segments for a file, relative to `src`.
/// `lib.rs`/`main.rs` at the root → []; `foo/mod.rs` → [foo]; `a/b.rs` → [a,b].
pub(crate) fn seg_of(file: &Path, src: &Path) -> Option<Vec<String>> {
    let rel = file.strip_prefix(src).ok()?;
    let comps: Vec<String> = rel
        .components()
        .filter_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })
        .collect();
    if comps.is_empty() {
        return None;
    }
    let last = comps.last().unwrap().clone();
    let mut segs: Vec<String> = comps[..comps.len() - 1].to_vec();
    match last.strip_suffix(".rs") {
        Some("lib" | "main") if segs.is_empty() => {} // crate root
        Some("mod") => {}                                   // parent dir is the module
        Some(stem) => segs.push(stem.to_string()),
        None => return None, // not a .rs file
    }
    Some(segs)
}

/// Is `canon` a file that lives physically under `<crate>/src` but is its OWN
/// crate target (a separate binary) rather than part of the lib/bin module tree we
/// are moving within? Such files reference the subject crate by its EXTERN name and
/// their `crate::`/`super::`/`self::` resolve against THEMSELVES — so they must be
/// treated as EXTERNAL (`internal = false`), not internal. Physical containment
/// (`canon.starts_with(crate_src)`) is not enough: it wrongly swallows these.
///
/// Cargo auto-discovers a binary for every `src/bin/*.rs` (and `src/bin/<n>/main.rs`),
/// and `src/main.rs` is the package's default bin whenever a `src/lib.rs` sibling
/// exists — `has_lib` carries that fact (when there is no lib, `main.rs` IS the crate
/// root and stays internal). `examples/`/`tests/`/`benches/` need no handling here:
/// they sit outside `src`, so `starts_with(crate_src)` already reports them external.
pub(crate) fn is_separate_target(canon: &Path, crate_src: &Path, has_lib: bool) -> bool {
    let Ok(rel) = canon.strip_prefix(crate_src) else {
        return false;
    };
    let first = rel.components().find_map(|c| match c {
        Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
        _ => None,
    });
    match first.as_deref() {
        Some("bin") => true,          // src/bin/** — always a separate binary
        Some("main.rs") => has_lib,   // src/main.rs — default bin only alongside a lib
        _ => false,
    }
}

/// The module tree of ONE binary target under `src/bin/`: its crate-root file and
/// the directory its `mod x;` children live in. `src/bin/tool.rs` → root
/// `src/bin/tool.rs`, children in `src/bin/tool/`, attached by
/// `#[path = "tool/x.rs"] mod x;` (a crate root looks for `x.rs` BESIDE itself, and
/// in `src/bin/` cargo would make that file a binary of its own); `src/bin/tool/main.rs`
/// → root that `main.rs`, children beside it. Inside it `crate::` is the binary, so a
/// file's module path is relative to THIS tree, not to `<crate>/src` (`seg_of` against
/// `src` would spell `crate::bin::tool::…`, which names nothing).
#[derive(Debug, PartialEq)]
pub(crate) struct BinTarget {
    pub(crate) root_file: PathBuf,
    pub(crate) mod_dir:   PathBuf,
}

impl BinTarget {
    /// The binary target `canon` belongs to, or None when it is not under
    /// `<crate_src>/bin/` (paths in the same canonical form as `crate_src`).
    pub(crate) fn of(canon: &Path, crate_src: &Path) -> Option<Self> {
        let bin_dir = crate_src.join("bin");
        let rel = canon.strip_prefix(&bin_dir).ok()?;
        let first = rel.components().find_map(|c| match c {
            Component::Normal(s) => Some(s.to_string_lossy().into_owned()),
            _ => None,
        })?;
        // A file inside `src/bin/tool/` is a child of `tool.rs` when that file exists
        // (`mod x;` of a non-mod.rs root looks in the same-named directory), else of
        // `tool/main.rs` — only the disk tells the two layouts apart.
        let stem = first.strip_suffix(".rs").unwrap_or(&first).to_string();
        let flat_root = bin_dir.join(format!("{stem}.rs"));
        let root_file = if first.ends_with(".rs") || flat_root.exists() {
            flat_root
        } else {
            bin_dir.join(&stem).join("main.rs")
        };
        Some(Self {
            root_file,
            mod_dir: bin_dir.join(stem),
        })
    }

    pub(crate) fn contains(&self, canon: &Path) -> bool {
        canon == self.root_file || canon.starts_with(&self.mod_dir)
    }

    /// Module path inside the binary: root → []; `<mod_dir>/a/b.rs` → [a, b].
    pub(crate) fn seg_of(&self, canon: &Path) -> Option<Vec<String>> {
        if canon == self.root_file {
            return Some(Vec::new());
        }
        seg_of(canon, &self.mod_dir)
    }
}

/// Resolve a path's leading segments (idents, in order) to an ABSOLUTE module
/// path within the subject crate, or None if the path does not target it.
pub(crate) fn resolve(idents: &[String], ctx: &FileCtx, extern_name: &str) -> Option<Vec<String>> {
    let first = idents.first()?;
    if ctx.internal {
        match first.as_str() {
            "crate" => Some(idents[1..].to_vec()),
            "self" => {
                // A lone `self` is the VALUE/receiver (`self.field`, `self.method()`),
                // NOT the `self::` module anchor — never a module path to rewrite.
                if idents.len() == 1 {
                    return None;
                }
                let mut v = ctx.modpath.clone();
                v.extend_from_slice(&idents[1..]);
                Some(v)
            }
            "super" => {
                let mut k = 0;
                while k < idents.len() && idents[k] == "super" {
                    k += 1;
                }
                if k > ctx.modpath.len() {
                    return None;
                }
                let mut v = ctx.modpath[..ctx.modpath.len() - k].to_vec();
                v.extend_from_slice(&idents[k..]);
                Some(v)
            }
            // an internal file that spells its own crate by extern name
            _ if first == extern_name => Some(idents[1..].to_vec()),
            _ => None,
        }
    } else if first == extern_name {
        Some(idents[1..].to_vec())
    } else {
        None
    }
}

/// Given a fully-resolved absolute target, produce the rewritten absolute path
/// string (anchor + new module path + suffix items), or None if it doesn't hit
/// the moved module.
pub(crate) fn rewrite_target(abs: &[String], spec: &MoveSpec, ctx: &FileCtx, leading_colon: bool) -> Option<String> {
    if !spec.hits(abs) {
        return None;
    }
    let suffix = &abs[spec.old_segs.len()..];
    let mut out: Vec<String> = spec.new_segs.clone();
    out.extend_from_slice(suffix);
    let anchor = dest_anchor(ctx, spec);
    let colon = if leading_colon { "::" } else { "" };
    Some(format!("{colon}{}", anchored(anchor, &out)))
}

// ------------------------------------------------------------- syn visitor

pub(crate) struct Collector<'a> {
    pub(crate) li: &'a LineIndex<'a>,
    pub(crate) ctx: &'a FileCtx,
    pub(crate) spec: &'a MoveSpec,
    pub(crate) edits: Vec<Edit>,
    /// Names of the nested INLINE `mod x { … }` blocks around the node currently being
    /// visited, outermost first. `super`/`self` inside an inline module are relative to
    /// THAT module, so relative paths resolve against `ctx.modpath ++ inline_path`
    /// ([`Self::here`]). Until 2026-10-15 only the depth was kept and every relative
    /// path inside an inline module was skipped — which is where test modules import
    /// from (`mod tests { use super::super::x::T; }`), so a move left all of them to
    /// the compiler. The `item_mv` moved-body pass still skips them (see `path_edit`).
    pub(crate) inline_path: Vec<String>,
    /// Are we visiting a path that sits inside a `Visibility` (`pub(super)`,
    /// `pub(in super::x)`)? Re-anchoring `super` there would produce `pub(crate::a)`
    /// — invalid syntax (the shorthand has no `in`). RA skips visibility paths too.
    pub(crate) in_visibility: bool,
    /// The file's top-level `use` names bound into the subject crate ([`use_aliases`]);
    /// resolves bare `alias::x` paths ([`Self::alias_rewrite`]). Empty = off.
    pub(crate) aliases: UseAliases,
}

/// Names a file binds by its TOP-LEVEL `use` items to paths of the subject crate,
/// name → absolute path: `use dep::outline;` and `use dep::outline::{self, X};` bind
/// `outline` → `[outline]`, `use crate::a::b as c;` binds `c` → `[a, b]`. Globs bind
/// nothing; paths outside the subject crate are dropped by [`resolve`]. Whether a name
/// is a module or an item is not known here — [`Collector::alias_rewrite`] uses only
/// those sitting strictly above the moved thing, which only a module can.
pub(crate) type UseAliases = BTreeMap<String, Vec<String>>;

pub(crate) fn use_aliases(file: &syn::File, ctx: &FileCtx, extern_name: &str) -> UseAliases {
    fn walk(tree: &syn::UseTree, prefix: &mut Vec<String>, out: &mut Vec<(String, Vec<String>)>) {
        match tree {
            syn::UseTree::Path(p) => {
                prefix.push(p.ident.to_string());
                walk(&p.tree, prefix, out);
                prefix.pop();
            }
            syn::UseTree::Name(n) if n.ident == "self" => {
                if let Some(last) = prefix.last() {
                    out.push((last.clone(), prefix.clone()));
                }
            }
            syn::UseTree::Name(n) => {
                let mut full = prefix.clone();
                full.push(n.ident.to_string());
                out.push((n.ident.to_string(), full));
            }
            syn::UseTree::Rename(r) => {
                let mut full = prefix.clone();
                if r.ident != "self" {
                    full.push(r.ident.to_string());
                }
                out.push((r.rename.to_string(), full));
            }
            syn::UseTree::Glob(_) => {}
            syn::UseTree::Group(g) => {
                for t in &g.items {
                    walk(t, prefix, out);
                }
            }
        }
    }
    let mut bound = Vec::new();
    for item in &file.items {
        if let syn::Item::Use(u) = item {
            if u.leading_colon.is_none() {
                walk(&u.tree, &mut Vec::new(), &mut bound);
            }
        }
    }
    bound
        .into_iter()
        .filter_map(|(name, full)| resolve(&full, ctx, extern_name).map(|abs| (name, abs)))
        .collect()
}

/// Rewrite state shared by all branches of one `use` item.
struct UseRewrite {
    new_abs:    String,
    vis_prefix: String,
    hits:       Vec<UseMemberHit>,
    groups:     Vec<UseGroupInfo>,
}

/// A member of the innermost enclosing `use` group.
#[derive(Clone, Copy)]
struct UseGroupMember {
    group_id:     usize,
    member_index: usize,
}

impl<'a> Collector<'a> {
    /// The file context as seen from the current node: inside inline modules the
    /// module path is longer, and a subtree file sits that much deeper in its subtree.
    fn here(&self) -> FileCtx {
        let mut modpath = self.ctx.modpath.clone();
        if self.ctx.internal {
            modpath.extend(self.inline_path.iter().cloned());
        }
        FileCtx {
            internal: self.ctx.internal,
            modpath,
            is_moved_file: self.ctx.is_moved_file,
            subtree_depth: self.ctx.subtree_depth.map(|d| d + self.inline_path.len()),
            in_new_crate: self.ctx.in_new_crate,
        }
    }

    /// Segments of a `syn::Path` as (ident string) plus the byte range from the
    /// first segment's ident to the LAST segment's ident (generic args excluded,
    /// so `Foo<T>` keeps its `<T>`).
    fn path_edit(&mut self, path: &syn::Path) {
        if path.segments.is_empty() {
            return;
        }
        let idents: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
        let first = path.segments.first().unwrap();
        let last = path.segments.last().unwrap();
        let start = self.li.byte(first.ident.span().start());
        let end = self.li.byte(last.ident.span().end());
        let leading_colon = path.leading_colon.is_some();
        self.rewrite_path_at(&idents, start, end, leading_colon);
    }

    /// Paths inside a macro body (`json!({"gap": super::MAX_GAP_MS})`, `format!`,
    /// `assert_eq!`): `syn` sees only tokens there, so before 2026-10-15 none of them
    /// was rewritten and every move left them to the compiler. A run
    /// `ident (:: ident)+` is taken as a path and judged exactly like a parsed one.
    /// Skipped: a run right after `::` (the tail of `<T as Tr>::x`) or after `$`
    /// (`$crate::…` in `macro_rules!`, whose anchor must stay `$crate`).
    fn macro_paths(&mut self, ts: proc_macro2::TokenStream) {
        use proc_macro2::{Spacing, TokenTree};
        let toks: Vec<TokenTree> = ts.into_iter().collect();
        let is_colon2 = |j: usize| {
            matches!((toks.get(j), toks.get(j + 1)),
                (Some(TokenTree::Punct(a)), Some(TokenTree::Punct(b)))
                    if a.as_char() == ':' && a.spacing() == Spacing::Joint && b.as_char() == ':')
        };
        let mut i = 0;
        while i < toks.len() {
            match &toks[i] {
                TokenTree::Group(g) => {
                    self.macro_paths(g.stream());
                    i += 1;
                }
                TokenTree::Ident(first) => {
                    let mut idents = vec![first.to_string()];
                    let mut end = first.span().end();
                    let mut j = i + 1;
                    while is_colon2(j) {
                        let Some(TokenTree::Ident(next)) = toks.get(j + 2) else { break };
                        idents.push(next.to_string());
                        end = next.span().end();
                        j += 3;
                    }
                    let after_colon2 = i >= 2 && is_colon2(i - 2);
                    let after_dollar = i >= 1 && matches!(&toks[i - 1], TokenTree::Punct(p) if p.as_char() == '$');
                    if idents.len() >= 2 && !after_colon2 && !after_dollar {
                        let start = self.li.byte(first.span().start());
                        let end = self.li.byte(end);
                        self.rewrite_path_at(&idents, start, end, false);
                    }
                    i = j.max(i + 1);
                }
                _ => i += 1,
            }
        }
    }

    /// The rewrite of one path occurrence `idents` at `start..end` — shared by parsed
    /// paths and by paths found in macro bodies.
    fn rewrite_path_at(&mut self, idents: &[String], start: usize, end: usize, leading_colon: bool) {
        let idents = idents.to_vec();

        // A file of the moved subtree has its own rule set ([`subtree_path`]). Paths in
        // a `Visibility` stay: `pub(crate)` / `pub(super)` keep their meaning relative
        // to wherever the subtree lands, and can't be re-spelled as a path anyway.
        if self.ctx.subtree_depth.is_some() {
            if self.in_visibility {
                return;
            }
            if let Some(new) = subtree_path(&idents, &self.here(), self.spec) {
                let colon = if leading_colon { "::" } else { "" };
                let replacement = format!("{colon}{new}");
                let old_text = self.li.text[start..end].to_string();
                if replacement != old_text {
                    self.edits.push(Edit { start, end, replacement, old_text });
                }
            }
            return;
        }

        // A path anchored on `super`/`self` is RELATIVE to the enclosing module.
        // Inside a `Visibility` the shorthand form (`pub(super)`) can't be re-spelled
        // `pub(crate::…)` (no `in`) — left to the compiler, as RA does. In `item_mv`'s
        // moved body a relative path inside an inline module is skipped too: the body
        // is re-anchored as if it were the file, which an inline module is not.
        let rel_anchor = matches!(idents.first().map(String::as_str), Some("super" | "self"));
        if rel_anchor && (self.in_visibility || (self.ctx.is_moved_file && !self.inline_path.is_empty())) {
            return;
        }
        let here = self.here();

        // Special case: inside the moved file itself, every `super::`-anchored
        // path changes meaning after the move → re-anchor to absolute `crate::`.
        if self.ctx.is_moved_file && idents.first().map(|s| s == "super").unwrap_or(false) {
            if let Some(abs) = resolve(&idents, self.ctx, &self.spec.extern_name) {
                let colon = if leading_colon { "::" } else { "" };
                let replacement = format!("{colon}crate::{}", abs.join("::"));
                let old_text = self.li.text[start..end].to_string();
                if replacement != old_text {
                    self.edits.push(Edit { start, end, replacement, old_text });
                }
            }
            return;
        }

        if let Some(abs) = resolve(&idents, &here, &self.spec.extern_name)
            .or_else(|| if leading_colon { None } else { self.root_relative(&idents, &here) }) {
            if let Some(replacement) = rewrite_target(&abs, self.spec, &here, leading_colon) {
                let old_text = self.li.text[start..end].to_string();
                if replacement != old_text {
                    self.edits.push(Edit { start, end, replacement, old_text });
                }
            }
            return;
        }

        if let Some(replacement) = self.alias_rewrite(&idents, leading_colon) {
            let old_text = self.li.text[start..end].to_string();
            if replacement != old_text {
                self.edits.push(Edit { start, end, replacement, old_text });
            }
        }
    }

    /// A path whose head is a name the file bound by `use` to a MODULE above the moved
    /// thing (`use dep::outline::{self, …}; … outline::of(…)`). Until 2026-11-29 such
    /// bare paths were never resolved, and the split of `outline.rs` in femmboy left ~300
    /// of them to the compiler. The alias stays the head when the new path still lies
    /// under it (`outline::of` → `outline::strip::of`), otherwise the path is spelled in
    /// full from the anchor. The alias must sit strictly ABOVE the moved thing: a name
    /// bound to the moved item itself (`use dep::outline::Fillets;`) is fixed by
    /// rewriting that `use`, and its bare uses (`Fillets::SHARP`) stay valid. Inline
    /// modules have their own `use` scope, so the file-level aliases are not applied there.
    fn alias_rewrite(&self, idents: &[String], leading_colon: bool) -> Option<String> {
        if leading_colon || idents.len() < 2 || !self.inline_path.is_empty() {
            return None;
        }
        let alias = self.aliases.get(&idents[0])?;
        let spec = self.spec;
        if spec.old_segs.len() <= alias.len() || !spec.old_segs.starts_with(alias) {
            return None;
        }
        let mut abs = alias.clone();
        abs.extend_from_slice(&idents[1..]);
        if !spec.hits(&abs) {
            return None;
        }
        if !spec.cross_crate() && spec.new_segs.starts_with(alias) {
            let suffix = &abs[spec.old_segs.len()..];
            let mut out = vec![idents[0].clone()];
            out.extend_from_slice(&spec.new_segs[alias.len()..]);
            out.extend_from_slice(suffix);
            return Some(out.join("::"));
        }
        rewrite_target(&abs, spec, &self.here(), false)
    }

    /// Handle one `use` item: walk it collecting (a) in-place reference edits and
    /// moved-file `super` re-anchors (pushed straight to `self.edits`) and (b)
    /// grouped-`use` members reaching the moved module (deferred as `UseMemberHit`s),
    /// then rewrite each affected group in one pass. Per-item — not streaming — so
    /// the whole group structure (siblings, separators) is in hand when we split.
    fn handle_item_use(&mut self, item: &syn::ItemUse) {
        if self.spec.new_segs.is_empty() {
            self.root_use(item);
            return;
        }
        let anchor = dest_anchor(self.ctx, self.spec);
        let new_abs = anchored(anchor, &self.spec.new_segs);
        // Carry the item's visibility onto every standalone import we emit, so a
        // `pub use a::{m, n}` splits into `pub use b::m;` (RA drops the `pub` here;
        // we keep it). `Inherited` has no tokens, hence the explicit empty case.
        let vis_prefix = match &item.vis {
            syn::Visibility::Inherited => String::new(),
            v => {
                let s = self.li.byte(v.span().start());
                let e = self.li.byte(v.span().end());
                format!("{} ", &self.li.text[s..e])
            }
        };
        if self.ctx.subtree_depth.is_some() {
            self.subtree_use(item, &vis_prefix);
            return;
        }

        let mut rewrite = UseRewrite {
            new_abs,
            vis_prefix,
            hits: Vec::new(),
            groups: Vec::new(),
        };
        self.walk_use(&item.tree, Vec::new(), None, &mut rewrite);
        if !rewrite.hits.is_empty() {
            self.emit_use_splits(item, &rewrite.hits, &rewrite.groups);
        }
    }

    /// Recursive walk of a `use` tree. `prefix` is the accumulated ident chain (with
    /// byte spans); `enc` identifies the innermost enclosing group member, or is
    /// `None` at the top. A group without an enclosing member is the top-level list.
    fn walk_use(
        &mut self,
        tree: &syn::UseTree,
        mut prefix: Vec<(String, usize, usize)>,
        enc: Option<UseGroupMember>,
        rewrite: &mut UseRewrite,
    ) {
        match tree {
            syn::UseTree::Path(p) => {
                let sp = p.ident.span();
                prefix.push((
                    p.ident.to_string(),
                    self.li.byte(sp.start()),
                    self.li.byte(sp.end()),
                ));
                self.moved_super_use(&prefix);
                // A path segment with a continuation is a module: never a leaf item.
                if !self.spec.leaf_only {
                    self.check_reach_m(&prefix, enc, rewrite);
                }
                self.walk_use(&p.tree, prefix, enc, rewrite);
            }
            syn::UseTree::Name(n) => {
                let sp = n.ident.span();
                prefix.push((
                    n.ident.to_string(),
                    self.li.byte(sp.start()),
                    self.li.byte(sp.end()),
                ));
                self.moved_super_use(&prefix);
                self.check_reach_m(&prefix, enc, rewrite);
            }
            syn::UseTree::Rename(r) => {
                // `m as mm`: match on the ORIGINAL ident `m`; the ` as mm` tail is
                // carried verbatim into the standalone import (member span covers it).
                let sp = r.ident.span();
                prefix.push((
                    r.ident.to_string(),
                    self.li.byte(sp.start()),
                    self.li.byte(sp.end()),
                ));
                self.moved_super_use(&prefix);
                self.check_reach_m(&prefix, enc, rewrite);
            }
            syn::UseTree::Glob(_) => {
                // `m::*` — reach is decided on the prefix accumulated so far (a glob
                // is over a module, never over a leaf item).
                if !self.spec.leaf_only {
                    self.check_reach_m(&prefix, enc, rewrite);
                }
            }
            syn::UseTree::Group(g) => {
                let gid = rewrite.groups.len();
                let members: Vec<(usize, usize)> = g
                    .items
                    .iter()
                    .map(|it| {
                        let s = it.span();
                        (self.li.byte(s.start()), self.li.byte(s.end()))
                    })
                    .collect();
                rewrite.groups.push(UseGroupInfo {
                    is_top: enc.is_none(),
                    members,
                });
                for (i, item) in g.items.iter().enumerate() {
                    self.walk_use(
                        item,
                        prefix.clone(),
                        Some(UseGroupMember {
                            group_id:     gid,
                            member_index: i,
                        }),
                        rewrite,
                    );
                }
            }
        }
    }

    /// At `prefix`, decide whether it exactly completes the moved module `m`, and if
    /// so either rewrite it in place (`self.edits`) or defer it as a group split
    /// (`hits`). Mirrors the old `try_use`, plus the RA port's group-split decision.
    fn check_reach_m(
        &mut self,
        prefix: &[(String, usize, usize)],
        enc: Option<UseGroupMember>,
        rewrite: &mut UseRewrite,
    ) {
        if prefix.is_empty() {
            return;
        }
        let idents: Vec<String> = prefix.iter().map(|(s, _, _)| s.clone()).collect();
        // same guard as in `path_edit`: item_mv's moved body inside an inline module
        if self.ctx.is_moved_file
            && !self.inline_path.is_empty()
            && matches!(idents[0].as_str(), "super" | "self")
        {
            return;
        }
        let here = self.here();
        let Some(abs) = resolve(&idents, &here, &self.spec.extern_name) else {
            return;
        };
        // Fire only when the accumulated prefix EXACTLY completes the moved module.
        if abs != self.spec.old_segs {
            return;
        }
        // Anchor = the leading crate/super*/self/<extern> idents that are NOT part of
        // the module path; we keep them and rewrite only the module segments.
        let is_super = here.internal && idents[0] == "super";
        let anchor_len = if is_super {
            idents.iter().take_while(|s| *s == "super").count()
        } else {
            1
        };
        if prefix.len() <= anchor_len {
            return;
        }
        // Keep the written anchor and splice only the module segments — unless the
        // anchor itself must change:
        // - a `super` climbing only partway: its target's head comes from the file's
        //   own modpath, not the written text, so the segments can't be spliced
        //   (before 2026-10-15 such a ref was skipped and left to the compiler);
        // - `self::m`: `self` is this file's module, not the root `new_segs` hangs off;
        // - cross-crate: `crate::a::m` / `super::m` now live in another crate;
        // - an anchor that isn't the destination's (`old_extern::a::m` → `new_extern::m`).
        let desired = dest_anchor(&here, self.spec);
        let anchor_changes = if is_super {
            anchor_len != here.modpath.len() || self.spec.cross_crate()
        } else {
            idents[0] != desired
        };
        let start = if anchor_changes {
            prefix[0].1
        } else {
            prefix[anchor_len].1
        };
        let end = prefix[prefix.len() - 1].2; // end of the `m` segment
        // In-place is only safe when the module segments form a contiguous text run
        // with no group `{` between them. When `m` is a group member whose changing
        // parent sits OUTSIDE the braces (`use a::{m}`), the run spans `a::{m` — the
        // splice would eat the brace. In that case defer to a group split instead.
        let straddles_brace = self.li.text[start..end].contains('{');
        match enc {
            Some(UseGroupMember {
                group_id,
                member_index,
            }) if straddles_brace => {
                let (_mstart, member_end) = rewrite.groups[group_id].members[member_index];
                // `<tail>` = the member text AFTER the `m` segment (`::X`, ` as mm`, …).
                let tail = &self.li.text[end..member_end];
                let standalone = format!("{}use {}{tail};", rewrite.vis_prefix, rewrite.new_abs);
                rewrite.hits.push(UseMemberHit {
                    group_id,
                    member_index,
                    standalone,
                });
            }
            _ => {
                let replacement = if anchor_changes {
                    rewrite.new_abs.clone()
                } else {
                    self.spec.new_segs.join("::")
                };
                let old_text = self.li.text[start..end].to_string();
                if replacement != old_text {
                    self.edits.push(Edit { start, end, replacement, old_text });
                }
            }
        }
    }

    /// Turn collected group-member hits into edits: a top-level list made entirely
    /// of moved members is replaced wholesale by the joined standalone imports;
    /// otherwise each maximal run of consecutive moved members is deleted (with one
    /// adjacent separator, overlap-free) and the standalones are inserted before the
    /// `use`. Ported from `rewrite_use_group_for_move`.
    fn emit_use_splits(&mut self, item: &syn::ItemUse, hits: &[UseMemberHit], groups: &[UseGroupInfo]) {
        let text = self.li.text;
        let use_start = self.li.byte(item.span().start());
        let use_end = self.li.byte(item.span().end());
        let indent = indent_at(text, use_start);

        // ---- top-level list empties: every direct child reaches `m` → wholesale ----
        if let Some(tid) = groups.iter().position(|g| g.is_top) {
            let total = groups[tid].members.len();
            let mut direct: Vec<&UseMemberHit> = hits.iter().filter(|h| h.group_id == tid).collect();
            if total > 0 && direct.len() == total {
                direct.sort_by_key(|h| groups[tid].members[h.member_index].0);
                let joined = direct
                    .iter()
                    .map(|h| h.standalone.clone())
                    .collect::<Vec<_>>()
                    .join(&format!("\n{indent}"));
                let old_text = text[use_start..use_end].to_string();
                self.edits.push(Edit { start: use_start, end: use_end, replacement: joined, old_text });
                return;
            }
        }

        // ---- group survives: run-delete moved members, insert standalone imports ----
        let mut by_group: BTreeMap<usize, Vec<&UseMemberHit>> = BTreeMap::new();
        for h in hits {
            by_group.entry(h.group_id).or_default().push(h);
        }
        let mut standalones: Vec<(usize, String)> = Vec::new(); // (member_start, stmt)
        for (gid, ghits) in &by_group {
            let members = &groups[*gid].members;
            // A nested list that would fully empty collapses to `{}` — leave it to the
            // compiler (the top-level empty case was handled above).
            if ghits.len() == members.len() {
                continue;
            }
            for h in ghits {
                standalones.push((members[h.member_index].0, h.standalone.clone()));
            }
            let mut idxs: Vec<usize> = ghits.iter().map(|h| h.member_index).collect();
            idxs.sort_unstable();
            let is_hit = |i: usize| idxs.binary_search(&i).is_ok();
            let n = members.len();
            let mut i = 0;
            while i < n {
                if !is_hit(i) {
                    i += 1;
                    continue;
                }
                let run_start = i;
                while i < n && is_hit(i) {
                    i += 1;
                }
                let run_end = i - 1; // inclusive
                let (del_s, del_e) = if run_end + 1 < n {
                    // separator toward the next surviving sibling
                    (members[run_start].0, members[run_end + 1].0)
                } else {
                    // run reaches the list end: separator toward the previous survivor
                    // (run_start > 0, else `ghits.len() == members.len()` short-circuited)
                    (members[run_start - 1].1, members[run_end].1)
                };
                let old_text = text[del_s..del_e].to_string();
                self.edits.push(Edit { start: del_s, end: del_e, replacement: String::new(), old_text });
            }
        }
        if !standalones.is_empty() {
            standalones.sort_by_key(|(p, _)| *p);
            let block: String = standalones.iter().map(|(_, s)| format!("{s}\n{indent}")).collect();
            self.edits.push(Edit { start: use_start, end: use_start, replacement: block, old_text: String::new() });
        }
    }

    /// The former parent can name its child without `self::`, including in a
    /// re-export. Keep this extension confined to crate-root extraction.
    fn root_relative(&self, idents: &[String], ctx: &FileCtx) -> Option<Vec<String>> {
        if !self.spec.new_segs.is_empty() || !ctx.internal || ctx.subtree_depth.is_some() { return None; }
        let mut abs = ctx.modpath.clone();
        abs.extend_from_slice(idents);
        self.spec.hits(&abs).then_some(abs)
    }

    /// Flatten affected root imports and retain their original local binding:
    /// `use old::tree::{self, leaf}` -> `use dest as tree; use dest::leaf`.
    fn root_use(&mut self, item: &syn::ItemUse) {
        let mut leaves = Vec::new();
        collect_use_leaves(&item.tree, Vec::new(), &mut leaves);
        let here = self.here();
        let mut changed = false;
        let start = self.li.byte(item.span().start());
        let end = self.li.byte(item.span().end());
        let prefix = &self.li.text[start..self.li.byte(item.use_token.span.start())];
        let colon = if item.leading_colon.is_some() { "::" } else { "" };
        let imports: Vec<_> = leaves.iter().map(|leaf| {
            let abs = resolve(&leaf.idents, &here, &self.spec.extern_name)
                .or_else(|| if item.leading_colon.is_some() { None } else { self.root_relative(&leaf.idents, &here) });
            let rewritten = if here.subtree_depth.is_some() {
                subtree_path(&leaf.idents, &here, self.spec)
            } else {
                abs.as_ref().and_then(|a| rewrite_target(a, self.spec, &here, item.leading_colon.is_some()))
            };
            let old = format!("{colon}{}", leaf.idents.join("::"));
            let new = rewritten.unwrap_or_else(|| old.clone());
            changed |= new != old;
            let tail = if abs.as_ref() == Some(&self.spec.old_segs) && leaf.tail.is_empty() {
                // The root's new name is not the module's previous binding.
                format!(" as {}", leaf.idents.last().unwrap())
            } else { leaf.tail.clone() };
            format!("{prefix}use {new}{tail};")
        }).collect();
        if changed {
            let indent = indent_at(self.li.text, start);
            self.edits.push(Edit { start, end, old_text:self.li.text[start..end].to_string(),
                replacement:imports.join(&format!("\n{indent}")) });
        }
    }

    /// A `use` in a file of the moved subtree. Every leaf is judged on its FULL path by
    /// [`subtree_path`]; then
    /// - nothing changes → no edit;
    /// - all leaves change by the same rewrite of the leading chain before the first
    ///   group (`use super::{a, b}` → `use old::x::{a, b}`) → that chain is spliced in
    ///   place, the group keeps its layout;
    /// - otherwise (`use crate::{a::m::X, sib::Y}` where `m` moves and `sib` stays) the
    ///   statement is flattened into one `use` per leaf — correct, if less compact.
    fn subtree_use(&mut self, item: &syn::ItemUse, vis_prefix: &str) {
        let mut chain: Vec<(String, usize, usize)> = Vec::new();
        let mut t = &item.tree;
        while let syn::UseTree::Path(p) = t {
            let sp = p.ident.span();
            chain.push((p.ident.to_string(), self.li.byte(sp.start()), self.li.byte(sp.end())));
            t = &p.tree;
        }
        let mut leaves: Vec<UseLeaf> = Vec::new();
        collect_use_leaves(&item.tree, Vec::new(), &mut leaves);
        let here = self.here();
        let rewritten: Vec<Option<String>> =
            leaves.iter().map(|l| subtree_path(&l.idents, &here, self.spec)).collect();
        let changed = |i: usize| match &rewritten[i] {
            Some(n) => *n != leaves[i].idents.join("::"),
            None => false,
        };
        if !(0..leaves.len()).any(changed) {
            return;
        }
        let new_segs = |i: usize| -> Vec<String> {
            match &rewritten[i] {
                Some(n) => n.split("::").map(str::to_string).collect(),
                None => leaves[i].idents.clone(),
            }
        };

        // In-place: one shared rewrite of the leading chain. A single-path `use`
        // (no group) is the degenerate case: its whole path is the "chain" + leaf.
        let chain_idents: Vec<String> = chain.iter().map(|(s, _, _)| s.clone()).collect();
        let mut shared: Option<Vec<String>> = None;
        let mut consistent = !chain.is_empty();
        for (i, leaf) in leaves.iter().enumerate() {
            if !consistent {
                break;
            }
            let old = &leaf.idents;
            let new = new_segs(i);
            let tail_len = old.len() - chain.len();
            if new.len() < tail_len || new[new.len() - tail_len..] != old[chain.len()..] {
                consistent = false;
                break;
            }
            let head = new[..new.len() - tail_len].to_vec();
            match &shared {
                None => shared = Some(head),
                Some(s) if *s == head => {}
                Some(_) => consistent = false,
            }
        }
        if let (true, Some(head)) = (consistent, shared) {
            if head != chain_idents {
                let start = chain[0].1;
                let end = chain[chain.len() - 1].2;
                let old_text = self.li.text[start..end].to_string();
                self.edits.push(Edit { start, end, replacement: head.join("::"), old_text });
            }
            return;
        }
        // A single non-group leaf with an empty chain (`use x;`) — splice the ident.
        if let (true, syn::UseTree::Name(n)) = (chain.is_empty() && leaves.len() == 1, &item.tree) {
            let start = self.li.byte(n.ident.span().start());
            let end = self.li.byte(n.ident.span().end());
            let old_text = self.li.text[start..end].to_string();
            self.edits.push(Edit { start, end, replacement: new_segs(0).join("::"), old_text });
            return;
        }

        // Flatten: one statement per leaf, in source order, visibility carried.
        let start = match &item.vis {
            syn::Visibility::Inherited => self.li.byte(item.use_token.span.start()),
            v => self.li.byte(v.span().start()),
        };
        let end = self.li.byte(item.semi_token.span.end());
        let indent = indent_at(self.li.text, start);
        let joined = (0..leaves.len())
            .map(|i| format!("{vis_prefix}use {}{};", new_segs(i).join("::"), leaves[i].tail))
            .collect::<Vec<_>>()
            .join(&format!("\n{indent}"));
        let old_text = self.li.text[start..end].to_string();
        self.edits.push(Edit { start, end, replacement: joined, old_text });
    }

    /// In the MOVED file itself, a `use super::...` (that does NOT target the
    /// moved module) changes meaning after the move → re-anchor the leading
    /// `super` run to its absolute `crate::<modprefix>` equivalent. Fires once,
    /// at the transition from the last `super` to the first real segment.
    fn moved_super_use(&mut self, prefix: &[(String, usize, usize)]) {
        if !self.ctx.is_moved_file {
            return;
        }
        // `use super::…` inside a nested inline `mod { … }` of the moved file is
        // relative to THAT inner module, not the file, so `ctx.modpath` is wrong —
        // skip (documented v1 boundary, mirrors the non-use `super` guard).
        if !self.inline_path.is_empty() {
            return;
        }
        let n = prefix.len();
        if n < 2 {
            return;
        }
        // all-but-last must be `super`, and the last must be the first non-super
        if prefix[..n - 1].iter().any(|(s, _, _)| s != "super") || prefix[n - 1].0 == "super" {
            return;
        }
        let k = n - 1; // number of leading supers
        if k > self.ctx.modpath.len() {
            return;
        }
        let modprefix = &self.ctx.modpath[..self.ctx.modpath.len() - k];
        let start = prefix[0].1;
        let end = prefix[k - 1].2; // end of the last `super` ident
        let replacement = if modprefix.is_empty() {
            "crate".to_string()
        } else {
            format!("crate::{}", modprefix.join("::"))
        };
        let old_text = self.li.text[start..end].to_string();
        if replacement != old_text {
            self.edits.push(Edit { start, end, replacement, old_text });
        }
    }
}

/// One imported leaf of a `use` tree: its full path and the text that follows the path
/// when the leaf is written as a standalone import (``, ` as y`, `::*`).
struct UseLeaf {
    idents: Vec<String>,
    tail: String,
}

/// Flatten a `use` tree into leaves. `a::{self, b}` → `a` and `a::b`.
fn collect_use_leaves(tree: &syn::UseTree, mut prefix: Vec<String>, out: &mut Vec<UseLeaf>) {
    match tree {
        syn::UseTree::Path(p) => {
            prefix.push(p.ident.to_string());
            collect_use_leaves(&p.tree, prefix, out);
        }
        syn::UseTree::Name(n) => {
            if n.ident != "self" {
                prefix.push(n.ident.to_string());
            }
            out.push(UseLeaf { idents: prefix, tail: String::new() });
        }
        syn::UseTree::Rename(r) => {
            if r.ident != "self" {
                prefix.push(r.ident.to_string());
            }
            out.push(UseLeaf { idents: prefix, tail: format!(" as {}", r.rename) });
        }
        syn::UseTree::Glob(_) => out.push(UseLeaf { idents: prefix, tail: "::*".to_string() }),
        syn::UseTree::Group(g) => {
            for it in &g.items {
                collect_use_leaves(it, prefix.clone(), out);
            }
        }
    }
}

/// Leading-whitespace indent of the line containing byte offset `pos` (so a
/// standalone import inserted before a `use` lines up with it). Empty if the line
/// has non-whitespace before `pos`.
pub(crate) fn indent_at(text: &str, pos: usize) -> String {
    let line_start = text[..pos].rfind('\n').map(|i| i + 1).unwrap_or(0);
    let seg = &text[line_start..pos];
    if seg.chars().all(|c| c == ' ' || c == '\t') {
        seg.to_string()
    } else {
        String::new()
    }
}

impl<'a, 'ast> Visit<'ast> for Collector<'a> {
    fn visit_path(&mut self, path: &'ast syn::Path) {
        self.path_edit(path);
        syn::visit::visit_path(self, path); // descend into generic args
    }
    fn visit_macro(&mut self, m: &'ast syn::Macro) {
        syn::visit::visit_macro(self, m); // the macro's own path (`crate::my_macro!`)
        self.macro_paths(m.tokens.clone());
    }
    fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
        self.handle_item_use(item);
        // do NOT descend (use trees aren't Paths; avoid double work)
    }
    fn visit_item_mod(&mut self, m: &'ast syn::ItemMod) {
        // Track nesting of INLINE modules only (`mod x { … }`); a `mod x;` decl has
        // no body here. Inside an inline module, `super`/`self` resolve against it
        // ([`Collector::here`]).
        if m.content.is_some() {
            self.inline_path.push(m.ident.to_string());
            syn::visit::visit_item_mod(self, m);
            self.inline_path.pop();
        } else {
            syn::visit::visit_item_mod(self, m);
        }
    }
    fn visit_visibility(&mut self, v: &'ast syn::Visibility) {
        // A `pub(super)` / `pub(in super::x)` path lives here; re-anchoring its
        // `super` to `crate::…` would be invalid syntax, so `path_edit` skips paths
        // while this flag is set. (Visibilities don't nest, so a bool suffices.)
        self.in_visibility = true;
        syn::visit::visit_visibility(self, v);
        self.in_visibility = false;
    }
}

// --------------------------------------------------------- sea_orm string report

pub(crate) struct StringHit {
    pub(crate) line: usize,
    pub(crate) start: usize, // byte offset of inner content (after opening quote)
    pub(crate) end: usize,   // byte offset of inner content end (before closing quote)
    pub(crate) original: String,
    pub(crate) suggestion: String,
}

/// Scan raw text for quoted path literals (sea_orm relation strings live in
/// `#[sea_orm(belongs_to = "super::user::Entity")]`) that resolve to the moved
/// module. Report-only in v1.
pub(crate) fn scan_strings(content: &str, ctx: &FileCtx, spec: &MoveSpec) -> Vec<StringHit> {
    let mut hits = Vec::new();
    let bytes = content.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'"' {
            i += 1;
            continue;
        }
        let Some(close) = content[i + 1..].find('"') else {
            i += 1;
            continue;
        };
        let inner = &content[i + 1..i + 1 + close];
        if inner.contains("::")
            && (inner.starts_with("super::")
                || inner.starts_with("crate::")
                || inner.starts_with("self::"))
        {
            let idents: Vec<String> = inner.split("::").map(|s| s.to_string()).collect();
            // A file of the moved subtree spells paths by the subtree rules, strings too:
            // `skip_serializing_if = "crate::a::m::f"` moved into `newc` must read
            // `crate::m::f`, not `newc::m::f` (a crate can't name itself; buildspeed s13).
            let suggestion = if ctx.subtree_depth.is_some() {
                subtree_path(&idents, ctx, spec)
            } else if ctx.is_moved_file && idents.first().map(|s| s == "super").unwrap_or(false) {
                resolve(&idents, ctx, &spec.extern_name).map(|abs| format!("crate::{}", abs.join("::")))
            } else {
                resolve(&idents, ctx, &spec.extern_name)
                    .and_then(|abs| rewrite_target(&abs, spec, ctx, false))
            };
            if let Some(s) = suggestion {
                if s != inner {
                    let line = content[..i].bytes().filter(|&b| b == b'\n').count() + 1;
                    hits.push(StringHit {
                        line,
                        start: i + 1,
                        end: i + 1 + close,
                        original: inner.to_string(),
                        suggestion: s,
                    });
                }
            }
        }
        i += 1 + close + 1;
    }
    hits
}

// ----------------------------------------------------------------- apply edits

pub(crate) fn apply_edits(content: &str, edits: &mut [Edit]) -> String {
    edits.sort_by_key(|edit| std::cmp::Reverse(edit.start)); // splice back-to-front
    let mut out = content.to_string();
    let mut last_start = usize::MAX;
    for e in edits.iter() {
        if e.end > last_start {
            // overlapping edit — should not happen; skip defensively
            continue;
        }
        out.replace_range(e.start..e.end, &e.replacement);
        last_start = e.start;
    }
    out
}

// ------------------------------------------------------------------ helpers

/// Lib name of the package (`sample-lib` → `sample_lib`): how `use` spells it.
pub(crate) fn read_crate_name(cargo_toml: &Path) -> Result<String> {
    Ok(read_package_name(cargo_toml)?.replace('-', "_"))
}

/// `[package] name` exactly as written: how manifests and `[workspace.dependencies]`
/// spell it.
pub(crate) fn read_package_name(cargo_toml: &Path) -> Result<String> {
    let text = fs::read_to_string(cargo_toml)?;
    let mut in_package = false;
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with('[') {
            in_package = t == "[package]";
            continue;
        }
        if in_package {
            if let Some(rest) = t.strip_prefix("name") {
                if let Some(eq) = rest.trim().strip_prefix('=') {
                    let name = eq.trim().trim_matches('"');
                    return Ok(name.to_string());
                }
            }
        }
    }
    bail!("no [package] name in {}", cargo_toml.display())
}

/// Nearest ancestor Cargo.toml that declares `[workspace]`.
pub(crate) fn find_workspace_root(from: &Path) -> Option<PathBuf> {
    from.ancestors().find(|d| {
        d.join("Cargo.toml")
            .as_path()
            .pipe(|f| fs::read_to_string(f).map(|t| t.contains("[workspace]")).unwrap_or(false))
    }).map(|d| d.to_path_buf())
}

/// Lexically normalize a path (resolve `..`/`.`) without touching the fs,
/// since NEW does not exist yet.
pub(crate) fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Canonical form of a path that may NOT exist yet (NEW of a move).
///
/// Why not just [`normalize`]: every path we compare it against (`crate_src`,
/// OLD) comes from `fs::canonicalize`, and on Windows that returns the verbatim
/// form `\\?\G:\…`. A lexically normalized `G:\…` then never `starts_with` the
/// crate src, and the move is refused as "not under the same crate" — the
/// tool was unusable on Windows for any NEW that didn't exist (2026-09-21).
/// On Linux the two forms coincide, which is why it went unnoticed.
///
/// So: canonicalize the nearest EXISTING ancestor (same form as `crate_src`)
/// and re-append the not-yet-existing tail. The tail is plain `Normal`
/// components after [`normalize`], so re-joining it is safe.
pub(crate) fn canonicalize_new(p: &Path) -> PathBuf {
    let norm = normalize(p);
    let mut tail: Vec<&std::ffi::OsStr> = Vec::new();
    let mut base: &Path = &norm;
    loop {
        if let Ok(canon) = fs::canonicalize(base) {
            let mut out = canon;
            for c in tail.iter().rev() {
                out.push(c);
            }
            return out;
        }
        // No existing ancestor at all (e.g. a bogus drive) — fall back to the
        // lexical form; the caller's `seg_of` check will refuse it loudly.
        let (Some(parent), Some(name)) = (base.parent(), base.file_name()) else {
            return norm.clone();
        };
        tail.push(name);
        base = parent;
    }
}

// tiny helper so find_workspace_root reads cleanly
trait Pipe: Sized {
    fn pipe<R>(self, f: impl FnOnce(Self) -> R) -> R {
        f(self)
    }
}
impl<T> Pipe for T {}

// ------------------------------------------------------------------------ tests

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(old: &[&str], new: &[&str], ext: &str) -> MoveSpec {
        MoveSpec {
            old_segs: old.iter().map(|s| s.to_string()).collect(),
            new_segs: new.iter().map(|s| s.to_string()).collect(),
            extern_name: ext.to_string(),
            // Paths are unused by the reference pass (only *_segs/extern_name are);
            // stub them so a MoveSpec can be built in isolation.
            crate_src: PathBuf::from("/x/src"),
            old_file: PathBuf::from("/x/src/old.rs"),
            new_file: PathBuf::from("/x/src/new.rs"),
            new_extern_name: ext.to_string(),
            new_crate_src: PathBuf::from("/x/src"),
            leaf_only: false,
        }
    }

    /// A cross-crate move: `oldc::<old>` → `newc::<new>`.
    fn xspec(old: &[&str], new: &[&str]) -> MoveSpec {
        MoveSpec {
            new_extern_name: "newc".to_string(),
            new_crate_src: PathBuf::from("/y/src"),
            ..spec(old, new, "oldc")
        }
    }

    fn ctx(internal: bool, modpath: &[&str], is_moved: bool) -> FileCtx {
        FileCtx {
            internal,
            modpath: modpath.iter().map(|s| s.to_string()).collect(),
            is_moved_file: is_moved,
            subtree_depth: None,
            in_new_crate: internal,
        }
    }

    /// A file of the source crate that is NOT moved (cross-crate: not in the new crate).
    fn src_ctx(modpath: &[&str]) -> FileCtx {
        FileCtx { in_new_crate: false, ..ctx(true, modpath, false) }
    }

    /// A file of the moved subtree at `modpath` (OLD coordinates), `depth` below its root.
    fn sub_ctx(modpath: &[&str], depth: usize) -> FileCtx {
        FileCtx { subtree_depth: Some(depth), in_new_crate: false, ..ctx(true, modpath, false) }
    }

    /// Run the reference pass over `src` and return the rewritten text.
    fn run(src: &str, spec: &MoveSpec, ctx: &FileCtx) -> String {
        let ast = syn::parse_file(src).expect("parse");
        let li = LineIndex::new(src);
        let mut col = Collector {
            li: &li,
            ctx,
            spec,
            edits: Vec::new(),
            inline_path: Vec::new(),
            in_visibility: false,
            aliases: use_aliases(&ast, ctx, &spec.extern_name),
        };
        col.visit_file(&ast);
        let mut edits = col.edits;
        apply_edits(src, &mut edits)
    }

    // --- bare paths through a module alias bound by `use` (femmboy outline split) ---

    #[test]
    fn a_module_alias_keeps_its_head_and_gains_the_new_segment() {
        // `outline::of` → `outline::strip::of`: an external file that imported the
        // module and calls into it by the bare alias.
        let s = spec(&["outline", "of"], &["outline", "strip", "of"], "fbs");
        let c = ctx(false, &[], false);
        assert_eq!(
            run("use fbs::outline::{self, Lands};\nfn f() { outline::of(); }\n", &s, &c),
            "use fbs::outline::{self, Lands};\nfn f() { outline::strip::of(); }\n"
        );
        assert_eq!(
            run("use fbs::outline;\nfn f() { let x = outline::of(); }\n", &s, &c),
            "use fbs::outline;\nfn f() { let x = outline::strip::of(); }\n"
        );
        // Inside the crate, with a rename, and inside a macro body.
        let c = ctx(true, &["mesh"], false);
        assert_eq!(
            run("use crate::outline as ol;\nfn f() { assert!(ol::of()); }\n", &s, &c),
            "use crate::outline as ol;\nfn f() { assert!(ol::strip::of()); }\n"
        );
    }

    #[test]
    fn an_alias_of_the_moved_item_itself_or_of_another_crate_is_left_alone() {
        let s = spec(&["outline", "Fillets"], &["outline", "fillet", "Fillets"], "fbs");
        let c = ctx(false, &[], false);
        // The `use` names the item: it is rewritten, the bare `Fillets::SHARP` stays.
        assert_eq!(
            run("use fbs::outline::Fillets;\nfn f() { Fillets::SHARP; }\n", &s, &c),
            "use fbs::outline::fillet::Fillets;\nfn f() { Fillets::SHARP; }\n"
        );
        // A same-named module of ANOTHER crate is not ours.
        assert_eq!(
            run("use other::outline;\nfn f() { outline::Fillets::SHARP; }\n", &s, &c),
            "use other::outline;\nfn f() { outline::Fillets::SHARP; }\n"
        );
    }

    #[test]
    fn an_alias_that_no_longer_heads_the_new_path_spells_it_in_full() {
        let s = spec(&["outline", "of"], &["contour", "of"], "fbs");
        let c = ctx(false, &[], false);
        assert_eq!(
            run("use fbs::outline;\nfn f() { outline::of(); }\n", &s, &c),
            "use fbs::outline;\nfn f() { fbs::contour::of(); }\n"
        );
    }

    // --- Δ1: grouped-`use` split (move m: crate::a::m -> crate::b::m) ---

    #[test]
    fn group_split_survivor() {
        // `m` shares a group with a sibling under the changing parent → split out.
        let s = spec(&["a", "m"], &["b", "m"], "mycrate");
        let c = ctx(true, &["consumer"], false);
        assert_eq!(
            run("use crate::a::{m, n};\n", &s, &c),
            "use crate::b::m;\nuse crate::a::{n};\n"
        );
    }

    #[test]
    fn group_wholesale_sole_member() {
        // Sole group member reaches m → the whole `use` is replaced.
        let s = spec(&["a", "m"], &["b", "m"], "mycrate");
        let c = ctx(true, &["consumer"], false);
        assert_eq!(run("use crate::a::{m};\n", &s, &c), "use crate::b::m;\n");
    }

    #[test]
    fn group_split_carries_tail() {
        // `{m::X, n}` → the `::X` tail travels with the module.
        let s = spec(&["a", "m"], &["b", "m"], "mycrate");
        let c = ctx(true, &["consumer"], false);
        assert_eq!(
            run("use crate::a::{m::X, n};\n", &s, &c),
            "use crate::b::m::X;\nuse crate::a::{n};\n"
        );
    }

    #[test]
    fn group_two_through_m_wholesale() {
        // Every top member reaches m → wholesale, two standalone imports.
        let s = spec(&["a", "m"], &["b", "m"], "mycrate");
        let c = ctx(true, &["consumer"], false);
        assert_eq!(
            run("use crate::a::{m::X, m::Y};\n", &s, &c),
            "use crate::b::m::X;\nuse crate::b::m::Y;\n"
        );
    }

    #[test]
    fn group_split_preserves_visibility() {
        // `pub use` groups keep their `pub` on the split-out statement.
        let s = spec(&["a", "m"], &["b", "m"], "mycrate");
        let c = ctx(true, &["consumer"], false);
        assert_eq!(
            run("pub use crate::a::{m, n};\n", &s, &c),
            "pub use crate::b::m;\npub use crate::a::{n};\n"
        );
    }

    #[test]
    fn group_split_rename_tail() {
        // `{m as mm, n}` → ` as mm` carried verbatim.
        let s = spec(&["a", "m"], &["b", "m"], "mycrate");
        let c = ctx(true, &["consumer"], false);
        assert_eq!(
            run("use crate::a::{m as mm, n};\n", &s, &c),
            "use crate::b::m as mm;\nuse crate::a::{n};\n"
        );
    }

    // --- in-place cases (no split needed) stay in place ---

    #[test]
    fn nongroup_group_after_m_stays_in_place() {
        // The group is AFTER m; the module segments are contiguous → in-place.
        let s = spec(&["a", "m"], &["b", "m"], "mycrate");
        let c = ctx(true, &["consumer"], false);
        assert_eq!(
            run("use crate::a::m::{X, Y};\n", &s, &c),
            "use crate::b::m::{X, Y};\n"
        );
    }

    #[test]
    fn extern_group_member_in_place() {
        // External consumer, moved module is a direct group member (anchor before
        // the brace) → in-place, no split. Move notes -> data::notes.
        let s = spec(&["notes"], &["data", "notes"], "entity");
        let c = ctx(false, &[], false);
        assert_eq!(
            run("use entity::{notes, machines};\n", &s, &c),
            "use entity::{data::notes, machines};\n"
        );
    }

    #[test]
    fn plain_qualified_ref_regression() {
        // A qualified path in normal code still rewrites by prefix.
        let s = spec(&["a", "m"], &["b", "m"], "mycrate");
        let c = ctx(true, &["foo"], false);
        assert_eq!(
            run("fn f() { let _ = crate::a::m::Item::new(); }\n", &s, &c),
            "fn f() { let _ = crate::b::m::Item::new(); }\n"
        );
    }

    // --- Δ2/Δ3: guards ---

    #[test]
    fn moved_file_pub_super_not_rewritten() {
        // `pub(super)` in the moved file must NOT become `pub(crate::a)` (invalid).
        let s = spec(&["a", "m"], &["b", "m"], "mycrate");
        let c = ctx(true, &["a", "m"], true);
        assert_eq!(run("pub(super) fn f() {}\n", &s, &c), "pub(super) fn f() {}\n");
    }

    #[test]
    fn moved_file_nested_inline_mod_super_not_reanchored() {
        // `super` inside a nested inline mod is relative to it → left to compiler.
        let s = spec(&["a", "m"], &["b", "m"], "mycrate");
        let c = ctx(true, &["a", "m"], true);
        let src = "mod child {\n    fn g() { super::sibling(); }\n}\n";
        assert_eq!(run(src, &s, &c), src);
    }

    #[test]
    fn moved_file_toplevel_super_still_reanchored() {
        // Top-level `super::` in the moved file IS re-anchored to `crate::…`.
        let s = spec(&["a", "m"], &["b", "m"], "mycrate");
        let c = ctx(true, &["a", "m"], true);
        assert_eq!(
            run("fn h() { super::util(); }\n", &s, &c),
            "fn h() { crate::a::util(); }\n"
        );
    }

    #[test]
    fn moved_file_use_super_reanchored() {
        // `use super::sibling;` in the moved file re-anchors the leading super run.
        let s = spec(&["a", "m"], &["b", "m"], "mycrate");
        let c = ctx(true, &["a", "m"], true);
        assert_eq!(
            run("use super::sibling;\n", &s, &c),
            "use crate::a::sibling;\n"
        );
    }

    // --- src/bin misclassification: separate crate targets under src/ ---

    #[test]
    fn separate_target_detection() {
        let src = Path::new("/x/src");
        // src/bin/** are always separate binaries, lib or not.
        assert!(is_separate_target(Path::new("/x/src/bin/tool.rs"), src, true));
        assert!(is_separate_target(Path::new("/x/src/bin/tool.rs"), src, false));
        assert!(is_separate_target(Path::new("/x/src/bin/pkg/main.rs"), src, false));
        // src/main.rs is the default bin ONLY when a lib.rs sibling exists;
        // without a lib it is the crate root itself → internal.
        assert!(is_separate_target(Path::new("/x/src/main.rs"), src, true));
        assert!(!is_separate_target(Path::new("/x/src/main.rs"), src, false));
        // ordinary lib modules (and the crate root) are internal.
        assert!(!is_separate_target(Path::new("/x/src/storage/archive_db.rs"), src, true));
        assert!(!is_separate_target(Path::new("/x/src/lib.rs"), src, true));
        // a file outside crate_src is not our concern here.
        assert!(!is_separate_target(Path::new("/y/src/main.rs"), src, true));
    }

    #[test]
    fn leaf_only_item_keeps_same_named_module_paths() {
        // `fn report` moves from the root into `mod report`; the root's import of
        // `crate::report::report_veto` goes through the MODULE, not into the fn.
        let s = MoveSpec {
            leaf_only: true,
            ..spec(&["report"], &["report", "report"], "c")
        };
        let c = ctx(true, &[], false);
        assert_eq!(
            run("use crate::report::report_veto;\n", &s, &c),
            "use crate::report::report_veto;\n"
        );
        assert_eq!(run("use crate::report;\n", &s, &c), "use crate::report::report;\n");
        // Positive control: without `leaf_only` (a module move) the prefix rule holds.
        let m = spec(&["report"], &["report", "report"], "c");
        assert_eq!(
            run("use crate::report::report_veto;\n", &m, &c),
            "use crate::report::report::report_veto;\n"
        );
    }

    #[test]
    fn bin_target_module_paths() {
        // Which root a child of `src/bin/tool/` hangs from is decided by the disk.
        let dir = std::env::temp_dir().join(format!("mod_mv_bin_target_{}", std::process::id()));
        let src = dir.join("src");
        fs::create_dir_all(src.join("bin/tool")).unwrap();
        fs::create_dir_all(src.join("bin/pkg")).unwrap();
        fs::write(src.join("bin/tool.rs"), "").unwrap();
        // src/bin/tool.rs: the file is the root, children in src/bin/tool/.
        let t = BinTarget::of(&src.join("bin/tool/report.rs"), &src).unwrap();
        assert_eq!(t, BinTarget::of(&src.join("bin/tool.rs"), &src).unwrap());
        assert_eq!(t.root_file, src.join("bin/tool.rs"));
        assert_eq!(t.seg_of(&src.join("bin/tool.rs")).unwrap(), Vec::<String>::new());
        assert_eq!(t.seg_of(&src.join("bin/tool/report.rs")).unwrap(), ["report"]);
        assert_eq!(t.seg_of(&src.join("bin/tool/a/mod.rs")).unwrap(), ["a"]);
        assert!(!t.contains(&src.join("bin/other.rs")));
        assert!(!t.contains(&src.join("lib.rs")));
        // src/bin/pkg/main.rs (no pkg.rs): main.rs is the root, children beside it.
        let p = BinTarget::of(&src.join("bin/pkg/util.rs"), &src).unwrap();
        assert_eq!(p.root_file, src.join("bin/pkg/main.rs"));
        assert_eq!(p.seg_of(&src.join("bin/pkg/main.rs")).unwrap(), Vec::<String>::new());
        assert_eq!(p.seg_of(&src.join("bin/pkg/util.rs")).unwrap(), ["util"]);
        // lib modules are not a binary target.
        assert!(BinTarget::of(&src.join("storage/db.rs"), &src).is_none());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn extern_inline_ref_keeps_extern_anchor() {
        // From a SEPARATE crate (external), an inline fully-qualified ref to the
        // moved lib module must KEEP the extern anchor — never collapse to `crate::`
        // (in a bin `crate::` is the bin, not the lib). This is the lib-layer guard
        // for the src/bin misclassification bug; the driver fix (correct `internal`)
        // is what actually feeds `ctx.internal = false` for such files.
        let s = spec(&["archive_db"], &["storage", "archive_db"], "archive_lib");
        let c = ctx(false, &[], false);
        assert_eq!(
            run("fn f() { let _ = archive_lib::archive_db::open(); }\n", &s, &c),
            "fn f() { let _ = archive_lib::storage::archive_db::open(); }\n"
        );
    }

    // --- cross-crate move: oldc::a::m → newc::m ---

    #[test]
    fn cross_source_crate_ref_changes_anchor() {
        let s = xspec(&["a", "m"], &["m"]);
        let c = src_ctx(&["a", "user"]);
        assert_eq!(run("use crate::a::m::X;\n", &s, &c), "use newc::m::X;\n");
        assert_eq!(
            run("fn f() { crate::a::m::g(); }\n", &s, &c),
            "fn f() { newc::m::g(); }\n"
        );
    }

    #[test]
    fn cross_group_member_splits_out_with_new_anchor() {
        let s = xspec(&["a", "m"], &["m"]);
        let c = src_ctx(&["user"]);
        assert_eq!(
            run("use crate::a::{m::X, n};\n", &s, &c),
            "use newc::m::X;\nuse crate::a::{n};\n"
        );
        // anchor outside the braces: the run `a::m` has no brace, but the anchor
        // changes too, so the whole member must leave the group
        assert_eq!(
            run("use crate::{a::m::X, b};\n", &s, &c),
            "use newc::m::X;\nuse crate::{b};\n"
        );
    }

    #[test]
    fn cross_partial_super_is_rewritten_not_skipped() {
        // file a::user: `super::m` = a::m, climbing only one of two levels
        let s = xspec(&["a", "m"], &["m"]);
        let c = src_ctx(&["a", "user"]);
        assert_eq!(run("use super::m::X;\n", &s, &c), "use newc::m::X;\n");
    }

    #[test]
    fn cross_third_crate_and_destination_crate() {
        let s = xspec(&["a", "m"], &["m"]);
        let third = ctx(false, &[], false);
        assert_eq!(run("use oldc::a::m::X;\n", &s, &third), "use newc::m::X;\n");
        let dest = FileCtx { in_new_crate: true, ..ctx(false, &[], false) };
        assert_eq!(run("use oldc::a::m::X;\n", &s, &dest), "use crate::m::X;\n");
    }

    #[test]
    fn intra_partial_super_now_rewritten_absolute() {
        // before 2026-10-15 this was skipped and left to the compiler
        let s = spec(&["a", "m"], &["b", "m"], "mycrate");
        let c = ctx(true, &["a", "user"], false);
        assert_eq!(run("use super::m::X;\n", &s, &c), "use crate::b::m::X;\n");
    }

    #[test]
    fn intra_self_anchor_rewritten_absolute() {
        // `self::m` from a::'s own file: `self` is `a`, not the root
        let s = spec(&["a", "m"], &["b", "m"], "mycrate");
        let c = ctx(true, &["a"], false);
        assert_eq!(run("use self::m::X;\n", &s, &c), "use crate::b::m::X;\n");
    }

    // --- subtree files (cross-crate): oldc::a::m (+ a/m/*.rs) → newc::m ---

    #[test]
    fn subtree_root_escaping_super_goes_to_source_extern() {
        let s = xspec(&["a", "m"], &["m"]);
        let c = sub_ctx(&["a", "m"], 0);
        assert_eq!(run("use super::sib::Y;\n", &s, &c), "use oldc::a::sib::Y;\n");
        assert_eq!(
            run("use super::{sib::Y, other};\n", &s, &c),
            "use oldc::a::{sib::Y, other};\n"
        );
        assert_eq!(run("use super::*;\n", &s, &c), "use oldc::a::*;\n");
        assert_eq!(run("fn f() { super::sib::g(); }\n", &s, &c), "fn f() { oldc::a::sib::g(); }\n");
    }

    #[test]
    fn subtree_crate_paths_split_by_where_they_point() {
        let s = xspec(&["a", "m"], &["m"]);
        let c = sub_ctx(&["a", "m", "x"], 1);
        assert_eq!(run("use crate::a::m::helper;\n", &s, &c), "use crate::m::helper;\n");
        assert_eq!(run("use crate::b::Z;\n", &s, &c), "use oldc::b::Z;\n");
        // mixed group: no shared rewrite of the leading chain → flattened
        assert_eq!(
            run("use crate::{a::m::helper, b::Z as W};\n", &s, &c),
            "use crate::m::helper;\nuse oldc::b::Z as W;\n"
        );
    }

    /// REGRESSION (e2e on a toy workspace, 2026-10-15): a leaf moved first to `newc` left
    /// the subtree saying `newc::leaf::Leaf`; inside `newc` that does not resolve.
    #[test]
    fn subtree_refs_to_the_destination_become_crate() {
        let s = xspec(&["a", "m"], &["m"]);
        let c = sub_ctx(&["a", "m", "x"], 1);
        assert_eq!(run("use newc::leaf::Leaf;\n", &s, &c), "use crate::leaf::Leaf;\n");
        assert_eq!(run("fn f() { newc::leaf::g(); }\n", &s, &c), "fn f() { crate::leaf::g(); }\n");
    }

    /// REGRESSION (buildspeed s13, 2026-11-21): a serde attribute string inside the moved
    /// subtree was rewritten to `newc::m::f` — inside `newc` that does not resolve.
    #[test]
    fn subtree_strings_follow_subtree_rules() {
        let s = xspec(&["a", "m"], &["m"]);
        let c = sub_ctx(&["a", "m"], 0);
        let src = "#[serde(skip_serializing_if = \"crate::a::m::empty\")]\n";
        let hits = scan_strings(src, &c, &s);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].suggestion, "crate::m::empty");
        // a string into what stays behind names the source crate
        let hits = scan_strings("#[x = \"crate::b::f\"]\n", &c, &s);
        assert_eq!(hits[0].suggestion, "oldc::b::f");
    }

    #[test]
    fn subtree_inner_relative_paths_stay() {
        let s = xspec(&["a", "m"], &["m"]);
        let child = sub_ctx(&["a", "m", "x"], 1);
        for src in [
            "use super::helper;\n",
            "use super::{helper, Other};\n",
            "use self::inner::Q;\n",
            "use serde::Serialize;\n",
            "pub(crate) fn f() {}\n",
            "pub(super) fn f() {}\n",
        ] {
            assert_eq!(run(src, &s, &child), src);
        }
        // `mod tests { use super::*; }` in the root climbs out of the inline mod only
        let root = sub_ctx(&["a", "m"], 0);
        let src = "mod tests {\n    use super::*;\n}\n";
        assert_eq!(run(src, &s, &root), src);
    }

    #[test]
    fn subtree_intra_crate_only_rewrites_paths_into_the_subtree() {
        let s = spec(&["a", "m"], &["b", "m"], "mycrate");
        let c = sub_ctx(&["a", "m", "x"], 1);
        assert_eq!(run("use crate::c::Z;\n", &s, &c), "use crate::c::Z;\n");
        assert_eq!(run("use crate::a::m::h;\n", &s, &c), "use crate::b::m::h;\n");
        assert_eq!(run("use super::super::sib;\n", &s, &c), "use crate::a::sib;\n");
    }

    /// REGRESSION (moving the hook-model root, 2026-10-15): `super::MAX_GAP_MS` inside
    /// `json!({…})` stayed behind — macro bodies were never scanned.
    #[test]
    fn paths_inside_macro_bodies_are_rewritten() {
        let s = spec(&["a", "m"], &["b", "m"], "mycrate");
        let c = ctx(true, &["a", "user"], false);
        assert_eq!(
            run("fn f() { json!({\"gap\": super::m::GAP, \"x\": 1}); }\n", &s, &c),
            "fn f() { json!({\"gap\": crate::b::m::GAP, \"x\": 1}); }\n"
        );
        assert_eq!(
            run("fn f() { assert_eq!(crate::a::m::g(), 2); }\n", &s, &c),
            "fn f() { assert_eq!(crate::b::m::g(), 2); }\n"
        );
        // `$crate::` in macro_rules and the tail of a qualified path stay
        for src in [
            "macro_rules! k { () => { $crate::a::m::g() }; }\n",
            "fn f() { v!(<T as crate::Tr>::m::x); }\n",
            "fn f() { v!(\"crate::a::m::g\"); }\n",
        ] {
            assert_eq!(run(src, &s, &c), src);
        }
    }

    /// REGRESSION: moving a type out of a nested module left its inline test
    /// imports untouched — every relative path inside an inline module was skipped.
    #[test]
    fn inline_test_module_relative_import_is_rewritten() {
        let s = spec(&["a", "m"], &["b", "m"], "mycrate");
        let c = ctx(true, &["a", "user"], false);
        let src = "mod tests {\n    use super::super::m::X;\n    use super::*;\n}\n";
        assert_eq!(run(src, &s, &c), "mod tests {\n    use crate::b::m::X;\n    use super::*;\n}\n");
        // the same through a group and in an expression
        let src = "mod tests {\n    use super::super::{m::X, n};\n    fn f() { super::super::m::g(); }\n}\n";
        assert_eq!(
            run(src, &s, &c),
            "mod tests {\n    use crate::b::m::X;\n    use super::super::{n};\n    fn f() { crate::b::m::g(); }\n}\n"
        );
    }

    /// An inline module of a subtree file sits one level deeper: `super::super` from
    /// `mod tests` in the subtree ROOT climbs out of the subtree.
    #[test]
    fn subtree_inline_module_escape_is_rewritten() {
        let s = xspec(&["a", "m"], &["m"]);
        let root = sub_ctx(&["a", "m"], 0);
        let src = "mod tests {\n    use super::super::sib::Y;\n}\n";
        assert_eq!(run(src, &s, &root), "mod tests {\n    use oldc::a::sib::Y;\n}\n");
    }

    /// A NEW path that does not exist yet must land in the SAME form as a
    /// canonicalized `crate_src`, or `seg_of` refuses the move. On Windows
    /// `fs::canonicalize` returns `\\?\G:\…` while a lexical path stays `G:\…`
    /// — that mismatch made `mod_mv` refuse every move to a new file there.
    /// The assertion holds on both OSes; on Windows it is the regression.
    #[test]
    fn nonexistent_new_path_shares_the_canonical_prefix() {
        let src = fs::canonicalize(env!("CARGO_MANIFEST_DIR")).unwrap().join("src");
        let new = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("src")
            .join("no_such_dir")
            .join("..")
            .join("not_yet.rs");
        assert!(!new.exists(), "fixture must NOT exist");

        let canon = canonicalize_new(&new);
        assert_eq!(canon, src.join("not_yet.rs"));
        assert_eq!(seg_of(&canon, &src), Some(vec!["not_yet".to_string()]));
    }
}
