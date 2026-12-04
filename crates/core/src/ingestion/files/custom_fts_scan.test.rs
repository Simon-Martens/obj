//! Exercise both FileLoader scan entry points with one candidate per source file.

use super::*;
use crate::{FtsSink, Visitor, helpers};

/// This decoded JSON record exposes two input fields as one derived span.
struct Row(Value);

impl Record for Row {
    fn read(&self, emit: &mut Visitor<'_>) -> Result<(), Error> {
        self.0.read(emit)
    }

    fn read_fts(&self, name: &str, sink: &mut FtsSink<'_>) -> Result<(), Error> {
        assert_eq!(name, "custom_norm");
        let text = sink.buffer();
        text.push_str(self.0["prefix"].as_str().unwrap());
        text.push('_');
        text.push_str(self.0["suffix"].as_str().unwrap());
        sink.emit_buffer().map(|_| ())
    }
}

/// The default scanner borrows the same decoded row for every residual term and sort key.
struct DefaultLoader {
    paths: Vec<PathBuf>,
    parses: AtomicUsize,
}

impl DefaultLoader {
    fn parse(&self, bytes: &[u8]) -> Result<Row, Error> {
        self.parses.fetch_add(1, Ordering::Relaxed);
        serde_json::from_slice(bytes)
            .map(Row)
            .map_err(|error| Error::Reader(error.to_string()))
    }

    fn new(dir: &Folder) -> Self {
        let paths = [1900, 1700, 1850]
            .into_iter()
            .enumerate()
            .map(|(i, year)| {
                let path = dir.0.join(i.to_string());
                let bytes = serde_json::to_vec(&serde_json::json!({
                    "year": year, "body": "body_word", "prefix": "Normalized", "suffix": "Word"
                }))
                .unwrap();
                fs::write(&path, bytes).unwrap();
                path
            })
            .collect();
        Self {
            paths,
            parses: AtomicUsize::default(),
        }
    }
}

impl FileLoader for DefaultLoader {
    type Scratch = (String, String);

    async fn discover(&self, sender: Discovery) -> Result<(), Error> {
        sender.ordered(self.paths.iter().cloned()).await
    }

    async fn records(
        &self,
        input: FileInput<'_>,
        _: &mut Self::Scratch,
        mut emit: impl FnMut(Range<u64>, &str, &[&str], &dyn Record) -> Result<(), Error> + Send,
    ) -> Result<(), Error> {
        let row = self.parse(input.bytes)?;
        emit(
            0..input.version.len,
            input.path.file_name().unwrap().to_str().unwrap(),
            &[],
            &row,
        )
    }

    fn decode(
        &self,
        _: FileHit<'_>,
        bytes: &[u8],
        _: &mut Self::Scratch,
        emit: &mut dyn FnMut(&dyn Record) -> Result<(), Error>,
    ) -> Result<(), Error> {
        emit(&self.parse(bytes)?)
    }
}

/// The overridden scanner records the range deliveries and index selectors it receives.
struct CustomScanner {
    loader: DefaultLoader,
    range_deliveries: AtomicUsize,
    default_terms: AtomicUsize,
    custom_terms: AtomicUsize,
}

impl FileLoader for CustomScanner {
    type Scratch = (String, String);

    async fn discover(&self, sender: Discovery) -> Result<(), Error> {
        self.loader.discover(sender).await
    }

    async fn records(
        &self,
        input: FileInput<'_>,
        scratch: &mut Self::Scratch,
        emit: impl FnMut(Range<u64>, &str, &[&str], &dyn Record) -> Result<(), Error> + Send,
    ) -> Result<(), Error> {
        self.loader.records(input, scratch, emit).await
    }

    fn decode(
        &self,
        hit: FileHit<'_>,
        bytes: &[u8],
        scratch: &mut Self::Scratch,
        emit: &mut dyn FnMut(&dyn Record) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.loader.decode(hit, bytes, scratch, emit)
    }

    async fn scan(
        &self,
        mut query: ScanQuery<'_>,
        bytes: &[u8],
        _: &mut Self::Scratch,
    ) -> Result<ScanResult, Error> {
        self.range_deliveries.fetch_add(1, Ordering::Relaxed);
        let row = self.loader.parse(bytes)?;
        let text = query.take_scratch().expect("file scan worker");
        query.evaluate_with_text(&row, text, |name, finder, buf| match name {
            None => {
                self.default_terms.fetch_add(1, Ordering::Relaxed);
                Ok(helpers::scan_str(
                    finder,
                    row.0["body"].as_str().unwrap(),
                    buf.fold_mut(),
                ))
            }
            Some(name) => {
                self.custom_terms.fetch_add(1, Ordering::Relaxed);
                helpers::scan_fts(&row, name, finder, buf)
            }
        })
    }
}

async fn compound_query<L: FileLoader>(files: &FileCollection<L>) -> u64 {
    let query = Query::parse(
        r#"year >= 1800 && "body_word" && custom_norm:"normalized_word":i SORT BY year ASC"#,
    )
    .unwrap();
    let mut ids = Vec::new();
    let summary = files
        .query(query)
        .delivery(FileDelivery::Locator)
        .for_each(|result| ids.push(result.hit.id.to_owned()))
        .await
        .unwrap();
    assert_eq!(ids, ["2", "0"]);
    assert_eq!(summary.total, 2);
    assert_eq!(summary.delivery_files_opened, 0);
    // Each candidate occupies a separate file, so coalescing cannot hide an extra open.
    assert_eq!(summary.scan_files_opened, summary.candidates_scanned);
    summary.candidates_scanned
}

#[test]
fn default_scan_verifies_derived_text_and_sorts_during_one_decode() {
    let dir = Folder::new();
    runtime().block_on(async {
        let settings = Settings::new().fts_index("custom_norm");
        let files = FileCollection::build(DefaultLoader::new(&dir), settings, workers(1))
            .await
            .unwrap();
        assert_eq!(files.loader.parses.swap(0, Ordering::Relaxed), 3);
        let scanned = compound_query(&files).await;
        assert_eq!(files.loader.parses.load(Ordering::Relaxed) as u64, scanned);
    });
}

#[test]
fn custom_scanner_receives_both_index_selectors_and_one_range_per_candidate() {
    let dir = Folder::new();
    runtime().block_on(async {
        let loader = CustomScanner {
            loader: DefaultLoader::new(&dir),
            range_deliveries: AtomicUsize::default(),
            default_terms: AtomicUsize::default(),
            custom_terms: AtomicUsize::default(),
        };
        let settings = Settings::new().fts_index("custom_norm");
        let files = FileCollection::build(loader, settings, workers(1))
            .await
            .unwrap();
        assert_eq!(files.loader.loader.parses.swap(0, Ordering::Relaxed), 3);
        let scanned = compound_query(&files).await;
        assert_eq!(
            files.loader.loader.parses.load(Ordering::Relaxed) as u64,
            scanned
        );
        assert_eq!(
            files.loader.range_deliveries.load(Ordering::Relaxed) as u64,
            scanned
        );
        assert!(files.loader.default_terms.load(Ordering::Relaxed) >= 2);
        assert!(files.loader.custom_terms.load(Ordering::Relaxed) >= 2);
    });
}
