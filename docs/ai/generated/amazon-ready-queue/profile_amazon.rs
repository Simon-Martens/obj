//! Time construction of the local million-file Musical Instruments review fixture.
use obj_core::{BuildOptions, Settings, profile_probe::Process};
use obj_loader_json::JsonLoader;
use std::{error::Error, num::NonZeroUsize, path::PathBuf};

fn main() -> Result<(), Box<dyn Error>> {
    let path =
        PathBuf::from(std::env::args_os().nth(1).expect("reviews directory")).canonicalize()?;
    let runtime = tokio::runtime::Runtime::new()?;
    let settings = Settings {
        fields: vec!["rating".parse()?, "helpful_vote".parse()?],
        auto_fts: true,
    };
    let options = BuildOptions {
        max_workers: NonZeroUsize::new(10),
    };
    let loader = JsonLoader::new(path)?;
    let clock = Process::start();
    let collection = runtime.block_on(loader.load(settings, options))?;
    let times = clock.elapsed();
    let catalog = collection.catalog();
    assert_eq!(catalog.len(), 1_000_000);
    for (id, ordinal) in [("0000001", 0), ("0500000", 499_999), ("1000000", 999_999)] {
        assert_eq!(catalog.metadata(id).expect("fixture ID").ordinal, ordinal);
    }
    println!(
        "{}",
        serde_json::json!({"records":catalog.len(),"build_ns":times})
    );
    Ok(())
}
