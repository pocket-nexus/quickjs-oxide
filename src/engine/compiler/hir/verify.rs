#![allow(dead_code)]
//! Structural and SSA verifier for resolved [`HirFunction`]s.
//!
//! Checks:
//! - every block/region/local/arg/capture/constant/iter/ret index is in bounds;
//! - region parent chains are acyclic;
//! - no unresolved parser/resolution markers remain;
//! - every [`VReg`] is defined at most once (single-assignment);
//! - every edge passes the exact number of block parameters expected by its target;
//! - every [`VReg`] read in a reachable block is defined before use along dominating paths.

use super::{
    BlockId, HirFunction, HirOp, HirRegionKind, HirTerminator, PrivateSource, RegionId, VReg,
    VRegRange,
};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct VerifyError {
    pub(crate) message: String,
}

impl std::fmt::Display for VerifyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

fn err(message: impl Into<String>) -> VerifyError {
    VerifyError {
        message: message.into(),
    }
}

/// Verify a resolved [`HirFunction`].
pub(crate) fn verify_function(f: &HirFunction) -> Result<(), VerifyError> {
    let nblocks = f.blocks.len();
    if nblocks == 0 {
        return Err(err("HIR function has no entry block"));
    }

    // 1. Check region parent chains for bounds and acyclicity.
    for (rid, reg) in f.regions.iter().enumerate() {
        let mut cursor = reg.parent;
        let mut steps = 0;
        while !cursor.is_none() {
            if cursor.index() >= f.regions.len() {
                return Err(err(format!(
                    "region {rid} has out-of-bounds parent {:?}",
                    cursor
                )));
            }
            steps += 1;
            if steps > f.regions.len() {
                return Err(err(format!("region {rid} has a cyclic parent chain")));
            }
            cursor = f.regions[cursor.index()].parent;
        }
        match reg.kind {
            HirRegionKind::Catch { handler } => {
                if handler.index() >= nblocks {
                    return Err(err(format!(
                        "catch region {rid} handler {:?} out of bounds",
                        handler
                    )));
                }
                if f.blocks[handler.index()].params.len() != 1 {
                    return Err(err(format!(
                        "catch handler {:?} expected 1 param (thrown value), got {}",
                        handler,
                        f.blocks[handler.index()].params.len()
                    )));
                }
            }
            HirRegionKind::Iterator { iter } => {
                if iter.0 >= f.iter_vars {
                    return Err(err(format!(
                        "iterator region {rid} iter {:?} out of bounds",
                        iter
                    )));
                }
            }
        }
    }

    // 2. Single-definition check across all blocks + bounds checks.
    let nvregs = f.next_vreg as usize;
    let mut def_block: Vec<Option<BlockId>> = vec![None; nvregs];
    let mut def_pos: Vec<u32> = vec![0; nvregs]; // 0 = block param, 1+ = insn index + 1

    let define = |v: VReg,
                  bb: BlockId,
                  pos: u32,
                  def_block: &mut [Option<BlockId>],
                  def_pos: &mut [u32]|
     -> Result<(), VerifyError> {
        if !v.is_some() {
            return Ok(());
        }
        if v.index() >= def_block.len() {
            return Err(err(format!(
                "VReg {:?} exceeds next_vreg {}",
                v,
                def_block.len()
            )));
        }
        if let Some(prev) = def_block[v.index()] {
            return Err(err(format!(
                "VReg {:?} defined twice (in {:?} and {:?})",
                v, prev, bb
            )));
        }
        def_block[v.index()] = Some(bb);
        def_pos[v.index()] = pos;
        Ok(())
    };

    let check_range = |r: VRegRange| -> Result<(), VerifyError> {
        let end = (r.start as usize).saturating_add(r.len as usize);
        if end > f.arg_pool.len() {
            return Err(err(format!(
                "VRegRange {:?} out of arg_pool bounds ({})",
                r,
                f.arg_pool.len()
            )));
        }
        Ok(())
    };

    for (bi, block) in f.blocks.iter().enumerate() {
        let bb = BlockId(bi as u32);
        if !block.region.is_none() && block.region.index() >= f.regions.len() {
            return Err(err(format!(
                "block {:?} region {:?} out of bounds",
                bb, block.region
            )));
        }
        for &p in &block.params {
            define(p, bb, 0, &mut def_block, &mut def_pos)?;
        }
        for (ii, insn) in block.ops.iter().enumerate() {
            let pos = (ii as u32) + 1;
            define(insn.dst, bb, pos, &mut def_block, &mut def_pos)?;
            if let Some(extra) = insn.op.extra_dst(&f.cold) {
                define(extra, bb, pos, &mut def_block, &mut def_pos)?;
            }
            // Check no unresolved markers remain and verify indices.
            match insn.op {
                HirOp::EnterScope(_)
                | HirOp::PrepareCatchScope(_)
                | HirOp::LeaveScope(_)
                | HirOp::ImportMeta { .. }
                | HirOp::UnresolvedIdent(_)
                | HirOp::UnresolvedPrivate(_) => {
                    return Err(err(format!(
                        "unresolved HIR op {:?} survived resolution in {:?}",
                        insn.op, bb
                    )));
                }
                HirOp::GetLocal { local, .. }
                | HirOp::PutLocal { local, .. }
                | HirOp::InitLocal { local, .. }
                | HirOp::InitDerivedLocal { local, .. }
                | HirOp::ClearLocal(local)
                | HirOp::CloseLocal(local)
                | HirOp::InitPrivateName(local)
                | HirOp::InitPrivateMethod { local, .. } => {
                    if usize::from(local) >= f.locals.len() {
                        return Err(err(format!("local {local} out of bounds in {:?}", bb)));
                    }
                }
                HirOp::GetArg(arg) | HirOp::PutArg { arg, .. } => {
                    if usize::from(arg) >= f.parameters.len() {
                        return Err(err(format!("arg {arg} out of bounds in {:?}", bb)));
                    }
                }
                HirOp::GetCapture { slot, .. }
                | HirOp::PutCapture { slot, .. }
                | HirOp::InitCapture { slot, .. }
                | HirOp::InitDerivedCapture { slot, .. }
                | HirOp::GetGlobal { slot, .. }
                | HirOp::PutGlobal { slot, .. }
                | HirOp::DeleteGlobal(slot)
                | HirOp::GlobalRef(slot) => {
                    if usize::from(slot) >= f.closure_variables.len() {
                        return Err(err(format!(
                            "closure slot {slot} out of bounds in {:?}",
                            bb
                        )));
                    }
                }
                HirOp::GetPrivate { source, .. }
                | HirOp::PutPrivate { source, .. }
                | HirOp::DefinePrivate { source, .. }
                | HirOp::PrivateIn { source, .. } => match source {
                    PrivateSource::Local(local) => {
                        if usize::from(local) >= f.locals.len() {
                            return Err(err(format!("private local {local} out of bounds")));
                        }
                    }
                    PrivateSource::Capture(slot) => {
                        if usize::from(slot) >= f.closure_variables.len() {
                            return Err(err(format!("private capture {slot} out of bounds")));
                        }
                    }
                },
                HirOp::Const(idx)
                | HirOp::NewRegExp(idx)
                | HirOp::MakeClosure(idx)
                | HirOp::GetField { name: idx, .. }
                | HirOp::PutField { name: idx, .. }
                | HirOp::DefineField { name: idx, .. }
                | HirOp::DeleteField { name: idx, .. }
                | HirOp::SetName { name: idx, .. }
                | HirOp::GetRef { name: idx, .. }
                | HirOp::PutRef { name: idx, .. }
                | HirOp::ThrowConstAssign(idx)
                | HirOp::ThrowRedeclaration(idx) => {
                    if (idx as usize) >= f.constants.len() {
                        return Err(err(format!("constant {idx} out of bounds in {:?}", bb)));
                    }
                }
                HirOp::NewArray(r)
                | HirOp::Call { args: r, .. }
                | HirOp::CallMethod { args: r, .. }
                | HirOp::Construct { args: r, .. }
                | HirOp::EvalCall { args: r, .. }
                | HirOp::TemplateCall { args: r, .. } => check_range(r)?,
                HirOp::IterStart { iter, .. }
                | HirOp::IterStartAsync { iter, .. }
                | HirOp::IterNext { iter, .. }
                | HirOp::IterNextRaw { iter }
                | HirOp::IterResult { iter, .. }
                | HirOp::IterClose(iter)
                | HirOp::IterObject(iter)
                | HirOp::IterCallNext { iter, .. }
                | HirOp::IterCallReturn { iter, .. }
                | HirOp::IterCallReturnNoArg { iter, .. }
                | HirOp::IterCallThrow { iter, .. } => {
                    if iter.0 >= f.iter_vars {
                        return Err(err(format!(
                            "iter var {:?} out of bounds in {:?}",
                            iter, bb
                        )));
                    }
                }
                _ => {}
            }
        }

        // Check terminator targets & edge argument counts.
        let check_edge = |target: BlockId, args: VRegRange| -> Result<(), VerifyError> {
            check_range(args)?;
            if target.index() >= nblocks {
                return Err(err(format!(
                    "edge target {:?} out of bounds in {:?}",
                    target, bb
                )));
            }
            let expected = f.blocks[target.index()].params.len();
            if args.len as usize != expected {
                return Err(err(format!(
                    "edge {:?} -> {:?} passed {} args, target expects {}",
                    bb, target, args.len, expected
                )));
            }
            Ok(())
        };
        match block.term {
            HirTerminator::Goto { target, args } => check_edge(target, args)?,
            HirTerminator::Branch {
                then_block,
                then_args,
                else_block,
                else_args,
                ..
            } => {
                check_edge(then_block, then_args)?;
                check_edge(else_block, else_args)?;
            }
            HirTerminator::BranchNullish {
                nullish_block,
                nullish_args,
                non_nullish_block,
                non_nullish_args,
                ..
            } => {
                check_edge(nullish_block, nullish_args)?;
                check_edge(non_nullish_block, non_nullish_args)?;
            }
            HirTerminator::ForInNext {
                body_block,
                done_block,
                ..
            } => {
                if body_block.index() >= nblocks || done_block.index() >= nblocks {
                    return Err(err(format!("ForInNext target out of bounds in {:?}", bb)));
                }
                if f.blocks[body_block.index()].params.len() != 1 {
                    return Err(err(format!(
                        "ForInNext body {:?} must have 1 param",
                        body_block
                    )));
                }
                if !f.blocks[done_block.index()].params.is_empty() {
                    return Err(err(format!(
                        "ForInNext done {:?} must have 0 params",
                        done_block
                    )));
                }
            }
            HirTerminator::Gosub {
                target,
                ret_var,
                ret_block,
            } => {
                if target.index() >= nblocks || ret_block.index() >= nblocks {
                    return Err(err(format!("Gosub target out of bounds in {:?}", bb)));
                }
                if ret_var.0 >= f.ret_vars {
                    return Err(err(format!("Gosub ret_var {:?} out of bounds", ret_var)));
                }
            }
            HirTerminator::Ret { ret_var } => {
                if ret_var.0 >= f.ret_vars {
                    return Err(err(format!("Ret ret_var {:?} out of bounds", ret_var)));
                }
            }
            HirTerminator::ReturnDerived { this_local, .. } => {
                if usize::from(this_local) >= f.locals.len() {
                    return Err(err(format!(
                        "ReturnDerived local {this_local} out of bounds"
                    )));
                }
            }
            HirTerminator::ThrowConstAssign(idx) | HirTerminator::ThrowRedeclaration(idx) => {
                if (idx as usize) >= f.constants.len() {
                    return Err(err(format!("throw constant {idx} out of bounds")));
                }
            }
            HirTerminator::Return(_)
            | HirTerminator::Throw(_)
            | HirTerminator::ThrowDeleteSuper
            | HirTerminator::ThrowIteratorMissingThrow
            | HirTerminator::Unreachable => {}
        }
    }

    // 3. Check def-before-use on all reachable blocks (using simple immediate
    // dominator tree via Cooper-Harvey-Kennedy).
    let rpo = f.reachable_rpo();
    let mut rpo_num = vec![usize::MAX; nblocks];
    for (idx, &bb) in rpo.iter().enumerate() {
        rpo_num[bb.index()] = idx;
    }
    let mut preds: Vec<Vec<usize>> = vec![Vec::new(); rpo.len()];
    for (pi, &bb) in rpo.iter().enumerate() {
        let block = &f.blocks[bb.index()];
        block.term.for_each_succ(|s| {
            let si = rpo_num[s.index()];
            if si != usize::MAX {
                preds[si].push(pi);
            }
        });
        let mut r = block.region;
        while !r.is_none() {
            let reg = f.regions[r.index()];
            if let HirRegionKind::Catch { handler } = reg.kind {
                let si = rpo_num[handler.index()];
                if si != usize::MAX {
                    preds[si].push(pi);
                }
            }
            r = reg.parent;
        }
    }
    let mut idom = vec![usize::MAX; rpo.len()];
    idom[0] = 0;
    let intersect = |mut a: usize, mut b: usize, idom: &[usize]| -> usize {
        while a != b {
            while a > b {
                a = idom[a];
            }
            while b > a {
                b = idom[b];
            }
        }
        a
    };
    let mut changed = true;
    while changed {
        changed = false;
        for i in 1..rpo.len() {
            let mut new_idom = usize::MAX;
            for &p in &preds[i] {
                if idom[p] != usize::MAX {
                    new_idom = if new_idom == usize::MAX {
                        p
                    } else {
                        intersect(p, new_idom, &idom)
                    };
                }
            }
            if new_idom != usize::MAX && idom[i] != new_idom {
                idom[i] = new_idom;
                changed = true;
            }
        }
    }
    let dominates = |def_rpo: usize, mut use_rpo: usize| -> bool {
        if def_rpo == usize::MAX || use_rpo == usize::MAX {
            return false;
        }
        loop {
            if use_rpo == def_rpo {
                return true;
            }
            if use_rpo == 0 || idom[use_rpo] == usize::MAX {
                return false;
            }
            use_rpo = idom[use_rpo];
        }
    };

    for (use_rpo, &bb) in rpo.iter().enumerate() {
        let block = &f.blocks[bb.index()];
        let check_use = |v: VReg, use_pos: u32| -> Result<(), VerifyError> {
            if !v.is_some() || v.index() >= nvregs {
                return Err(err(format!("use of invalid VReg {:?} in {:?}", v, bb)));
            }
            let Some(def_bb) = def_block[v.index()] else {
                return Err(err(format!("use of undefined VReg {:?} in {:?}", v, bb)));
            };
            if def_bb == bb {
                if def_pos[v.index()] >= use_pos {
                    return Err(err(format!(
                        "VReg {:?} used before definition in {:?}",
                        v, bb
                    )));
                }
                return Ok(());
            }
            let def_rpo = rpo_num[def_bb.index()];
            if !dominates(def_rpo, use_rpo) {
                return Err(err(format!(
                    "VReg {:?} defined in {:?} does not dominate use in {:?}",
                    v, def_bb, bb
                )));
            }
            Ok(())
        };

        for (ii, insn) in block.ops.iter().enumerate() {
            let use_pos = (ii as u32) + 1;
            let mut failed = None;
            insn.op.for_each_use(&f.arg_pool, &f.cold, |v| {
                if failed.is_none()
                    && let Err(e) = check_use(v, use_pos)
                {
                    failed = Some(e);
                }
            });
            if let Some(e) = failed {
                return Err(e);
            }
        }
        let term_pos = (block.ops.len() as u32) + 1;
        let mut failed = None;
        block.term.for_each_use(&f.arg_pool, |v| {
            if failed.is_none()
                && let Err(e) = check_use(v, term_pos)
            {
                failed = Some(e);
            }
        });
        if let Some(e) = failed {
            return Err(e);
        }
    }

    let _ = RegionId::NONE;
    Ok(())
}
