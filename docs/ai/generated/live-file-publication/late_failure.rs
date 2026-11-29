//! One JSON value per line. The last malformed line follows two complete private segments.
use obj_core::{
    BuildOptions, Error, FileCollection, FileLoader, Record, Settings,
    ingestion::{FileInput, ScanQuery, ScanResult},
};
use std::{ops::Range, path::PathBuf, time::Instant};
struct Lines(PathBuf);
impl FileLoader for Lines {
    type Scratch = String;
    #[cfg(live)]
    async fn discover(&self, out: obj_core::ingestion::Discovery) -> Result<(), Error> {
        out.send(vec![self.0.clone()]).await
    }
    #[cfg(not(live))]
    async fn files(&self) -> Result<Vec<PathBuf>, Error> {
        Ok(vec![self.0.clone()])
    }
    async fn records(
        &self,
        src: FileInput<'_>,
        _: &mut String,
        mut emit: impl FnMut(Range<u64>, &str, &dyn Record) -> Result<(), Error> + Send,
    ) -> Result<(), Error> {
        let mut offset = 0;
        for line in src.bytes.split(|b| *b == b'\n') {
            let value: serde_json::Value =
                serde_json::from_slice(line).map_err(|e| Error::Reader(e.to_string()))?;
            let end = offset + line.len() as u64;
            emit(offset..end, value["id"].as_str().unwrap(), &value)?;
            offset = end + 1;
        }
        Ok(())
    }
    async fn scan(
        &self,
        q: ScanQuery<'_>,
        bytes: &[u8],
        s: &mut String,
    ) -> Result<ScanResult, Error> {
        let row: serde_json::Value =
            serde_json::from_slice(bytes).map_err(|e| Error::Reader(e.to_string()))?;
        q.evaluate(&row, s)
    }
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let loader = Lines(PathBuf::from(std::env::args_os().nth(1).unwrap()));
    let rt = tokio::runtime::Runtime::new()?;
    let start = Instant::now();
    #[cfg(live)]
    {
        let (available, finished) = rt.block_on(async {
            let s = FileCollection::start(loader, Settings::default(), BuildOptions::default())?;
            let mut changes = s.subscribe();
            loop {
                if s.progress().failed_files > 0 {
                    break;
                }
                changes.changed().await.unwrap();
            }
            let available = start.elapsed().as_nanos();
            let col = s.finish().await?;
            let finished = start.elapsed().as_nanos();
            assert!(col.catalog().is_empty());
            assert_eq!(
                col.search_failed("BROKEN", obj_core::CaseSensitivity::Sensitive)
                    .await?
                    .len(),
                1
            );
            Ok::<_, Error>((available, finished))
        })?;
        println!("{{\"failure_ns\":{available},\"complete_ns\":{finished},\"searchable\":true}}");
    }
    #[cfg(not(live))]
    {
        assert!(
            rt.block_on(FileCollection::build(
                loader,
                Settings::default(),
                BuildOptions::default()
            ))
            .is_err()
        );
        println!(
            "{{\"failure_ns\":{},\"searchable\":false}}",
            start.elapsed().as_nanos()
        );
    }
    Ok(())
}
