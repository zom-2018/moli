//! Host contract for deciding a pending Page's exact lifecycle target.
//!
//! This module contains only the data and callback crossing the
//! renderer boundary. Snapshot capture, callback isolation, scheduler gates,
//! and successor navigation stay in `owner::lifecycle_decision`.

use super::document_lifecycle::RendererDocumentLifecycleIdentity;
use crate::PageVmInitStage;
use url::Url;

/// Immutable facts for the exact Document that reached a requested
/// page-creation lifecycle target.
///
/// This snapshot is intentionally narrow. In particular, producing it does
/// not capture the whole Page VM state or advance lifecycle execution.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RendererLifecycleSnapshot {
    pub stage: PageVmInitStage,
    pub document: RendererDocumentLifecycleIdentity,
    pub requested_url: Url,
    pub final_url: Url,
    pub status: u16,
    /// Delay of the top-level `<meta http-equiv="refresh">` that this Document
    /// has declared and will navigate with, if any. The delay runs from its
    /// declaration, so it bounds how long a successor can take to start.
    pub top_level_meta_refresh_delay_ms: Option<u32>,
}

/// Decision made synchronously when page creation reaches its exact lifecycle
/// target.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RendererLifecycleDecision {
    /// Accept the Page at the lifecycle target and let page creation reply.
    Finish,
    /// Observe one cross-Document navigation within the supplied grace
    /// period, then follow its successor to the same lifecycle target before
    /// page creation replies.
    FollowNextDocument { navigation_grace_ms: u64 },
    /// Observe one cross-Document navigation within the supplied grace
    /// period and follow it to the same lifecycle target. If no successor
    /// starts in time, accept the current Document instead of failing page
    /// creation. A per-document decider is consulted about the successor too.
    FollowNextDocumentOrFinish { navigation_grace_ms: u64 },
}

type DecideOnce = dyn FnOnce(RendererLifecycleSnapshot) -> anyhow::Result<RendererLifecycleDecision>
    + Send
    + 'static;
type DecidePerDocument = dyn FnMut(RendererLifecycleSnapshot) -> anyhow::Result<RendererLifecycleDecision>
    + Send
    + 'static;

enum DeciderCallback {
    Once(Box<DecideOnce>),
    PerDocument(Box<DecidePerDocument>),
}

/// Synchronous policy decider for a page-creation lifecycle target.
///
/// The renderer invokes this decider in the owner turn that observes the target,
/// after lifecycle output has been settled and before another Page turn can
/// run. The callback must only inspect the supplied snapshot and return
/// promptly. It must not block, await, or call back into this renderer owner;
/// doing so would stall or deadlock the owner lane.
pub struct RendererLifecycleDecider {
    callback: DeciderCallback,
}

impl RendererLifecycleDecider {
    /// A one-shot policy for the first Document that reaches the target.
    pub fn new<F>(callback: F) -> Self
    where
        F: FnOnce(RendererLifecycleSnapshot) -> anyhow::Result<RendererLifecycleDecision>
            + Send
            + 'static,
    {
        Self {
            callback: DeciderCallback::Once(Box::new(callback)),
        }
    }

    /// A policy that is also consulted about each successor reached after
    /// `FollowNextDocumentOrFinish`. It must bound the length of that chain.
    pub fn per_document<F>(callback: F) -> Self
    where
        F: FnMut(RendererLifecycleSnapshot) -> anyhow::Result<RendererLifecycleDecision>
            + Send
            + 'static,
    {
        Self {
            callback: DeciderCallback::PerDocument(Box::new(callback)),
        }
    }

    /// Returns the decision and, for a per-document policy, the decider to
    /// consult about a successor.
    pub(super) fn decide(
        self,
        snapshot: RendererLifecycleSnapshot,
    ) -> anyhow::Result<(RendererLifecycleDecision, Option<Self>)> {
        match self.callback {
            DeciderCallback::Once(callback) => Ok((callback(snapshot)?, None)),
            DeciderCallback::PerDocument(mut callback) => {
                let decision = callback(snapshot)?;
                let successor = Self {
                    callback: DeciderCallback::PerDocument(callback),
                };
                Ok((decision, Some(successor)))
            }
        }
    }
}

impl std::fmt::Debug for RendererLifecycleDecider {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RendererLifecycleDecider")
            .finish_non_exhaustive()
    }
}

pub(super) struct PendingLifecycleDecision {
    target_stage: PageVmInitStage,
    decider: RendererLifecycleDecider,
    /// Only the first target Document is held by a page-creation gate; a
    /// successor is decided in the turn that completes its navigation.
    gated: bool,
}

impl PendingLifecycleDecision {
    pub(super) fn new(target_stage: PageVmInitStage, decider: RendererLifecycleDecider) -> Self {
        Self {
            target_stage,
            decider,
            gated: true,
        }
    }

    pub(super) fn for_successor(
        target_stage: PageVmInitStage,
        decider: RendererLifecycleDecider,
    ) -> Self {
        Self {
            target_stage,
            decider,
            gated: false,
        }
    }

    pub(super) fn into_parts(self) -> (PageVmInitStage, RendererLifecycleDecider, bool) {
        (self.target_stage, self.decider, self.gated)
    }
}
