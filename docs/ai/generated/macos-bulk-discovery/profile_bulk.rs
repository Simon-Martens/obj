use obj_core::{
    BuildOptions, Settings,
    profile_probe::{Process, WALK_NS},
};
use obj_loader_json::JsonLoader;
use std::{
    error::Error,
    hash::{DefaultHasher, Hash, Hasher},
    num::NonZeroUsize,
    path::PathBuf,
    sync::atomic::Ordering,
};

fn main() -> Result<(), Box<dyn Error>> {
    let dir =
        PathBuf::from(std::env::args_os().nth(1).expect("reviews directory")).canonicalize()?;
    let runtime = tokio::runtime::Runtime::new()?;
    let loader = JsonLoader::new(dir)?;
    let settings = Settings {
        fields: vec!["rating".parse()?, "helpful_vote".parse()?],
        auto_fts: true,
    };
    let options = BuildOptions {
        max_workers: NonZeroUsize::new(10),
    };
    let timer = Process::start();
    let collection = runtime.block_on(loader.load(settings, options))?;
    let elapsed = timer.elapsed();
    let walk_ns = WALK_NS.load(Ordering::Relaxed);
    let catalog = collection.catalog();
    assert_eq!(catalog.len(), 1_000_000);
    let mut digest = DefaultHasher::new();
    for ordinal in 0..1_000_000 {
        let id = format!("{:07}", ordinal + 1);
        let hit = catalog.metadata(&id).expect("all fixture IDs present");
        assert_eq!(hit.ordinal, ordinal);
        assert_eq!(hit.range, 0..hit.version.len);
        hit.id.hash(&mut digest);
        hit.path.hash(&mut digest);
        hit.version.modified.hash(&mut digest);
        hit.version.len.hash(&mut digest);
    }
    println!(
        "{}",
        serde_json::json!({"records":catalog.len(), "build_ns":elapsed,
             "walk_ns":walk_ns, "catalog_digest":digest.finish()})
    );
    Ok(())
}
