use super::{ExtractCache, convert_instance_shared_types};
use kfrc_body::HeapAllocKind;
use rustc_driver::{Callbacks, Compilation};
use rustc_interface::interface::Compiler;
use rustc_middle::mir::TerminatorKind;
use rustc_middle::ty::{self, Instance, TyCtxt, TypingEnv};
use std::{cell::RefCell, rc::Rc};

struct CheckBuffers;

impl Callbacks for CheckBuffers {
    fn after_analysis<'tcx>(&mut self, _: &Compiler, tcx: TyCtxt<'tcx>) -> Compilation {
        let sample = tcx
            .hir_body_owners()
            .find(|&id| {
                tcx.opt_item_name(id.to_def_id())
                    .is_some_and(|name| name.as_str() == "sample")
            })
            .unwrap();
        let mir = tcx.optimized_mir(sample);
        let cache = Rc::new(RefCell::new(ExtractCache::default()));
        let mut seen = Vec::new();
        for block in mir.basic_blocks.iter() {
            let TerminatorKind::Call { func, .. } = &block.terminator().kind else {
                continue;
            };
            let ty::FnDef(id, args) = *func.ty(&mir.local_decls, tcx).kind() else {
                continue;
            };
            let instance = Instance::expect_resolve(
                tcx,
                TypingEnv::fully_monomorphized(),
                id,
                args,
                block.terminator().source_info.span,
            );
            let body = convert_instance_shared_types(
                tcx,
                &cache,
                instance,
                tcx.symbol_name(instance).name.to_string(),
                false,
            )
            .unwrap();
            let name = tcx.item_name(id);
            seen.push(name.as_str().to_owned());
            match name.as_str() {
                "pop" => {
                    // Vec::pop returns Option<T>. Its T may itself be String or another Vec.
                    let elem = args.type_at(0);
                    let (ty, needs_drop) = body.container_elem_info.expect("missing Vec owner");
                    assert_eq!(
                        cache.borrow().shared_ty_ids.get(&elem),
                        Some(&ty),
                        "{instance}"
                    );
                    assert_eq!(
                        needs_drop,
                        elem.needs_drop(tcx, TypingEnv::fully_monomorphized())
                    );
                }
                "build" => assert_eq!(body.container_elem_info, None, "{instance}"),
                "new" | "alloc" | "alloc_zeroed" => {
                    let [(_, decl)] = body.call_heap_allocs.as_slice() else {
                        panic!("expected one allocation in {instance}");
                    };
                    assert_eq!(decl.zeroed, name.as_str() == "alloc_zeroed");
                    if name.as_str() == "new" {
                        assert_eq!(decl.kind, HeapAllocKind::BoxedObject);
                        assert_eq!(
                            decl.elem_ty,
                            Some(cache.borrow().shared_ty_ids[&args.type_at(0)])
                        );
                        assert!(decl.elem_needs_drop);
                    } else {
                        assert_eq!(decl.kind, HeapAllocKind::RawBytes);
                        assert_eq!(decl.elem_ty, None);
                        assert!(!decl.elem_needs_drop);
                    }
                }
                _ => unreachable!("unexpected call to {instance}"),
            }
        }
        seen.sort();
        assert_eq!(
            seen,
            [
                "alloc",
                "alloc_zeroed",
                "build",
                "new",
                "pop",
                "pop",
                "pop",
                "pop"
            ]
        );
        Compilation::Stop
    }
}

#[test]
fn buffer_metadata_follows_the_owner_not_nested_types() {
    let args = [
        "rustc",
        "--edition=2024",
        "--crate-type=lib",
        "-Cpanic=abort",
        "-Zmir-opt-level=0",
        "tests/buffer-owner/fixture.rs",
    ];
    rustc_driver::run_compiler(&args.map(String::from), &mut CheckBuffers);
}
