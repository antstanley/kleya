//! `kleya space recover <name> --shared`: replace the roots of the shared slices that fail.

use super::{count_files, list_lost_files, short_endpoint, utc_minute};
use crate::{
    output,
    space::{
        confirm_on_terminal, map_space_err, mint_worker_authority,
        owner::{overtaken, unexpected, CurrentAccess, Owner},
        parse_ws_name,
    },
};
use kleya_core::{Error, ParsedConfig, Result};
use space_core::{
    limits::ACCESS_ATTEMPTS_MAX,
    model::{
        root_plans_digest,
        worker::{PlanSource, WorkerRequest, WorkerResponse},
        Blake3Digest, NamedRootMark, RootMarks, RootPlan,
    },
};
use tokio_util::sync::CancellationToken;

/// Workspace that the lock names. The grant itself is not limited to workspaces.
const LOCK_NAME: &str = "roots";

/// Options of `kleya space recover <name> --shared`.
#[derive(Debug, Clone, Copy)]
pub(in crate::space) struct RootOptions {
    marks: RootMarks,
    accept_loss: bool,
}

impl RootOptions {
    pub(in crate::space) fn new(given: &[NamedRootMark], accept_loss: bool) -> Result<Self> {
        let mut marks = RootMarks::default();
        for named in given {
            if marks.get(named.slice).is_some() {
                return Err(Error::ConfigInvalid {
                    reason: format!("--mark is given twice for '{}'", named.slice),
                });
            }
            marks.set(named.slice, Some(named.mark));
        }
        assert_eq!(marks.named().count(), given.len());
        Ok(Self { marks, accept_loss })
    }
}

/// Ask for the plans, or with `apply` for the repair that the operator confirmed.
fn request(
    owner: &Owner,
    current: CurrentAccess,
    options: RootOptions,
    apply: Option<Blake3Digest>,
) -> Result<WorkerRequest> {
    // A new grant for each run: the operator may take longer to answer than one lasts.
    let lock_name = parse_ws_name(LOCK_NAME)?;
    let signer = &owner.root.signer;
    let authority = mint_worker_authority(signer, &current.state, lock_name, Vec::new())?;
    Ok(WorkerRequest::RecoverRoots {
        config: Box::new(owner.config.clone()),
        subkeys: Box::new(current.subkeys),
        authority: Box::new(authority),
        marks: options.marks,
        accept_loss: options.accept_loss,
        apply,
    })
}

/// As with a lease, only the plans that the operator has seen are carried out.
pub(in crate::space) async fn run_recover_shared(
    cfg: &ParsedConfig,
    name: &str,
    options: RootOptions,
    cancel: &CancellationToken,
) -> Result<i32> {
    let mut owner = Owner::open(cfg, name)?;
    for _ in 0..ACCESS_ATTEMPTS_MAX {
        if let Some(code) = repair(&mut owner, name, options, cancel).await? {
            return Ok(code);
        }
    }
    Err(overtaken())
}

/// One plan, question and repair. Returns nothing if the access record changed meanwhile.
async fn repair(
    owner: &mut Owner,
    name: &str,
    options: RootOptions,
    cancel: &CancellationToken,
) -> Result<Option<i32>> {
    let build = |owner: &Owner, current| request(owner, current, options, None);
    let plans = match owner.ask(build, cancel).await? {
        WorkerResponse::Ok => return roots_pass(name).map(Some),
        WorkerResponse::RecoverRootsPlan { roots } if are_plausible(&roots) => roots,
        _ => return Err(unexpected("recover")),
    };
    let findings: Vec<String> = plans.iter().flat_map(describe).collect();
    if plans.iter().any(|plan| plan.source == PlanSource::None) {
        findings.iter().try_for_each(output::line)?;
        output::line(format_args!(
            "not every slice of Space '{name}' has a complete snapshot left; nothing changed"
        ))?;
        output::hint(
            "Mount the Space on a host that still has the data, which repairs the roots by \
             itself, or add --accept-loss to restore the rest.",
        );
        return Ok(Some(1));
    }
    findings.iter().for_each(output::hint);
    confirm_on_terminal(describe_question(&plans, name), cancel).await?;

    let current = owner.current(cancel).await?;
    let confirmed = root_plans_digest(&plans).map_err(map_space_err)?;
    let request = request(owner, current, options, Some(confirmed))?;
    match owner.invoke(&request, Some(cancel)).await? {
        WorkerResponse::Ok => roots_pass(name).map(Some),
        WorkerResponse::AccessChanged { .. } => Ok(None),
        WorkerResponse::RootsRecovered { roots } if is_answer(&roots, &plans) => {
            for written in roots.named() {
                output::line(format_args!(
                    "recovered root '{}' of Space '{name}' seq={} root_snapshot={}",
                    written.slice, written.mark.seq, written.mark.root_snapshot
                ))?;
            }
            Ok(Some(0))
        }
        _ => Err(unexpected("recover")),
    }
}

fn roots_pass(name: &str) -> Result<i32> {
    output::line(format_args!(
        "the roots of Space '{name}' pass; nothing changed"
    ))?;
    Ok(0)
}

/// Whether there is one plan at most for each slice, in order, and each keeps to its limits.
fn are_plausible(plans: &[RootPlan]) -> bool {
    let in_order = plans.windows(2).all(|pair| pair[0].slice < pair[1].slice);
    !plans.is_empty() && in_order && plans.iter().all(RootPlan::is_plausible)
}

/// Whether the worker wrote the roots that were planned, and no others.
fn is_answer(roots: &RootMarks, plans: &[RootPlan]) -> bool {
    let written = roots.named().map(|written| written.slice);
    written.eq(plans.iter().map(|plan| plan.slice))
}

/// Why a root fails, what is lost, and what would take its place.
fn describe(plan: &RootPlan) -> Vec<String> {
    let mut lines = vec![format!(
        "root '{}' fails: {}",
        plan.slice,
        plan.reason.as_str()
    )];
    if plan.mark.is_none() {
        lines.push("  no mark is known here, so a newer root may have existed".into());
    }
    if plan.loses() {
        let from = "a snapshot of it".to_owned();
        lines.extend(list_lost_files(
            plan.lost_files_total,
            &plan.lost_files,
            &from,
        ));
        if plan.lost_parts > 0 {
            lines.push(format!(
                "  and all files that {} of its listing named",
                count_parts(plan.lost_parts)
            ));
        }
    }
    if let Some(newer) = &plan.newer {
        lines.push(format!(
            "a newer complete snapshot exists: {} (seq {}, written by {})",
            utc_minute(Some(newer.created_at)),
            newer.mark.seq,
            short_endpoint(&newer.author)
        ));
        let named = NamedRootMark {
            slice: plan.slice,
            mark: newer.mark,
        };
        lines.push(format!("  to use it, answer no and add --mark {named}"));
    }
    lines.extend(describe_base(plan));
    lines
}

/// What the new root would name. Nothing if there is no new root.
fn describe_base(plan: &RootPlan) -> Option<String> {
    match (plan.source, plan.base_seq, &plan.base_author) {
        (PlanSource::None, ..) => None,
        (_, Some(seq), Some(author)) => Some(format!(
            "the new root '{}' would name the snapshot of {} (seq {seq}, written by {})",
            plan.slice,
            utc_minute(plan.base_created_at),
            short_endpoint(author)
        )),
        _ => Some(format!("the new root '{}' would be empty", plan.slice)),
    }
}

fn count_parts(count: u64) -> String {
    let noun = if count == 1 { "part" } else { "parts" };
    format!("{count} {noun}")
}

/// The question to which only a clear yes lets the worker write.
fn describe_question(plans: &[RootPlan], space: &str) -> String {
    // Files that only a snapshot lacks which is not restored are lost in any case.
    let restored = plans.iter();
    let restored = restored.filter(|plan| plan.loses() && plan.lost_from == plan.base_snapshot);
    let (files, parts) = restored.fold((0_u64, 0_u64), |(files, parts), plan| {
        (
            files.saturating_add(plan.lost_files_total),
            parts.saturating_add(plan.lost_parts),
        )
    });
    let without = match (files, parts) {
        (0, 0) => String::new(),
        (files, 0) => format!(" without {}", count_files(files)),
        (0, parts) => format!(" without {} of a listing", count_parts(parts)),
        (files, parts) => format!(
            " without {} and {} of a listing",
            count_files(files),
            count_parts(parts)
        ),
    };
    format!(
        "recover the shared data of Space '{space}'{without}? \
         Changes that these snapshots lack are not kept."
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use space_core::model::{
        IrohEndpointId, NewerRoot, RootFailureReason, RootMark, SharedSlice, SharedSlice::Coord,
        SharedSlice::UnionCas,
    };

    fn mark(seq: u64) -> RootMark {
        RootMark {
            seq,
            updated_at: 1_760_000_001,
            root_snapshot: Blake3Digest::from_bytes([3; 32]),
        }
    }

    fn plan(slice: SharedSlice) -> RootPlan {
        RootPlan {
            slice,
            reason: RootFailureReason::Incomplete,
            source: PlanSource::Other,
            mark: Some(mark(7)),
            base_snapshot: Some(Blake3Digest::from_bytes([1; 32])),
            base_seq: Some(6),
            base_created_at: Some(1_760_000_000),
            base_author: Some(IrohEndpointId::from_bytes([0x3f; 32])),
            newer: None,
            lost_from: Some(Blake3Digest::from_bytes([2; 32])),
            lost_files: vec!["artifacts/report".into(), "repo/\u{1b}[2J".into()],
            lost_files_total: 2,
            lost_parts: 0,
            lost_digest: Some(Blake3Digest::from_bytes([9; 32])),
            root_etag: Some("\"e\"".into()),
        }
    }

    #[test]
    fn a_plan_is_shown_in_full_before_the_question() {
        let mut plan = plan(UnionCas);
        assert_eq!(
            describe(&plan),
            [
                "root 'union-cas' fails: incomplete",
                "2 files are lost from a snapshot of it:",
                "  artifacts/report",
                // Escaped when it is printed.
                "  repo/\u{1b}[2J",
                "the new root 'union-cas' would name the snapshot of 2025-10-09 08:53 UTC \
                 (seq 6, written by 3f3f…3f)",
            ]
        );
        plan.lost_files_total = 3;
        plan.lost_parts = 1;
        plan.mark = None;
        plan.newer = Some(NewerRoot {
            created_at: 1_760_000_000,
            author: IrohEndpointId::from_bytes([0xab; 32]),
            mark: mark(9),
        });
        let shown = describe(&plan).join("\n") + "\n";
        let printed = format!("add --mark union-cas:{}\n", mark(9));
        for part in [
            "\n  no mark is known here, so a newer root may have existed\n",
            "\n  and 1 more\n",
            "\n  and all files that 1 part of its listing named\n",
            "(seq 9, written by abab…ab)\n",
            &printed,
        ] {
            assert!(shown.contains(part), "{part:?} is not in {shown}");
        }
    }

    #[test]
    fn a_slice_without_a_snapshot_is_empty_or_stays_as_it_is() {
        let mut plan = plan(Coord);
        (plan.base_snapshot, plan.base_seq, plan.base_author) = (None, None, None);
        plan.source = PlanSource::Empty;
        let last = describe(&plan).pop().unwrap();
        assert_eq!(last, "the new root 'coord' would be empty");
        plan.source = PlanSource::None;
        assert!(!describe(&plan).pop().unwrap().contains("new root"));
    }

    #[test]
    fn the_question_counts_what_the_restored_snapshots_lack() {
        let mut plans = [plan(UnionCas), plan(Coord)];
        let question = describe_question(&plans, "work");
        assert_eq!(
            question,
            "recover the shared data of Space 'work'? \
             Changes that these snapshots lack are not kept."
        );
        plans[0].lost_from = plans[0].base_snapshot;
        let question = describe_question(&plans, "work");
        assert!(question.contains("'work' without 2 files?"), "{question}");
        plans[1].lost_from = plans[1].base_snapshot;
        plans[1].lost_parts = 2;
        let question = describe_question(&plans, "work");
        let without = "without 4 files and 2 parts of a listing?";
        assert!(question.contains(without), "{question}");
    }

    #[test]
    fn an_answer_has_each_slice_once_and_in_order() {
        assert!(are_plausible(&[plan(UnionCas), plan(Coord)]));
        assert!(are_plausible(&[plan(Coord)]));
        assert!(!are_plausible(&[]));
        assert!(!are_plausible(&[plan(Coord), plan(UnionCas)]));
        assert!(!are_plausible(&[plan(Coord), plan(Coord)]));
        let mut baseless = plan(Coord);
        baseless.base_snapshot = None;
        assert!(!are_plausible(&[baseless]));

        let mut written = RootMarks::default();
        written.set(Coord, Some(mark(8)));
        assert!(is_answer(&written, &[plan(Coord)]));
        assert!(!is_answer(&written, &[plan(UnionCas)]));
        assert!(!is_answer(&written, &[plan(UnionCas), plan(Coord)]));
    }

    #[test]
    fn each_slice_has_one_mark_at_most() {
        let named = |slice, seq| NamedRootMark {
            slice,
            mark: mark(seq),
        };
        let both = RootOptions::new(&[named(Coord, 3), named(UnionCas, 4)], false).unwrap();
        assert_eq!(both.marks.get(UnionCas), Some(mark(4)));
        assert_eq!(both.marks.get(Coord), Some(mark(3)));
        let twice = RootOptions::new(&[named(Coord, 3), named(Coord, 4)], false);
        assert!(matches!(twice, Err(Error::ConfigInvalid { .. })));
    }
}
