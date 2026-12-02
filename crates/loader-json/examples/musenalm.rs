//! Load every collection specified under examples/musenalm/.objekte/collections.
//! cargo run --release -p obj-loader-json --example musenalm
#[path = "musenalm/fixture.rs"]
mod fixture;
use obj_core::BuildOptions;
use obj_loader_json::JsonLoader;
use std::error::Error;

fn main() -> Result<(), Box<dyn Error>> {
    let runtime = tokio::runtime::Builder::new_multi_thread().build()?;
    let mut total = 0;
    for (name, path, settings) in fixture::schemas()? {
        let collection = runtime.block_on(
            JsonLoader::new(path)?
                .settings(settings)
                .build(BuildOptions::default()),
        )?;
        let count = collection.catalog().len();
        println!(
            "{}: {count} records, {} indexes",
            name,
            collection.indexes().len()
        );
        total += count;
    }
    println!("Total: {total} records");
    Ok(())
}
