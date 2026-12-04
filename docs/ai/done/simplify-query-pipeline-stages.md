# Task: Simplify Query Pipeline Stages (Unified Boolean IR & File Sort/Delivery Plan)

- **Task ID:** `simplify-query-pipeline-stages`
- **Target Integration Branch:** `integration/simplify-query-pipeline-stages`
- **Target Integration Worktree:** `../obj-integration-simplify-query-pipeline-stages`
- **Base Commit:** `573d11c6d8` (`main`) *(or `main` after `remove-legacy-btree-backends` merges — both tasks touch disjoint modules!)*
- **Status:** Exhaustive implementation blueprint — all decisions locked, pending explicit user authorization
- **Affected Crates:** `obj-core`
- **Format Change:** **None.** Zero changes to any persisted binary format or public API type (`SortRoute`, `Explanation`, `AccessRoute`, `Query`, `FileQuery`, `CollectionQuery` stay 100% unchanged).

> **Strict Instructions for the Implementing Agent:**
> - Follow `docs/ai/README.md`, `docs/human/coding_style.md`, and `docs/human/TIGER_STYLE.md`.
> - Work only in `../obj-integration-simplify-query-pipeline-stages` on branch `integration/simplify-query-pipeline-stages`. Never commit or push to `main`. Never write to `docs/human/`.
> - **Do not change public API signatures or `diagnostics::SortRoute` / `Explanation` outputs.** This is an internal pipeline simplification with 100% behavioral and diagnostic parity.
> - **Do not improvise or redesign.** Every struct name, enum variant, method signature, and invariant is specified below. Implement **Steps 1 through 6 in exact order**.
> - Keep every production function `<= 70` lines and every line `<= 100` columns. Add doc comments (`///`) to every new struct and enum. Put all tests in dedicated `.test.rs` files.
> - Do **not** add any `unsafe` blocks anywhere.
> - Run all shell validation commands with `set -euo pipefail`.

---

## 1. Problem, Goal & Locked Decisions

Two areas of `crates/core/src/query/` have accumulated avoidable duplication and late overrides:

1. **Duplicate Boolean filter representations (`plan.rs` vs. `file_filter.rs`):**
   - `plan.rs` compiles `Query::terms` into a De Morgan stack bytecode (`Instruction::{Leaf, Save, Complement}`) used by resident `Collection::select` (`execute.rs`), `derive_sort_bounds` (`plan.rs`), and `positive_conjunction` (`file_filter.rs`).
   - `file_filter.rs` ignores `plan.program` and re-compiles the exact same `Query::terms` into a **second** AST (`Expr::{All, Any, Not, Leaf}`) to compute three-valued `(certain, possible)` bounds and candidate verification.
2. **Scattered sort overrides & 9–10 argument orchestration in `query/files.rs`:**
   - `select_sections` and `select_page` re-derive `forward_computed` (`resolve_forward_sorts`) and `order.is_some()` in two separate places to override `SortRoute`, while `SortRoute::Metadata` duplicates `forward_computed_page` (using full `O(N log N)` sort instead of bounded `select_nth_unstable_by`).
   - Five functions in `query/files.rs` (`execute_sections_with_relations`, `deliver_sections`, `deliver_raw_page`, `indexed_prefix_page`, `metadata_page`) carry `#[allow(clippy::too_many_arguments)]` (8–10 args each) because request, page-window, and delivery stage state are passed as loose parameters.

### Locked Decisions (Do Not Reopen)

1. **One shared `plan::FilterExpr` IR (delete `Instruction` and `file_filter::Expr`):**
   - Compile `Query::terms` **once** during `plan::bind_terms` into `pub(super) enum FilterExpr { All(Vec<Self>), Any(Vec<Self>), Not(Box<Self>), Leaf(usize) }`, flattening nested `Term::And` into the enclosing `All`.
   - Delete `plan::Instruction`, `Bindings::program`, `Plan::program`, `file_filter::Expr`, `Expr::conjunction`, and `Expr::compile`.
   - Keep `relation.rs::visit_leaves` / `query_leaves` untouched (it operates on raw `&Term` AST nodes before binding to split relation hops).
2. **Exact diagnostic trace parity in `execute.rs`:**
   - Resident `Collection::select` evaluates `plan.expr` recursively via `eval_expr` using the exact same De Morgan `Any` short-circuiting (`remaining` starts as `input`; each branch evaluates on `remaining` and subtracts its hits from `remaining`; final result is `input - remaining`). Every `SegmentObservation` (`term_index`, `input_slots`, `output_slots`, `skipped`) stays 100% identical.
3. **Keep public `diagnostics::SortRoute` unchanged; add internal `FileSortPlan<'a>` in `files.rs`:**
   - Resolve `FileSortPlan` **once** inside `select_sections` from `(route, &query.sort, order)` and thread it through `scan_order`, `retain_strategy`, and `select_page` — zero repeated `resolve_forward_sorts` calls or `forward_computed`/`skip_sort_scan` booleans.
   - Collapse `SortRoute::Metadata` and `forward_computed` into a single `FileSortPlan::InMemoryKeys(Vec<ForwardSortSource<'a>>)` using bounded `select_nth_unstable_by` selection (`in_memory_sort_page`), eliminating the duplicated full sort in `metadata_page`.
   - Keep `SortRoute::MetadataPrefix` as `FileSortPlan::MetadataPrefix { prefix }` (so non-tied rows never touch secondary columns).
4. **Replace all 5 `#[allow(clippy::too_many_arguments)]` functions in `query/files.rs` with typed stage structs:**
   - `pub(super) struct SectionRequest<'a>` (query + delivery + evidence + raw + cancel)
   - `struct PageWindow { total: u64, start: usize, count: usize }`
   - `struct DeliveryStage<'a>` (started + delivery + internal + prepared + raw_evidence + relations + cancel)
   - Zero `#[allow(clippy::too_many_arguments)]` left in `query/files.rs`!

---

## 2. Exact Step-by-Step Implementation Plan

### Step 1: Replace `Instruction` with `FilterExpr` in `crates/core/src/query/plan.rs`

1. **Define `FilterExpr` in `crates/core/src/query/plan.rs`** (replacing `enum Instruction`):
   ```rust
   /// Compiled Boolean filter tree shared by planning, resident execution, and file bounds.
   /// Nested `Term::And` nodes are flattened into their enclosing `All`.
   #[derive(Clone, Debug)]
   pub(super) enum FilterExpr {
       All(Vec<Self>),
       Any(Vec<Self>),
       Not(Box<Self>),
       Leaf(usize),
   }

   impl FilterExpr {
       /// True when the root expression is a flat conjunction of positive leaves (no `Not`/`Any`).
       #[cfg(feature = "file-ingestion")]
       pub(super) fn is_positive_conjunction(&self) -> bool {
           matches!(self, Self::All(nodes) if nodes.iter().all(|n| matches!(n, Self::Leaf(_))))
       }
   }
   ```
   *(Move the three evaluation helpers from `file_filter.rs` right onto `impl FilterExpr` under `#[cfg(feature = "file-ingestion")]`: `pub(super) fn bounds(&self, evidence: &[super::file_filter::Evidence], count: u32) -> (crate::storage::Slots, crate::storage::Slots)`, `pub(super) fn eval_partial(&self, check: &mut impl FnMut(usize) -> Result<Option<bool>, Error>) -> Result<Option<bool>, Error>`, and `pub(super) fn matches(&self, check: &mut impl FnMut(usize) -> Result<bool, Error>) -> Result<bool, Error>` — copy their exact existing bodies from `file_filter.rs:81-177` without changing a single branch!)*

2. **Update `Bindings<'a>` and `Plan<'query>` in `plan.rs`:**
   - Replace `program: Vec<Instruction>` on `Bindings` with `pub(super) expr: FilterExpr` (implement `Default` manually or initialize `expr: FilterExpr::All(Vec::new())` inside `bind_terms`).
   - Replace `pub(super) program: &'query [Instruction]` on `Plan<'query>` with `pub(super) expr: &'query FilterExpr`.
   - Update `bind_terms` + `Bindings::compile_conjunction` + `Bindings::compile_node`:
     ```rust
     pub(super) fn bind_terms<'a>(
         terms: &'a [super::Term<'_>],
         file: bool,
         now: i128,
     ) -> Result<Bindings<'a>, Error> {
         let mut bindings = Bindings {
             #[cfg(feature = "file-ingestion")]
             has_macros: false,
             #[cfg(feature = "file-ingestion")]
             now,
             terms: Vec::new(),
             expr: FilterExpr::All(Vec::new()),
         };
         let mut root = Vec::with_capacity(terms.len());
         bindings.compile_conjunction(terms, 0, file, now, &mut root)?;
         bindings.expr = FilterExpr::All(root);
         Ok(bindings)
     }
     ```
     Where `compile_conjunction` flattens nested `Term::And`:
     ```rust
     fn compile_conjunction<'q>(
         &mut self,
         terms: &'a [super::Term<'q>],
         depth: usize,
         file: bool,
         now: i128,
         out: &mut Vec<FilterExpr>,
     ) -> Result<(), Error> {
         for term in terms {
             if let super::Term::And(nodes) = term {
                 if depth > super::FILTER_DEPTH_MAX {
                     return Err(Error::InvalidPredicate("filter nested too deeply"));
                 }
                 self.compile_conjunction(nodes, depth + 1, file, now, out)?;
             } else {
                 out.push(self.compile_node(term, depth, file, now)?);
             }
         }
         Ok(())
     }
     ```
     And `compile_node`:
     ```rust
     fn compile_node<'q>(
         &mut self,
         term: &'a super::Term<'q>,
         depth: usize,
         file: bool,
         now: i128,
     ) -> Result<FilterExpr, Error> {
         if depth > super::FILTER_DEPTH_MAX {
             return Err(Error::InvalidPredicate("filter nested too deeply"));
         }
         use super::Term;
         match term {
             Term::And(nodes) => {
                 let mut flat = Vec::with_capacity(nodes.len());
                 self.compile_conjunction(nodes, depth + 1, file, now, &mut flat)?;
                 Ok(FilterExpr::All(flat))
             }
             Term::Not(node) => Ok(FilterExpr::Not(Box::new(
                 self.compile_node(node, depth + 1, file, now)?,
             ))),
             Term::Or(nodes) => {
                 let mut branches = Vec::with_capacity(nodes.len());
                 for node in nodes {
                     branches.push(self.compile_node(node, depth + 1, file, now)?);
                 }
                 Ok(FilterExpr::Any(branches))
             }
             _ => {
                 if !file
                     && let Term::Predicate { path, operand, .. }
                     | Term::ModifiedPredicate { path, operand, .. } = term
                     && (path.metadata().is_some()
                         || matches!(operand, super::Operand::Field(t) if t.metadata().is_some()))
                 {
                     return Err(FILE_REQUIRED);
                 }
                 #[cfg(feature = "file-ingestion")]
                 {
                     self.has_macros |= matches!(
                         term,
                         Term::Predicate {
                             operand: super::Operand::Literal(crate::Literal::TemporalMacro(_)),
                             ..
                         }
                     );
                 }
                 let idx = self.terms.len();
                 self.terms.push(BoundTerm::bind_with(term, now)?);
                 Ok(FilterExpr::Leaf(idx))
             }
         }
     }
     ```
     *(Verify depth check parity: previously `compile` checked `if depth > FILTER_DEPTH_MAX` on every call including `Term::And` at `depth + 1`. Checking `if depth > super::FILTER_DEPTH_MAX` in both `compile_conjunction` on `Term::And` and at the top of `compile_node` matches exact nesting limits!)*

3. **Simplify `derive_sort_bounds` in `plan.rs`:**
   ```rust
   /// Only top-level conjunctive leaves imply a valid bound on the sorted index.
   fn derive_sort_bounds(
       sort: SortRoute,
       terms: &[PlannedTerm<'_>],
       expr: &FilterExpr,
   ) -> SortBounds {
       let (SortRoute::Indexed { index } | SortRoute::IndexedPrefix { index }) = sort else {
           return SortBounds::Unbounded;
       };
       let FilterExpr::All(nodes) = expr else {
           return SortBounds::Unbounded;
       };
       let mut bounds = SortBounds::Unbounded;
       for node in nodes {
           if let FilterExpr::Leaf(leaf) = *node
               && let Some(term_bounds) = terms[leaf].sort_bounds(index)
           {
               bounds = bounds.intersect(term_bounds);
           }
       }
       bounds
   }
   ```
   Update `plan_indexes` to pass `&bindings.expr` to `derive_sort_bounds` and store `expr: &bindings.expr` on `Plan`.

---

### Step 2: Update Resident Execution (`crates/core/src/query/execute.rs`) to Evaluate `FilterExpr`

1. Update imports in `crates/core/src/query/execute.rs`: replace `Instruction` with `FilterExpr`.
2. Replace the stack-VM loop in `Collection::select` with `eval_expr`:
   ```rust
   pub(super) fn select(
       &self,
       cancel: &crate::CancelToken,
       plan: &Plan<'_>,
       mut trace: Option<&mut Trace>,
   ) -> Result<Vec<SegmentHits>, Error> {
       let mut folded = String::new();
       let mut matches = Vec::with_capacity(self.segments.len());
       for &segment in &self.segments {
           cancel.check()?;
           let slots = self.eval_expr(
               cancel,
               plan,
               plan.expr,
               segment,
               Slots::all(segment.count()),
               &mut folded,
               trace.as_deref_mut(),
           )?;
           matches.push(SegmentHits { segment, slots });
       }
       Ok(matches)
   }
   ```
3. Implement `eval_expr` and `eval_leaf` on `impl<'a, R> Collection<'a, R>` (each `<= 45` lines):
   ```rust
   #[allow(clippy::too_many_arguments)]
   fn eval_expr(
       &self,
       cancel: &crate::CancelToken,
       plan: &Plan<'_>,
       expr: &FilterExpr,
       segment: SegmentRange,
       input: Slots,
       folded: &mut String,
       mut trace: Option<&mut Trace>,
   ) -> Result<Slots, Error> {
       cancel.check()?;
       match expr {
           FilterExpr::Leaf(term_index) => {
               self.eval_leaf(cancel, plan, *term_index, segment, input, folded, trace)
           }
           FilterExpr::All(nodes) => {
               let mut current = input;
               for node in nodes {
                   current = self.eval_expr(
                       cancel,
                       plan,
                       node,
                       segment,
                       current,
                       folded,
                       trace.as_deref_mut(),
                   )?;
               }
               Ok(current)
           }
           FilterExpr::Not(child) => {
               let matched =
                   self.eval_expr(cancel, plan, child, segment, input.clone(), folded, trace)?;
               let mut out = input;
               out.subtract(&matched);
               Ok(out)
           }
           FilterExpr::Any(nodes) => {
               // Evaluate each branch only on slots not yet matched by earlier branches
               // (preserves exact short-circuiting and diagnostic observation counts).
               let mut remaining = input.clone();
               for node in nodes {
                   let branch = self.eval_expr(
                       cancel,
                       plan,
                       node,
                       segment,
                       remaining.clone(),
                       folded,
                       trace.as_deref_mut(),
                   )?;
                   remaining.subtract(&branch);
               }
               let mut out = input;
               out.subtract(&remaining);
               Ok(out)
           }
       }
   }
   ```
   *(To avoid `#[allow(clippy::too_many_arguments)]` on `eval_expr` too, group `(cancel, plan, segment, folded, trace)` into a small `struct SegmentEval<'a, 'q, 't>` with method `eval(&mut self, expr: &FilterExpr, input: Slots) -> Result<Slots, Error>`! That keeps both `eval` and `eval_leaf` down to 3 arguments each!)*
   - Inside `eval_leaf(term_index, input)`:
     - Same exact logic as lines 392–415 of `execute.rs`:
       - Compute `route = self.segment_route(term_plan.route(), segment.index())` and `skipped = input.is_empty()`.
       - Wrap `let mut hits = SegmentHits { segment, slots: input };`.
       - If `trace` is `Some`: record `work.input_slots`, run `self.apply(...)` if `!skipped`, record `work.output_slots`, call `trace.observe(...)`.
       - Else if `!skipped`: run `self.apply(...)`.
       - Return `Ok(hits.slots)`.

---

### Step 3: Remove Duplicate `Expr` from `crates/core/src/query/file_filter.rs`

1. Delete `enum Expr` and `impl Expr` (lines 50–178) from `crates/core/src/query/file_filter.rs`.
2. Change `FileFilter::expr` field type from `Expr` to `super::plan::FilterExpr`.
3. In `FileFilter::new_with_relations` (lines 222–227):
   - Replace:
     ```rust
     let expr = Expr::conjunction(&query.terms);
     let positive_conjunction = plan
         .program
         .iter()
         .all(|i| matches!(i, super::plan::Instruction::Leaf(_)));
     ```
     with:
     ```rust
     let expr = plan.expr.clone();
     let positive_conjunction = expr.is_positive_conjunction();
     ```
   - All existing calls `self.expr.bounds(...)`, `self.expr.eval_partial(...)`, and `self.expr.matches(...)` continue working identically on `plan::FilterExpr`!

---

### Step 4: Introduce `FileSortPlan`, `SectionRequest`, `PageWindow`, and `DeliveryStage` in `crates/core/src/query/files.rs`

1. **Define the 4 clean internal stage types near the top of `crates/core/src/query/files.rs`:**
   ```rust
   /// Bundled request parameters for a file-collection query execution.
   pub(super) struct SectionRequest<'a> {
       pub(super) query: Arc<Query<'static>>,
       pub(super) delivery: FileDelivery,
       pub(super) evidence: Option<crate::EvidenceOptions>,
       pub(super) raw: Option<crate::RawQueryOptions>,
       pub(super) cancel: &'a crate::CancelToken,
   }

   /// Single source of truth for file-query scan sorting, payload retention, and page selection.
   enum FileSortPlan<'a> {
       InputOrder,
       Indexed {
           index: usize,
           forward: Option<Vec<ForwardSortSource<'a>>>,
       },
       IndexedPrefix {
           index: usize,
       },
       /// Every sort key is readable in memory (metadata and/or covering forward columns).
       InMemoryKeys(Vec<ForwardSortSource<'a>>),
       MetadataPrefix {
           prefix: usize,
       },
       ComputedScan,
       RelationOrder(&'a dyn super::relation_cache::RelationPage),
   }

   /// Validated pagination slice `[start .. start + count)` within `total` surviving hits.
   #[derive(Clone, Copy)]
   struct PageWindow {
       total: u64,
       start: usize,
       count: usize,
   }

   /// Prepared delivery configuration shared across structured and raw result sections.
   struct DeliveryStage<'a> {
       started: Instant,
       delivery: FileDelivery,
       internal: FileDelivery,
       prepared: Option<&'a super::evidence::PreparedEvidence<'a>>,
       raw_evidence: Option<&'a super::evidence::PreparedEvidence<'a>>,
       relations: Option<&'a ResolvedRelations>,
       cancel: &'a crate::CancelToken,
   }
   ```
2. **Implement `FileSortPlan<'a>`:**
   ```rust
   impl<'a> FileSortPlan<'a> {
       fn resolve<L: FileLoader>(
           collection: &'a FileCollection<L>,
           route: SortRoute,
           sorts: &[crate::Sort],
           order: Option<&'a dyn super::relation_cache::RelationPage>,
       ) -> Self {
           if let Some(order) = order {
               return Self::RelationOrder(order);
           }
           match route {
               SortRoute::InputOrder => Self::InputOrder,
               SortRoute::Indexed { index } => Self::Indexed {
                   index,
                   forward: collection.resolve_forward_sorts(sorts),
               },
               SortRoute::IndexedPrefix { index } => Self::IndexedPrefix { index },
               SortRoute::Metadata => Self::InMemoryKeys(
                   collection
                       .resolve_forward_sorts(sorts)
                       .expect("metadata sorts resolve in memory"),
               ),
               SortRoute::MetadataPrefix => {
                   let prefix = sorts
                       .iter()
                       .take_while(|s| s.path.metadata().is_some())
                       .count();
                   assert!(prefix > 0);
                   Self::MetadataPrefix { prefix }
               }
               SortRoute::Computed => match collection.resolve_forward_sorts(sorts) {
                   Some(sources) => Self::InMemoryKeys(sources),
                   None => Self::ComputedScan,
               },
           }
       }

       fn needs_scan_sort(&self) -> bool {
           matches!(self, Self::ComputedScan)
       }

       fn retain_strategy(
           &self,
           query: &Query<'_>,
           delivery: FileDelivery,
           compiled: &Arc<[super::collation::CompiledSort]>,
       ) -> RetainStrategy {
           if matches!(self, Self::RelationOrder(_))
               || !delivery.needs_bytes()
               || query.limit == Some(0)
           {
               return RetainStrategy::None;
           }
           let top_k = query
               .limit
               .and_then(|limit| query.offset.checked_add(limit))
               .and_then(|size| usize::try_from(size).ok())
               .filter(|&size| size <= scan::RETAIN_TOPK_MAX);
           match (self, top_k) {
               (Self::InputOrder, Some(top_k)) => RetainStrategy::InputOrder { top_k },
               (Self::ComputedScan, Some(top_k)) => RetainStrategy::Computed {
                   top_k,
                   sorts: compiled.clone(),
               },
               _ => RetainStrategy::Bounded,
           }
       }
   }
   ```
3. **Update `scan_order`, `select_sections`, `select_page`, `metadata_prefix_page`, `in_memory_sort_page`, `deliver_sections`, `deliver_raw_page`, and `execute_sections_with_relations`:**
   - `scan_order` takes `sort_plan: &FileSortPlan<'_>` (deletes `route: SortRoute` and `skip_sort_scan: bool`; simply checks `sort_plan.needs_scan_sort()`!).
   - Delete standalone `fn retain_strategy(...)` (replaced by `FileSortPlan::retain_strategy`).
   - In `select_sections`:
     - Build `let sort_plan = FileSortPlan::resolve(self, route, &filter.query.sort, order);` **once**.
     - Call `scan_order(&filter.query, &sort_plan, certain, &hits, &mut pending)` and `sort_plan.retain_strategy(&filter.query, delivery, &filter.compiled)`.
     - Pass `&sort_plan` directly into `self.select_page(filter, &sort_plan, hits, deferred, strategy, &mut scan).await?` (removes the `if let Some(order) = order { ... } else { ... }` split in `select_sections`!).
   - In `select_page`:
     - Merge verified hits first (`self.include_verified_hits(&mut hits, scan, &filter.cancel)?;`).
     - Match cleanly on `sort_plan`:
       - `FileSortPlan::RelationOrder(order)` → `return order.page(&filter, &hits, scan).await;` (note: `order.page` already handles `total` and empty pages itself, preserving exact existing behavior!).
       - Otherwise compute `window = PageWindow { total, start, count }`; if `window.count == 0`, return `Ok((window.total, Vec::new()))`.
       - Match on `sort_plan`:
         - `FileSortPlan::InputOrder` → `self.input_order_page(&hits, window)`
         - `FileSortPlan::Indexed { index, forward }`:
           - If `let Some(sources) = forward` AND `window.total as usize <= SMALL_INDEXED_SORT_MAX` AND `self.segments.len() >= SMALL_INDEXED_MIN_SEGMENTS`:
             `self.in_memory_sort_page(&filter, &hits, sources, window)?`
           - Else: `merge::file_page(...)`
         - `FileSortPlan::IndexedPrefix { index }` → `self.indexed_prefix_page(filter, *index, hits, window, strategy, scan).await?`
         - `FileSortPlan::InMemoryKeys(sources)` → `self.in_memory_sort_page(&filter, &hits, sources, window)?` (handles **both** `SortRoute::Metadata` and `forward_computed` with bounded `select_nth_unstable_by`!)
         - `FileSortPlan::MetadataPrefix { prefix }` → `self.metadata_prefix_page(filter, *prefix, &hits, window, strategy, scan).await?` (deletes the `if route == SortRoute::Metadata` branch from the old `metadata_page`!)
         - `FileSortPlan::ComputedScan` → `self.computed_sort_page(filter, deferred, strategy, scan, window).await?`
         - `FileSortPlan::RelationOrder(_)` → `unreachable!()` (already returned above).
   - Rename `forward_computed_page` → `in_memory_sort_page` (taking `window: PageWindow`) and `metadata_page` → `metadata_prefix_page` (taking `prefix: usize, window: PageWindow`).
   - Update `execute_sections_with_relations` to accept `req: SectionRequest<'a>`, `relations: Option<&mut ResolvedRelations>`, `order: Option<&dyn RelationPage>`, `emit`, `emit_raw` (5 arguments — remove `#[allow(clippy::too_many_arguments)]`!).
   - Update `deliver_sections` and `deliver_raw_page` to accept `stage: &DeliveryStage<'_>` (remove `#[allow(clippy::too_many_arguments)]` from both, AND from `indexed_prefix_page` and `metadata_prefix_page`!).
   - Update the 3 callers of `execute_sections_with_relations` (`crates/core/src/query/files.rs:139`, `crates/core/src/query/relation.rs:1144`, `crates/core/src/query/relation.rs:1174`) to pass `SectionRequest { ... }`.

---

### Step 5: Add Targeted Unit Tests (All in `.test.rs` Files)

1. **`crates/core/src/query/diagnostics.test.rs`:**
   - Add `nested_and_or_not_preserves_sort_bounds_and_trace_observations`: verify nested `Term::And([Term::And([a, b]), c])` still derives `SortBounds` and `positive_conjunction`, and complex `Or` / `Not` queries produce exact `SegmentObservation` (`input_slots`, `output_slots`, `skipped`) matching De Morgan short-circuiting.
2. **`crates/core/src/ingestion/files/metadata.test.rs`:**
   - Add `metadata_sort_uses_bounded_in_memory_page_selection`: verify `SORT BY @path DESC` / `@size ASC, @path ASC` with `offset` + `limit` (both small and large pages) matches full sorted order and opens zero source files for `FileDelivery::Locator`.

---

### Step 6: Full Verification Suite, Static Audits & Smoke Benchmark

Run in `/home/simon/source/obj-integration-simplify-query-pipeline-stages`:

```bash
set -euo pipefail
cargo fmt --all --check
cargo clippy --workspace --all-targets --all-features --locked --offline -- -D warnings
cargo clippy -p obj-core --no-default-features --locked --offline -- -D warnings
cargo clippy -p obj-cli --no-default-features --all-targets --locked --offline -- -D warnings
cargo test --workspace --all-targets --all-features --locked --offline
cargo test -p obj-core --no-default-features --locked --offline
cargo test -p obj-cli --no-default-features --all-targets --locked --offline
cargo test --workspace --doc --all-features --locked --offline
```

Static audits (must all pass):
- Zero matches for `enum Instruction|plan\.program|bindings\.program|enum Expr` in `crates/core/src/query/`.
- Zero matches for `too_many_arguments` in `crates/core/src/query/files.rs` and `crates/core/src/query/execute.rs`.
- Zero added `unsafe` blocks (`git diff main..HEAD -- crates/ | grep -E '^\+.*unsafe'` empty).
- Zero edits to `docs/human/`.
- Zero added lines `> 100` columns across `crates/`.
- Zero new/modified production functions `> 70` lines across `crates/`.

Smoke benchmark & parity check:
- Build release `bench_musenalm_json` and `bench_amazon_reviews` and run `--open-cache` query passes (150 Musenalm queries + 6 Amazon FTS + 4 Amazon no-FTS + 6 relation queries), confirming 100% exact totals/page sizes and zero query latency regression vs. `main`.
- Move this task file to `docs/ai/done/simplify-query-pipeline-stages.md` with a concise Implementation Report (line-count delta, validation results, query smoke timings) and retain the integration worktree for merge review.

## Implementation report

Completed 2026-12-04 on `integration/simplify-query-pipeline-stages`, based on
`main` at `573d11c6d8`. Implementation commit `e6cd4c0726` covers all six steps.

- Planning binds one Boolean expression, flattens nested conjunctions and derives sort bounds
  from positive root leaves. Resident evaluation preserves per-leaf short-circuit observations.
  File filtering uses the same expression for bounds, partial truth and verification.
- File selection resolves the sort plan once. Metadata and covering forward-column sorts use
  bounded page selection. Prefix sorts still read secondary keys only for intersecting ties.
  Requests, page windows and delivery configuration carry the stage parameters.
- Regression tests cover nested Boolean bounds and trace counts, plus small, large, truncated
  and empty metadata pages with zero locator file opens. Production Rust grew by 71 lines
  (500 added, 429 removed). Tests added 95 lines. No public API or persisted format changed.

### Verification

Ran all eight Cargo commands in Step 6 as written. Formatting and all three Clippy checks passed.
The all-features workspace suite passed 485 tests. The minimal core and CLI commands passed 190
and 38 respectively, and the workspace documentation suite passed 6. All static audits passed.
The longest changed production function is 70 lines. The existing resident prefix-sort helper
now accepts the selected buckets, removing the last argument-count suppression in execute.rs.

### Release query benchmarks

Built both revisions with
`cargo build --release --locked --offline -p obj-loader-json --example bench_musenalm_json --example bench_amazon_reviews`.
Ran on Linux 7.3.3, Intel Core i9-13900K, Rust 1.100.0, with affinity fixed to CPUs 0–15.
Each pair used the same main-built cache, with one warmup pair and alternating revision order.
Commands were `bench_musenalm_json --legacy-only --open-cache DIR` and
`bench_amazon_reviews --data-dir REVIEWS [--no-fts] --open-cache DIR`.
Musenalm contained 148,486 records. Amazon contained 1,000,000 reviews.

The stock six-query relation runner builds its own index. For cache-open parity, a temporary
wrapper reused its fixture and six query bodies, saved its relation-enabled index once, reopened
it with each revision, and recorded emitted page sizes with the totals. Relation timings sum
the six query durations and exclude the open. All 150 Musenalm totals matched the benchmark
oracle. All 166 totals and page sizes matched across revisions and measured passes.

| Query suite | Pairs | Main median (ms) | Branch median (ms) | Paired median change, ms (95% interval) |
| --- | ---: | ---: | ---: | ---: |
| Musenalm, 150 queries | 12 | 627.836 | 617.710 | +5.826 (−21.651 to +30.507) |
| Amazon FTS, 6 queries | 12 | 31.391 | 31.926 | +0.535 (−0.327 to +1.744) |
| Amazon without FTS, 4 queries | 12 | 3.446 | 3.377 | −0.025 (−0.123 to +0.032) |
| Musenalm relations, 6 queries | 12 | 79.525 | 80.657 | +1.494 (−1.272 to +6.462) |
| Amazon FTS follow-up | 40 | 31.255 | 31.252 | +0.094 (−0.111 to +0.536) |
| Musenalm relations follow-up | 40 | 78.671 | 78.974 | +0.387 (−0.434 to +1.011) |

Intervals are distribution-free sign intervals for the median paired difference. The follow-up
checked the two suites with slower initial medians. All intervals include zero. These timings
detected no sustained suite-level regression within the precision of the smoke benchmark.

Integration worktree retained for merge review at
`/home/simon/source/obj-integration-simplify-query-pipeline-stages`.
No subordinate worktrees, outstanding issues or merge to main.
