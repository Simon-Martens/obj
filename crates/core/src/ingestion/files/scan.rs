use super::*;
use crate::model::ScalarKey;

/// Worker operation for a batch of borrowed source ranges.
trait BatchAction<L: FileLoader>: Send + Sync + 'static {
    type Output: Send;
    type State<'a>: Send + Sync;
    fn prepare(&self) -> Result<Self::State<'_>, Error>;
    fn visit(
        &self,
        state: &Self::State<'_>,
        loader: &L,
        scratch: &mut L::Scratch,
        batch: Candidates<'_>,
        out: &mut Vec<Self::Output>,
    ) -> impl Future<Output = Result<(), Error>> + Send;
}

/// State shared across all workers verifying a single query leaf.
struct Verify {
    query: Arc<Query<'static>>,
    term: Term<'static>,
    finder: Option<TextFinder>,
}
impl<L: FileLoader> BatchAction<L> for Verify {
    type Output = usize;
    type State<'a> = crate::query::term::BoundTerm<'a>;
    fn prepare(&self) -> Result<Self::State<'_>, Error> {
        crate::query::term::BoundTerm::bind(&self.term)
    }
    async fn visit(
        &self,
        state: &Self::State<'_>,
        loader: &L,
        scratch: &mut L::Scratch,
        batch: Candidates<'_>,
        out: &mut Vec<usize>,
    ) -> Result<(), Error> {
        let request = ScanQuery {
            query: &self.query,
            term: &self.term,
            text: self.finder.as_ref(),
            bound: state,
        };
        let ordinals = batch.ordinals;
        let mut flags = [false; read::BATCH];
        loader
            .scan(request, batch, scratch, &mut flags[..ordinals.len()])
            .await?;
        out.extend(
            ordinals
                .iter()
                .zip(flags)
                .filter_map(|(&i, yes)| yes.then_some(i)),
        );
        Ok(())
    }
}

impl<L: FileLoader> BatchAction<L> for crate::Sort {
    type Output = (Option<ScalarKey>, usize);
    type State<'a> = ();
    fn prepare(&self) -> Result<(), Error> {
        Ok(())
    }
    async fn visit(
        &self,
        _: &Self::State<'_>,
        loader: &L,
        scratch: &mut L::Scratch,
        batch: Candidates<'_>,
        out: &mut Vec<Self::Output>,
    ) -> Result<(), Error> {
        for (hit, bytes) in batch.iter() {
            let input = FileInput {
                path: hit.path,
                range: hit.range,
                bytes,
            };
            let key = loader
                .open(input, scratch, |id, row| {
                    if id != hit.id {
                        return Err(catalog::stale(hit.path));
                    }
                    let mut key = None;
                    self.path.visit(row, |value| {
                        let scalar = ScalarKey::from_value(value, &mut String::new())?;
                        if scalar >= ScalarKey::EmptyArray {
                            return Err(Error::ContainerSortKey {
                                ordinal: hit.ordinal,
                            });
                        }
                        key = Some(scalar);
                        Ok(())
                    })?;
                    Ok(key)
                })
                .await?;
            out.push((key, hit.ordinal as usize));
        }
        Ok(())
    }
}
impl<L: FileLoader> FileCollection<L> {
    async fn visit_candidates<A: BatchAction<L>>(
        &self,
        mut ordinals: Vec<usize>,
        action: A,
    ) -> Result<Vec<Vec<A::Output>>, Error> {
        if ordinals.is_empty() {
            return Ok(Vec::new());
        }
        let location = |i: &usize| {
            let r = self.catalog.sources.rows()[*i];
            (r.file, r.start, r.end)
        };
        if !ordinals.is_sorted_by_key(location) {
            ordinals.sort_unstable_by_key(location);
        }
        let size = ordinals
            .len()
            .div_ceil(self.workers)
            .clamp(1, read::BATCH * 8);
        let count = ordinals.len().div_ceil(size);
        let (ordinals, action) = (Arc::new(ordinals), Arc::new(action));
        let results = workers::run(count, self.workers, |jobs| {
            let (loader, catalog, ordinals, action) = (
                self.loader.clone(),
                self.catalog.clone(),
                ordinals.clone(),
                action.clone(),
            );
            async move {
                let mut reader = read::Reader::default();
                let mut scratch = L::Scratch::default();
                let mut out = Vec::new();
                let state = action.prepare()?;
                while let Some(i) = jobs.next() {
                    let mut rest = &ordinals[i * size..((i + 1) * size).min(ordinals.len())];
                    while !rest.is_empty() {
                        let window = reader.window(&catalog.sources, rest, &jobs).await?;
                        let (ordinals, tail) = rest.split_at(window.count);
                        let batch = Candidates {
                            catalog: &catalog,
                            ordinals,
                            reader: window.reader,
                        };
                        action
                            .visit(&state, &loader, &mut scratch, batch, &mut out)
                            .await?;
                        rest = tail;
                    }
                }
                Ok(out)
            }
        })
        .await?;
        Ok(results)
    }
    pub(crate) async fn verify_files(
        &self,
        query: Arc<Query<'static>>,
        term: Term<'static>,
        ordinals: Vec<usize>,
    ) -> Result<impl Iterator<Item = usize> + use<L>, Error> {
        let finder = match &term {
            Term::Fts { needle, case } => Some(TextFinder::new(needle, *case)?),
            _ => None,
        };
        self.visit_candidates(
            ordinals,
            Verify {
                query,
                term,
                finder,
            },
        )
        .await
        .map(|chunks| chunks.into_iter().flatten())
    }

    pub(crate) async fn sort_files(
        &self,
        sort: crate::Sort,
        ordinals: Vec<usize>,
    ) -> Result<impl Iterator<Item = usize> + use<L>, Error> {
        let direction = sort.direction;
        let chunks = self.visit_candidates(ordinals, sort).await?;
        let mut ranks = Vec::with_capacity(chunks.iter().map(Vec::len).sum());
        for chunk in chunks {
            ranks.extend(chunk);
        }
        ranks.sort_unstable_by(|(a, i), (b, j)| {
            use std::cmp::Ordering;
            match (a, b) {
                (Some(a), Some(b)) if direction == crate::SortDirection::Descending => b.cmp(a),
                (Some(a), Some(b)) => a.cmp(b),
                (Some(_), None) => Ordering::Less,
                (None, Some(_)) => Ordering::Greater,
                _ => Ordering::Equal,
            }
            .then_with(|| i.cmp(j))
        });
        Ok(ranks.into_iter().map(|(_, i)| i))
    }
}
