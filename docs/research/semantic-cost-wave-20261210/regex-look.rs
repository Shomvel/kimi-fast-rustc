use regex_syntax::{hir::{Hir,HirKind,Look}, Parser};
fn numeric(h: &Hir, v: &mut Vec<u32>) {
 if let HirKind::Look(k)=h.kind() {v.push(*k as u32);}
 for child in h.kind().subs() {numeric(child,v);}
}
fn main() {
 for p in [r"^",r"$",r"(?m)^",r"(?m)$",r"(?mR)^",r"(?mR)$",r"\b",r"(?-u:\b)",r"\b{start}",r"\b{end}",r"\b{start-half}",r"\b{end-half}",r"^\bword\b$",r"(?m)^$"]{
  let ast=regex_syntax::ast::parse::Parser::new().parse(p).unwrap();
  let node=Parser::new().parse(p).unwrap();let mut v=Vec::new();numeric(&node,&mut v);
  println!("parse {p}: {ast:?} => {v:?} {node}");
 }
 for k in [Look::Start,Look::End,Look::StartLF,Look::EndLF,Look::StartCRLF,Look::EndCRLF,Look::WordAscii,Look::WordUnicode,Look::WordStartAscii,Look::WordStartUnicode] {
  let h=Hir::look(std::hint::black_box(k));let mut v=Vec::new();numeric(&h,&mut v);
  println!("direct {} => {v:?} {h}",k as u32)
 }
}
