//! Checked rename plans use the same publication and recovery as moves.
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf, Component};
use anyhow::{Context, Result, ensure};
use ra_ap_ide::{Analysis, SourceChange, FileSystemEdit, SymbolKind};
use ra_ap_vfs::Vfs;
use rmcp::schemars;
use super::super::{mover::{MoveEdit, FileRewrite, TextChange, transfer::{Resource, Pair, Directory}}, position, word_index::WordIndex};

#[derive(Debug, Clone, Default, serde::Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Step {
    pub symbol: Option<String>,
    pub file: Option<String>,
    /// 1-based line; column is UTF-8 bytes, character is UTF-16 code units.
    pub line: Option<u32>,
    pub column: Option<u32>,
    pub character: Option<u32>,
    pub kind: Option<String>,
    pub new: String,
    pub ident: Option<String>,
    pub confine: Option<Vec<String>>,
    /// Resolve the identifier on this line at execution time (sequential CLI).
    pub old: Option<String>,
}

fn path(vfs: &Vfs, id: ra_ap_vfs::FileId) -> Result<PathBuf> {
    Ok(vfs.file_path(id).as_path().context("rename touches virtual file")?.to_path_buf().into())
}
fn anchored(vfs: &Vfs, id: ra_ap_vfs::FileId, relative: &str) -> Result<PathBuf> {
    let joined = path(vfs,id)?.parent().context("anchor has no parent")?.join(relative);
    let mut out = PathBuf::new();
    for part in joined.components() {
        match part { Component::ParentDir => { ensure!(out.pop(), "rename path escapes root"); },
            Component::CurDir => {}, _ => out.push(part.as_os_str()) }
    }
    Ok(out)
}

/// Snapshot source texts from analysis, then map resource changes onto them.
/// No writer or second analysis server is involved in planning.
pub(super) fn source_edit(analysis: &Analysis, vfs: &Vfs, change: &SourceChange) -> Result<MoveEdit> {
    let mut edit = MoveEdit::default();
    for (id,(edits,_)) in &change.source_file_edits {
        let before = analysis.file_text(*id)?.to_string();
        let mut after = before.clone(); edits.apply(&mut after);
        let changes = edits.iter().map(|e| { let s=usize::from(e.delete.start()); let t=usize::from(e.delete.end());
            TextChange { line:before[..s].matches('\n').count()+1, deleted:before[s..t].to_owned(), inserted:e.insert.clone() }
        }).collect();
        edit.files.push(FileRewrite { path:path(vfs,*id)?, before, after, changes });
    }
    let mut pairs = Vec::new();
    let mut creates = Vec::new();
    for op in &change.file_system_edits {
        match op {
            FileSystemEdit::CreateFile { dst,initial_contents } => creates.push((anchored(vfs,dst.anchor,&dst.path)?,initial_contents.as_bytes().to_vec())),
            FileSystemEdit::MoveFile { src,dst } => pairs.push((path(vfs,*src)?,anchored(vfs,dst.anchor,&dst.path)?)),
            FileSystemEdit::MoveDir { src,dst,.. } => {
                let from=anchored(vfs,src.anchor,&src.path)?; let to=anchored(vfs,dst.anchor,&dst.path)?;
                if from==to { continue; }
                ensure!(!to.exists(),"rename plan: destination directory already exists: {}",to.display());
                let (entries,subdirectories)=super::super::mover::transfer::directory_entries(&from)?;
                for entry in &entries { if from.join(entry).is_file() { pairs.push((from.join(entry),to.join(entry))); } }
                edit.directories.push(Directory { source:from, destination:to, entries, subdirectories, merge:false });
            }
        }
    }
    let mut destinations=BTreeSet::new();
    for (from,to) in pairs {
        if from==to { continue; }
        ensure!(destinations.insert(to.clone()) && !to.exists(), "rename plan: destination already exists: {}",to.display());
        let meta=std::fs::symlink_metadata(&from)?;
        ensure!(meta.is_file() && !meta.file_type().is_symlink(), "rename plan: source is not a regular file");
        let (before,after)=if let Some(i)=edit.files.iter().position(|f| f.path==from) {
            let f=edit.files.remove(i); (f.before.into_bytes(),f.after.into_bytes())
        } else {
            let id=vfs.file_id(&ra_ap_vfs::VfsPath::new_real_path(from.display().to_string()));
            let bytes=if let Some((id,_))=id.filter(|_|from.extension().is_some_and(|e|e=="rs")) {
                analysis.file_text(id)?.as_bytes().to_vec()
            } else { std::fs::read(&from)? };
            (bytes.clone(),bytes)
        };
        edit.resources.push(Resource { path:from.clone(),before:Some(before),after:None });
        edit.resources.push(Resource { path:to.clone(),before:None,after:Some(after) });
        edit.moves.push(Pair { source:from.display().to_string(),destination:to.display().to_string() });
    }
    for (to,bytes) in creates {
        ensure!(destinations.insert(to.clone()) && !to.exists(), "rename plan: destination exists: {}",to.display());
        edit.resources.push(Resource { path:to,before:None,after:Some(bytes) });
    }
    edit.files.sort_by(|a,b|a.path.cmp(&b.path));
    Ok(edit)
}

fn kind_name(kind: SymbolKind) -> &'static str {
    match kind { SymbolKind::CrateRoot=>"package", SymbolKind::Module | SymbolKind::ToolModule => "module", SymbolKind::Struct | SymbolKind::Union => "struct",
        SymbolKind::Enum=>"enum", SymbolKind::Variant=>"enum-member", SymbolKind::Function | SymbolKind::Macro | SymbolKind::ProcMacro | SymbolKind::BuiltinAttr | SymbolKind::Attribute | SymbolKind::Derive | SymbolKind::DeriveHelper=>"function",
        SymbolKind::Method=>"method", SymbolKind::Field=>"field", SymbolKind::Const | SymbolKind::ConstParam | SymbolKind::Static=>"constant",
        SymbolKind::Trait=>"interface", SymbolKind::TypeAlias | SymbolKind::TypeParam | SymbolKind::SelfType=>"type-param", SymbolKind::Local | SymbolKind::SelfParam | SymbolKind::LifetimeParam | SymbolKind::ValueParam | SymbolKind::Label | SymbolKind::InlineAsmRegOrRegClass=>"variable",
        SymbolKind::Impl=>"object" }
}
fn kind_at(analysis:&Analysis,vfs:&Vfs,p:&Path,line:u32,col:u32,wanted:&str)->Result<bool> {
    let pos=position::file_position(analysis,vfs,p,line,col)?;
    Ok(analysis.goto_definition(pos,&position::goto_config())?.is_some_and(|nav|
        nav.info.iter().any(|n|n.kind.is_some_and(|k|kind_name(k)==wanted || (k==SymbolKind::TypeAlias && wanted=="type-alias") || (k==SymbolKind::Union && wanted=="union")))))
}
fn byte_column(text:&str,line:u32,character:u32)->Result<u32> {
    ensure!(line>0 && character>0,"rename plan: positions are 1-based");
    let text=text.split('\n').nth((line-1) as usize).context("rename plan: line outside file")?;
    let mut units=0;
    for (byte,c) in text.char_indices() {
        if units==character-1 { return Ok(byte as u32+1); }
        units+=c.len_utf16() as u32;
    }
    ensure!(units==character-1,"rename plan: invalid UTF-16 column");
    Ok(text.len() as u32+1)
}
fn preview(analysis:&Analysis,db:&ra_ap_ide::RootDatabase,vfs:&Vfs,words:&WordIndex,root:&Path,step:&Step)->Result<super::RenamePreview> {
    ensure!(!step.new.is_empty(),"rename plan: empty new name");
    ensure!(step.old.is_none() || (step.column.is_none() && step.character.is_none()),"rename plan: old-on-line cannot be combined with a column");
    let file=step.file.as_ref().map(|p|root.join(p));
    let budget=position::SweepBudget::of(position::sweep_duration());
    if let Some(line)=step.line {
        ensure!(line>0 && file.is_some(),"rename plan: position needs file and positive line");
        let file=file.unwrap();
        let id=position::file_position(analysis,vfs,&file,1,1)?.file_id;
        let text=analysis.file_text(id)?;
        let column=if let Some(old)=&step.old {
            let begin=text.split_inclusive('\n').take((line-1) as usize).map(str::len).sum::<usize>();
            ensure!(line as usize<=text.split('\n').count(),"rename plan: line outside file");
            let end=text[begin..].find('\n').map_or(text.len(),|e|begin+e);
            let hits=super::super::word_index::code_occurrences(&text[begin..end],old);
            hits.first().context("rename plan: old identifier not on line")?.to_owned() as u32+1
        } else { match (step.column,step.character) {
            (Some(c),None) if c>0=>c, (None,Some(c))=>byte_column(&text,line,c)?,
            _=>anyhow::bail!("rename plan: provide one positive column or character")
        }};
        let pos=position::file_position(analysis,vfs,&file,line,column)?;
        let name=super::identifier_at_offset(&text,usize::from(pos.offset)).context("rename plan: position is not on identifier")?;
        if let Some(symbol)=&step.symbol { ensure!(name.trim_start_matches("r#")==symbol.rsplit("::").next().unwrap().trim_start_matches("r#"),"rename plan: unexpected symbol at position"); }
        if let Some(kind)=&step.kind { ensure!(kind_at(analysis,vfs,&file,line,column,kind)?,"rename plan: kind filter does not match"); }
        return super::rename_by_position(analysis,vfs,&file,line,column,name,&step.new);
    }
    ensure!(step.column.is_none() && step.character.is_none() && step.old.is_none(),"rename plan: position needs line");
    let name=step.symbol.as_deref().context("rename plan: step needs symbol or position")?;
    if file.is_none() && step.kind.is_none() { return super::rename_by_name(analysis,db,vfs,words,name,&step.new,budget); }
    let found=position::symbol_search_within(analysis,db,vfs,words,name,usize::MAX,true,budget)?;
    ensure!(found.incomplete.is_none(),"rename plan: incomplete symbol search: {:?}",found.incomplete);
    let mut candidates=Vec::new();
    for loc in found.locations {
        if file.as_ref().is_some_and(|f| !loc.file_path.ends_with(Path::new(step.file.as_deref().unwrap())) && f.canonicalize().ok().as_ref()!=Some(&loc.file_path)) { continue; }
        if let Some(kind)=&step.kind { if !kind_at(analysis,vfs,&loc.file_path,loc.line,loc.column,kind)? { continue; } }
        candidates.push(loc);
    }
    ensure!(candidates.len()==1,"rename plan: `{name}` resolved to {} exact candidates after file/kind filters: {:?}",candidates.len(),candidates);
    let loc=&candidates[0];
    super::rename_by_position(analysis,vfs,&loc.file_path,loc.line,loc.column,name,&step.new)
}

type Span=(usize,usize,String);
#[derive(Default)]
struct Atomic {
    texts:BTreeMap<PathBuf,String>,
    spans:BTreeMap<PathBuf,BTreeMap<(usize,usize),BTreeSet<String>>>,
}
fn offset(text:&str,line:u32,column:u32)->Result<usize> {
    ensure!(line>0 && column>0,"rename plan: invalid edit position");
    let start=text.split_inclusive('\n').take((line-1) as usize).map(str::len).sum::<usize>();
    let at=start+(column-1) as usize;
    ensure!(at<=text.len() && text.is_char_boundary(at),"rename plan: edit outside text"); Ok(at)
}
impl Atomic {
    fn add(&mut self,p:&super::RenamePreview)->Result<()> {
        ensure!(p.plan.resources.is_empty() && p.plan.directories.is_empty(),"rename plan: atomic mode refuses file operations; rename modules sequentially");
        for f in &p.plan.files {
            if let Some(old)=self.texts.insert(f.path.clone(),f.before.clone()) { ensure!(old==f.before,"rename plan: inconsistent snapshots"); }
        }
        for e in &p.edits {
            let text=&self.texts[&e.file_path];
            let s=offset(text,e.start_line,e.start_column)?; let t=offset(text,e.end_line,e.end_column)?;
            self.spans.entry(e.file_path.clone()).or_default().entry((s,t)).or_default().insert(e.new_text.clone());
        }
        Ok(())
    }
    fn finish(self)->Result<MoveEdit> {
        let mut edit=MoveEdit::default();
        for (path,per) in self.spans {
            let before=self.texts[&path].clone();
            let mut spans=Vec::new();
            for ((s,t),news) in per {
                let new=if news.len()==1 { news.into_iter().next().unwrap() } else {
                    shorthand(&before[s..t],&news).context("rename plan: conflicting replacement texts")?
                };
                spans.push((s,t,new));
            }
            let spans=merge_inserts(&before,spans)?;
            for pair in spans.windows(2) { ensure!(pair[1].0>=pair[0].1,"rename plan: overlapping edits in {}",path.display()); }
            let changes=spans.iter().map(|(s,t,new)|TextChange { line:before[..*s].matches('\n').count()+1,deleted:before[*s..*t].to_owned(),inserted:new.clone() }).collect();
            let mut after=before.clone();
            for (s,t,new) in spans.into_iter().rev() { after.replace_range(s..t,&new); }
            edit.files.push(FileRewrite { path,before,after,changes });
        }
        Ok(edit)
    }
}
fn shorthand(old:&str,news:&BTreeSet<String>)->Option<String> {
    if news.len()!=2 { return None; }
    let field=news.iter().find_map(|s|s.strip_suffix(&format!(": {old}")))?;
    let local=news.iter().find_map(|s|s.strip_prefix(&format!("{old}: ")))?;
    Some(if field==local { field.to_owned() } else { format!("{field}: {local}") })
}
fn merge_inserts(text:&str,spans:Vec<Span>)->Result<Vec<Span>> {
    let mut out=Vec::new(); let mut i=0;
    while i<spans.len() {
        let (s,t,new)=&spans[i];
        if let Some((a,b,next))=spans.get(i+1) {
            // Current RA can keep the old shorthand token and insert on
            // both sides: `N: ` + x + `: M`. Treat that as one replacement.
            if s==t && a==b && a>s && new.ends_with(": ") && next.starts_with(": ") {
                let old=&text[*s..*a];
                ensure!(super::identifier_at_offset(text,*s)==Some(old),"rename plan: insertions surround more than one identifier");
                let field=new.strip_suffix(": ").unwrap(); let local=next.strip_prefix(": ").unwrap();
                out.push((*s,*a,if field==local { field.to_owned() } else { format!("{field}: {local}") }));i+=2;continue;
            }
            if s==t && a==s && b>a {
                let old=&text[*a..*b];
                let field=new.strip_suffix(": ").context("rename plan: conflicting insertion at replacement start")?;
                let local=next.strip_prefix(&format!("{old}: ")).context("rename plan: conflicting shorthand insertion")?;
                out.push((*s,*b,if field==local { field.to_owned() } else { format!("{field}: {local}") })); i+=2;continue;
            }
            if t>s && a==t && a==b {
                ensure!(next==&format!(" as {new}"),"rename plan: conflicting insertion at replacement end");
                out.push(spans[i].clone());i+=2;continue;
            }
        }
        out.push(spans[i].clone()); i+=1;
    }
    Ok(out)
}

pub(crate) fn compute(analysis:&Analysis,db:&ra_ap_ide::RootDatabase,vfs:&Vfs,words:&WordIndex,root:&Path,steps:&[Step],atomic:bool)->Result<MoveEdit> {
    ensure!(!steps.is_empty() && (atomic || steps.len()==1),"rename plan: empty or non-atomic multiple steps");
    let mut merged=Atomic::default(); let mut notes=Vec::new();
    for step in steps {
        ensure!(!step.new.is_empty(),"rename plan: empty new name");
        if let Some(ident)=&step.ident {
            ensure!(atomic && step.symbol.is_none() && step.line.is_none() && step.column.is_none() && step.character.is_none() && step.kind.is_none() && step.old.is_none(),"rename plan: ident sweep needs atomic mode and no symbol/position");
            let file=root.join(step.file.as_deref().context("rename plan: ident needs file")?).canonicalize()?;
            let confine=step.confine.clone().unwrap_or_else(||vec![file.display().to_string()]).into_iter()
                .map(|p|root.join(p).canonicalize()).collect::<std::io::Result<Vec<_>>>()?;
            let id=position::file_position(analysis,vfs,&file,1,1)?.file_id; let text=analysis.file_text(id)?;
            let deadline=std::time::Instant::now()+position::sweep_duration();
            let index=analysis.file_line_index(id)?; let mut covered=BTreeSet::new(); let mut escaped=BTreeSet::new();let mut refused=0;
            for at in super::super::word_index::code_occurrences(&text,ident) {
                ensure!(std::time::Instant::now()<deadline,"rename plan: ident sweep budget exhausted");
                if covered.contains(&at) { continue; }
                let lc=index.line_col(ra_ap_ide::TextSize::from(at as u32));
                // The word index supplies code/format-capture occurrences of
                // this exact name. Ask RA directly: a format capture is not an
                // IDENT token in the containing source file.
                let result=super::rename_at_file_position(vfs,analysis,
                    ra_ap_ide::FilePosition { file_id:id, offset:ra_ap_ide::TextSize::from(at as u32) },&step.new);
                let p=match result { Ok(p)=>p,Err(e) if format!("{e:#}").contains("rust-analyzer rename refused")=>{refused+=1;continue;},Err(e)=>return Err(e) };
                if p.plan.files.iter().any(|f|!confine.iter().any(|c|f.path.starts_with(c))) || !p.plan.resources.is_empty() || !p.plan.directories.is_empty() {
                    escaped.insert(format!("{}:{}:{}",file.display(),lc.line+1,lc.col+1));continue;
                }
                for e in &p.edits { if e.file_path==file { covered.insert(offset(&text,e.start_line,e.start_column)?); } }
                merged.add(&p)?;
            }
            notes.push(serde_json::json!({"ident":ident,"escaped":escaped,"refused":refused}));
        } else {
            ensure!(step.confine.is_none(),"rename plan: confine is only valid for ident sweep");
            let p=preview(analysis,db,vfs,words,root,step)?;
            if !atomic { let mut edit=p.plan; validate_paths(root,&edit)?;edit.notes.push(serde_json::json!({"warning":"rust-analyzer may miss macro-body references; inspect remaining names"}));return Ok(edit); }
            merged.add(&p)?;
        }
    }
    let mut edit=merged.finish()?; edit.notes=notes; validate_paths(root,&edit)?;Ok(edit)
}
fn validate_paths(root:&Path,edit:&MoveEdit)->Result<()> {
    for path in edit.files.iter().map(|f|&f.path).chain(edit.resources.iter().map(|r|&r.path)).chain(edit.directories.iter().flat_map(|d|[&d.source,&d.destination])) {
        ensure!(path.starts_with(root),"rename plan: edit outside workspace: {}",path.display());
        for ancestor in path.ancestors().take_while(|p|p.starts_with(root)) {
            if let Ok(meta)=std::fs::symlink_metadata(ancestor) { ensure!(!meta.file_type().is_symlink(),"rename plan: symlink traversal refused"); }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn planned_text_is_checked_before_any_write() {
        let dir=tempfile::tempdir().unwrap(); let file=dir.path().join("lib.rs");
        let before="pub fn café() {}\n";
        std::fs::write(&file,before).unwrap();
        let mut host=ra_ap_ide::AnalysisHost::default();
        let mut change=ra_ap_ide_db::ChangeWithProcMacros::default();
        let id=ra_ap_vfs::FileId::from_raw(0);
        let mut files=ra_ap_ide_db::base_db::FileSet::default();
        files.insert(id,ra_ap_vfs::VfsPath::new_real_path(file.display().to_string()));
        change.set_roots(vec![ra_ap_ide_db::base_db::SourceRoot::new_local(files)]);
        change.change_file(id,Some(before.to_owned()));host.apply_change(change);
        let mut vfs=Vfs::default();vfs.set_file_contents(ra_ap_vfs::VfsPath::new_real_path(file.display().to_string()),Some(before.as_bytes().to_vec()));
        let mut change=SourceChange::default();
        let mut text_edit=ra_ap_ide_db::text_edit::TextEdit::builder();
        text_edit.replace(ra_ap_syntax::TextRange::new(ra_ap_syntax::TextSize::from(7),ra_ap_syntax::TextSize::from(12)),"renamed".into());
        change.insert_source_edit(id,text_edit.finish());
        let edit=source_edit(&host.analysis(),&vfs,&change).unwrap();
        assert!(edit.files[0].after.contains("renamed"));
        std::fs::write(&file,"pub fn edit() {}\n").unwrap();
        let failure=super::super::super::mover::write_all(&edit).unwrap_err();
        assert_eq!(failure.disk_state,"unchanged");
        assert_eq!(std::fs::read_to_string(file).unwrap(),"pub fn edit() {}\n");
    }

    #[test]
    fn unicode_and_shorthand_conflicts() {
        assert_eq!(byte_column("// 😀 café",1,10).unwrap(),12);
        assert!(byte_column("😀",1,2).is_err());
        assert_eq!(super::super::identifier_at_offset("let café=1;",7),Some("café"));
        let news=["field: x".into(),"x: local".into()].into_iter().collect();
        assert_eq!(shorthand("x",&news).as_deref(),Some("field: local"));
        assert_eq!(merge_inserts("x",vec![(0,0,"n: ".into()),(0,1,"x: n".into())]).unwrap(),vec![(0,1,"n".into())]);
        assert_eq!(merge_inserts("x",vec![(0,0,"n: ".into()),(1,1,": m".into())]).unwrap(),vec![(0,1,"n: m".into())]);
        assert_eq!(merge_inserts("x",vec![(0,0,"n: ".into()),(1,1,": n".into())]).unwrap(),vec![(0,1,"n".into())]);
        assert_eq!(merge_inserts("x",vec![(0,1,"n".into()),(1,1," as n".into())]).unwrap(),vec![(0,1,"n".into())]);
        assert!(merge_inserts("x",vec![(0,0,"bad".into()),(0,1,"x: n".into())]).is_err());
        let mut a=Atomic::default(); a.texts.insert("a".into(),"abc".into());
        a.spans.insert("a".into(),[((0,2),["X".into()].into_iter().collect()),((1,3),["Y".into()].into_iter().collect())].into_iter().collect());
        assert!(a.finish().is_err());
    }
}
