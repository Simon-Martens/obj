//! Apply the shared plan across file segments, batching each leaf's remaining candidates.
use super::{
    execute::SegmentHits,
    merge,
    plan::{self, Instruction, PlannedTerm},
};
use crate::{
    Error, ExecuteError, FileCollection, FileLoader, Query, QuerySummary, Term,
    diagnostics::SortRoute, ingestion::FileHit, storage::Slots,
};
use std::sync::Arc;

impl<L: FileLoader> FileCollection<L> {
    /// Execute an owned query, or reuse an Arc<Query> across searches. Hits arrive in page order.
    pub async fn execute<'a, E>(
        &'a self,
        query: impl Into<Arc<Query<'static>>>,
        mut emit: impl FnMut(FileHit<'a>) -> Result<(), E>,
    ) -> Result<QuerySummary, ExecuteError<E>> {
        let query = query.into();
        let mut leaves = Vec::new();
        let bindings = plan::bind_with(&query, |term| leaves.push(term))?;
        let plan = plan::plan_indexes(&self.indexes, self.segments.len(), &query, &bindings)?;
        let hits = self.select_files(&query, &plan, &leaves).await?;
        let total: u64 = hits.iter().map(|h| h.slots.len()).sum();
        let start = query.offset.min(total) as usize;
        let count = query.limit.unwrap_or(total).min(total - start as u64) as usize;
        if count > 0 {
            let mut deliver = |i| emit(self.catalog.hit(i)).map_err(ExecuteError::Callback);
            match plan.sort {
                SortRoute::InputOrder => {
                    for i in super::execute::input_order(&hits).skip(start).take(count) {
                        deliver(i)?;
                    }
                }
                SortRoute::Indexed { index } => {
                    let sort = query.sort.as_ref().unwrap();
                    for (pos, i) in
                        merge::indexed_order(&self.indexes[index], hits, sort.direction)?
                            .take(start + count)
                            .enumerate()
                    {
                        let i = i?;
                        if pos >= start {
                            deliver(i)?;
                        }
                    }
                }
                SortRoute::Computed => {
                    let ordinals = super::execute::input_order(&hits).collect();
                    let ordered = self
                        .sort_files(query.sort.clone().unwrap(), ordinals)
                        .await?;
                    for i in ordered.skip(start).take(count) {
                        deliver(i)?;
                    }
                }
            }
        }
        Ok(QuerySummary {
            total,
            emitted: count as u64,
        })
    }

    async fn select_files(
        &self,
        query: &Arc<Query<'static>>,
        plan: &plan::Plan<'_>,
        leaves: &[&Term<'static>],
    ) -> Result<Vec<SegmentHits>, Error> {
        let mut hits: Vec<_> = self
            .segments
            .iter()
            .map(|&segment| SegmentHits {
                segment,
                slots: Slots::all(segment.count()),
            })
            .collect();
        let mut saved = Vec::new();
        for op in plan.program {
            match *op {
                Instruction::Save => {
                    saved.push(hits.iter().map(|h| h.slots.clone()).collect::<Vec<_>>())
                }
                Instruction::Complement => {
                    let input = saved.pop().expect("balanced filter");
                    for (mut slots, hit) in input.into_iter().zip(&mut hits) {
                        slots.subtract(&hit.slots);
                        hit.slots = slots;
                    }
                }
                Instruction::Leaf(i) => {
                    self.file_leaf(query, leaves[i], &plan.terms[i], &mut hits)
                        .await?
                }
            }
        }
        Ok(hits)
    }

    async fn file_leaf(
        &self,
        query: &Arc<Query<'static>>,
        leaf: &Term<'static>,
        term: &PlannedTerm<'_>,
        hits: &mut [SegmentHits],
    ) -> Result<(), Error> {
        let mut ordinals = Vec::new();
        for hit in hits.iter_mut().filter(|h| !h.slots.is_empty()) {
            let segment = hit.segment.index() as usize;
            if let Ok((index, prepared)) = &term.access
                && segment < self.indexes[*index].info.covered_segments as usize
            {
                let slots = (prepared.lookup)(segment)?
                    .ok_or_else(|| Error::Storage("missing covered segment".into()))?;
                hit.slots.intersect(&slots);
                if prepared.check.is_none() {
                    continue;
                }
            }
            ordinals.extend(hit.slots.iter().map(|slot| hit.segment.ordinal(slot)));
            hit.slots = Slots::default();
        }
        if !ordinals.is_empty() {
            let width = self.segments[0].count() as usize;
            for i in self
                .verify_files(query.clone(), leaf.clone(), ordinals)
                .await?
            {
                hits[i / width].slots.insert((i % width) as u32);
            }
        }
        Ok(())
    }
}
